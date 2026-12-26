//! Typed D-Bus method calls, bus-name waiting, and notification payload building (#341).
//!
//! This module validates every D-Bus identifier and argument against its D-Bus
//! signature before constructing a `busctl --json=short` invocation with `--`
//! separating options from positional arguments, so relayed strings beginning
//! with `--hint=x`, `-rf`, or `--` can never be reinterpreted as flags.
//!
//! Keeping the transport behind `busctl --json=short` preserves the binary-size
//! budget (#82) while locking down the exact typed contracts. A future
//! feature-gated in-process D-Bus client (including `NameOwnerChanged`
//! subscriptions) can replace the transport with no contract change.

use super::{
    checkpoint_work, invalid, optional_bool, optional_string, optional_u64, required_string,
    AppletError, ExecutionContext,
};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::io::Read;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const MAX_DBUS_NAME_LEN: usize = 255;
const MAX_OBJECT_PATH_LEN: usize = 1_024;
const MAX_SIGNATURE_LEN: usize = 255;
const MAX_SIGNATURE_DEPTH: usize = 32;
const DEFAULT_CALL_TIMEOUT_MS: u64 = 5_000;
const MAX_CALL_TIMEOUT_MS: u64 = 300_000;
const DEFAULT_WAIT_TIMEOUT_MS: u64 = 10_000;
const MAX_WAIT_TIMEOUT_MS: u64 = 300_000;
const DEFAULT_POLL_INTERVAL_MS: u64 = 100;
const MIN_POLL_INTERVAL_MS: u64 = 10;
const MAX_POLL_INTERVAL_MS: u64 = 5_000;
const CHECKPOINT_SLICE_MS: u64 = 25;
const MAX_BUSCTL_ARGS: usize = 4_096;
const MAX_NOTIFY_ACTIONS: usize = 64;
const MAX_NOTIFY_HINTS: usize = 128;

const DBUS_DAEMON_DEST: &str = "org.freedesktop.DBus";
const DBUS_DAEMON_PATH: &str = "/org/freedesktop/DBus";
const DBUS_DAEMON_IFACE: &str = "org.freedesktop.DBus";
const NOTIFY_DEST: &str = "org.freedesktop.Notifications";
const NOTIFY_PATH: &str = "/org/freedesktop/Notifications";
const NOTIFY_IFACE: &str = "org.freedesktop.Notifications";
const NOTIFY_SIGNATURE: &str = "susssasa{sv}i";
const NOTIFY_EXEC_ARGV_HINT: &str = "x-execute-exec-argv";

/// Validates a bus selector (`session` or `system`) and returns its `busctl` flag.
pub(crate) fn validate_bus(bus: &str) -> Result<&'static str, AppletError> {
    match bus {
        "session" => Ok("--user"),
        "system" => Ok("--system"),
        _ => Err(invalid(format!(
            "args.bus must be \"session\" or \"system\", got {bus:?}"
        ))),
    }
}

/// Validates a D-Bus well-known or unique bus name per the D-Bus specification.
pub(crate) fn validate_bus_name(name: &str) -> Result<(), AppletError> {
    if name.is_empty() || name.len() > MAX_DBUS_NAME_LEN {
        return Err(invalid(format!(
            "D-Bus bus name must be 1..={MAX_DBUS_NAME_LEN} bytes"
        )));
    }
    if !name.is_ascii() || name.contains('\0') {
        return Err(invalid("D-Bus bus name must be ASCII without NUL bytes"));
    }
    let (is_unique, body) = match name.strip_prefix(':') {
        Some(rest) => (true, rest),
        None => (false, name),
    };
    let elements: Vec<&str> = body.split('.').collect();
    if elements.len() < 2 {
        return Err(invalid(format!(
            "D-Bus bus name {name:?} must contain at least two dot-separated elements"
        )));
    }
    for element in elements {
        if element.is_empty() {
            return Err(invalid(format!(
                "D-Bus bus name {name:?} contains an empty element"
            )));
        }
        if !is_unique && element.as_bytes()[0].is_ascii_digit() {
            return Err(invalid(format!(
                "D-Bus well-known bus name element {element:?} must not begin with a digit"
            )));
        }
        if !element
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err(invalid(format!(
                "D-Bus bus name element {element:?} contains invalid characters"
            )));
        }
    }
    Ok(())
}

/// Validates a D-Bus object path per the D-Bus specification.
pub(crate) fn validate_object_path(path: &str) -> Result<(), AppletError> {
    if path.is_empty() || path.len() > MAX_OBJECT_PATH_LEN {
        return Err(invalid(format!(
            "D-Bus object path must be 1..={MAX_OBJECT_PATH_LEN} bytes"
        )));
    }
    if !path.is_ascii() || path.contains('\0') {
        return Err(invalid("D-Bus object path must be ASCII without NUL bytes"));
    }
    if !path.starts_with('/') {
        return Err(invalid(format!(
            "D-Bus object path {path:?} must start with '/'"
        )));
    }
    if path == "/" {
        return Ok(());
    }
    if path.ends_with('/') {
        return Err(invalid(format!(
            "D-Bus object path {path:?} must not end with '/'"
        )));
    }
    for element in path[1..].split('/') {
        if element.is_empty() {
            return Err(invalid(format!(
                "D-Bus object path {path:?} contains an empty element"
            )));
        }
        if !element
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return Err(invalid(format!(
                "D-Bus object path element {element:?} contains invalid characters"
            )));
        }
    }
    Ok(())
}

/// Validates a D-Bus interface name per the D-Bus specification.
pub(crate) fn validate_interface_name(name: &str) -> Result<(), AppletError> {
    if name.is_empty() || name.len() > MAX_DBUS_NAME_LEN {
        return Err(invalid(format!(
            "D-Bus interface name must be 1..={MAX_DBUS_NAME_LEN} bytes"
        )));
    }
    if !name.is_ascii() || name.contains('\0') {
        return Err(invalid(
            "D-Bus interface name must be ASCII without NUL bytes",
        ));
    }
    let elements: Vec<&str> = name.split('.').collect();
    if elements.len() < 2 {
        return Err(invalid(format!(
            "D-Bus interface name {name:?} must contain at least two dot-separated elements"
        )));
    }
    for element in elements {
        if element.is_empty() {
            return Err(invalid(format!(
                "D-Bus interface name {name:?} contains an empty element"
            )));
        }
        if element.as_bytes()[0].is_ascii_digit() {
            return Err(invalid(format!(
                "D-Bus interface element {element:?} must not begin with a digit"
            )));
        }
        if !element
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return Err(invalid(format!(
                "D-Bus interface element {element:?} contains invalid characters"
            )));
        }
    }
    Ok(())
}

/// Validates a D-Bus member (method, signal, or property) name per the D-Bus specification.
pub(crate) fn validate_member_name(name: &str) -> Result<(), AppletError> {
    if name.is_empty() || name.len() > MAX_DBUS_NAME_LEN {
        return Err(invalid(format!(
            "D-Bus member name must be 1..={MAX_DBUS_NAME_LEN} bytes"
        )));
    }
    if !name.is_ascii() || name.contains('\0') {
        return Err(invalid("D-Bus member name must be ASCII without NUL bytes"));
    }
    if name.as_bytes()[0].is_ascii_digit() {
        return Err(invalid(format!(
            "D-Bus member name {name:?} must not begin with a digit"
        )));
    }
    if !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return Err(invalid(format!(
            "D-Bus member name {name:?} contains invalid characters"
        )));
    }
    Ok(())
}

fn is_basic_type(byte: u8) -> bool {
    matches!(
        byte,
        b'y' | b'b' | b'n' | b'q' | b'i' | b'u' | b'x' | b't' | b'd' | b's' | b'o' | b'g' | b'h'
    )
}

fn parse_complete_type(bytes: &[u8], start: usize, depth: usize) -> Result<usize, AppletError> {
    if depth > MAX_SIGNATURE_DEPTH {
        return Err(invalid(format!(
            "D-Bus signature nesting exceeds maximum depth {MAX_SIGNATURE_DEPTH}"
        )));
    }
    let Some(&head) = bytes.get(start) else {
        return Err(invalid("D-Bus signature ended unexpectedly"));
    };
    match head {
        b if is_basic_type(b) || b == b'v' => Ok(start + 1),
        b'a' => {
            let next = start + 1;
            let Some(&elem) = bytes.get(next) else {
                return Err(invalid("D-Bus array signature 'a' is missing element type"));
            };
            if elem == b'{' {
                if depth + 1 > MAX_SIGNATURE_DEPTH {
                    return Err(invalid(format!(
                        "D-Bus signature nesting exceeds maximum depth {MAX_SIGNATURE_DEPTH}"
                    )));
                }
                let Some(&key_byte) = bytes.get(next + 1) else {
                    return Err(invalid("D-Bus dict entry signature is missing key type"));
                };
                if !is_basic_type(key_byte) {
                    return Err(invalid(format!(
                        "D-Bus dict entry key must be a basic type, got '{}'",
                        key_byte as char
                    )));
                }
                let value_end = parse_complete_type(bytes, next + 2, depth + 1)?;
                if bytes.get(value_end) != Some(&b'}') {
                    return Err(invalid("D-Bus dict entry signature is missing closing '}'"));
                }
                Ok(value_end + 1)
            } else {
                parse_complete_type(bytes, next, depth + 1)
            }
        }
        b'(' => {
            let mut cursor = start + 1;
            if bytes.get(cursor) == Some(&b')') {
                return Err(invalid("D-Bus struct signature '()' must not be empty"));
            }
            if cursor >= bytes.len() {
                return Err(invalid("D-Bus struct signature is missing closing ')'"));
            }
            while cursor < bytes.len() && bytes[cursor] != b')' {
                cursor = parse_complete_type(bytes, cursor, depth + 1)?;
            }
            if bytes.get(cursor) != Some(&b')') {
                return Err(invalid("D-Bus struct signature is missing closing ')'"));
            }
            Ok(cursor + 1)
        }
        other => Err(invalid(format!(
            "invalid D-Bus signature character '{}'",
            other as char
        ))),
    }
}

/// Splits a D-Bus signature into its top-level complete type strings.
pub(crate) fn split_signature_types(sig: &str) -> Result<Vec<&str>, AppletError> {
    if sig.len() > MAX_SIGNATURE_LEN {
        return Err(invalid(format!(
            "D-Bus signature exceeds maximum length of {MAX_SIGNATURE_LEN} bytes"
        )));
    }
    if !sig.is_ascii() || sig.contains('\0') {
        return Err(invalid("D-Bus signature must be ASCII without NUL bytes"));
    }
    let bytes = sig.as_bytes();
    let mut parts = Vec::new();
    let mut pos = 0usize;
    while pos < bytes.len() {
        let end = parse_complete_type(bytes, pos, 0)?;
        parts.push(&sig[pos..end]);
        pos = end;
    }
    Ok(parts)
}

/// Validates a D-Bus type signature (empty string is valid for zero-argument calls).
pub(crate) fn validate_signature(sig: &str) -> Result<(), AppletError> {
    split_signature_types(sig).map(|_| ())
}

fn push_busctl_arg(out: &mut Vec<String>, token: String) -> Result<(), AppletError> {
    if out.len() >= MAX_BUSCTL_ARGS {
        return Err(invalid(format!(
            "D-Bus call exceeds the bounded {MAX_BUSCTL_ARGS}-argument limit"
        )));
    }
    if token.contains('\0') {
        return Err(invalid("D-Bus string argument must not contain NUL bytes"));
    }
    out.push(token);
    Ok(())
}

fn check_no_nul(text: &str, label: &str) -> Result<(), AppletError> {
    if text.contains('\0') {
        return Err(invalid(format!("{label} must not contain NUL bytes")));
    }
    Ok(())
}

fn serialize_dict_key(key_type: u8, key: &str) -> Result<String, AppletError> {
    match key_type {
        b's' => {
            check_no_nul(key, "D-Bus dict key")?;
            Ok(key.to_string())
        }
        b'o' => {
            validate_object_path(key)?;
            Ok(key.to_string())
        }
        b'g' => {
            validate_signature(key)?;
            Ok(key.to_string())
        }
        b'b' => match key {
            "true" | "false" => Ok(key.to_string()),
            _ => Err(invalid(format!(
                "D-Bus dict boolean key must be \"true\" or \"false\", got {key:?}"
            ))),
        },
        b'y' => key
            .parse::<u8>()
            .map(|n| n.to_string())
            .map_err(|_| invalid(format!("invalid D-Bus byte dict key {key:?}"))),
        b'n' => key
            .parse::<i16>()
            .map(|n| n.to_string())
            .map_err(|_| invalid(format!("invalid D-Bus int16 dict key {key:?}"))),
        b'q' => key
            .parse::<u16>()
            .map(|n| n.to_string())
            .map_err(|_| invalid(format!("invalid D-Bus uint16 dict key {key:?}"))),
        b'i' => key
            .parse::<i32>()
            .map(|n| n.to_string())
            .map_err(|_| invalid(format!("invalid D-Bus int32 dict key {key:?}"))),
        b'u' | b'h' => key
            .parse::<u32>()
            .map(|n| n.to_string())
            .map_err(|_| invalid(format!("invalid D-Bus uint32 dict key {key:?}"))),
        b'x' => key
            .parse::<i64>()
            .map(|n| n.to_string())
            .map_err(|_| invalid(format!("invalid D-Bus int64 dict key {key:?}"))),
        b't' => key
            .parse::<u64>()
            .map(|n| n.to_string())
            .map_err(|_| invalid(format!("invalid D-Bus uint64 dict key {key:?}"))),
        b'd' => {
            let n = key
                .parse::<f64>()
                .map_err(|_| invalid(format!("invalid D-Bus double dict key {key:?}")))?;
            if !n.is_finite() {
                return Err(invalid("D-Bus double dict key must be finite"));
            }
            Ok(n.to_string())
        }
        other => Err(invalid(format!(
            "unsupported D-Bus dict key type '{}'",
            other as char
        ))),
    }
}

fn infer_variant_type(value: &Value) -> Result<(&'static str, &Value), AppletError> {
    match value {
        Value::Bool(_) => Ok(("b", value)),
        Value::String(_) => Ok(("s", value)),
        Value::Number(num) => {
            if let Some(i) = num.as_i64() {
                if (i64::from(i32::MIN)..=i64::from(i32::MAX)).contains(&i) {
                    Ok(("i", value))
                } else {
                    Ok(("x", value))
                }
            } else if num.as_u64().is_some() {
                Ok(("t", value))
            } else if num.as_f64().is_some_and(f64::is_finite) {
                Ok(("d", value))
            } else {
                Err(invalid("D-Bus variant number must be finite"))
            }
        }
        _ => Err(invalid(
            "D-Bus variant value must be a scalar or explicit {\"type\": sig, \"value\": val} object",
        )),
    }
}

fn serialize_typed_value(
    type_sig: &str,
    value: &Value,
    out: &mut Vec<String>,
    context: &ExecutionContext<'_>,
    work: &mut usize,
) -> Result<(), AppletError> {
    checkpoint_work(context, *work)?;
    *work += 1;

    match type_sig {
        "y" => {
            let n = value
                .as_u64()
                .filter(|&n| n <= u64::from(u8::MAX))
                .ok_or_else(|| invalid("D-Bus type 'y' requires an integer in 0..=255"))?;
            push_busctl_arg(out, n.to_string())
        }
        "b" => {
            let b = value
                .as_bool()
                .ok_or_else(|| invalid("D-Bus type 'b' requires a boolean"))?;
            push_busctl_arg(out, if b { "true" } else { "false" }.to_string())
        }
        "n" => {
            let n = value
                .as_i64()
                .filter(|&n| (i64::from(i16::MIN)..=i64::from(i16::MAX)).contains(&n))
                .ok_or_else(|| invalid("D-Bus type 'n' requires an integer in -32768..=32767"))?;
            push_busctl_arg(out, n.to_string())
        }
        "q" => {
            let n = value
                .as_u64()
                .filter(|&n| n <= u64::from(u16::MAX))
                .ok_or_else(|| invalid("D-Bus type 'q' requires an integer in 0..=65535"))?;
            push_busctl_arg(out, n.to_string())
        }
        "i" => {
            let n = value
                .as_i64()
                .filter(|&n| (i64::from(i32::MIN)..=i64::from(i32::MAX)).contains(&n))
                .ok_or_else(|| invalid("D-Bus type 'i' requires a 32-bit signed integer"))?;
            push_busctl_arg(out, n.to_string())
        }
        "u" | "h" => {
            let n = value
                .as_u64()
                .filter(|&n| n <= u64::from(u32::MAX))
                .ok_or_else(|| {
                    invalid(format!(
                        "D-Bus type '{type_sig}' requires a 32-bit unsigned integer"
                    ))
                })?;
            push_busctl_arg(out, n.to_string())
        }
        "x" => {
            let n = value
                .as_i64()
                .ok_or_else(|| invalid("D-Bus type 'x' requires a 64-bit signed integer"))?;
            push_busctl_arg(out, n.to_string())
        }
        "t" => {
            let n = value
                .as_u64()
                .ok_or_else(|| invalid("D-Bus type 't' requires a 64-bit unsigned integer"))?;
            push_busctl_arg(out, n.to_string())
        }
        "d" => {
            let n = value
                .as_f64()
                .filter(|n| n.is_finite())
                .ok_or_else(|| invalid("D-Bus type 'd' requires a finite number"))?;
            push_busctl_arg(out, n.to_string())
        }
        "s" => {
            let s = value
                .as_str()
                .ok_or_else(|| invalid("D-Bus type 's' requires a string"))?;
            check_no_nul(s, "D-Bus string argument")?;
            push_busctl_arg(out, s.to_string())
        }
        "o" => {
            let s = value
                .as_str()
                .ok_or_else(|| invalid("D-Bus type 'o' requires an object path string"))?;
            validate_object_path(s)?;
            push_busctl_arg(out, s.to_string())
        }
        "g" => {
            let s = value
                .as_str()
                .ok_or_else(|| invalid("D-Bus type 'g' requires a signature string"))?;
            validate_signature(s)?;
            push_busctl_arg(out, s.to_string())
        }
        "v" => {
            if let Some(obj) = value.as_object() {
                if obj.len() == 2 && obj.contains_key("type") && obj.contains_key("value") {
                    let inner_sig = obj["type"].as_str().ok_or_else(|| {
                        invalid("D-Bus variant 'type' must be a signature string")
                    })?;
                    let parts = split_signature_types(inner_sig)?;
                    if parts.len() != 1 {
                        return Err(invalid(format!(
                            "D-Bus variant 'type' must be a single complete type, got {inner_sig:?}"
                        )));
                    }
                    push_busctl_arg(out, inner_sig.to_string())?;
                    return serialize_typed_value(inner_sig, &obj["value"], out, context, work);
                }
            }
            let (inferred_sig, inner) = infer_variant_type(value)?;
            push_busctl_arg(out, inferred_sig.to_string())?;
            serialize_typed_value(inferred_sig, inner, out, context, work)
        }
        sig if sig.starts_with("a{") && sig.ends_with('}') => {
            let map = value.as_object().ok_or_else(|| {
                invalid(format!("D-Bus dict type {sig:?} requires a JSON object"))
            })?;
            let key_byte = sig.as_bytes()[2];
            let val_sig = &sig[3..sig.len() - 1];
            push_busctl_arg(out, map.len().to_string())?;
            for (k, v) in map {
                let serialized_key = serialize_dict_key(key_byte, k)?;
                push_busctl_arg(out, serialized_key)?;
                serialize_typed_value(val_sig, v, out, context, work)?;
            }
            Ok(())
        }
        sig if sig.starts_with('a') => {
            let items = value.as_array().ok_or_else(|| {
                invalid(format!("D-Bus array type {sig:?} requires a JSON array"))
            })?;
            let elem_sig = &sig[1..];
            push_busctl_arg(out, items.len().to_string())?;
            for item in items {
                serialize_typed_value(elem_sig, item, out, context, work)?;
            }
            Ok(())
        }
        sig if sig.starts_with('(') && sig.ends_with(')') => {
            let inner = &sig[1..sig.len() - 1];
            let field_types = split_signature_types(inner)?;
            let items = value.as_array().ok_or_else(|| {
                invalid(format!("D-Bus struct type {sig:?} requires a JSON array"))
            })?;
            if items.len() != field_types.len() {
                return Err(invalid(format!(
                    "D-Bus struct type {sig:?} expects {} elements, got {}",
                    field_types.len(),
                    items.len()
                )));
            }
            for (field_sig, item) in field_types.into_iter().zip(items) {
                serialize_typed_value(field_sig, item, out, context, work)?;
            }
            Ok(())
        }
        other => Err(invalid(format!(
            "unsupported D-Bus type signature {other:?}"
        ))),
    }
}

/// Builds a strictly validated `busctl --json=short ... call -- ...` argv list.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_call_argv(
    bus: &str,
    destination: &str,
    path: &str,
    interface: &str,
    method: &str,
    signature: &str,
    call_args: &[Value],
    timeout_ms: u64,
    context: &ExecutionContext<'_>,
) -> Result<Vec<String>, AppletError> {
    let bus_flag = validate_bus(bus)?;
    validate_bus_name(destination)?;
    validate_object_path(path)?;
    validate_interface_name(interface)?;
    validate_member_name(method)?;
    let types = split_signature_types(signature)?;
    if timeout_ms == 0 || timeout_ms > MAX_CALL_TIMEOUT_MS {
        return Err(invalid(format!(
            "args.timeout_ms must be between 1 and {MAX_CALL_TIMEOUT_MS}"
        )));
    }
    if call_args.len() != types.len() {
        return Err(invalid(format!(
            "D-Bus signature {signature:?} expects {} argument(s), got {}",
            types.len(),
            call_args.len()
        )));
    }

    let mut argv = vec![
        "busctl".to_string(),
        bus_flag.to_string(),
        "--json=short".to_string(),
        format!("--timeout={timeout_ms}ms"),
        "call".to_string(),
        "--".to_string(),
        destination.to_string(),
        path.to_string(),
        interface.to_string(),
        method.to_string(),
    ];
    if !signature.is_empty() {
        argv.push(signature.to_string());
        let mut work = 0usize;
        for (type_sig, arg_val) in types.into_iter().zip(call_args) {
            serialize_typed_value(type_sig, arg_val, &mut argv, context, &mut work)?;
        }
    }
    Ok(argv)
}

fn build_wait_name_argv(bus_flag: &str, name: &str, timeout_ms: u64) -> Vec<String> {
    let rpc_timeout_ms = timeout_ms.max(1);
    vec![
        "busctl".to_string(),
        bus_flag.to_string(),
        "--json=short".to_string(),
        format!("--timeout={rpc_timeout_ms}ms"),
        "call".to_string(),
        "--".to_string(),
        DBUS_DAEMON_DEST.to_string(),
        DBUS_DAEMON_PATH.to_string(),
        DBUS_DAEMON_IFACE.to_string(),
        "GetNameOwner".to_string(),
        "s".to_string(),
        name.to_string(),
    ]
}

/// Parses a `busctl --json=short` reply into normalized `{ "type": sig, "data": [...] }`.
pub(crate) fn parse_busctl_json(raw: &str) -> Result<Value, AppletError> {
    super::shared::check_bytes(raw.len())?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(json!({
            "type": "",
            "data": [],
        }));
    }
    let parsed: Value = serde_json::from_str(trimmed).map_err(|err| {
        AppletError::failed("invalid_reply", format!("invalid busctl JSON: {err}"))
    })?;
    let Some(obj) = parsed.as_object() else {
        return Err(AppletError::failed(
            "invalid_reply",
            "busctl JSON reply must be an object",
        ));
    };
    let Some(sig) = obj.get("type").and_then(Value::as_str) else {
        return Err(AppletError::failed(
            "invalid_reply",
            "busctl JSON reply is missing string field \"type\"",
        ));
    };
    validate_signature(sig).map_err(|err| {
        AppletError::failed(
            "invalid_reply",
            format!(
                "busctl JSON reply has invalid signature {sig:?}: {}",
                err.message
            ),
        )
    })?;
    let Some(data) = obj.get("data").and_then(Value::as_array) else {
        return Err(AppletError::failed(
            "invalid_reply",
            "busctl JSON reply is missing array field \"data\"",
        ));
    };
    Ok(json!({
        "type": sig,
        "data": data,
    }))
}

/// Parses a `busctl --json=short` reply from `org.freedesktop.Notifications.Notify`.
pub(crate) fn parse_notify_reply(raw: &str) -> Result<u32, AppletError> {
    let parsed = parse_busctl_json(raw)?;
    let sig = parsed["type"].as_str().unwrap_or_default();
    if sig != "u" {
        return Err(AppletError::failed(
            "invalid_reply",
            format!("Notify reply expected signature \"u\", got {sig:?}"),
        ));
    }
    let data = parsed["data"]
        .as_array()
        .ok_or_else(|| AppletError::failed("invalid_reply", "Notify reply missing data array"))?;
    let [value] = data.as_slice() else {
        return Err(AppletError::failed(
            "invalid_reply",
            format!("Notify reply expected 1 uint32 element, got {}", data.len()),
        ));
    };
    value
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| {
            AppletError::failed("invalid_reply", "Notify reply ID must be a uint32 integer")
        })
}

fn read_bounded_stream<R: Read + Send + 'static>(
    mut stream: R,
) -> thread::JoinHandle<Result<Vec<u8>, String>> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        let limit = (super::shared::MAX_BYTES as u64).saturating_add(1);
        stream
            .by_ref()
            .take(limit)
            .read_to_end(&mut buf)
            .map_err(|err| err.to_string())?;
        Ok(buf)
    })
}

fn run_busctl(
    argv: &[String],
    timeout_ms: u64,
    context: &ExecutionContext<'_>,
) -> Result<String, AppletError> {
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            AppletError::absence("not_found", format!("busctl not found: {err}"))
        } else {
            AppletError::failed("io_error", format!("failed to spawn busctl: {err}"))
        }
    })?;

    let stdout_reader = child.stdout.take().map(read_bounded_stream);
    let stderr_reader = child.stderr.take().map(read_bounded_stream);
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);

    let status = loop {
        if let Err(err) = context.checkpoint() {
            let _ = child.kill();
            let _ = child.wait();
            return Err(err);
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(AppletError::timeout(format!(
                        "busctl call exceeded {timeout_ms}ms timeout"
                    )));
                }
                let remaining = deadline.saturating_duration_since(now);
                thread::sleep(remaining.min(Duration::from_millis(CHECKPOINT_SLICE_MS)));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(AppletError::failed(
                    "io_error",
                    format!("failed waiting on busctl: {err}"),
                ));
            }
        }
    };

    let stdout_bytes = match stdout_reader {
        Some(handle) => handle
            .join()
            .map_err(|_| AppletError::failed("io_error", "busctl stdout reader panicked"))?
            .map_err(|err| {
                AppletError::failed("io_error", format!("reading busctl stdout: {err}"))
            })?,
        None => Vec::new(),
    };
    let stderr_bytes = match stderr_reader {
        Some(handle) => handle
            .join()
            .map_err(|_| AppletError::failed("io_error", "busctl stderr reader panicked"))?
            .map_err(|err| {
                AppletError::failed("io_error", format!("reading busctl stderr: {err}"))
            })?,
        None => Vec::new(),
    };
    super::shared::check_bytes(stdout_bytes.len())?;

    if !status.success() {
        let stderr_text = String::from_utf8_lossy(&stderr_bytes).trim().to_string();
        let detail = if stderr_text.is_empty() {
            format!("busctl exited with status {status}")
        } else {
            stderr_text
        };
        return Err(AppletError::failed("dbus_error", detail));
    }

    String::from_utf8(stdout_bytes).map_err(|err| {
        AppletError::failed(
            "invalid_reply",
            format!("busctl stdout is not valid UTF-8: {err}"),
        )
    })
}

/// `dbus.call`: typed D-Bus method call backed by `busctl --json=short`.
pub(super) fn call(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;

    let bus = required_string(args, "bus")?;
    let destination = required_string(args, "destination")?;
    let path = required_string(args, "path")?;
    let interface = required_string(args, "interface")?;
    let method = required_string(args, "method")?;
    let signature = optional_string(args, "signature", "")?;
    let timeout_ms = optional_u64(args, "timeout_ms", DEFAULT_CALL_TIMEOUT_MS)?;
    let dry_run = optional_bool(args, "dry_run", false)?;

    let call_args: &[Value] = match args.get("args") {
        None => &[],
        Some(Value::Array(items)) => items.as_slice(),
        Some(_) => return Err(invalid("args.args must be a list of typed arguments")),
    };

    let raw = match args.get("raw") {
        None => None,
        Some(Value::String(s)) => Some(s.as_str()),
        Some(_) => return Err(invalid("args.raw must be a string")),
    };

    if dry_run && raw.is_some() {
        return Err(invalid("provide either dry_run or raw, not both"));
    }

    let argv = build_call_argv(
        bus,
        destination,
        path,
        interface,
        method,
        signature,
        call_args,
        timeout_ms,
        context,
    )?;

    if dry_run {
        return Ok(json!({
            "dry_run": true,
            "bus": bus,
            "destination": destination,
            "path": path,
            "interface": interface,
            "method": method,
            "signature": signature,
            "argv": argv,
            "type": Value::Null,
            "data": Value::Null,
        }));
    }

    let output_text = match raw {
        Some(fixture) => fixture.to_string(),
        None => run_busctl(&argv, timeout_ms, context)?,
    };
    let parsed = parse_busctl_json(&output_text)?;

    Ok(json!({
        "dry_run": false,
        "bus": bus,
        "destination": destination,
        "path": path,
        "interface": interface,
        "method": method,
        "signature": signature,
        "argv": argv,
        "type": parsed["type"],
        "data": parsed["data"],
    }))
}

fn sleep_with_checkpoints(
    duration: Duration,
    context: &ExecutionContext<'_>,
) -> Result<(), AppletError> {
    let end = Instant::now() + duration;
    loop {
        context.checkpoint()?;
        let now = Instant::now();
        if now >= end {
            return Ok(());
        }
        let slice = end
            .saturating_duration_since(now)
            .min(Duration::from_millis(CHECKPOINT_SLICE_MS));
        thread::sleep(slice);
    }
}

fn parse_fixture_owners(
    args: &Map<String, Value>,
) -> Result<Option<Vec<Option<String>>>, AppletError> {
    let Some(value) = args.get("fixture_owners") else {
        return Ok(None);
    };
    let items = value
        .as_array()
        .ok_or_else(|| invalid("args.fixture_owners must be a list of strings or nulls"))?;
    let mut out = Vec::with_capacity(items.len());
    for (idx, item) in items.iter().enumerate() {
        match item {
            Value::Null => out.push(None),
            Value::String(s) if s.is_empty() => out.push(None),
            Value::String(s) => {
                validate_bus_name(s).map_err(|err| {
                    invalid(format!("args.fixture_owners[{idx}]: {}", err.message))
                })?;
                out.push(Some(s.clone()));
            }
            _ => {
                return Err(invalid(format!(
                    "args.fixture_owners[{idx}] must be a string or null"
                )));
            }
        }
    }
    Ok(Some(out))
}

/// `dbus.wait_name`: waits for a D-Bus name to acquire an owner within a bounded
/// timeout and cooperative cancellation checks.
pub(super) fn wait_name(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;

    let bus = required_string(args, "bus")?;
    let bus_flag = validate_bus(bus)?;
    let name = required_string(args, "name")?;
    validate_bus_name(name)?;

    let timeout_ms = optional_u64(args, "timeout_ms", DEFAULT_WAIT_TIMEOUT_MS)?;
    if timeout_ms > MAX_WAIT_TIMEOUT_MS {
        return Err(invalid(format!(
            "args.timeout_ms must be between 0 and {MAX_WAIT_TIMEOUT_MS}"
        )));
    }
    let poll_interval_ms = optional_u64(args, "poll_interval_ms", DEFAULT_POLL_INTERVAL_MS)?;
    if !(MIN_POLL_INTERVAL_MS..=MAX_POLL_INTERVAL_MS).contains(&poll_interval_ms) {
        return Err(invalid(format!(
            "args.poll_interval_ms must be between {MIN_POLL_INTERVAL_MS} and {MAX_POLL_INTERVAL_MS}"
        )));
    }
    let dry_run = optional_bool(args, "dry_run", false)?;
    let fixture_owners = parse_fixture_owners(args)?;
    let argv = build_wait_name_argv(bus_flag, name, timeout_ms);

    if dry_run {
        return Ok(json!({
            "dry_run": true,
            "status": "dry_run",
            "acquired": false,
            "bus": bus,
            "name": name,
            "owner": Value::Null,
            "elapsed_ms": 0,
            "argv": argv,
        }));
    }

    let start = Instant::now();
    let deadline = start + Duration::from_millis(timeout_ms);
    let mut fixture_index = 0usize;

    loop {
        context.checkpoint()?;

        let owner = match &fixture_owners {
            Some(sequence) => {
                if fixture_index < sequence.len() {
                    let entry = sequence[fixture_index].clone();
                    fixture_index += 1;
                    entry
                } else {
                    let elapsed_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
                    return Ok(json!({
                        "dry_run": false,
                        "status": "timeout",
                        "acquired": false,
                        "bus": bus,
                        "name": name,
                        "owner": Value::Null,
                        "elapsed_ms": elapsed_ms,
                        "argv": argv,
                    }));
                }
            }
            None => {
                let remaining_ms = deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis();
                let rpc_timeout_ms = u64::try_from(remaining_ms)
                    .unwrap_or(MAX_WAIT_TIMEOUT_MS)
                    .clamp(1, poll_interval_ms);
                let probe_argv = build_wait_name_argv(bus_flag, name, rpc_timeout_ms);
                match run_busctl(&probe_argv, rpc_timeout_ms, context) {
                    Ok(raw) => {
                        let parsed = parse_busctl_json(&raw)?;
                        parsed["data"]
                            .as_array()
                            .and_then(|arr| arr.first())
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(String::from)
                    }
                    Err(err) if matches!(err.code, "cancelled" | "not_found") => {
                        return Err(err);
                    }
                    Err(err) if err.code == "timeout" && Instant::now() < deadline => None,
                    Err(err) if err.code == "timeout" => {
                        let elapsed_ms =
                            u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
                        return Ok(json!({
                            "dry_run": false,
                            "status": "timeout",
                            "acquired": false,
                            "bus": bus,
                            "name": name,
                            "owner": Value::Null,
                            "elapsed_ms": elapsed_ms,
                            "argv": argv,
                        }));
                    }
                    Err(_) => None,
                }
            }
        };

        if let Some(owner_name) = owner {
            let elapsed_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
            return Ok(json!({
                "dry_run": false,
                "status": "acquired",
                "acquired": true,
                "bus": bus,
                "name": name,
                "owner": owner_name,
                "elapsed_ms": elapsed_ms,
                "argv": argv,
            }));
        }

        let now = Instant::now();
        if now >= deadline {
            let elapsed_ms =
                u64::try_from(now.saturating_duration_since(start).as_millis()).unwrap_or(u64::MAX);
            return Ok(json!({
                "dry_run": false,
                "status": "timeout",
                "acquired": false,
                "bus": bus,
                "name": name,
                "owner": Value::Null,
                "elapsed_ms": elapsed_ms,
                "argv": argv,
            }));
        }
        let sleep_for = deadline
            .saturating_duration_since(now)
            .min(Duration::from_millis(poll_interval_ms));
        sleep_with_checkpoints(sleep_for, context)?;
    }
}

fn parse_urgency_str(value: &str) -> Result<u8, AppletError> {
    match value {
        "low" => Ok(0),
        "normal" => Ok(1),
        "critical" => Ok(2),
        _ => Err(invalid(format!(
            "urgency must be \"low\", \"normal\", or \"critical\", got {value:?}"
        ))),
    }
}

fn parse_replaces_id(args: &Map<String, Value>) -> Result<u32, AppletError> {
    let from_replaces = args.get("replaces_id");
    let from_replace = args.get("replace_id");
    let parse_one = |name: &str, value: &Value| -> Result<u32, AppletError> {
        value
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| invalid(format!("args.{name} must be an unsigned 32-bit integer")))
    };
    match (from_replaces, from_replace) {
        (Some(a), Some(b)) => {
            let va = parse_one("replaces_id", a)?;
            let vb = parse_one("replace_id", b)?;
            if va != vb {
                return Err(invalid(
                    "args.replaces_id and args.replace_id conflict; provide only one",
                ));
            }
            Ok(va)
        }
        (Some(a), None) => parse_one("replaces_id", a),
        (None, Some(b)) => parse_one("replace_id", b),
        (None, None) => Ok(0),
    }
}

fn parse_notify_timeout_ms(args: &Map<String, Value>) -> Result<i32, AppletError> {
    let from_timeout = args.get("timeout_ms");
    let from_expire = args.get("expire_ms");
    let parse_one = |name: &str, value: &Value| -> Result<i32, AppletError> {
        let n = value
            .as_i64()
            .ok_or_else(|| invalid(format!("args.{name} must be an integer >= -1")))?;
        if n < -1 || n > i64::from(i32::MAX) {
            return Err(invalid(format!(
                "args.{name} must be between -1 and {}",
                i32::MAX
            )));
        }
        Ok(n as i32)
    };
    match (from_timeout, from_expire) {
        (Some(a), Some(b)) => {
            let va = parse_one("timeout_ms", a)?;
            let vb = parse_one("expire_ms", b)?;
            if va != vb {
                return Err(invalid(
                    "args.timeout_ms and args.expire_ms conflict; provide only one",
                ));
            }
            Ok(va)
        }
        (Some(a), None) => parse_one("timeout_ms", a),
        (None, Some(b)) => parse_one("expire_ms", b),
        (None, None) => Ok(-1),
    }
}

fn normalize_hint_entry(
    key: &str,
    value: &Value,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    if key.is_empty() {
        return Err(invalid("notify hint key must not be empty"));
    }
    check_no_nul(key, "notify hint key")?;

    // Explicit typed variant wrapper {"type": sig, "value": val}
    if let Some(obj) = value.as_object() {
        if obj.len() == 2 && obj.contains_key("type") && obj.contains_key("value") {
            let sig = obj["type"]
                .as_str()
                .ok_or_else(|| invalid(format!("notify hint {key:?} 'type' must be a string")))?;
            let parts = split_signature_types(sig)?;
            if parts.len() != 1 {
                return Err(invalid(format!(
                    "notify hint {key:?} 'type' must be a single complete D-Bus type, got {sig:?}"
                )));
            }
            if key == "urgency" {
                if sig != "y" {
                    return Err(invalid(
                        "notify hint \"urgency\" must have D-Bus byte type \"y\"",
                    ));
                }
                let byte = obj["value"].as_u64().ok_or_else(|| {
                    invalid("notify hint \"urgency\" must be an integer in 0..=2")
                })?;
                if byte > 2 {
                    return Err(invalid(
                        "notify hint \"urgency\" byte must be 0 (low), 1 (normal), or 2 (critical)",
                    ));
                }
            }
            // Validate value against the declared signature right away.
            let mut probe = Vec::new();
            let mut work = 0usize;
            serialize_typed_value(sig, &obj["value"], &mut probe, context, &mut work)?;
            return Ok(json!({
                "type": sig,
                "value": obj["value"],
            }));
        }
        return Err(invalid(format!(
            "notify hint {key:?} object must use {{\"type\": sig, \"value\": val}}"
        )));
    }

    if key == "urgency" {
        let byte = match value {
            Value::String(s) => parse_urgency_str(s)?,
            Value::Number(_) => {
                let n = value.as_u64().ok_or_else(|| {
                    invalid("notify hint \"urgency\" must be 0..=2 or low/normal/critical")
                })?;
                if n > 2 {
                    return Err(invalid(
                        "notify hint \"urgency\" byte must be 0 (low), 1 (normal), or 2 (critical)",
                    ));
                }
                n as u8
            }
            _ => {
                return Err(invalid(
                    "notify hint \"urgency\" must be byte 0..=2 or low/normal/critical",
                ));
            }
        };
        return Ok(json!({
            "type": "y",
            "value": byte,
        }));
    }

    if let Some(items) = value.as_array() {
        let mut strings = Vec::with_capacity(items.len());
        for item in items {
            let s = item.as_str().ok_or_else(|| {
                invalid(format!(
                    "notify hint {key:?} array must contain only strings (or wrap with {{\"type\", \"value\"}})"
                ))
            })?;
            check_no_nul(s, "notify hint array element")?;
            strings.push(Value::String(s.to_string()));
        }
        return Ok(json!({
            "type": "as",
            "value": strings,
        }));
    }

    let (sig, inner) = infer_variant_type(value)?;
    if sig == "s" {
        if let Some(s) = inner.as_str() {
            check_no_nul(s, "notify hint string value")?;
        }
    }
    Ok(json!({
        "type": sig,
        "value": inner,
    }))
}

fn parse_notify_actions(args: &Map<String, Value>) -> Result<Vec<String>, AppletError> {
    let has_typed = args.contains_key("actions");
    let has_legacy = args.contains_key("action_1")
        || args.contains_key("action_2")
        || args.contains_key("action_3");
    if has_typed && has_legacy {
        return Err(invalid(
            "provide either args.actions or legacy action_1..action_3, not both",
        ));
    }

    let mut seen_keys = BTreeSet::new();
    let mut flat = Vec::new();

    if has_typed {
        let items = args["actions"].as_array().ok_or_else(|| {
            invalid("args.actions must be a list of {\"key\", \"label\"} objects")
        })?;
        if items.len() > MAX_NOTIFY_ACTIONS {
            return Err(invalid(format!(
                "args.actions exceeds maximum of {MAX_NOTIFY_ACTIONS} entries"
            )));
        }
        for (idx, item) in items.iter().enumerate() {
            let obj = item.as_object().ok_or_else(|| {
                invalid(format!(
                    "args.actions[{idx}] must be an object with key and label"
                ))
            })?;
            let key = obj
                .get("key")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid(format!("args.actions[{idx}].key must be a string")))?;
            let label = obj
                .get("label")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid(format!("args.actions[{idx}].label must be a string")))?;
            if key.is_empty() {
                return Err(invalid(format!(
                    "args.actions[{idx}].key must not be empty"
                )));
            }
            check_no_nul(key, "notify action key")?;
            check_no_nul(label, "notify action label")?;
            if !seen_keys.insert(key.to_string()) {
                return Err(invalid(format!("duplicate notify action key {key:?}")));
            }
            flat.push(key.to_string());
            flat.push(label.to_string());
        }
    } else {
        for field in ["action_1", "action_2", "action_3"] {
            let Some(val) = args.get(field) else {
                continue;
            };
            let raw = val
                .as_str()
                .ok_or_else(|| invalid(format!("args.{field} must be a string")))?;
            check_no_nul(raw, field)?;
            let (key, label) = raw
                .split_once('=')
                .ok_or_else(|| invalid(format!("args.{field} must use \"key=label\" format")))?;
            if key.is_empty() {
                return Err(invalid(format!(
                    "args.{field} action key must not be empty"
                )));
            }
            if !seen_keys.insert(key.to_string()) {
                return Err(invalid(format!("duplicate notify action key {key:?}")));
            }
            flat.push(key.to_string());
            flat.push(label.to_string());
        }
    }
    Ok(flat)
}

fn parse_click_command(args: &Map<String, Value>) -> Result<Vec<String>, AppletError> {
    let Some(val) = args.get("click_command") else {
        return Ok(Vec::new());
    };
    let items = val
        .as_array()
        .ok_or_else(|| invalid("args.click_command must be a list of strings"))?;
    if items.is_empty() {
        return Err(invalid(
            "args.click_command must not be empty when provided",
        ));
    }
    let mut argv = Vec::with_capacity(items.len());
    for (idx, item) in items.iter().enumerate() {
        let s = item
            .as_str()
            .ok_or_else(|| invalid(format!("args.click_command[{idx}] must be a string")))?;
        check_no_nul(s, "args.click_command")?;
        if idx == 0 && s.is_empty() {
            return Err(invalid("args.click_command[0] must not be empty"));
        }
        argv.push(s.to_string());
    }
    Ok(argv)
}

/// Builds a typed `org.freedesktop.Notifications.Notify` payload and `busctl`
/// invocation. Strings beginning with `--hint=x`, `-rf`, or `--` are carried
/// strictly as `s` arguments after `--` and can never be interpreted as flags.
pub(super) fn notify_payload(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;

    let app_name = optional_string(args, "app_name", "")?;
    check_no_nul(app_name, "args.app_name")?;
    let icon = optional_string(args, "icon", "")?;
    check_no_nul(icon, "args.icon")?;
    let summary = required_string(args, "summary")?;
    check_no_nul(summary, "args.summary")?;
    let body = optional_string(args, "body", "")?;
    check_no_nul(body, "args.body")?;

    let replaces_id = parse_replaces_id(args)?;
    let timeout_ms = parse_notify_timeout_ms(args)?;
    let wait_for_action = optional_bool(args, "wait_for_action", false)?;
    let actions = parse_notify_actions(args)?;
    let click_command = parse_click_command(args)?;

    let mut hints = Map::new();
    if let Some(raw_hints) = args.get("hints") {
        let obj = raw_hints
            .as_object()
            .ok_or_else(|| invalid("args.hints must be a JSON object"))?;
        if obj.len() > MAX_NOTIFY_HINTS {
            return Err(invalid(format!(
                "args.hints exceeds maximum of {MAX_NOTIFY_HINTS} entries"
            )));
        }
        for (k, v) in obj {
            let normalized = normalize_hint_entry(k, v, context)?;
            hints.insert(k.clone(), normalized);
        }
    }

    if let Some(urgency_val) = args.get("urgency") {
        let urgency_str = urgency_val
            .as_str()
            .ok_or_else(|| invalid("args.urgency must be \"low\", \"normal\", or \"critical\""))?;
        let byte = parse_urgency_str(urgency_str)?;
        let typed_urgency = json!({ "type": "y", "value": byte });
        if let Some(existing) = hints.get("urgency") {
            if existing != &typed_urgency {
                return Err(invalid(
                    "args.urgency conflicts with args.hints.urgency; provide matching values or only one",
                ));
            }
        } else {
            hints.insert("urgency".to_string(), typed_urgency);
        }
    }

    if !click_command.is_empty() {
        let encoded = serde_json::to_string(&click_command)
            .map_err(|err| invalid(format!("failed to encode click_command: {err}")))?;
        hints.insert(
            NOTIFY_EXEC_ARGV_HINT.to_string(),
            json!({ "type": "s", "value": encoded }),
        );
    }

    let typed_args = vec![
        Value::String(app_name.to_string()),
        json!(replaces_id),
        Value::String(icon.to_string()),
        Value::String(summary.to_string()),
        Value::String(body.to_string()),
        Value::Array(actions.iter().cloned().map(Value::String).collect()),
        Value::Object(hints.clone()),
        json!(timeout_ms),
    ];

    let argv = build_call_argv(
        "session",
        NOTIFY_DEST,
        NOTIFY_PATH,
        NOTIFY_IFACE,
        "Notify",
        NOTIFY_SIGNATURE,
        &typed_args,
        DEFAULT_CALL_TIMEOUT_MS,
        context,
    )?;

    let notification_id = match args.get("raw") {
        None => None,
        Some(Value::String(raw)) => Some(parse_notify_reply(raw)?),
        Some(_) => return Err(invalid("args.raw must be a string")),
    };

    Ok(json!({
        "bus": "session",
        "destination": NOTIFY_DEST,
        "path": NOTIFY_PATH,
        "interface": NOTIFY_IFACE,
        "method": "Notify",
        "signature": NOTIFY_SIGNATURE,
        "app_name": app_name,
        "replaces_id": replaces_id,
        "icon": icon,
        "summary": summary,
        "body": body,
        "actions": actions,
        "hints": hints,
        "timeout_ms": timeout_ms,
        "wait_for_action": wait_for_action,
        "click_command": click_command,
        "id": notification_id,
        "argv": argv,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_dbus_identifiers_strictly() {
        assert!(validate_bus_name("org.freedesktop.Notifications").is_ok());
        assert!(validate_bus_name("org.example.my-app_1").is_ok());
        assert!(validate_bus_name(":1.42").is_ok());
        assert!(validate_bus_name("--system").is_err());
        assert!(validate_bus_name("org.1bad.Name").is_err());
        assert!(validate_bus_name("single").is_err());
        assert!(validate_bus_name("org..double").is_err());

        assert!(validate_object_path("/").is_ok());
        assert!(validate_object_path("/org/freedesktop/Notifications").is_ok());
        assert!(validate_object_path("/org/freedesktop/Notifications/").is_err());
        assert!(validate_object_path("relative/path").is_err());
        assert!(validate_object_path("/a//b").is_err());
        assert!(validate_object_path("/bad-hyphen").is_err());

        assert!(validate_interface_name("org.freedesktop.Notifications").is_ok());
        assert!(validate_interface_name("org.example.my-iface").is_err());
        assert!(validate_interface_name("NoDots").is_err());
        assert!(validate_interface_name("org.2bad.Iface").is_err());

        assert!(validate_member_name("Notify").is_ok());
        assert!(validate_member_name("Get_Name2").is_ok());
        assert!(validate_member_name("1Bad").is_err());
        assert!(validate_member_name("has.dot").is_err());
        assert!(validate_member_name("--flag").is_err());
    }

    #[test]
    fn validates_and_splits_dbus_signatures() {
        assert_eq!(split_signature_types("").unwrap(), Vec::<&str>::new());
        assert_eq!(
            split_signature_types("susssasa{sv}i").unwrap(),
            vec!["s", "u", "s", "s", "s", "as", "a{sv}", "i"]
        );
        assert_eq!(
            split_signature_types("(is)a{su}").unwrap(),
            vec!["(is)", "a{su}"]
        );
        assert!(validate_signature("()").is_err());
        assert!(validate_signature("a{vs}").is_err());
        assert!(validate_signature("a").is_err());
        assert!(validate_signature("(is").is_err());
        assert!(validate_signature("z").is_err());
    }

    #[test]
    fn parses_busctl_json_and_notify_reply() {
        let parsed = parse_busctl_json(r#"{"type":"u","data":[42]}"#).unwrap();
        assert_eq!(parsed, json!({"type": "u", "data": [42]}));
        assert_eq!(
            parse_notify_reply(r#"{"type":"u","data":[42]}"#).unwrap(),
            42
        );
        assert!(parse_notify_reply(r#"{"type":"s","data":["oops"]}"#).is_err());
        assert!(parse_busctl_json("not json").is_err());
        assert!(parse_busctl_json(r#"{"type":"z","data":[]}"#).is_err());
    }
}
