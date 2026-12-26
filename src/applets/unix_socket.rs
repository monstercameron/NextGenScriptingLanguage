//! `unix.request`: in-process Unix-domain socket request/reply applet (#312).
//!
//! Replaces `socat` + `timeout` pipelines on hot IPC paths such as
//! `omarchy-shell` and Chromium singleton handoff while keeping the strict
//! retry rule from [`crate::socket_request`]: only `not_connected` sets
//! `may_retry_safely` to `true`.

use super::filesystem::resolve_path;
use super::{
    checkpoint_work, invalid, optional_bool, optional_string, optional_u64, required_string,
    AppletError, ExecutionContext,
};
use crate::socket_request::{self, Framing, Outcome, TransportError};
use serde_json::{json, Map, Value};
use std::path::Path;

const DEFAULT_TIMEOUT_MS: u64 = 5_000;
const MAX_TIMEOUT_MS: u64 = 300_000;

pub(super) fn request(
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;

    let path_text = required_string(args, "path")?;
    if path_text.is_empty() || path_text.contains('\0') {
        return Err(invalid("args.path must be nonempty and contain no NUL"));
    }
    let path = resolve_path(path_text, cwd);

    let payload = decode_request_bytes(args, context)?;
    let (framing, shutdown_write) = parse_framing(args)?;
    let timeout_ms = optional_u64(args, "timeout_ms", DEFAULT_TIMEOUT_MS)?;
    if timeout_ms == 0 || timeout_ms > MAX_TIMEOUT_MS {
        return Err(invalid(format!(
            "args.timeout_ms must be between 1 and {MAX_TIMEOUT_MS}"
        )));
    }
    let check_owner = optional_bool(args, "check_owner", false)?;

    context.checkpoint()?;
    let outcome = socket_request::unix_request(
        &path,
        &payload,
        &framing,
        timeout_ms,
        check_owner,
        shutdown_write,
    )
    .map_err(transport_error)?;
    context.checkpoint()?;

    Ok(format_outcome(outcome))
}

fn decode_request_bytes(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Vec<u8>, AppletError> {
    let has_text = args.contains_key("request");
    let has_hex = args.contains_key("request_hex");
    let has_bytes = args.contains_key("request_bytes");
    let count = usize::from(has_text) + usize::from(has_hex) + usize::from(has_bytes);
    if count == 0 {
        return Err(invalid(
            "provide one of args.request, args.request_hex, or args.request_bytes",
        ));
    }
    if count > 1 {
        return Err(invalid(
            "provide only one of args.request, args.request_hex, or args.request_bytes",
        ));
    }

    let bytes = if has_text {
        let text = args
            .get("request")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("args.request must be a string"))?;
        text.as_bytes().to_vec()
    } else if has_hex {
        let hex = args
            .get("request_hex")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("args.request_hex must be a string"))?;
        decode_hex(hex, context)?
    } else {
        let items = args
            .get("request_bytes")
            .and_then(Value::as_array)
            .ok_or_else(|| invalid("args.request_bytes must be a list of byte integers"))?;
        if items.len() > super::shared::MAX_BYTES {
            return Err(invalid(format!(
                "args.request_bytes exceeds the bounded {}-byte limit",
                super::shared::MAX_BYTES
            )));
        }
        let mut out = Vec::with_capacity(items.len());
        for (index, item) in items.iter().enumerate() {
            let value = item
                .as_u64()
                .ok_or_else(|| invalid("args.request_bytes entries must be integers in 0..=255"))?;
            let byte = u8::try_from(value)
                .map_err(|_| invalid("args.request_bytes entries must be integers in 0..=255"))?;
            out.push(byte);
            checkpoint_work(context, index)?;
        }
        out
    };

    if bytes.len() > super::shared::MAX_BYTES {
        return Err(invalid(format!(
            "request exceeds the bounded {}-byte limit",
            super::shared::MAX_BYTES
        )));
    }
    Ok(bytes)
}

fn parse_framing(args: &Map<String, Value>) -> Result<(Framing, bool), AppletError> {
    let framing_name = optional_string(args, "framing", "until_close")?;
    let max_reply_u64 = optional_u64(
        args,
        "max_reply_bytes",
        socket_request::DEFAULT_MAX_REPLY_BYTES as u64,
    )?;
    let max_reply_bytes = usize::try_from(max_reply_u64)
        .ok()
        .filter(|&n| n <= socket_request::DEFAULT_MAX_REPLY_BYTES)
        .ok_or_else(|| {
            invalid(format!(
                "args.max_reply_bytes must be between 0 and {}",
                socket_request::DEFAULT_MAX_REPLY_BYTES
            ))
        })?;

    if framing_name != "delimiter" && args.contains_key("delimiter") {
        return Err(invalid(
            "args.delimiter is only valid when args.framing is \"delimiter\"",
        ));
    }
    if framing_name != "fixed_len" && args.contains_key("fixed_len") {
        return Err(invalid(
            "args.fixed_len is only valid when args.framing is \"fixed_len\"",
        ));
    }

    match framing_name {
        "none" => Ok((Framing::none(), false)),
        "until_close" => Ok((Framing::until_close(max_reply_bytes), true)),
        "line" => Framing::delimiter(b"\n", max_reply_bytes)
            .map(|framing| (framing, false))
            .map_err(|err| invalid(err.to_string())),
        "delimiter" => {
            let delimiter = required_string(args, "delimiter")?;
            Framing::delimiter(delimiter.as_bytes(), max_reply_bytes)
                .map(|framing| (framing, false))
                .map_err(|err| invalid(err.to_string()))
        }
        "fixed_len" => {
            let len_u64 = args
                .get("fixed_len")
                .and_then(Value::as_u64)
                .ok_or_else(|| invalid("args.fixed_len must be a nonnegative integer"))?;
            let len = usize::try_from(len_u64)
                .map_err(|_| invalid("args.fixed_len exceeds platform usize limit"))?;
            Framing::fixed_len(len, max_reply_bytes)
                .map(|framing| (framing, false))
                .map_err(|err| invalid(err.to_string()))
        }
        "length_prefix" => Ok((Framing::length_prefix(max_reply_bytes), false)),
        other => Err(invalid(format!(
            "args.framing must be one of none, until_close, line, delimiter, fixed_len, length_prefix (got {other:?})"
        ))),
    }
}

fn format_outcome(outcome: Outcome) -> Value {
    let outcome_name = outcome.name();
    let may_retry_safely = outcome.may_retry_safely();
    let truncated = matches!(
        outcome,
        Outcome::ReplyTruncated { .. } | Outcome::ReplyTooLarge { .. }
    );
    let reply_bytes = match outcome {
        Outcome::ReplyComplete { reply } => Some(reply),
        Outcome::ReplyTruncated { partial } => Some(partial),
        Outcome::TrailingBytes { reply, .. } => Some(reply),
        Outcome::NotConnected
        | Outcome::SentNoReply
        | Outcome::TimeoutAfterSend
        | Outcome::ReplyTooLarge { .. } => None,
    };
    let (reply, reply_hex) = match reply_bytes {
        Some(bytes) => {
            let hex = encode_hex(&bytes);
            let text = String::from_utf8(bytes)
                .ok()
                .map(Value::String)
                .unwrap_or(Value::Null);
            (text, Value::String(hex))
        }
        None => (Value::Null, Value::Null),
    };

    json!({
        "outcome": outcome_name,
        "reply": reply,
        "reply_hex": reply_hex,
        "may_retry_safely": may_retry_safely,
        "truncated": truncated,
    })
}

fn transport_error(err: TransportError) -> AppletError {
    match err {
        TransportError::UnsupportedPlatform => {
            super::failed("unsupported_platform", err.to_string())
        }
        TransportError::InvalidPath(_) => invalid(err.to_string()),
        TransportError::UntrustedPath(_) => super::failed("untrusted_socket", err.to_string()),
        TransportError::SocketSetup(_) => super::failed("socket_error", err.to_string()),
    }
}

fn encode_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

fn decode_hex(text: &str, context: &ExecutionContext<'_>) -> Result<Vec<u8>, AppletError> {
    if !text.len().is_multiple_of(2) {
        return Err(invalid(
            "args.request_hex must have an even number of digits",
        ));
    }
    if text.len() / 2 > super::shared::MAX_BYTES {
        return Err(invalid(format!(
            "args.request_hex exceeds the bounded {}-byte limit",
            super::shared::MAX_BYTES
        )));
    }
    let mut out = Vec::with_capacity(text.len() / 2);
    for (index, pair) in text.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        let hi = (pair[0] as char).to_digit(16);
        let lo = (pair[1] as char).to_digit(16);
        match (hi, lo) {
            (Some(a), Some(b)) => out.push(((a << 4) | b) as u8),
            _ => return Err(invalid("args.request_hex contains a non-hex digit")),
        }
        checkpoint_work(context, index)?;
    }
    Ok(out)
}
