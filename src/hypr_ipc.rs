//! Hyprland IPC: request encoding, typed replies, Unix socket transport, and
//! event lines (#316).
//!
//! The pure protocol layer works over byte slices and generic `Read`, `Write`,
//! and `BufRead` values. On Unix, [`send_request`], [`send_batch`],
//! [`discover_instance`], [`resolve_socket_path`], and [`listen_events`] speak
//! directly to `.socket.sock` and `.socket2.sock` with bounded reads, timeouts,
//! allow-list filtering, and coalescing.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Largest encoded request, in bytes, including the `[[BATCH]]` prefix.
pub const MAX_REQUEST_BYTES: usize = 1 << 20;
/// Largest reply read to end of stream, in bytes.
pub const MAX_REPLY_BYTES: usize = 16 << 20;
/// Largest `NAME>>DATA` event line, in bytes, without its newline.
pub const MAX_EVENT_LINE_BYTES: usize = 64 << 10;

const BATCH_PREFIX: &str = "[[BATCH]]";
const MAX_WORD_BYTES: usize = 64;
const MAX_REJECT_TEXT_BYTES: usize = 512;

/// Known query verbs that return structured JSON under `j/<verb>`.
pub const QUERY_VERBS: &[&str] = &[
    "monitors",
    "workspaces",
    "clients",
    "activewindow",
    "activeworkspace",
    "binds",
    "devices",
    "configerrors",
    "instances",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HyprIpcError {
    BadRuntimeDir(&'static str),
    BadSignature(&'static str),
    BadName(&'static str),
    BadArgument(&'static str),
    EmptyBatch,
    TooLarge { what: &'static str, limit: usize },
    Rejected(String),
    Json(String),
    MalformedEvent(&'static str),
    FieldCount { expected: usize, found: usize },
    EventStreamFailed,
    Timeout,
    Interrupted,
    MissingEnv(&'static str),
    NoInstance,
    Unsupported(&'static str),
    Io(String),
}

impl fmt::Display for HyprIpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadRuntimeDir(why) => write!(f, "runtime directory {why}"),
            Self::BadSignature(why) => write!(f, "Hyprland instance signature {why}"),
            Self::BadName(what) => write!(f, "{what} is not a plain name"),
            Self::BadArgument(why) => write!(f, "argument {why}"),
            Self::EmptyBatch => write!(f, "batch has no commands"),
            Self::TooLarge { what, limit } => write!(f, "{what} exceeds {limit} bytes"),
            Self::Rejected(text) => write!(f, "Hyprland rejected the request: {text}"),
            Self::Json(text) => write!(f, "invalid Hyprland JSON: {text}"),
            Self::MalformedEvent(why) => write!(f, "malformed Hyprland event: {why}"),
            Self::FieldCount { expected, found } => {
                write!(f, "expected {expected} event fields, found {found}")
            }
            Self::EventStreamFailed => write!(f, "event stream failed earlier and cannot resync"),
            Self::Timeout => write!(f, "Hyprland IPC operation timed out"),
            Self::Interrupted => write!(f, "Hyprland IPC operation interrupted"),
            Self::MissingEnv(name) => write!(f, "environment variable {name} is not set"),
            Self::NoInstance => write!(f, "no reachable Hyprland instance found"),
            Self::Unsupported(why) => write!(f, "{why}"),
            Self::Io(text) => write!(f, "I/O error: {text}"),
        }
    }
}

impl std::error::Error for HyprIpcError {}

fn io_err(e: io::Error) -> HyprIpcError {
    HyprIpcError::Io(e.to_string())
}

/// Which of Hyprland's two per-instance sockets to address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    /// `.socket.sock`: request and reply.
    Request,
    /// `.socket2.sock`: the event stream.
    Events,
}

/// Resolves `<runtime_dir>/hypr/<signature>/<socket file>`.
///
/// The runtime directory must be an absolute path. The signature may only hold
/// ASCII letters, digits, `_`, `-` and `.`, and may not contain `..` or be `.`,
/// so no environment value can point the connection outside that directory.
pub fn socket_path(
    runtime_dir: &str,
    signature: &str,
    channel: Channel,
) -> Result<PathBuf, HyprIpcError> {
    if runtime_dir.is_empty() || !runtime_dir.starts_with('/') || runtime_dir.contains('\0') {
        return Err(HyprIpcError::BadRuntimeDir("must be an absolute path"));
    }
    if signature.is_empty() {
        return Err(HyprIpcError::BadSignature("is empty"));
    }
    if signature == "." || signature.contains("..") {
        return Err(HyprIpcError::BadSignature(
            "contains a relative path component",
        ));
    }
    if !signature
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.')
    {
        return Err(HyprIpcError::BadSignature(
            "has a character outside [A-Za-z0-9_.-]",
        ));
    }
    let file = match channel {
        Channel::Request => ".socket.sock",
        Channel::Events => ".socket2.sock",
    };
    Ok(PathBuf::from(runtime_dir)
        .join("hypr")
        .join(signature)
        .join(file))
}

/// One command for the command socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request<'a> {
    /// `hyprctl <verb>`, or `j/<verb>` when `json` is set for JSON replies.
    Query { verb: &'a str, json: bool },
    /// `dispatch <dispatcher> <args...>`.
    Dispatch {
        dispatcher: &'a str,
        args: &'a [&'a str],
    },
    /// `getoption <name>`, or `j/getoption <name>` when `json` is set. The name
    /// is an option path such as `general:gaps_in`.
    GetOption { name: &'a str, json: bool },
    /// `reload`.
    Reload,
    /// `eval <expr>`.
    Eval { expr: &'a str },
    /// `keyword <option> <value>`.
    Keyword { option: &'a str, value: &'a str },
    /// `setcursor <theme> <size>`.
    SetCursor { theme: &'a str, size: u32 },
    /// `switchxkblayout <device> <cmd>` where `cmd` is `next`, `prev`, or a layout index.
    SwitchXkbLayout { device: &'a str, cmd: &'a str },
    /// `setenv <name> <value>`.
    SetEnv { name: &'a str, value: &'a str },
    /// `plugin <action>[ <target>]` where `action` is `list`, `load`, or `unload`.
    Plugin {
        action: &'a str,
        target: Option<&'a str>,
    },
}

fn check_word(word: &str, what: &'static str) -> Result<(), HyprIpcError> {
    if word.is_empty()
        || word.len() > MAX_WORD_BYTES
        || !word.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err(HyprIpcError::BadName(what));
    }
    Ok(())
}

/// Option paths hold letters, digits and `_ : . -` only. That set excludes
/// whitespace, newline, NUL and `;`, so the name cannot add a second command.
fn check_option_name(name: &str) -> Result<(), HyprIpcError> {
    if name.is_empty()
        || name.len() > MAX_WORD_BYTES
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b':' | b'.' | b'-'))
    {
        return Err(HyprIpcError::BadName("option name"));
    }
    Ok(())
}

fn check_arg(arg: &str, batch: bool) -> Result<(), HyprIpcError> {
    if arg.bytes().any(|b| b == b'\n' || b == b'\r' || b == 0) {
        return Err(HyprIpcError::BadArgument("contains a newline or NUL"));
    }
    if batch && arg.contains(';') {
        return Err(HyprIpcError::BadArgument("contains ';' inside a batch"));
    }
    Ok(())
}

fn check_token(token: &str, what: &'static str, batch: bool) -> Result<(), HyprIpcError> {
    if token.is_empty() {
        return Err(HyprIpcError::BadName(what));
    }
    if token
        .bytes()
        .any(|b| b.is_ascii_whitespace() || b == 0 || (batch && b == b';'))
    {
        return Err(HyprIpcError::BadArgument(
            "contains whitespace, NUL, or ';' inside a batch",
        ));
    }
    Ok(())
}

fn check_env_name(name: &str) -> Result<(), HyprIpcError> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_WORD_BYTES {
        return Err(HyprIpcError::BadName("environment variable name"));
    }
    if !(bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        || !bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
    {
        return Err(HyprIpcError::BadName("environment variable name"));
    }
    Ok(())
}

fn check_xkb_cmd(cmd: &str) -> Result<(), HyprIpcError> {
    if matches!(cmd, "next" | "prev")
        || (!cmd.is_empty() && cmd.bytes().all(|b| b.is_ascii_digit()))
    {
        Ok(())
    } else {
        Err(HyprIpcError::BadArgument(
            "layout command must be 'next', 'prev', or a non-negative integer",
        ))
    }
}

fn check_plugin_action(action: &str) -> Result<(), HyprIpcError> {
    if matches!(action, "list" | "load" | "unload") {
        Ok(())
    } else {
        Err(HyprIpcError::BadArgument(
            "plugin action must be 'list', 'load', or 'unload'",
        ))
    }
}

/// Renders one command. `batch` also refuses `;`, the batch separator.
fn render(request: &Request<'_>, batch: bool) -> Result<String, HyprIpcError> {
    match *request {
        Request::Query { verb, json } => {
            check_word(verb, "verb")?;
            Ok(if json {
                format!("j/{verb}")
            } else {
                verb.to_string()
            })
        }
        Request::Dispatch { dispatcher, args } => {
            check_word(dispatcher, "dispatcher")?;
            let mut out = format!("dispatch {dispatcher}");
            for arg in args {
                check_arg(arg, batch)?;
                out.push(' ');
                out.push_str(arg);
            }
            Ok(out)
        }
        Request::GetOption { name, json } => {
            check_option_name(name)?;
            let verb = if json { "j/getoption" } else { "getoption" };
            Ok(format!("{verb} {name}"))
        }
        Request::Reload => Ok("reload".to_string()),
        Request::Eval { expr } => {
            if expr.is_empty() {
                return Err(HyprIpcError::BadArgument("eval expression is empty"));
            }
            check_arg(expr, batch)?;
            Ok(format!("eval {expr}"))
        }
        Request::Keyword { option, value } => {
            check_option_name(option)?;
            check_arg(value, batch)?;
            Ok(format!("keyword {option} {value}"))
        }
        Request::SetCursor { theme, size } => {
            check_token(theme, "cursor theme", batch)?;
            if theme.contains(';') {
                return Err(HyprIpcError::BadArgument("cursor theme contains ';'"));
            }
            Ok(format!("setcursor {theme} {size}"))
        }
        Request::SwitchXkbLayout { device, cmd } => {
            check_token(device, "keyboard device", batch)?;
            check_xkb_cmd(cmd)?;
            Ok(format!("switchxkblayout {device} {cmd}"))
        }
        Request::SetEnv { name, value } => {
            check_env_name(name)?;
            check_arg(value, batch)?;
            Ok(format!("setenv {name} {value}"))
        }
        Request::Plugin { action, target } => {
            check_plugin_action(action)?;
            match target {
                Some(t) => {
                    if t.is_empty() {
                        return Err(HyprIpcError::BadArgument("plugin target is empty"));
                    }
                    check_arg(t, batch)?;
                    Ok(format!("plugin {action} {t}"))
                }
                None => Ok(format!("plugin {action}")),
            }
        }
    }
}

fn sized(bytes: Vec<u8>) -> Result<Vec<u8>, HyprIpcError> {
    if bytes.len() > MAX_REQUEST_BYTES {
        return Err(HyprIpcError::TooLarge {
            what: "request",
            limit: MAX_REQUEST_BYTES,
        });
    }
    Ok(bytes)
}

/// Encodes one command. No terminator is added; the caller writes these bytes
/// and then reads the reply.
pub fn encode(request: &Request<'_>) -> Result<Vec<u8>, HyprIpcError> {
    sized(render(request, false)?.into_bytes())
}

/// Encodes `[[BATCH]]cmd1;cmd2;...` as one request.
pub fn encode_batch(requests: &[Request<'_>]) -> Result<Vec<u8>, HyprIpcError> {
    if requests.is_empty() {
        return Err(HyprIpcError::EmptyBatch);
    }
    let mut out = String::from(BATCH_PREFIX);
    for (index, request) in requests.iter().enumerate() {
        if index > 0 {
            out.push(';');
        }
        out.push_str(&render(request, true)?);
    }
    sized(out.into_bytes())
}

/// Writes a complete encoded request.
pub fn write_request<W: Write>(writer: &mut W, request: &[u8]) -> Result<(), HyprIpcError> {
    writer.write_all(request).map_err(io_err)?;
    writer.flush().map_err(io_err)
}

/// Reads the reply to end of stream. Fails if it exceeds `MAX_REPLY_BYTES`.
pub fn read_reply<R: Read>(reader: &mut R) -> Result<Vec<u8>, HyprIpcError> {
    let mut buf = Vec::new();
    reader
        .by_ref()
        .take(MAX_REPLY_BYTES as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(io_err)?;
    if buf.len() > MAX_REPLY_BYTES {
        return Err(HyprIpcError::TooLarge {
            what: "reply",
            limit: MAX_REPLY_BYTES,
        });
    }
    Ok(buf)
}

/// Accepts the plain `ok` reply (with an optional trailing newline) that a
/// dispatch or keyword command returns. Anything else is a rejection, and its
/// text is kept, bounded, in the error.
pub fn parse_ok_reply(reply: &[u8]) -> Result<(), HyprIpcError> {
    let trimmed = reply.strip_suffix(b"\n").unwrap_or(reply);
    if trimmed == b"ok" {
        return Ok(());
    }
    let shown = reply.get(..MAX_REJECT_TEXT_BYTES).unwrap_or(reply);
    Err(HyprIpcError::Rejected(
        String::from_utf8_lossy(shown).trim().to_string(),
    ))
}

fn parse_json<T: DeserializeOwned>(reply: &[u8]) -> Result<T, HyprIpcError> {
    serde_json::from_slice(reply).map_err(|e| HyprIpcError::Json(e.to_string()))
}

/// A workspace reference inside monitor and client records.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceRef {
    pub id: i64,
    pub name: String,
}

/// One entry of `j/monitors`. Unknown fields are kept in `rest`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Monitor {
    pub id: i64,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub x: i64,
    pub y: i64,
    pub scale: f64,
    pub refresh_rate: f64,
    pub focused: bool,
    pub active_workspace: WorkspaceRef,
    #[serde(flatten)]
    pub rest: serde_json::Map<String, serde_json::Value>,
}

/// One entry of `j/workspaces` or the object `j/activeworkspace` returns.
/// Unknown fields are kept in `rest`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Workspace {
    pub id: i64,
    pub name: String,
    pub monitor: String,
    #[serde(rename = "monitorID")]
    pub monitor_id: Option<i64>,
    pub windows: u32,
    #[serde(flatten)]
    pub rest: serde_json::Map<String, serde_json::Value>,
}

/// One window from `j/clients`, or the object `j/activewindow` returns.
/// Unknown fields are kept in `rest`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Client {
    pub address: String,
    pub class: String,
    pub initial_class: String,
    pub title: String,
    #[serde(rename = "focusHistoryID")]
    pub focus_history_id: i64,
    pub workspace: WorkspaceRef,
    pub monitor: Option<i64>,
    pub pid: Option<i64>,
    pub mapped: Option<bool>,
    pub hidden: Option<bool>,
    pub floating: Option<bool>,
    pub focused: Option<bool>,
    pub at: Option<(i64, i64)>,
    pub size: Option<(i64, i64)>,
    #[serde(flatten)]
    pub rest: serde_json::Map<String, serde_json::Value>,
}

/// One keybind entry from `j/binds`. Unknown fields are kept in `rest`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Bind {
    #[serde(default)]
    pub locked: bool,
    #[serde(default)]
    pub mouse: bool,
    #[serde(default)]
    pub release: bool,
    #[serde(default)]
    pub repeat: bool,
    #[serde(default)]
    pub modmask: i64,
    #[serde(default)]
    pub submap: String,
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub keycode: i64,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub dispatcher: String,
    #[serde(default)]
    pub arg: String,
    #[serde(flatten)]
    pub rest: serde_json::Map<String, serde_json::Value>,
}

/// Input device inventory from `j/devices`. Unknown fields are kept in `rest`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Devices {
    #[serde(default)]
    pub mice: Vec<serde_json::Value>,
    #[serde(default)]
    pub keyboards: Vec<serde_json::Value>,
    #[serde(default)]
    pub tablets: Vec<serde_json::Value>,
    #[serde(default)]
    pub touch: Vec<serde_json::Value>,
    #[serde(default)]
    pub switches: Vec<serde_json::Value>,
    #[serde(flatten)]
    pub rest: serde_json::Map<String, serde_json::Value>,
}

/// One running compositor entry from `j/instances`. Unknown fields are kept in `rest`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Instance {
    pub instance: String,
    #[serde(default)]
    pub time: i64,
    #[serde(default)]
    pub pid: i64,
    #[serde(default)]
    pub wl_socket: String,
    #[serde(flatten)]
    pub rest: serde_json::Map<String, serde_json::Value>,
}

/// Parses the reply to `j/monitors`.
pub fn parse_monitors(reply: &[u8]) -> Result<Vec<Monitor>, HyprIpcError> {
    parse_json(reply)
}

/// Parses the reply to `j/workspaces`.
pub fn parse_workspaces(reply: &[u8]) -> Result<Vec<Workspace>, HyprIpcError> {
    parse_json(reply)
}

/// Parses the reply to `j/activeworkspace`.
pub fn parse_activeworkspace(reply: &[u8]) -> Result<Workspace, HyprIpcError> {
    parse_json(reply)
}

/// Parses the reply to `j/clients`.
pub fn parse_clients(reply: &[u8]) -> Result<Vec<Client>, HyprIpcError> {
    parse_json(reply)
}

/// Parses the reply to `j/activewindow`. Hyprland answers `{}` when no window
/// has focus, which decodes to `None`.
pub fn parse_activewindow(reply: &[u8]) -> Result<Option<Client>, HyprIpcError> {
    let value: serde_json::Value = parse_json(reply)?;
    let is_empty_object = matches!(&value, serde_json::Value::Object(map) if map.is_empty());
    if is_empty_object {
        return Ok(None);
    }
    serde_json::from_value(value)
        .map(Some)
        .map_err(|e| HyprIpcError::Json(e.to_string()))
}

/// Parses the reply to `j/binds`.
pub fn parse_binds(reply: &[u8]) -> Result<Vec<Bind>, HyprIpcError> {
    parse_json(reply)
}

/// Parses the reply to `j/devices`.
pub fn parse_devices(reply: &[u8]) -> Result<Devices, HyprIpcError> {
    parse_json(reply)
}

/// Parses the reply to `j/configerrors`.
pub fn parse_configerrors(reply: &[u8]) -> Result<Vec<String>, HyprIpcError> {
    parse_json(reply)
}

/// Parses the reply to `j/instances`.
pub fn parse_instances(reply: &[u8]) -> Result<Vec<Instance>, HyprIpcError> {
    parse_json(reply)
}

/// One `NAME>>DATA` line from socket2. `data` is the raw text after the first
/// `>>`, so it may itself contain `>>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Event {
    pub name: String,
    pub data: String,
}

impl Event {
    /// Splits `data` into exactly `count` fields on `,`. The last field keeps
    /// any further commas, so a window title stays intact.
    pub fn fields(&self, count: usize) -> Result<Vec<&str>, HyprIpcError> {
        split_fields(&self.data, count)
    }

    /// Splits `data` according to Hyprland's documented field count for well-known
    /// events, keeping commas inside the final field (such as window titles).
    pub fn decoded_fields(&self) -> Vec<String> {
        let count = match self.name.as_str() {
            "configreloaded" => return Vec::new(),
            "activewindow" | "workspacev2" | "focusedmon" | "focusedmonv2"
            | "createworkspacev2" | "destroyworkspacev2" | "renameworkspace" | "activelayout"
            | "changefloatingmode" | "windowtitlev2" => 2,
            "movewindowv2" | "moveworkspacev2" | "monitoraddedv2" | "monitorremovedv2" => 3,
            "openwindow" => 4,
            _ => {
                return if self.data.is_empty() {
                    Vec::new()
                } else {
                    vec![self.data.clone()]
                };
            }
        };
        match self.fields(count) {
            Ok(parts) => parts.into_iter().map(str::to_string).collect(),
            Err(_) => {
                if self.data.is_empty() {
                    Vec::new()
                } else {
                    self.data.split(',').map(str::to_string).collect()
                }
            }
        }
    }

    /// Serializes this event as `{"name": ..., "data": ..., "fields": [...]}`.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "name": self.name,
            "data": self.data,
            "fields": self.decoded_fields(),
        })
    }
}

/// Splits `data` into exactly `count` fields on `,`, the last one unsplit.
pub fn split_fields(data: &str, count: usize) -> Result<Vec<&str>, HyprIpcError> {
    if count == 0 {
        return Err(HyprIpcError::BadArgument("field count must be at least 1"));
    }
    let parts: Vec<&str> = data.splitn(count, ',').collect();
    if parts.len() != count {
        return Err(HyprIpcError::FieldCount {
            expected: count,
            found: parts.len(),
        });
    }
    Ok(parts)
}

/// Parses one line without its newline. A malformed line is recoverable: the
/// caller may skip it and keep reading.
pub fn parse_event_line(line: &str) -> Result<Event, HyprIpcError> {
    let (name, data) = line
        .split_once(">>")
        .ok_or(HyprIpcError::MalformedEvent("no '>>' separator"))?;
    if name.is_empty()
        || name.len() > MAX_WORD_BYTES
        || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err(HyprIpcError::MalformedEvent(
            "event name is not a plain word",
        ));
    }
    Ok(Event {
        name: name.to_string(),
        data: data.to_string(),
    })
}

enum LineEnd {
    Newline,
    Eof,
}

/// Appends one line to `line` without its newline, reading across as many
/// buffer fills as needed. Fails once the line would exceed `limit`, and
/// stores nothing past that point.
fn read_line_bounded<R: BufRead>(
    reader: &mut R,
    line: &mut Vec<u8>,
    limit: usize,
) -> Result<LineEnd, HyprIpcError> {
    loop {
        let (consumed, end) = {
            let available = match reader.fill_buf() {
                Ok(bytes) => bytes,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(io_err(e)),
            };
            if available.is_empty() {
                return Ok(LineEnd::Eof);
            }
            let (take, newline) = match available.iter().position(|&b| b == b'\n') {
                Some(index) => (index, true),
                None => (available.len(), false),
            };
            let chunk = available.get(..take).unwrap_or(available);
            if line.len() + chunk.len() > limit {
                return Err(HyprIpcError::TooLarge {
                    what: "event line",
                    limit,
                });
            }
            line.extend_from_slice(chunk);
            (take + usize::from(newline), newline)
        };
        reader.consume(consumed);
        if end {
            return Ok(LineEnd::Newline);
        }
    }
}

/// Reads socket2 events from a buffered reader.
///
/// A malformed line is returned as an error and the reader stays usable. An
/// over-long line or a read error is fatal: the reader cannot resync, so later
/// calls return `EventStreamFailed`.
pub struct EventReader<R: BufRead> {
    inner: R,
    limit: usize,
    failed: bool,
}

impl<R: BufRead> EventReader<R> {
    pub fn new(inner: R) -> Self {
        Self::with_limit(inner, MAX_EVENT_LINE_BYTES)
    }

    pub fn with_limit(inner: R, limit: usize) -> Self {
        Self {
            inner,
            limit,
            failed: false,
        }
    }

    /// Returns the next event, or `Ok(None)` at end of stream.
    pub fn next_event(&mut self) -> Result<Option<Event>, HyprIpcError> {
        if self.failed {
            return Err(HyprIpcError::EventStreamFailed);
        }
        let mut line = Vec::new();
        let end = match read_line_bounded(&mut self.inner, &mut line, self.limit) {
            Ok(end) => end,
            Err(e) => {
                self.failed = true;
                return Err(e);
            }
        };
        if matches!(end, LineEnd::Eof) && line.is_empty() {
            return Ok(None);
        }
        let text = String::from_utf8_lossy(&line).into_owned();
        let text = text.strip_suffix('\r').unwrap_or(text.as_str());
        parse_event_line(text).map(Some)
    }
}

/// Optional overrides for locating Hyprland's IPC sockets without mutating
/// process environment variables.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SocketTarget<'a> {
    pub socket_path: Option<&'a str>,
    pub runtime_dir: Option<&'a str>,
    pub signature: Option<&'a str>,
}

/// Options controlling event filtering, limits, timeout, and coalescing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EventOptions {
    /// Event names to keep. Empty accepts every event.
    pub filter: Vec<String>,
    /// Stop once this many output events have been collected.
    pub max_events: Option<usize>,
    /// Total wall-clock timeout for socket reads (`None` reads until EOF).
    pub timeout: Option<Duration>,
    /// Coalescing window: repeated events with the same name arriving within
    /// this window collapse to the latest occurrence while keeping the original
    /// arrival deadline so bursts cannot starve delivery.
    pub coalesce: Option<Duration>,
}

/// Result of reading, filtering, and coalescing events from a stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CollectedEvents {
    pub events: Vec<Event>,
    pub coalesced: usize,
    pub malformed: usize,
    pub eof: bool,
    pub timed_out: bool,
}

impl EventOptions {
    fn accepts(&self, event: &Event) -> bool {
        self.filter.is_empty() || self.filter.iter().any(|name| name == &event.name)
    }
}

#[derive(Debug)]
struct Coalescer {
    window: Option<Duration>,
    pending: Vec<(Event, Instant)>,
    coalesced: usize,
}

impl Coalescer {
    fn new(window: Option<Duration>) -> Self {
        let window = window.filter(|d| !d.is_zero());
        Self {
            window,
            pending: Vec::new(),
            coalesced: 0,
        }
    }

    fn push(
        &mut self,
        event: Event,
        now: Instant,
        out: &mut Vec<Event>,
        max_events: Option<usize>,
    ) {
        if self.window.is_none() {
            out.push(event);
            return;
        }
        self.flush_ready(now, out, max_events);
        if max_events.is_some_and(|limit| out.len() >= limit) {
            return;
        }
        if let Some((slot, _)) = self
            .pending
            .iter_mut()
            .find(|(existing, _)| existing.name == event.name)
        {
            *slot = event;
            self.coalesced += 1;
        } else {
            self.pending.push((event, now));
        }
    }

    fn flush_ready(&mut self, now: Instant, out: &mut Vec<Event>, max_events: Option<usize>) {
        let Some(window) = self.window else {
            return;
        };
        let mut keep = Vec::new();
        for (event, first_seen) in self.pending.drain(..) {
            if max_events.is_some_and(|limit| out.len() >= limit) {
                keep.push((event, first_seen));
                continue;
            }
            if now.saturating_duration_since(first_seen) >= window {
                out.push(event);
            } else {
                keep.push((event, first_seen));
            }
        }
        self.pending = keep;
    }

    fn flush_all(&mut self, out: &mut Vec<Event>, max_events: Option<usize>) {
        for (event, _) in self.pending.drain(..) {
            if max_events.is_some_and(|limit| out.len() >= limit) {
                break;
            }
            out.push(event);
        }
    }

    fn next_flush_in(&self, now: Instant) -> Option<Duration> {
        let window = self.window?;
        self.pending
            .iter()
            .map(|(_, first_seen)| {
                let elapsed = now.saturating_duration_since(*first_seen);
                window.saturating_sub(elapsed)
            })
            .min()
    }
}

/// Decodes, filters, and coalesces events from any buffered reader until EOF or
/// `options.max_events` is reached.
pub fn collect_events_from_reader<R: BufRead>(
    reader: R,
    options: &EventOptions,
) -> Result<CollectedEvents, HyprIpcError> {
    let mut events = Vec::new();
    if options.max_events == Some(0) {
        return Ok(CollectedEvents {
            events,
            coalesced: 0,
            malformed: 0,
            eof: false,
            timed_out: false,
        });
    }
    let mut stream = EventReader::new(reader);
    let mut coalescer = Coalescer::new(options.coalesce);
    let mut malformed = 0usize;
    let mut eof = false;
    loop {
        if options
            .max_events
            .is_some_and(|limit| events.len() >= limit)
        {
            break;
        }
        match stream.next_event() {
            Ok(Some(event)) => {
                if options.accepts(&event) {
                    coalescer.push(event, Instant::now(), &mut events, options.max_events);
                }
            }
            Ok(None) => {
                eof = true;
                break;
            }
            Err(HyprIpcError::MalformedEvent(_)) => {
                malformed += 1;
            }
            Err(e) => return Err(e),
        }
    }
    coalescer.flush_all(&mut events, options.max_events);
    Ok(CollectedEvents {
        events,
        coalesced: coalescer.coalesced,
        malformed,
        eof,
        timed_out: false,
    })
}

/// Resolves the socket path using explicit overrides, falling back to
/// `XDG_RUNTIME_DIR` and `HYPRLAND_INSTANCE_SIGNATURE` (or newest reachable
/// instance when the signature is unset).
pub fn resolve_socket_path(
    target: &SocketTarget<'_>,
    channel: Channel,
) -> Result<PathBuf, HyprIpcError> {
    if let Some(explicit) = target.socket_path {
        if explicit.is_empty() || explicit.contains('\0') {
            return Err(HyprIpcError::BadArgument(
                "socket_path must be non-empty and contain no NUL bytes",
            ));
        }
        return Ok(PathBuf::from(explicit));
    }

    let owned_runtime;
    let runtime_dir = match target.runtime_dir {
        Some(dir) if !dir.is_empty() => dir,
        Some(_) => return Err(HyprIpcError::BadRuntimeDir("is empty")),
        None => {
            owned_runtime = std::env::var("XDG_RUNTIME_DIR")
                .ok()
                .filter(|v| !v.is_empty())
                .ok_or(HyprIpcError::MissingEnv("XDG_RUNTIME_DIR"))?;
            owned_runtime.as_str()
        }
    };

    let owned_sig;
    let signature = match target.signature {
        Some(sig) if !sig.is_empty() => Some(sig),
        Some(_) => None,
        None if target.runtime_dir.is_some() => None,
        None => {
            owned_sig = std::env::var("HYPRLAND_INSTANCE_SIGNATURE")
                .ok()
                .filter(|v| !v.is_empty());
            owned_sig.as_deref()
        }
    };

    match signature {
        Some(sig) => socket_path(runtime_dir, sig, channel),
        None => {
            let discovered = discover_instance(runtime_dir)?;
            socket_path(runtime_dir, &discovered, channel)
        }
    }
}

/// Discovers the newest reachable Hyprland instance under `<runtime_dir>/hypr/`.
#[cfg(unix)]
pub fn discover_instance(runtime_dir: &str) -> Result<String, HyprIpcError> {
    use std::os::unix::net::UnixStream;
    use std::time::SystemTime;

    if runtime_dir.is_empty() || !runtime_dir.starts_with('/') || runtime_dir.contains('\0') {
        return Err(HyprIpcError::BadRuntimeDir("must be an absolute path"));
    }
    let hypr_dir = Path::new(runtime_dir).join("hypr");
    let entries = std::fs::read_dir(&hypr_dir).map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            HyprIpcError::NoInstance
        } else {
            io_err(e)
        }
    })?;

    let mut candidates: Vec<(SystemTime, String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(req_path) = socket_path(runtime_dir, &name, Channel::Request) else {
            continue;
        };
        let Ok(meta) = std::fs::metadata(&req_path) else {
            continue;
        };
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        candidates.push((mtime, name, req_path));
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));

    for (_, name, req_path) in candidates {
        if UnixStream::connect(&req_path).is_ok() {
            return Ok(name);
        }
    }
    Err(HyprIpcError::NoInstance)
}

#[cfg(not(unix))]
pub fn discover_instance(_runtime_dir: &str) -> Result<String, HyprIpcError> {
    Err(HyprIpcError::Unsupported(
        "Hyprland Unix sockets are only supported on Unix",
    ))
}

/// Sends an already-encoded request over `.socket.sock` and returns the bounded reply.
#[cfg(unix)]
pub fn send_request(
    path: &Path,
    encoded: &[u8],
    timeout: Duration,
) -> Result<Vec<u8>, HyprIpcError> {
    use std::net::Shutdown;
    use std::os::unix::net::UnixStream;

    if encoded.len() > MAX_REQUEST_BYTES {
        return Err(HyprIpcError::TooLarge {
            what: "request",
            limit: MAX_REQUEST_BYTES,
        });
    }
    let mut stream = UnixStream::connect(path).map_err(map_unix_io_err)?;
    if !timeout.is_zero() {
        stream.set_read_timeout(Some(timeout)).map_err(io_err)?;
        stream.set_write_timeout(Some(timeout)).map_err(io_err)?;
    }
    stream.write_all(encoded).map_err(map_unix_io_err)?;
    stream.flush().map_err(map_unix_io_err)?;
    let _ = stream.shutdown(Shutdown::Write);
    let mut buf = Vec::new();
    Read::by_ref(&mut stream)
        .take(MAX_REPLY_BYTES as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(map_unix_io_err)?;
    if buf.len() > MAX_REPLY_BYTES {
        return Err(HyprIpcError::TooLarge {
            what: "reply",
            limit: MAX_REPLY_BYTES,
        });
    }
    Ok(buf)
}

#[cfg(not(unix))]
pub fn send_request(
    _path: &Path,
    _encoded: &[u8],
    _timeout: Duration,
) -> Result<Vec<u8>, HyprIpcError> {
    Err(HyprIpcError::Unsupported(
        "Hyprland Unix sockets are only supported on Unix",
    ))
}

/// Encodes and sends a batch of requests in a single `.socket.sock` round trip.
pub fn send_batch(
    path: &Path,
    requests: &[Request<'_>],
    timeout: Duration,
) -> Result<Vec<u8>, HyprIpcError> {
    let encoded = encode_batch(requests)?;
    send_request(path, &encoded, timeout)
}

#[cfg(unix)]
fn map_unix_io_err(e: io::Error) -> HyprIpcError {
    if matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    ) {
        HyprIpcError::Timeout
    } else {
        io_err(e)
    }
}

#[cfg(unix)]
enum SocketLineStatus {
    Line,
    Eof,
    TimedOut,
}

#[cfg(unix)]
fn read_line_socket_bounded<R: BufRead>(
    reader: &mut R,
    line: &mut Vec<u8>,
    limit: usize,
) -> Result<SocketLineStatus, HyprIpcError> {
    loop {
        let (consumed, end) = {
            let available = match reader.fill_buf() {
                Ok(bytes) => bytes,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    return Ok(SocketLineStatus::TimedOut);
                }
                Err(e) => return Err(io_err(e)),
            };
            if available.is_empty() {
                return Ok(SocketLineStatus::Eof);
            }
            let (take, newline) = match available.iter().position(|&b| b == b'\n') {
                Some(index) => (index, true),
                None => (available.len(), false),
            };
            let chunk = available.get(..take).unwrap_or(available);
            if line.len() + chunk.len() > limit {
                return Err(HyprIpcError::TooLarge {
                    what: "event line",
                    limit,
                });
            }
            line.extend_from_slice(chunk);
            (take + usize::from(newline), newline)
        };
        reader.consume(consumed);
        if end {
            return Ok(SocketLineStatus::Line);
        }
    }
}

/// Connects to `.socket2.sock` and reads decoded, filtered, and optionally
/// coalesced events until `max_events`, `timeout`, EOF, or `should_stop` stops
/// the loop.
#[cfg(unix)]
pub fn listen_events(
    path: &Path,
    options: &EventOptions,
    should_stop: impl Fn() -> Result<(), HyprIpcError>,
) -> Result<CollectedEvents, HyprIpcError> {
    use std::io::BufReader;
    use std::os::unix::net::UnixStream;

    const MAX_POLL_SLICE: Duration = Duration::from_millis(100);

    if options.max_events == Some(0) {
        should_stop()?;
        return Ok(CollectedEvents {
            events: Vec::new(),
            coalesced: 0,
            malformed: 0,
            eof: false,
            timed_out: false,
        });
    }

    let stream = UnixStream::connect(path).map_err(map_unix_io_err)?;
    let mut reader = BufReader::new(stream);
    let mut line = Vec::new();
    let mut events = Vec::new();
    let mut coalescer = Coalescer::new(options.coalesce);
    let mut malformed = 0usize;
    let mut eof = false;
    let mut timed_out = false;
    let deadline = options.timeout.map(|d| Instant::now() + d);

    loop {
        should_stop()?;
        let now = Instant::now();
        coalescer.flush_ready(now, &mut events, options.max_events);
        if options
            .max_events
            .is_some_and(|limit| events.len() >= limit)
        {
            break;
        }
        let mut slice = MAX_POLL_SLICE;
        if let Some(end) = deadline {
            if now >= end {
                timed_out = true;
                break;
            }
            slice = slice.min(end.saturating_duration_since(now));
        }
        if let Some(flush_in) = coalescer.next_flush_in(now) {
            slice = slice.min(flush_in.max(Duration::from_millis(1)));
        }
        reader
            .get_ref()
            .set_read_timeout(Some(slice.max(Duration::from_millis(1))))
            .map_err(io_err)?;

        match read_line_socket_bounded(&mut reader, &mut line, MAX_EVENT_LINE_BYTES)? {
            SocketLineStatus::Line => {
                let text = String::from_utf8_lossy(&line).into_owned();
                line.clear();
                let text = text.strip_suffix('\r').unwrap_or(text.as_str());
                match parse_event_line(text) {
                    Ok(event) => {
                        if options.accepts(&event) {
                            coalescer.push(event, Instant::now(), &mut events, options.max_events);
                        }
                    }
                    Err(HyprIpcError::MalformedEvent(_)) => {
                        malformed += 1;
                    }
                    Err(e) => return Err(e),
                }
            }
            SocketLineStatus::Eof => {
                if !line.is_empty() {
                    let text = String::from_utf8_lossy(&line).into_owned();
                    line.clear();
                    let text = text.strip_suffix('\r').unwrap_or(text.as_str());
                    match parse_event_line(text) {
                        Ok(event) => {
                            if options.accepts(&event) {
                                coalescer.push(
                                    event,
                                    Instant::now(),
                                    &mut events,
                                    options.max_events,
                                );
                            }
                        }
                        Err(HyprIpcError::MalformedEvent(_)) => {
                            malformed += 1;
                        }
                        Err(e) => return Err(e),
                    }
                }
                eof = true;
                break;
            }
            SocketLineStatus::TimedOut => {}
        }
    }

    coalescer.flush_all(&mut events, options.max_events);
    Ok(CollectedEvents {
        events,
        coalesced: coalescer.coalesced,
        malformed,
        eof,
        timed_out,
    })
}

#[cfg(not(unix))]
pub fn listen_events(
    _path: &Path,
    _options: &EventOptions,
    _should_stop: impl Fn() -> Result<(), HyprIpcError>,
) -> Result<CollectedEvents, HyprIpcError> {
    Err(HyprIpcError::Unsupported(
        "Hyprland Unix sockets are only supported on Unix",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    const MONITORS: &str = r#"[{"id":0,"name":"DP-1","description":"Dell U2720Q","make":"Dell",
        "width":3840,"height":2160,"refreshRate":59.997,"x":0,"y":0,
        "activeWorkspace":{"id":1,"name":"1"},"specialWorkspace":{"id":0,"name":""},
        "reserved":[0,0,0,0],"scale":1.5,"transform":0,"focused":true,"dpmsStatus":true,
        "vrr":false,"futureField":{"nested":[1,2,{"x":null}]}}]"#;

    const CLIENTS: &str = r#"[{"address":"0x55d5c0a1b2c0","mapped":true,"hidden":false,
        "at":[10,20],"size":[800,600],"workspace":{"id":2,"name":"2"},"floating":false,
        "monitor":0,"class":"firefox","title":"Mail, Calendar, and more - Mozilla Firefox",
        "initialClass":"firefox","initialTitle":"Mozilla Firefox","pid":4242,
        "xwayland":false,"pinned":false,"fullscreen":0,"focusHistoryID":0,
        "inhibitingIdle":false,"tags":[],"grouped":[],"newUnknown":"kept"}]"#;

    const WORKSPACES: &str = r#"[{"id":1,"name":"1","monitor":"DP-1","monitorID":0,
        "windows":2,"hasfullscreen":false,"lastwindow":"0x55d5c0a1b2c0",
        "lastwindowtitle":"Mail","ispersistent":false,"tiledLayout":"dwindle"}]"#;

    fn events(input: &[u8]) -> EventReader<Cursor<&[u8]>> {
        EventReader::new(Cursor::new(input))
    }

    // Socket paths.

    #[test]
    fn socket_paths_resolve_under_the_instance_directory() {
        let request = socket_path("/run/user/1000", "sig_1", Channel::Request).unwrap();
        let events = socket_path("/run/user/1000", "sig_1", Channel::Events).unwrap();
        assert_eq!(
            request,
            PathBuf::from("/run/user/1000")
                .join("hypr")
                .join("sig_1")
                .join(".socket.sock")
        );
        assert_eq!(
            events,
            PathBuf::from("/run/user/1000")
                .join("hypr")
                .join("sig_1")
                .join(".socket2.sock")
        );
    }

    #[test]
    fn socket_path_refuses_hostile_signatures() {
        for bad in [
            "", ".", "..", "a/../b", "../etc", "x/y", "a\\b", "a\0b", "a b", "a;b", "sig\n",
        ] {
            assert!(
                socket_path("/run/user/1000", bad, Channel::Request).is_err(),
                "accepted signature {bad:?}"
            );
        }
    }

    #[test]
    fn socket_path_refuses_relative_or_empty_runtime_dir() {
        for bad in ["", "run/user/1000", "relative", "/run\0/x"] {
            assert!(
                socket_path(bad, "sig", Channel::Request).is_err(),
                "accepted runtime dir {bad:?}"
            );
        }
    }

    // Request encoding.

    #[test]
    fn json_query_uses_the_j_prefix() {
        let bytes = encode(&Request::Query {
            verb: "monitors",
            json: true,
        })
        .unwrap();
        assert_eq!(bytes, b"j/monitors");
        let plain = encode(&Request::Query {
            verb: "configerrors",
            json: false,
        })
        .unwrap();
        assert_eq!(plain, b"configerrors");
    }

    #[test]
    fn query_verb_must_be_a_plain_word() {
        for bad in ["", "monitors\ndispatch exec x", "a;b", "a b", "../x", "a\0"] {
            assert!(
                encode(&Request::Query {
                    verb: bad,
                    json: true
                })
                .is_err(),
                "accepted verb {bad:?}"
            );
        }
    }

    #[test]
    fn dispatch_encodes_name_and_arguments() {
        let bytes = encode(&Request::Dispatch {
            dispatcher: "workspace",
            args: &["2"],
        })
        .unwrap();
        assert_eq!(bytes, b"dispatch workspace 2");
        let bare = encode(&Request::Dispatch {
            dispatcher: "togglefloating",
            args: &[],
        })
        .unwrap();
        assert_eq!(bare, b"dispatch togglefloating");
    }

    #[test]
    fn dispatch_refuses_a_hostile_dispatcher_name() {
        for bad in ["", "exec;reboot", "focus window", "a\nb", "x,y", "../x"] {
            assert!(
                encode(&Request::Dispatch {
                    dispatcher: bad,
                    args: &[]
                })
                .is_err(),
                "accepted dispatcher {bad:?}"
            );
        }
    }

    #[test]
    fn dispatch_refuses_newline_and_nul_in_arguments() {
        for bad in ["2\nkill", "2\rx", "2\0x"] {
            assert!(
                encode(&Request::Dispatch {
                    dispatcher: "exec",
                    args: &[bad]
                })
                .is_err(),
                "accepted argument {bad:?}"
            );
        }
    }

    #[test]
    fn single_dispatch_allows_semicolon_but_batch_does_not() {
        let single = encode(&Request::Dispatch {
            dispatcher: "exec",
            args: &["echo a;echo b"],
        });
        assert!(single.is_ok());
        let batch = encode_batch(&[Request::Dispatch {
            dispatcher: "exec",
            args: &["echo a;dispatch exit"],
        }]);
        assert_eq!(
            batch,
            Err(HyprIpcError::BadArgument("contains ';' inside a batch"))
        );
    }

    #[test]
    fn batch_joins_commands_with_semicolons() {
        let bytes = encode_batch(&[
            Request::Query {
                verb: "clients",
                json: true,
            },
            Request::Dispatch {
                dispatcher: "focuswindow",
                args: &["address:0x55d5c0a1b2c0"],
            },
        ])
        .unwrap();
        assert_eq!(
            bytes,
            b"[[BATCH]]j/clients;dispatch focuswindow address:0x55d5c0a1b2c0".to_vec()
        );
    }

    #[test]
    fn empty_batch_is_refused() {
        assert_eq!(encode_batch(&[]), Err(HyprIpcError::EmptyBatch));
    }

    #[test]
    fn reload_and_configerrors_encode_as_plain_verbs() {
        let reload = encode(&Request::Query {
            verb: "reload",
            json: false,
        })
        .unwrap();
        assert_eq!(reload, b"reload");
        let errors = encode(&Request::Query {
            verb: "configerrors",
            json: true,
        })
        .unwrap();
        assert_eq!(errors, b"j/configerrors");
    }

    #[test]
    fn getoption_encodes_the_option_path() {
        let json = encode(&Request::GetOption {
            name: "general:gaps_in",
            json: true,
        })
        .unwrap();
        assert_eq!(json, b"j/getoption general:gaps_in");
        let plain = encode(&Request::GetOption {
            name: "decoration.blur.size",
            json: false,
        })
        .unwrap();
        assert_eq!(plain, b"getoption decoration.blur.size");
    }

    #[test]
    fn getoption_refuses_newline_nul_and_separators() {
        for bad in [
            "general:gaps_in\nkill",
            "general:gaps_in\r",
            "x\0y",
            "a b",
            "a;reload",
            "../x",
            "a,b",
            "",
        ] {
            assert!(
                encode(&Request::GetOption {
                    name: bad,
                    json: true
                })
                .is_err(),
                "accepted option name {bad:?}"
            );
        }
    }

    #[test]
    fn getoption_joins_a_batch_without_extra_separators() {
        let bytes = encode_batch(&[
            Request::Query {
                verb: "reload",
                json: false,
            },
            Request::GetOption {
                name: "general:border_size",
                json: true,
            },
        ])
        .unwrap();
        assert_eq!(
            bytes,
            b"[[BATCH]]reload;j/getoption general:border_size".to_vec()
        );
        let bad = encode_batch(&[Request::GetOption {
            name: "x\n;reload",
            json: false,
        }]);
        assert!(bad.is_err());
    }

    #[test]
    fn oversized_request_is_refused() {
        let big = "x".repeat(MAX_REQUEST_BYTES);
        let result = encode(&Request::Dispatch {
            dispatcher: "exec",
            args: &[big.as_str()],
        });
        assert_eq!(
            result,
            Err(HyprIpcError::TooLarge {
                what: "request",
                limit: MAX_REQUEST_BYTES
            })
        );
    }

    #[test]
    fn write_request_writes_the_bytes_unchanged() {
        let mut out = Vec::new();
        write_request(&mut out, b"j/monitors").unwrap();
        assert_eq!(out, b"j/monitors");
    }

    // Reply handling.

    #[test]
    fn read_reply_reads_to_end_of_stream() {
        let mut stream = Cursor::new(b"[]".to_vec());
        assert_eq!(read_reply(&mut stream).unwrap(), b"[]");
    }

    #[test]
    fn read_reply_stops_at_the_size_bound() {
        let mut endless = io::repeat(b'a');
        assert_eq!(
            read_reply(&mut endless),
            Err(HyprIpcError::TooLarge {
                what: "reply",
                limit: MAX_REPLY_BYTES
            })
        );
    }

    #[test]
    fn ok_reply_accepts_plain_ok_only() {
        assert_eq!(parse_ok_reply(b"ok"), Ok(()));
        assert_eq!(parse_ok_reply(b"ok\n"), Ok(()));
        let cases: [&[u8]; 5] = [b"", b"okay", b"ok\nextra", b"ok ", b"Invalid dispatcher"];
        for bad in cases {
            assert!(
                matches!(parse_ok_reply(bad), Err(HyprIpcError::Rejected(_))),
                "accepted reply {bad:?}"
            );
        }
    }

    #[test]
    fn rejection_text_is_bounded_and_lossy() {
        let long = vec![b'z'; MAX_REJECT_TEXT_BYTES * 4];
        match parse_ok_reply(&long) {
            Err(HyprIpcError::Rejected(text)) => assert_eq!(text.len(), MAX_REJECT_TEXT_BYTES),
            other => panic!("unexpected {other:?}"),
        }
        match parse_ok_reply(&[0xff, b'x']) {
            Err(HyprIpcError::Rejected(text)) => assert!(text.contains('x')),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn monitors_decode_and_keep_unknown_fields() {
        let monitors = parse_monitors(MONITORS.as_bytes()).unwrap();
        assert_eq!(monitors.len(), 1);
        let m = &monitors[0];
        assert_eq!(m.name, "DP-1");
        assert_eq!((m.width, m.height), (3840, 2160));
        assert_eq!(m.scale, 1.5);
        assert_eq!(m.refresh_rate, 59.997);
        assert!(m.focused);
        assert_eq!(m.active_workspace.id, 1);
        assert!(m.rest.contains_key("futureField"));
        assert!(m.rest.contains_key("description"));
        assert!(!m.rest.contains_key("name"));
    }

    #[test]
    fn clients_decode_and_keep_titles_with_commas() {
        let clients = parse_clients(CLIENTS.as_bytes()).unwrap();
        let c = &clients[0];
        assert_eq!(c.address, "0x55d5c0a1b2c0");
        assert_eq!(c.class, "firefox");
        assert_eq!(c.initial_class, "firefox");
        assert_eq!(c.title, "Mail, Calendar, and more - Mozilla Firefox");
        assert_eq!(c.focus_history_id, 0);
        assert_eq!(c.workspace.name, "2");
        assert_eq!(c.at, Some((10, 20)));
        assert_eq!(c.size, Some((800, 600)));
        assert_eq!(
            c.rest.get("newUnknown").and_then(|v| v.as_str()),
            Some("kept")
        );
    }

    #[test]
    fn workspaces_decode_with_monitor_id_rename() {
        let workspaces = parse_workspaces(WORKSPACES.as_bytes()).unwrap();
        let w = &workspaces[0];
        assert_eq!(w.id, 1);
        assert_eq!(w.monitor, "DP-1");
        assert_eq!(w.monitor_id, Some(0));
        assert_eq!(w.windows, 2);
        assert!(w.rest.contains_key("tiledLayout"));
    }

    #[test]
    fn activewindow_empty_object_means_no_focus() {
        assert_eq!(parse_activewindow(b"{}"), Ok(None));
        assert_eq!(parse_activewindow(b" {} \n"), Ok(None));
    }

    #[test]
    fn activewindow_decodes_one_client_object() {
        let object = r#"{"address":"0x1","class":"kitty","initialClass":"kitty","title":"a, b","focusHistoryID":0,"workspace":{"id":1,"name":"1"},"fullscreen":0}"#;
        let window = parse_activewindow(object.as_bytes()).unwrap().unwrap();
        assert_eq!(window.class, "kitty");
        assert_eq!(window.title, "a, b");
    }

    #[test]
    fn missing_or_mistyped_fields_are_errors_not_panics() {
        let missing_name = r#"[{"id":0,"width":1,"height":1,"x":0,"y":0,"scale":1.0,"refreshRate":60.0,"focused":true,"activeWorkspace":{"id":1,"name":"1"}}]"#;
        assert!(matches!(
            parse_monitors(missing_name.as_bytes()),
            Err(HyprIpcError::Json(_))
        ));
        let string_id = r#"[{"id":"x","name":"1","monitor":"DP-1","windows":0}]"#;
        assert!(matches!(
            parse_workspaces(string_id.as_bytes()),
            Err(HyprIpcError::Json(_))
        ));
        assert!(parse_clients(b"{}").is_err());
        assert!(parse_monitors(b"null").is_err());
        assert!(parse_activewindow(b"[]").is_err());
    }

    #[test]
    fn truncated_and_deeply_nested_json_are_errors() {
        assert!(parse_clients(b"[{\"address\":").is_err());
        let deep = "[".repeat(10_000);
        assert!(matches!(
            parse_clients(deep.as_bytes()),
            Err(HyprIpcError::Json(_))
        ));
        assert!(parse_monitors(b"").is_err());
        assert!(parse_monitors(&[0xff, 0xfe, 0x00]).is_err());
    }

    // Event lines.

    #[test]
    fn events_arrive_as_name_and_raw_data() {
        let mut reader = events(b"monitoradded>>DP-1\nworkspace>>3\nconfigreloaded>>\n");
        let first = reader.next_event().unwrap().unwrap();
        assert_eq!(
            first,
            Event {
                name: "monitoradded".into(),
                data: "DP-1".into()
            }
        );
        let second = reader.next_event().unwrap().unwrap();
        assert_eq!(second.data, "3");
        let third = reader.next_event().unwrap().unwrap();
        assert_eq!(
            third,
            Event {
                name: "configreloaded".into(),
                data: String::new()
            }
        );
        assert_eq!(reader.next_event().unwrap(), None);
    }

    #[test]
    fn data_keeps_later_separators_and_commas() {
        let event = parse_event_line("openwindow>>0x1,1,kitty,a>>b, c").unwrap();
        assert_eq!(event.name, "openwindow");
        assert_eq!(event.data, "0x1,1,kitty,a>>b, c");
    }

    #[test]
    fn a_line_split_across_reads_is_reassembled() {
        let bytes = b"activewindow>>kitty,a, title, here\nworkspace>>2\n";
        let slow = io::BufReader::with_capacity(1, Cursor::new(&bytes[..]));
        let mut reader = EventReader::new(slow);
        let first = reader.next_event().unwrap().unwrap();
        assert_eq!(first.data, "kitty,a, title, here");
        assert_eq!(reader.next_event().unwrap().unwrap().data, "2");
        assert_eq!(reader.next_event().unwrap(), None);
    }

    #[test]
    fn crlf_and_missing_final_newline_are_handled() {
        let mut reader = events(b"workspace>>1\r\nworkspacev2>>2,name");
        assert_eq!(reader.next_event().unwrap().unwrap().data, "1");
        assert_eq!(reader.next_event().unwrap().unwrap().data, "2,name");
        assert_eq!(reader.next_event().unwrap(), None);
    }

    #[test]
    fn malformed_lines_are_recoverable() {
        let mut reader = events(b"nodelimiter\n>>empty\nbad name>>x\n\nworkspace>>7\n");
        for _ in 0..4 {
            assert!(matches!(
                reader.next_event(),
                Err(HyprIpcError::MalformedEvent(_))
            ));
        }
        assert_eq!(reader.next_event().unwrap().unwrap().data, "7");
    }

    #[test]
    fn invalid_utf8_in_a_name_is_malformed_not_a_panic() {
        let mut reader = events(b"\xff\xfe>>x\nworkspace>>1\n");
        assert!(matches!(
            reader.next_event(),
            Err(HyprIpcError::MalformedEvent(_))
        ));
        assert_eq!(reader.next_event().unwrap().unwrap().data, "1");
    }

    #[test]
    fn overlong_line_is_fatal_and_bounded() {
        let mut reader = EventReader::with_limit(io::BufReader::new(io::repeat(b'a')), 1024);
        assert_eq!(
            reader.next_event(),
            Err(HyprIpcError::TooLarge {
                what: "event line",
                limit: 1024
            })
        );
        assert_eq!(reader.next_event(), Err(HyprIpcError::EventStreamFailed));
    }

    #[test]
    fn line_exactly_at_the_limit_is_accepted() {
        let mut line = b"activewindow>>".to_vec();
        line.extend(vec![b'b'; 16]);
        line.push(b'\n');
        let mut reader = EventReader::with_limit(Cursor::new(line), 14 + 16);
        assert_eq!(reader.next_event().unwrap().unwrap().data.len(), 16);
    }

    #[test]
    fn default_limit_matches_the_constant() {
        let mut huge = b"activewindow>>".to_vec();
        huge.extend(vec![b'c'; MAX_EVENT_LINE_BYTES]);
        huge.push(b'\n');
        let mut reader = EventReader::new(Cursor::new(huge));
        assert!(matches!(
            reader.next_event(),
            Err(HyprIpcError::TooLarge { .. })
        ));
    }

    #[test]
    fn split_fields_keeps_the_last_field_intact() {
        let event = parse_event_line("activewindow>>Firefox,Mail, Calendar, x").unwrap();
        assert_eq!(
            event.fields(2).unwrap(),
            vec!["Firefox", "Mail, Calendar, x"]
        );
        assert_eq!(event.fields(1).unwrap(), vec!["Firefox,Mail, Calendar, x"]);
    }

    #[test]
    fn split_fields_refuses_wrong_counts() {
        let event = parse_event_line("activewindow>>only").unwrap();
        assert_eq!(
            event.fields(2),
            Err(HyprIpcError::FieldCount {
                expected: 2,
                found: 1
            })
        );
        assert_eq!(
            split_fields("a,b", 0),
            Err(HyprIpcError::BadArgument("field count must be at least 1"))
        );
        assert_eq!(split_fields(",", 2).unwrap(), vec!["", ""]);
    }
}
