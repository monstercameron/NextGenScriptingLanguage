//! `redact.text`, `redact.json`, and `redact.restore`: applet wrappers over the
//! pure engine in `crate::redact`.
//!
//! The engine reads no files, opens no sockets and keeps no state, so these
//! applets declare no effects. In `redact.text`, `include_map` defaults to
//! `false` so matched values never leave the engine unless explicitly opted in.
//! In `redact.json`, `include_map` defaults to `true` so callers can pass the
//! map directly to `redact.restore` (and can opt out with `include_map: false`).

use super::{invalid, AppletError};
use crate::redact::{Counts, Mode, RedactOptions};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

pub(super) fn text(args: &Map<String, Value>) -> Result<Value, AppletError> {
    let input = super::required_string(args, "text")?;
    let literals = optional_string_list(args, "literals")?;
    let mode = optional_mode(args)?;
    let hash_key = optional_str(args, "hash_key")?;
    let require_clean = super::optional_bool(args, "require_clean", false)?;
    let include_map = super::optional_bool(args, "include_map", false)?;
    let options = RedactOptions {
        literals: &literals,
        mode,
        hash_key,
    };
    let redaction = crate::redact::redact_text_with_options(input, &options, include_map)
        .map_err(map_redact_error)?;
    // The second pass runs over the redacted text, so a value that survives
    // masking (for example inside a placeholder) fails the step. The message
    // never repeats the input or the matched value.
    if require_clean && !crate::redact::require_clean(&redaction.text, &literals) {
        return Err(super::failed(
            "not_clean",
            "redacted text still contains a detectable value; the step refuses to pass it on",
        ));
    }
    Ok(json!({
        "text": redaction.text,
        "counts": counts_json(redaction.counts),
        "dropped_lines": redaction.dropped_lines,
        "map": redaction.map,
    }))
}

pub(super) fn json(args: &Map<String, Value>) -> Result<Value, AppletError> {
    let document = args
        .get("document")
        .ok_or_else(|| invalid("args.document is required"))?;
    let pointers = optional_string_list(args, "pointers")?;
    let keys = optional_string_list(args, "keys")?;
    let literals = optional_string_list(args, "literals")?;
    let mode = optional_mode(args)?;
    let hash_key = optional_str(args, "hash_key")?;
    let require_clean = super::optional_bool(args, "require_clean", false)?;
    let include_map = super::optional_bool(args, "include_map", true)?;
    let options = RedactOptions {
        literals: &literals,
        mode,
        hash_key,
    };
    let redaction = crate::redact::redact_json(document, &options, &pointers, &keys, include_map)
        .map_err(map_redact_error)?;
    if require_clean && !crate::redact::require_clean_json(&redaction.document, &literals) {
        return Err(super::failed(
            "not_clean",
            "redacted JSON still contains a detectable value; the step refuses to pass it on",
        ));
    }
    Ok(json!({
        "document": redaction.document,
        "counts": counts_json(redaction.counts),
        "dropped_lines": redaction.dropped_lines,
        "map": redaction.map,
    }))
}

pub(super) fn restore(args: &Map<String, Value>) -> Result<Value, AppletError> {
    let raw_map = args
        .get("map")
        .and_then(Value::as_object)
        .ok_or_else(|| invalid("args.map must be a record mapping strings to strings"))?;
    let mut map = BTreeMap::new();
    for (key, value) in raw_map {
        let original = value
            .as_str()
            .ok_or_else(|| invalid("args.map must be a record mapping strings to strings"))?;
        map.insert(key.clone(), original.to_owned());
    }
    match (args.get("text"), args.get("document")) {
        (Some(Value::String(text)), None) => {
            let restored = crate::redact::redact_restore(text, &map).map_err(map_redact_error)?;
            Ok(json!({
                "text": restored.text,
                "document": Value::Null,
                "replacements": restored.replacements,
            }))
        }
        (Some(_), None) => Err(invalid("args.text must be a string")),
        (None, Some(document)) => {
            let (restored, replacements) =
                crate::redact::redact_restore_json(document, &map).map_err(map_redact_error)?;
            Ok(json!({
                "text": Value::Null,
                "document": restored,
                "replacements": replacements,
            }))
        }
        (Some(_), Some(_)) | (None, None) => {
            Err(invalid("provide exactly one of args.text or args.document"))
        }
    }
}

fn optional_string_list<'a>(
    args: &'a Map<String, Value>,
    name: &str,
) -> Result<Vec<&'a str>, AppletError> {
    match args.get(name) {
        None => Ok(Vec::new()),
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

fn optional_str<'a>(
    args: &'a Map<String, Value>,
    name: &str,
) -> Result<Option<&'a str>, AppletError> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.as_str())),
        Some(_) => Err(invalid(format!("args.{name} must be a string"))),
    }
}

fn optional_mode(args: &Map<String, Value>) -> Result<Mode, AppletError> {
    match args.get("mode") {
        None => Ok(Mode::Mask),
        Some(Value::String(raw)) => Mode::parse(raw).map_err(map_redact_error),
        Some(_) => Err(invalid("args.mode must be a string")),
    }
}

fn map_redact_error(error: crate::redact::RedactError) -> AppletError {
    match error {
        crate::redact::RedactError::TooManyLiterals
        | crate::redact::RedactError::LiteralTooLong
        | crate::redact::RedactError::SpanOutOfRange => invalid(format!("args.literals: {error}")),
        crate::redact::RedactError::InvalidMode => invalid(format!("args.mode: {error}")),
        crate::redact::RedactError::MissingHashKey => invalid(format!("args.hash_key: {error}")),
        crate::redact::RedactError::InvalidPointer
        | crate::redact::RedactError::TooManyPointers => invalid(format!("args.pointers: {error}")),
        crate::redact::RedactError::JsonDepthExceeded => invalid(format!("args.document: {error}")),
        crate::redact::RedactError::TooManyMapEntries => invalid(format!("args.map: {error}")),
    }
}

fn counts_json(counts: Counts) -> Value {
    json!({
        "literal": counts.literal,
        "token": counts.token,
        "email": counts.email,
        "ipv4": counts.ipv4,
        "url_credential": counts.url_credential,
        "pem_key": counts.pem_key,
        "pem_unterminated": counts.pem_unterminated,
        "ipv6": counts.ipv6,
        "mac": counts.mac,
    })
}
