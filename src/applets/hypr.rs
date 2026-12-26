use super::{failed, invalid, optional_bool, optional_u64, AppletError, ExecutionContext};
use crate::hypr_ipc::{self, Channel, EventOptions, HyprIpcError, Request, SocketTarget};
use serde_json::{json, Map, Value};
use std::cell::Cell;
use std::io::Cursor;
use std::path::Path;
use std::time::Duration;

const DEFAULT_REQUEST_TIMEOUT_MS: u64 = 5_000;
const MAX_REQUEST_TIMEOUT_MS: u64 = 60_000;
const DEFAULT_EVENTS_TIMEOUT_MS: u64 = 5_000;
const MAX_EVENTS_TIMEOUT_MS: u64 = 300_000;
const MAX_EVENTS_COUNT: u64 = 10_000;
const MAX_COALESCE_MS: u64 = 60_000;

enum OwnedRequest {
    Query {
        verb: String,
        json: bool,
    },
    Dispatch {
        dispatcher: String,
        args: Vec<String>,
    },
    GetOption {
        name: String,
        json: bool,
    },
    Reload,
    Eval {
        expr: String,
    },
    Keyword {
        option: String,
        value: String,
    },
    SetCursor {
        theme: String,
        size: u32,
    },
    SwitchXkbLayout {
        device: String,
        cmd: String,
    },
    SetEnv {
        name: String,
        value: String,
    },
    Plugin {
        action: String,
        target: Option<String>,
    },
}

impl OwnedRequest {
    fn as_request<'a>(&'a self, arg_slices: &'a [&'a str]) -> Request<'a> {
        match self {
            Self::Query { verb, json } => Request::Query { verb, json: *json },
            Self::Dispatch { dispatcher, .. } => Request::Dispatch {
                dispatcher,
                args: arg_slices,
            },
            Self::GetOption { name, json } => Request::GetOption { name, json: *json },
            Self::Reload => Request::Reload,
            Self::Eval { expr } => Request::Eval { expr },
            Self::Keyword { option, value } => Request::Keyword { option, value },
            Self::SetCursor { theme, size } => Request::SetCursor { theme, size: *size },
            Self::SwitchXkbLayout { device, cmd } => Request::SwitchXkbLayout { device, cmd },
            Self::SetEnv { name, value } => Request::SetEnv { name, value },
            Self::Plugin { action, target } => Request::Plugin {
                action,
                target: target.as_deref(),
            },
        }
    }

    fn dispatch_args(&self) -> Vec<&str> {
        match self {
            Self::Dispatch { args, .. } => args.iter().map(String::as_str).collect(),
            _ => Vec::new(),
        }
    }
}

fn map_ipc_error(err: HyprIpcError) -> AppletError {
    match err {
        HyprIpcError::Timeout => AppletError::timeout(err.to_string()),
        HyprIpcError::NoInstance => AppletError::absence("not_found", err.to_string()),
        HyprIpcError::MissingEnv(_) => AppletError::absence("missing_env", err.to_string()),
        HyprIpcError::Unsupported(_) => failed("unsupported", err.to_string()),
        HyprIpcError::BadRuntimeDir(_)
        | HyprIpcError::BadSignature(_)
        | HyprIpcError::BadName(_)
        | HyprIpcError::BadArgument(_)
        | HyprIpcError::EmptyBatch
        | HyprIpcError::TooLarge { .. } => invalid(err.to_string()),
        HyprIpcError::Rejected(_) => failed("hypr_rejected", err.to_string()),
        HyprIpcError::Json(_)
        | HyprIpcError::MalformedEvent(_)
        | HyprIpcError::FieldCount { .. } => failed("invalid_reply", err.to_string()),
        HyprIpcError::EventStreamFailed | HyprIpcError::Io(_) => {
            failed("io_error", err.to_string())
        }
        HyprIpcError::Interrupted => failed("interrupted", err.to_string()),
    }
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

fn optional_string_list(args: &Map<String, Value>, name: &str) -> Result<Vec<String>, AppletError> {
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
        out.push(s.to_string());
    }
    Ok(out)
}

fn required_str_field<'a>(
    args: &'a Map<String, Value>,
    name: &str,
    verb: &str,
) -> Result<&'a str, AppletError> {
    optional_str_field(args, name)?
        .ok_or_else(|| invalid(format!("args.{name} is required for verb {verb:?}")))
}

fn socket_target(args: &Map<String, Value>) -> Result<SocketTarget<'_>, AppletError> {
    Ok(SocketTarget {
        socket_path: optional_str_field(args, "socket_path")?,
        runtime_dir: optional_str_field(args, "runtime_dir")?,
        signature: optional_str_field(args, "signature")?,
    })
}

fn parse_single_request(
    map: &Map<String, Value>,
    default_json: bool,
) -> Result<OwnedRequest, AppletError> {
    let json = optional_bool(map, "json", default_json)?;
    let explicit_dispatcher = optional_str_field(map, "dispatcher")?;
    let verb = match optional_str_field(map, "verb")? {
        Some(v) => v,
        None if explicit_dispatcher.is_some() => "dispatch",
        None => {
            return Err(invalid(
                "args.verb is required (or provide args.dispatcher or args.batch)",
            ));
        }
    };

    match verb {
        "dispatch" => {
            let mut raw_args = optional_string_list(map, "args")?;
            let (dispatcher, dispatch_args) = if let Some(d) = explicit_dispatcher {
                (d.to_string(), raw_args)
            } else {
                if raw_args.is_empty() {
                    return Err(invalid(
                        "dispatch requires args.dispatcher or a non-empty args.args list",
                    ));
                }
                let head = raw_args.remove(0);
                (head, raw_args)
            };
            Ok(OwnedRequest::Dispatch {
                dispatcher,
                args: dispatch_args,
            })
        }
        "reload" => Ok(OwnedRequest::Reload),
        "eval" => {
            let expr = required_str_field(map, "value", "eval")?;
            Ok(OwnedRequest::Eval {
                expr: expr.to_string(),
            })
        }
        "getoption" => {
            let name = required_str_field(map, "option", "getoption")?;
            Ok(OwnedRequest::GetOption {
                name: name.to_string(),
                json,
            })
        }
        "keyword" => {
            let option = required_str_field(map, "option", "keyword")?;
            let value = required_str_field(map, "value", "keyword")?;
            Ok(OwnedRequest::Keyword {
                option: option.to_string(),
                value: value.to_string(),
            })
        }
        "setcursor" => {
            let theme = required_str_field(map, "theme", "setcursor")?;
            let size = map
                .get("size")
                .and_then(Value::as_u64)
                .ok_or_else(|| invalid("args.size must be a non-negative integer for setcursor"))?;
            let size = u32::try_from(size)
                .map_err(|_| invalid("args.size exceeds u32::MAX for setcursor"))?;
            Ok(OwnedRequest::SetCursor {
                theme: theme.to_string(),
                size,
            })
        }
        "switchxkblayout" => {
            let device = required_str_field(map, "device", "switchxkblayout")?;
            let cmd = required_str_field(map, "cmd", "switchxkblayout")?;
            Ok(OwnedRequest::SwitchXkbLayout {
                device: device.to_string(),
                cmd: cmd.to_string(),
            })
        }
        "setenv" => {
            let name = required_str_field(map, "name", "setenv")?;
            let value = required_str_field(map, "value", "setenv")?;
            Ok(OwnedRequest::SetEnv {
                name: name.to_string(),
                value: value.to_string(),
            })
        }
        "plugin" => {
            let action = required_str_field(map, "action", "plugin")?;
            let target = optional_str_field(map, "target")?.map(str::to_string);
            Ok(OwnedRequest::Plugin {
                action: action.to_string(),
                target,
            })
        }
        other => Ok(OwnedRequest::Query {
            verb: other.to_string(),
            json,
        }),
    }
}

fn decode_typed_query(verb: &str, reply: &[u8]) -> Result<Value, HyprIpcError> {
    let val = match verb {
        "monitors" => serde_json::to_value(hypr_ipc::parse_monitors(reply)?),
        "workspaces" => serde_json::to_value(hypr_ipc::parse_workspaces(reply)?),
        "clients" => serde_json::to_value(hypr_ipc::parse_clients(reply)?),
        "activewindow" => match hypr_ipc::parse_activewindow(reply)? {
            Some(client) => serde_json::to_value(client),
            None => Ok(Value::Null),
        },
        "activeworkspace" => serde_json::to_value(hypr_ipc::parse_activeworkspace(reply)?),
        "binds" => serde_json::to_value(hypr_ipc::parse_binds(reply)?),
        "devices" => serde_json::to_value(hypr_ipc::parse_devices(reply)?),
        "configerrors" => serde_json::to_value(hypr_ipc::parse_configerrors(reply)?),
        "instances" => serde_json::to_value(hypr_ipc::parse_instances(reply)?),
        _ => serde_json::from_slice(reply),
    };
    val.map_err(|e| HyprIpcError::Json(e.to_string()))
}

fn decode_single_reply(
    req: &OwnedRequest,
    reply: &[u8],
    typed: bool,
) -> Result<Value, HyprIpcError> {
    match req {
        OwnedRequest::Dispatch { .. }
        | OwnedRequest::Reload
        | OwnedRequest::Eval { .. }
        | OwnedRequest::Keyword { .. }
        | OwnedRequest::SetCursor { .. }
        | OwnedRequest::SwitchXkbLayout { .. }
        | OwnedRequest::SetEnv { .. } => {
            hypr_ipc::parse_ok_reply(reply)?;
            Ok(json!({ "ok": true }))
        }
        OwnedRequest::Plugin { action, .. } => {
            if action == "list" {
                Ok(json!({
                    "ok": true,
                    "text": String::from_utf8_lossy(reply).into_owned(),
                }))
            } else {
                hypr_ipc::parse_ok_reply(reply)?;
                Ok(json!({ "ok": true }))
            }
        }
        OwnedRequest::GetOption { json: true, .. } => {
            serde_json::from_slice(reply).map_err(|e| HyprIpcError::Json(e.to_string()))
        }
        OwnedRequest::GetOption { json: false, .. } => Ok(json!({
            "text": String::from_utf8_lossy(reply).into_owned(),
        })),
        OwnedRequest::Query { verb, json: true } => {
            if typed {
                decode_typed_query(verb, reply)
            } else {
                serde_json::from_slice(reply).map_err(|e| HyprIpcError::Json(e.to_string()))
            }
        }
        OwnedRequest::Query { json: false, .. } => Ok(json!({
            "text": String::from_utf8_lossy(reply).into_owned(),
        })),
    }
}

pub(super) fn request(
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let _ = cwd;
    context.checkpoint()?;

    let timeout_ms = optional_u64(args, "timeout_ms", DEFAULT_REQUEST_TIMEOUT_MS)?;
    if timeout_ms == 0 || timeout_ms > MAX_REQUEST_TIMEOUT_MS {
        return Err(invalid(format!(
            "args.timeout_ms must be between 1 and {MAX_REQUEST_TIMEOUT_MS}"
        )));
    }
    let dry_run = optional_bool(args, "dry_run", false)?;
    let typed = optional_bool(args, "typed", true)?;
    let default_json = optional_bool(args, "json", true)?;

    if let Some(batch_value) = args.get("batch") {
        if args.contains_key("verb") || args.contains_key("dispatcher") {
            return Err(invalid(
                "args.batch cannot be combined with args.verb or args.dispatcher",
            ));
        }
        let items = batch_value
            .as_array()
            .ok_or_else(|| invalid("args.batch must be a list of request objects"))?;
        if items.is_empty() {
            return Err(invalid("args.batch must not be empty"));
        }
        let mut owned = Vec::with_capacity(items.len());
        for (idx, item) in items.iter().enumerate() {
            let map = item
                .as_object()
                .ok_or_else(|| invalid(format!("args.batch[{idx}] must be a record")))?;
            owned.push(parse_single_request(map, default_json)?);
        }
        let arg_vecs: Vec<Vec<&str>> = owned.iter().map(OwnedRequest::dispatch_args).collect();
        let reqs: Vec<Request<'_>> = owned
            .iter()
            .zip(arg_vecs.iter())
            .map(|(item, slices)| item.as_request(slices.as_slice()))
            .collect();
        let encoded = hypr_ipc::encode_batch(&reqs).map_err(map_ipc_error)?;
        if dry_run {
            return Ok(json!({
                "dry_run": true,
                "encoded": String::from_utf8_lossy(&encoded).into_owned(),
            }));
        }
        let target = socket_target(args)?;
        let path =
            hypr_ipc::resolve_socket_path(&target, Channel::Request).map_err(map_ipc_error)?;
        context.checkpoint()?;
        let reply = hypr_ipc::send_request(&path, &encoded, Duration::from_millis(timeout_ms))
            .map_err(map_ipc_error)?;
        return Ok(json!({
            "ok": true,
            "batch": true,
            "count": owned.len(),
            "reply": String::from_utf8_lossy(&reply).into_owned(),
        }));
    }

    let owned = parse_single_request(args, default_json)?;
    let arg_vec = owned.dispatch_args();
    let req = owned.as_request(arg_vec.as_slice());
    let encoded = hypr_ipc::encode(&req).map_err(map_ipc_error)?;
    if dry_run {
        return Ok(json!({
            "dry_run": true,
            "encoded": String::from_utf8_lossy(&encoded).into_owned(),
        }));
    }
    let target = socket_target(args)?;
    let path = hypr_ipc::resolve_socket_path(&target, Channel::Request).map_err(map_ipc_error)?;
    context.checkpoint()?;
    let reply = hypr_ipc::send_request(&path, &encoded, Duration::from_millis(timeout_ms))
        .map_err(map_ipc_error)?;
    decode_single_reply(&owned, &reply, typed).map_err(map_ipc_error)
}

fn collected_to_value(collected: hypr_ipc::CollectedEvents) -> Value {
    let events: Vec<Value> = collected
        .events
        .iter()
        .map(hypr_ipc::Event::to_json)
        .collect();
    json!({
        "events": events,
        "coalesced": collected.coalesced,
        "malformed": collected.malformed,
        "eof": collected.eof,
        "timed_out": collected.timed_out,
    })
}

pub(super) fn events(
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let _ = cwd;
    context.checkpoint()?;

    let filter = optional_string_list(args, "events")?;
    let max_events_u64 = optional_u64(args, "max_events", 1)?;
    if max_events_u64 > MAX_EVENTS_COUNT {
        return Err(invalid(format!(
            "args.max_events must be between 0 and {MAX_EVENTS_COUNT}"
        )));
    }
    let timeout_ms = optional_u64(args, "timeout_ms", DEFAULT_EVENTS_TIMEOUT_MS)?;
    if timeout_ms == 0 || timeout_ms > MAX_EVENTS_TIMEOUT_MS {
        return Err(invalid(format!(
            "args.timeout_ms must be between 1 and {MAX_EVENTS_TIMEOUT_MS}"
        )));
    }
    let coalesce_ms = optional_u64(args, "coalesce_ms", 0)?;
    if coalesce_ms > MAX_COALESCE_MS {
        return Err(invalid(format!(
            "args.coalesce_ms must be between 0 and {MAX_COALESCE_MS}"
        )));
    }

    let options = EventOptions {
        filter,
        max_events: Some(max_events_u64 as usize),
        timeout: Some(Duration::from_millis(timeout_ms)),
        coalesce: if coalesce_ms > 0 {
            Some(Duration::from_millis(coalesce_ms))
        } else {
            None
        },
    };

    if let Some(raw) = optional_str_field(args, "raw")? {
        if args.contains_key("socket_path")
            || args.contains_key("runtime_dir")
            || args.contains_key("signature")
        {
            return Err(invalid(
                "args.raw cannot be combined with socket_path, runtime_dir, or signature",
            ));
        }
        let collected = hypr_ipc::collect_events_from_reader(Cursor::new(raw.as_bytes()), &options)
            .map_err(map_ipc_error)?;
        return Ok(collected_to_value(collected));
    }

    let target = socket_target(args)?;
    let path = hypr_ipc::resolve_socket_path(&target, Channel::Events).map_err(map_ipc_error)?;
    let captured_err: Cell<Option<AppletError>> = Cell::new(None);
    let result = hypr_ipc::listen_events(&path, &options, || match context.checkpoint() {
        Ok(()) => Ok(()),
        Err(err) => {
            captured_err.set(Some(err));
            Err(HyprIpcError::Interrupted)
        }
    });
    match result {
        Ok(collected) => Ok(collected_to_value(collected)),
        Err(HyprIpcError::Interrupted) => {
            if let Some(err) = captured_err.take() {
                Err(err)
            } else {
                Err(failed("interrupted", "event listener interrupted"))
            }
        }
        Err(err) => Err(map_ipc_error(err)),
    }
}
