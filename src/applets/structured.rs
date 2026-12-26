//! Bounded, declarative transforms for JSON values.
//!
//! The predicates and paths accepted here are data, never executable source.
//! JSON Pointer uses RFC 6901 escaping and indexes arrays by decimal position.
//!
//! # Item-limit and byte-bound contract
//!
//! Array and object operations share [`super::list::ITEM_LIMIT`] (10,000,000
//! items) as a DoS backstop against huge counts of tiny elements, replacing the
//! earlier 100,000-item ceiling. Practical output size is governed by the byte
//! budget (`MAX_JSON_BYTES`, 16 MiB) and nesting limit (`MAX_DEPTH`, 128), plus
//! cooperative cancellation checkpoints.
//!
//! When reading raw JSON bytes from stdin or `args.text` (without a bound
//! `args.document`):
//! - `json.get` (single `pointer` and multi-pointer `pointers`) uses
//!   [`get_while_parsing`] / `crate::structured::walk_pointer` (backed by the
//!   simdjson stage-1 SIMD/SWAR structural index above the threshold with full
//!   `serde_json` fallback parity) and `crate::structured::walk_pointers` to
//!   extract the target value in a single streaming pass without constructing
//!   unreferenced sibling branches.
//! - `json.has` uses `crate::structured::walk_pointer_exists` (stage-1 indexed
//!   above the threshold) to check pointer existence without materializing the
//!   target value or sibling branches.
//! - `json.type` helper ([`value_type`]) uses `crate::structured::walk_pointer_type`
//!   (stage-1 indexed above the threshold) to extract the JSON type tag without
//!   materializing arrays, objects, or strings.
//! - `json.map` uses `crate::structured::walk_map_array` to project only the
//!   selected field of each array element without materializing discarded sibling
//!   fields or the surrounding document.
//! - `json.filter` uses `crate::structured::walk_filter_array` to evaluate
//!   predicates one element at a time and drop non-matching items immediately.

#[cfg(test)]
use super::shared::escaped_length;
use super::shared::{check_size_and_depth, escaped_length_checked, number_length};
use super::{
    absence, checkpoint_work, invalid, optional_bool, required_string, AppletError,
    ExecutionContext,
};
use crate::ast::Value as TypedValue;
use serde_json::{Map, Value};
use std::borrow::Cow;

const MAX_JSON_BYTES: usize = super::shared::MAX_BYTES;
const MAX_FILTER_CLAUSES: usize = 32;
const MAX_DEPTH: usize = super::shared::MAX_DEPTH;
const MAX_JSON_ITEMS: usize = super::list::ITEM_LIMIT;

pub(super) fn parse(
    args: &Map<String, Value>,
    input: &[u8],
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let text = match args.get("text") {
        Some(Value::String(text)) => text.as_bytes(),
        Some(_) => return Err(invalid("args.text must be a string")),
        None => input,
    };
    if text.len() > MAX_JSON_BYTES {
        return Err(invalid(format!(
            "JSON text exceeds the {MAX_JSON_BYTES}-byte limit"
        )));
    }
    let value = crate::structured::parse_json_value(text)
        .map_err(|error| invalid(format!("text is not valid JSON: {error:#}")))?;
    check_size_and_depth(&value, context)?;
    Ok(value)
}

pub(super) fn stringify(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let value = args
        .get("value")
        .ok_or_else(|| invalid("args.value is required"))?;
    let encoded_len = check_size_and_depth(value, context)?;
    let mut output = Vec::with_capacity(encoded_len);
    serde_json::to_writer(&mut output, value)
        .map_err(|error| invalid(format!("JSON value cannot be serialized: {error}")))?;
    let text = String::from_utf8(output)
        .map_err(|error| invalid(format!("JSON value cannot be serialized: {error}")))?;
    Ok(Value::String(text))
}

pub(super) fn get(
    args: &Map<String, Value>,
    input: &[u8],
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    if !args.contains_key("document") {
        let (bytes, source_name, limit_label) = raw_json_source(args, input)?;
        context.checkpoint()?;
        if bytes.len() > MAX_JSON_BYTES {
            return Err(invalid(format!(
                "{limit_label} exceeds the {MAX_JSON_BYTES}-byte limit"
            )));
        }
        if args.contains_key("pointers") {
            let pointers = get_pointers(args);
            let walk = match &pointers {
                Ok(pointers) => crate::structured::walk_pointers(bytes, pointers),
                Err(_) => crate::structured::walk_pointer_skip(bytes),
            }
            .map_err(|error| invalid(format!("{source_name} is not valid JSON: {error:#}")))?;
            return finish_while_parsing_multi(walk, pointers, args.get("default"), context);
        }
        let pointer = optional_pointer(args, "pointer");
        let (walk, segments) = match pointer {
            Ok(pointer) => {
                let segments = parse_pointer(pointer);
                let walk = match &segments {
                    Ok(segments) => crate::structured::walk_pointer(bytes, segments),
                    Err(_) => crate::structured::walk_pointer_skip(bytes),
                }
                .map_err(|error| invalid(format!("{source_name} is not valid JSON: {error:#}")))?;
                (walk, segments)
            }
            Err(error) => {
                let walk = crate::structured::walk_pointer_skip(bytes).map_err(|parse_error| {
                    invalid(format!("{source_name} is not valid JSON: {parse_error:#}"))
                })?;
                (walk, Err(error))
            }
        };
        return finish_while_parsing(walk, segments, args.get("default"), context);
    }
    let selected = match document_ref(args, input, context)? {
        Cow::Owned(mut owned) => get_from_pointers_owned(&mut owned, args)?,
        Cow::Borrowed(borrowed) => get_from_pointers(borrowed, args)?,
    };
    match selected {
        Some(Value::Null) => Ok(checked_default(args, context)?.unwrap_or(Value::Null)),
        Some(value) => Ok(value),
        None => checked_default(args, context)?
            .ok_or_else(|| absence("not_found", "no JSON Pointer identifies a value")),
    }
}

/// Resolves raw JSON bytes from `args.text` (when supplied) or stdin `input`.
fn raw_json_source<'a>(
    args: &'a Map<String, Value>,
    input: &'a [u8],
) -> Result<(&'a [u8], &'static str, &'static str), AppletError> {
    match args.get("text") {
        Some(Value::String(text)) => Ok((text.as_bytes(), "text", "JSON text")),
        Some(_) => Err(invalid("args.text must be a string")),
        None => Ok((input, "stdin", "JSON input")),
    }
}

/// A returned `args.default` becomes applet output, so it must satisfy the same
/// size and depth limits as a value selected from a checked document.
fn checked_default(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Option<Value>, AppletError> {
    checked_default_value(args.get("default"), context)
}

fn checked_default_value(
    default: Option<&Value>,
    context: &ExecutionContext<'_>,
) -> Result<Option<Value>, AppletError> {
    let Some(value) = default else {
        return Ok(None);
    };
    check_size_and_depth(value, context)?;
    Ok(Some(value.clone()))
}

/// `json.get` of one `pointer` over JSON `bytes` without building the whole typed tree.
/// The result equals `parse` followed by `get_typed` with `{pointer, default}`, including
/// error text and the order in which errors are reported: parse errors first, then the
/// document's size and depth, then the pointer, then the lookup and the default.
#[cfg(test)]
pub(crate) fn get_while_parsing(
    bytes: &[u8],
    pointer: &str,
    default: Option<&Value>,
    context: &ExecutionContext<'_>,
) -> anyhow::Result<Result<Value, AppletError>> {
    // A malformed pointer is reported only after the document has been checked, so the
    // walk validates and measures the document in skip mode without building a tree.
    let segments = parse_pointer(pointer);
    let walk = match &segments {
        Ok(segments) => crate::structured::walk_pointer(bytes, segments)?,
        Err(_) => crate::structured::walk_pointer_skip(bytes)?,
    };
    Ok(finish_while_parsing(walk, segments, default, context))
}

fn finish_while_parsing(
    walk: crate::structured::PointerWalk,
    segments: Result<Vec<String>, AppletError>,
    default: Option<&Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    check_walk_limits(walk.max_depth, walk.encoded_bytes)?;
    segments?;
    finish_pointer_selection(walk.selected, default, context)
}

fn finish_while_parsing_multi(
    walk: crate::structured::PointerWalk,
    pointers: Result<Vec<Vec<String>>, AppletError>,
    default: Option<&Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    check_walk_limits(walk.max_depth, walk.encoded_bytes)?;
    pointers?;
    finish_pointer_selection(walk.selected, default, context)
}

fn finish_pointer_selection(
    selected: crate::structured::PointerSelection,
    default: Option<&Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    use crate::structured::PointerSelection;
    match selected {
        PointerSelection::Failed(message) => Err(invalid(message)),
        PointerSelection::Found(Value::Null) => {
            Ok(checked_default_value(default, context)?.unwrap_or(Value::Null))
        }
        PointerSelection::Found(value) => Ok(value),
        PointerSelection::Absent => checked_default_value(default, context)?
            .ok_or_else(|| absence("not_found", "no JSON Pointer identifies a value")),
    }
}

fn finish_has_while_parsing(
    walk: crate::structured::PointerWalk,
    segments: Result<Vec<String>, AppletError>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    use crate::structured::PointerSelection;
    context.checkpoint()?;
    check_walk_limits(walk.max_depth, walk.encoded_bytes)?;
    segments?;
    match walk.selected {
        PointerSelection::Failed(message) => Err(invalid(message)),
        PointerSelection::Found(_) => Ok(Value::Bool(true)),
        PointerSelection::Absent => Ok(Value::Bool(false)),
    }
}

#[cfg_attr(not(test), allow(dead_code))]
fn finish_type_while_parsing(
    walk: crate::structured::PointerTypeWalk,
    segments: Result<Vec<String>, AppletError>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    use crate::structured::PointerTypeSelection;
    context.checkpoint()?;
    check_walk_limits(walk.max_depth, walk.encoded_bytes)?;
    segments?;
    match walk.selected {
        PointerTypeSelection::Failed(message) => Err(invalid(message)),
        PointerTypeSelection::Found(kind) => Ok(Value::String(kind.to_owned())),
        PointerTypeSelection::Absent => {
            Err(absence("not_found", "no JSON Pointer identifies a value"))
        }
    }
}

/// `json.get` fast path for a parsed runtime binding. It still checks the complete
/// document's size and depth, then converts only the selected value for applet output.
pub(super) fn get_typed(
    args: &Map<String, Value>,
    document: &TypedValue,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    check_typed_size_and_depth(document, context)?;
    let pointers = get_pointers(args)?;
    let mut saw_null = false;
    for pointer in pointers {
        let selected = lookup_typed(document, &pointer)?;
        if let Some(selected) = selected {
            if matches!(selected, TypedValue::Null) {
                saw_null = true;
                continue;
            }
            return typed_value_json(selected);
        }
    }
    checked_default(args, context)?
        .or_else(|| saw_null.then_some(Value::Null))
        .ok_or_else(|| absence("not_found", "no JSON Pointer identifies a value"))
}

/// Convert one value selected from a checked typed document. Such a value holds no
/// reference, so the conversion cannot fail in practice; the error keeps the result typed.
fn typed_value_json(value: &TypedValue) -> Result<Value, AppletError> {
    crate::structured::to_json(value)
        .map_err(|error| invalid(format!("JSON value cannot be converted: {error}")))
}

fn get_from_pointers(
    document: &Value,
    args: &Map<String, Value>,
) -> Result<Option<Value>, AppletError> {
    let mut saw_null = false;
    for pointer in get_pointers(args)? {
        if let Some(value) = lookup(document, &pointer)? {
            if value.is_null() {
                saw_null = true;
                continue;
            }
            return Ok(Some(value.clone()));
        }
    }
    Ok(saw_null.then_some(Value::Null))
}

fn get_from_pointers_owned(
    document: &mut Value,
    args: &Map<String, Value>,
) -> Result<Option<Value>, AppletError> {
    let mut saw_null = false;
    for pointer in get_pointers(args)? {
        if let Some(value) = lookup_mut_checked(document, &pointer)? {
            if value.is_null() {
                saw_null = true;
                continue;
            }
            return Ok(Some(std::mem::take(value)));
        }
    }
    Ok(saw_null.then_some(Value::Null))
}

fn get_pointers(args: &Map<String, Value>) -> Result<Vec<Vec<String>>, AppletError> {
    if let Some(value) = args.get("pointers") {
        if args.contains_key("pointer") {
            return Err(invalid("provide pointer or pointers, not both"));
        }
        let values = value
            .as_array()
            .ok_or_else(|| invalid("args.pointers must be an array of JSON Pointer strings"))?;
        let mut pointers = Vec::with_capacity(values.len());
        for value in values {
            let pointer = value
                .as_str()
                .ok_or_else(|| invalid("args.pointers entries must be strings"))?;
            pointers.push(parse_pointer(pointer)?);
        }
        return Ok(pointers);
    }
    Ok(vec![parse_pointer(optional_pointer(args, "pointer")?)?])
}

fn check_typed_size_and_depth(
    value: &TypedValue,
    context: &ExecutionContext<'_>,
) -> Result<(), AppletError> {
    let mut pending = vec![(value, 0usize)];
    let mut work = 0usize;
    let mut bytes = 0usize;
    while let Some((value, depth)) = pending.pop() {
        checkpoint_work(context, work)?;
        work += 1;
        if depth > MAX_DEPTH {
            return Err(invalid(format!(
                "JSON value exceeds the {MAX_DEPTH}-level depth limit"
            )));
        }
        bytes = bytes.saturating_add(match value {
            TypedValue::Null => 4,
            TypedValue::Bool(true) => 4,
            TypedValue::Bool(false) => 5,
            TypedValue::Integer(number) => number.to_string().len(),
            TypedValue::Number(number) => number_length(number),
            TypedValue::String(text) => escaped_length_checked(text, context)?,
            TypedValue::List(items) => {
                let minimum = 2usize
                    .saturating_add(items.len().saturating_sub(1))
                    .saturating_add(items.len());
                if bytes.saturating_add(pending.len()).saturating_add(minimum) > MAX_JSON_BYTES {
                    return Err(invalid(format!(
                        "JSON value exceeds the {MAX_JSON_BYTES}-byte limit"
                    )));
                }
                for item in items {
                    checkpoint_work(context, work)?;
                    work += 1;
                    pending.push((item, depth + 1));
                }
                2 + items.len().saturating_sub(1)
            }
            TypedValue::Record(fields) => {
                let mut length = 2 + fields.len().saturating_sub(1);
                if bytes
                    .saturating_add(pending.len())
                    .saturating_add(length)
                    .saturating_add(fields.len().saturating_mul(4))
                    > MAX_JSON_BYTES
                {
                    return Err(invalid(format!(
                        "JSON value exceeds the {MAX_JSON_BYTES}-byte limit"
                    )));
                }
                for (key, item) in fields {
                    checkpoint_work(context, work)?;
                    work += 1;
                    length = length.saturating_add(escaped_length_checked(key, context)? + 1);
                    if bytes
                        .saturating_add(length)
                        .saturating_add(pending.len())
                        .saturating_add(1)
                        > MAX_JSON_BYTES
                    {
                        return Err(invalid(format!(
                            "JSON value exceeds the {MAX_JSON_BYTES}-byte limit"
                        )));
                    }
                    pending.push((item, depth + 1));
                }
                length
            }
            TypedValue::Reference(_) => {
                return Err(invalid("JSON document contains an unresolved reference"));
            }
        });
        if bytes.saturating_add(pending.len()) > MAX_JSON_BYTES {
            return Err(invalid(format!(
                "JSON value exceeds the {MAX_JSON_BYTES}-byte limit"
            )));
        }
    }
    context.checkpoint()?;
    if bytes > MAX_JSON_BYTES {
        return Err(invalid(format!(
            "JSON value exceeds the {MAX_JSON_BYTES}-byte limit"
        )));
    }
    Ok(())
}

fn lookup_typed<'a>(
    root: &'a TypedValue,
    pointer: &[String],
) -> Result<Option<&'a TypedValue>, AppletError> {
    let mut current = root;
    for segment in pointer {
        current = match current {
            TypedValue::Record(fields) => match fields.get(segment) {
                Some(value) => value,
                None => return Ok(None),
            },
            // Mirrors `lookup`: a name on an array is absent; a malformed number is an error.
            TypedValue::List(items) => match parse_array_index(segment) {
                Err(error)
                    if !segment.is_empty() && segment.bytes().all(|byte| byte.is_ascii_digit()) =>
                {
                    return Err(error)
                }
                Err(_) => return Ok(None),
                Ok(Some(index)) => match items.get(index) {
                    Some(value) => value,
                    None => return Ok(None),
                },
                Ok(None) => return Ok(None),
            },
            _ => return Ok(None),
        };
    }
    Ok(Some(current))
}

pub(super) fn set(
    args: &Map<String, Value>,
    input: &[u8],
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let mut document = document(args, input, context)?;
    let pointer = parse_pointer(optional_pointer(args, "pointer")?)?;
    let value = args
        .get("value")
        .ok_or_else(|| invalid("args.value is required"))?;
    set_at(&mut document, &pointer, value.clone())?;
    check_size_and_depth(&document, context)?;
    Ok(document)
}

pub(super) fn map(
    args: &Map<String, Value>,
    input: &[u8],
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    if !args.contains_key("document") {
        return map_streaming(args, input, context);
    }
    // Borrow the document and clone only the selected values, so a bound document
    // is not copied as a whole before the selection runs.
    let document = document_ref(args, input, context)?;
    let array_pointer = parse_pointer(optional_pointer(args, "pointer")?)?;
    let selection_pointer = parse_pointer(required_string(args, "select")?)?;
    let array = match lookup(&document, &array_pointer)? {
        Some(Value::Array(array)) => array,
        _ => return Err(invalid("the selected JSON value must be an array")),
    };
    let mut mapped = Vec::new();
    let mut output_bytes = 2usize;
    for (index, item) in array.iter().enumerate() {
        checkpoint_work(context, index)?;
        let value = match lookup(item, &selection_pointer)? {
            Some(Value::Null) => mapped_default(args),
            Some(value) => value.clone(),
            None => mapped_absent(args, index)?,
        };
        output_bytes = add_output_item_size(output_bytes, &value)?;
        mapped.push(value);
    }
    let result = Value::Array(mapped);
    check_size_and_depth(&result, context)?;
    Ok(result)
}

/// Owned-document fast path for `json.map`: consumes `document` and moves selected
/// subtrees out via [`take_pointer_checked`] with zero deep clones. The caller must
/// have already verified `document` against `check_size_and_depth`.
#[cfg_attr(not(test), allow(dead_code))]
fn map_owned(
    args: &Map<String, Value>,
    mut document: Value,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let array_pointer = parse_pointer(optional_pointer(args, "pointer")?)?;
    let selection_pointer = parse_pointer(required_string(args, "select")?)?;
    let array = match take_pointer_checked(&mut document, &array_pointer)? {
        Some(Value::Array(array)) => array,
        _ => return Err(invalid("the selected JSON value must be an array")),
    };
    let mut mapped = Vec::new();
    let mut output_bytes = 2usize;
    for (index, mut item) in array.into_iter().enumerate() {
        checkpoint_work(context, index)?;
        let value = match take_pointer_checked(&mut item, &selection_pointer)? {
            Some(Value::Null) => mapped_default(args),
            Some(value) => value,
            None => mapped_absent(args, index)?,
        };
        output_bytes = add_output_item_size(output_bytes, &value)?;
        mapped.push(value);
    }
    let result = Value::Array(mapped);
    check_size_and_depth(&result, context)?;
    Ok(result)
}

/// Streams `json.map` over raw stdin or `args.text` JSON bytes without building the full
/// document tree or materializing discarded sibling fields inside each array item.
fn map_streaming(
    args: &Map<String, Value>,
    input: &[u8],
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let (bytes, source_name, limit_label) = raw_json_source(args, input)?;
    context.checkpoint()?;
    if bytes.len() > MAX_JSON_BYTES {
        return Err(invalid(format!(
            "{limit_label} exceeds the {MAX_JSON_BYTES}-byte limit"
        )));
    }
    let array_pointer = optional_pointer(args, "pointer").and_then(parse_pointer);
    let selection_pointer = required_string(args, "select").and_then(parse_pointer);
    let (array_segments, select_segments) = match (array_pointer, selection_pointer) {
        (Ok(array_segments), Ok(select_segments)) => (array_segments, select_segments),
        (array_result, select_result) => {
            let walk = crate::structured::walk_pointer_skip(bytes)
                .map_err(|error| invalid(format!("{source_name} is not valid JSON: {error:#}")))?;
            context.checkpoint()?;
            check_walk_limits(walk.max_depth, walk.encoded_bytes)?;
            array_result?;
            select_result?;
            unreachable!("at least one pointer argument failed validation");
        }
    };
    let mut mapped = Vec::new();
    let mut output_bytes = 2usize;
    let mut first_item_error: Option<AppletError> = None;
    let mut used_default = false;
    let walk = crate::structured::walk_map_array(
        bytes,
        &array_segments,
        &select_segments,
        |index, selection| {
            if first_item_error.is_some() {
                return false;
            }
            if let Err(error) = checkpoint_work(context, index) {
                first_item_error = Some(error);
                return false;
            }
            let value = match selection {
                crate::structured::PointerSelection::Failed(message) => {
                    first_item_error = Some(invalid(message));
                    return false;
                }
                crate::structured::PointerSelection::Found(Value::Null) => {
                    used_default = true;
                    mapped_default(args)
                }
                crate::structured::PointerSelection::Found(value) => value,
                crate::structured::PointerSelection::Absent => match mapped_absent(args, index) {
                    Ok(value) => {
                        used_default = true;
                        value
                    }
                    Err(error) => {
                        first_item_error = Some(error);
                        return false;
                    }
                },
            };
            match add_output_item_size(output_bytes, &value) {
                Ok(total) => {
                    output_bytes = total;
                    mapped.push(value);
                    true
                }
                Err(error) => {
                    first_item_error = Some(error);
                    false
                }
            }
        },
    )
    .map_err(|error| invalid(format!("{source_name} is not valid JSON: {error:#}")))?;
    context.checkpoint()?;
    check_walk_limits(walk.max_depth, walk.encoded_bytes)?;
    if let Some(message) = walk.array_error {
        return Err(invalid(message));
    }
    if !walk.found_array {
        return Err(invalid("the selected JSON value must be an array"));
    }
    if let Some(error) = first_item_error {
        return Err(error);
    }
    if used_default {
        if let Some(default) = args.get("default") {
            check_depth_offset(default, 1, context)?;
        }
    }
    Ok(Value::Array(mapped))
}

/// `json.map` over a bound document, read in place from the typed tree. Only each
/// selected value is converted, so the result, the errors and their order equal `map`
/// over the converted document.
pub(super) fn map_typed(
    args: &Map<String, Value>,
    document: &TypedValue,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    check_typed_size_and_depth(document, context)?;
    let array_pointer = parse_pointer(optional_pointer(args, "pointer")?)?;
    let selection_pointer = parse_pointer(required_string(args, "select")?)?;
    let items = match lookup_typed(document, &array_pointer)? {
        Some(TypedValue::List(items)) => items,
        _ => return Err(invalid("the selected JSON value must be an array")),
    };
    let mut mapped = Vec::new();
    let mut output_bytes = 2usize;
    for (index, item) in items.iter().enumerate() {
        checkpoint_work(context, index)?;
        let value = match lookup_typed(item, &selection_pointer)? {
            Some(TypedValue::Null) => mapped_default(args),
            Some(value) => typed_value_json(value)?,
            None => mapped_absent(args, index)?,
        };
        output_bytes = add_output_item_size(output_bytes, &value)?;
        mapped.push(value);
    }
    let result = Value::Array(mapped);
    check_size_and_depth(&result, context)?;
    Ok(result)
}

/// The value `json.map` yields for a selected `null`.
fn mapped_default(args: &Map<String, Value>) -> Value {
    args.get("default").cloned().unwrap_or(Value::Null)
}

/// The value `json.map` yields for an absent selection, or the error when no default is set.
fn mapped_absent(args: &Map<String, Value>, index: usize) -> Result<Value, AppletError> {
    args.get("default").cloned().ok_or_else(|| {
        absence(
            "not_found",
            format!("select pointer is absent from array item {index}"),
        )
    })
}

pub(super) fn filter(
    args: &Map<String, Value>,
    input: &[u8],
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    if !args.contains_key("document") {
        return filter_streaming(args, input, context);
    }
    // Borrow the document; only matching items are cloned into the result.
    let document = document_ref(args, input, context)?;
    let array_pointer = parse_pointer(optional_pointer(args, "pointer")?)?;
    let Some(array) = lookup(&document, &array_pointer)?.and_then(Value::as_array) else {
        return Err(invalid("the selected JSON value must be an array"));
    };
    let predicates = parse_where(args, context)?;
    let mut selected = Vec::new();
    let mut output_bytes = 2usize;
    let mut work = 0usize;
    for item in array {
        checkpoint_work(context, work)?;
        work += 1;
        let mut matches = true;
        for predicate in &predicates {
            checkpoint_work(context, work)?;
            work += 1;
            if !predicate.matches(item, context, &mut work)? {
                matches = false;
                break;
            }
        }
        if matches {
            output_bytes = add_output_item_size(output_bytes, item)?;
            selected.push(item.clone());
        }
    }
    let result = Value::Array(selected);
    check_size_and_depth(&result, context)?;
    Ok(result)
}

/// Owned-document fast path for `json.filter`: consumes `document`, evaluates
/// predicates by reference, and moves matching items out with zero deep clones.
/// The caller must have already verified `document` against `check_size_and_depth`.
#[cfg_attr(not(test), allow(dead_code))]
fn filter_owned(
    args: &Map<String, Value>,
    mut document: Value,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let array_pointer = parse_pointer(optional_pointer(args, "pointer")?)?;
    let Some(Value::Array(array)) = take_pointer_checked(&mut document, &array_pointer)? else {
        return Err(invalid("the selected JSON value must be an array"));
    };
    let predicates = parse_where(args, context)?;
    let mut selected = Vec::new();
    let mut output_bytes = 2usize;
    let mut work = 0usize;
    for item in array {
        checkpoint_work(context, work)?;
        work += 1;
        let mut matches = true;
        for predicate in &predicates {
            checkpoint_work(context, work)?;
            work += 1;
            if !predicate.matches(&item, context, &mut work)? {
                matches = false;
                break;
            }
        }
        if matches {
            output_bytes = add_output_item_size(output_bytes, &item)?;
            selected.push(item);
        }
    }
    let result = Value::Array(selected);
    check_size_and_depth(&result, context)?;
    Ok(result)
}

/// Streams `json.filter` over raw stdin or `args.text` JSON bytes, materializing one array
/// element at a time and dropping non-matching elements immediately.
fn filter_streaming(
    args: &Map<String, Value>,
    input: &[u8],
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let (bytes, source_name, limit_label) = raw_json_source(args, input)?;
    context.checkpoint()?;
    if bytes.len() > MAX_JSON_BYTES {
        return Err(invalid(format!(
            "{limit_label} exceeds the {MAX_JSON_BYTES}-byte limit"
        )));
    }
    let array_pointer = optional_pointer(args, "pointer").and_then(parse_pointer);
    let array_segments = match array_pointer {
        Ok(segments) => segments,
        Err(error) => {
            let walk = crate::structured::walk_pointer_skip(bytes).map_err(|parse_error| {
                invalid(format!("{source_name} is not valid JSON: {parse_error:#}"))
            })?;
            context.checkpoint()?;
            check_walk_limits(walk.max_depth, walk.encoded_bytes)?;
            return Err(error);
        }
    };
    // Parse predicates up front so we can evaluate elements during the walk, but defer any
    // predicate error until after document and target-array checks preserve error ordering.
    let predicates = parse_where(args, context);
    let mut selected = Vec::new();
    let mut output_bytes = 2usize;
    let mut work = 0usize;
    let mut first_item_error: Option<AppletError> = None;
    let walk = crate::structured::walk_filter_array(bytes, &array_segments, |item| {
        let Ok(preds) = &predicates else {
            return false;
        };
        if first_item_error.is_some() {
            return false;
        }
        if let Err(error) = checkpoint_work(context, work) {
            first_item_error = Some(error);
            return false;
        }
        work += 1;
        let mut matches = true;
        for predicate in preds {
            if let Err(error) = checkpoint_work(context, work) {
                first_item_error = Some(error);
                return false;
            }
            work += 1;
            match predicate.matches(&item, context, &mut work) {
                Ok(true) => {}
                Ok(false) => {
                    matches = false;
                    break;
                }
                Err(error) => {
                    first_item_error = Some(error);
                    return false;
                }
            }
        }
        if matches {
            match add_output_item_size(output_bytes, &item) {
                Ok(total) => {
                    output_bytes = total;
                    selected.push(item);
                }
                Err(error) => {
                    first_item_error = Some(error);
                    return false;
                }
            }
        }
        true
    })
    .map_err(|error| invalid(format!("{source_name} is not valid JSON: {error:#}")))?;
    context.checkpoint()?;
    check_walk_limits(walk.max_depth, walk.encoded_bytes)?;
    if let Some(message) = walk.array_error {
        return Err(invalid(message));
    }
    if !walk.found_array {
        return Err(invalid("the selected JSON value must be an array"));
    }
    predicates?;
    if let Some(error) = first_item_error {
        return Err(error);
    }
    Ok(Value::Array(selected))
}

fn check_walk_limits(max_depth: usize, encoded_bytes: usize) -> Result<(), AppletError> {
    if max_depth > MAX_DEPTH {
        return Err(invalid(format!(
            "JSON value exceeds the {MAX_DEPTH}-level depth limit"
        )));
    }
    if encoded_bytes > MAX_JSON_BYTES {
        return Err(invalid(format!(
            "JSON value exceeds the {MAX_JSON_BYTES}-byte limit"
        )));
    }
    Ok(())
}

/// Checks that `value` fits within `MAX_DEPTH` when nested at `base_depth` inside an output
/// container (for example, `args.default` placed inside the result array of `json.map`).
fn check_depth_offset(
    value: &Value,
    base_depth: usize,
    context: &ExecutionContext<'_>,
) -> Result<(), AppletError> {
    let mut pending = vec![(value, base_depth)];
    let mut work = 0usize;
    while let Some((node, depth)) = pending.pop() {
        checkpoint_work(context, work)?;
        work += 1;
        if depth > MAX_DEPTH {
            return Err(invalid(format!(
                "JSON value exceeds the {MAX_DEPTH}-level depth limit"
            )));
        }
        match node {
            Value::Array(items) => {
                for item in items {
                    pending.push((item, depth + 1));
                }
            }
            Value::Object(fields) => {
                for item in fields.values() {
                    pending.push((item, depth + 1));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// `json.filter` over a bound document, read in place from the typed tree. Only matching
/// items are converted into the result; the errors and their order equal `filter` over
/// the converted document.
pub(super) fn filter_typed(
    args: &Map<String, Value>,
    document: &TypedValue,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    check_typed_size_and_depth(document, context)?;
    let array_pointer = parse_pointer(optional_pointer(args, "pointer")?)?;
    let Some(TypedValue::List(items)) = lookup_typed(document, &array_pointer)? else {
        return Err(invalid("the selected JSON value must be an array"));
    };
    let predicates = parse_where(args, context)?;
    let mut selected = Vec::new();
    let mut output_bytes = 2usize;
    let mut work = 0usize;
    for item in items {
        checkpoint_work(context, work)?;
        work += 1;
        let mut matches = true;
        for predicate in &predicates {
            checkpoint_work(context, work)?;
            work += 1;
            if !predicate.matches_typed(item, context, &mut work)? {
                matches = false;
                break;
            }
        }
        if matches {
            let value = typed_value_json(item)?;
            output_bytes = add_output_item_size(output_bytes, &value)?;
            selected.push(value);
        }
    }
    let result = Value::Array(selected);
    check_size_and_depth(&result, context)?;
    Ok(result)
}

/// The `where` clauses of `json.filter`, checked and parsed in order.
fn parse_where(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Vec<Predicate>, AppletError> {
    let clauses = args
        .get("where")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("args.where must be an array of predicate objects"))?;
    if clauses.len() > MAX_FILTER_CLAUSES {
        return Err(invalid(format!(
            "args.where exceeds the {MAX_FILTER_CLAUSES}-predicate limit"
        )));
    }
    let mut predicates = Vec::with_capacity(clauses.len());
    for (index, clause) in clauses.iter().enumerate() {
        context.checkpoint()?;
        check_size_and_depth(clause, context)?;
        predicates.push(parse_predicate(clause, index)?);
    }
    Ok(predicates)
}

pub(super) fn keys(
    args: &Map<String, Value>,
    input: &[u8],
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let document = document(args, input, context)?;
    let object = lookup(
        &document,
        &parse_pointer(optional_pointer(args, "pointer")?)?,
    )?
    .and_then(Value::as_object)
    .ok_or_else(|| invalid("the selected JSON value must be an object"))?;
    if object.len() > MAX_JSON_ITEMS {
        return Err(invalid(format!(
            "JSON object exceeds the {MAX_JSON_ITEMS} item limit"
        )));
    }
    let mut keys = Vec::with_capacity(object.len());
    for (index, key) in object.keys().enumerate() {
        checkpoint_work(context, index)?;
        keys.push(Value::String(key.clone()));
    }
    Ok(Value::Array(keys))
}

pub(super) fn entries(
    args: &Map<String, Value>,
    input: &[u8],
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let document = document(args, input, context)?;
    let object = lookup(
        &document,
        &parse_pointer(optional_pointer(args, "pointer")?)?,
    )?
    .and_then(Value::as_object)
    .ok_or_else(|| invalid("the selected JSON value must be an object"))?;
    if object.len() > MAX_JSON_ITEMS {
        return Err(invalid(format!(
            "JSON object exceeds the {MAX_JSON_ITEMS} item limit"
        )));
    }
    let mut entries = Vec::with_capacity(object.len());
    for (index, (key, value)) in object.iter().enumerate() {
        checkpoint_work(context, index)?;
        entries.push(serde_json::json!({"key":key,"value":value}));
    }
    // Wrapping each value in an entry object makes the output deeper and
    // larger than the checked input, so check the transformed result.
    let result = Value::Array(entries);
    check_size_and_depth(&result, context)?;
    Ok(result)
}

pub(super) fn has(
    args: &Map<String, Value>,
    input: &[u8],
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    if !args.contains_key("document") {
        let (bytes, source_name, limit_label) = raw_json_source(args, input)?;
        context.checkpoint()?;
        if bytes.len() > MAX_JSON_BYTES {
            return Err(invalid(format!(
                "{limit_label} exceeds the {MAX_JSON_BYTES}-byte limit"
            )));
        }
        let pointer = optional_pointer(args, "path").and_then(parse_pointer);
        let walk = match &pointer {
            Ok(segments) => crate::structured::walk_pointer_exists(bytes, segments),
            Err(_) => crate::structured::walk_pointer_skip(bytes),
        }
        .map_err(|error| invalid(format!("{source_name} is not valid JSON: {error:#}")))?;
        return finish_has_while_parsing(walk, pointer, context);
    }
    let document = document_ref(args, input, context)?;
    let pointer = parse_pointer(optional_pointer(args, "path")?)?;
    Ok(Value::Bool(lookup(&document, &pointer)?.is_some()))
}

/// Zero-materialization `json.type` over raw JSON bytes (`args.text` or stdin) or a
/// bound `args.document`. Returns `"null"`, `"boolean"`, `"number"`, `"string"`,
/// `"array"`, or `"object"` without materializing arrays, objects, or strings.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn value_type(
    args: &Map<String, Value>,
    input: &[u8],
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    if !args.contains_key("document") {
        let (bytes, source_name, limit_label) = raw_json_source(args, input)?;
        context.checkpoint()?;
        if bytes.len() > MAX_JSON_BYTES {
            return Err(invalid(format!(
                "{limit_label} exceeds the {MAX_JSON_BYTES}-byte limit"
            )));
        }
        let pointer = optional_pointer(args, "pointer").and_then(parse_pointer);
        let walk = match &pointer {
            Ok(segments) => crate::structured::walk_pointer_type(bytes, segments),
            Err(_) => crate::structured::walk_pointer_skip(bytes).map(|w| {
                crate::structured::PointerTypeWalk {
                    encoded_bytes: w.encoded_bytes,
                    max_depth: w.max_depth,
                    selected: crate::structured::PointerTypeSelection::Absent,
                }
            }),
        }
        .map_err(|error| invalid(format!("{source_name} is not valid JSON: {error:#}")))?;
        return finish_type_while_parsing(walk, pointer, context);
    }
    let document = document_ref(args, input, context)?;
    let pointer = parse_pointer(optional_pointer(args, "pointer")?)?;
    let selected = lookup(&document, &pointer)?
        .ok_or_else(|| absence("not_found", "no JSON Pointer identifies a value"))?;
    Ok(Value::String(json_type(selected).to_owned()))
}

pub(super) fn delete(
    args: &Map<String, Value>,
    input: &[u8],
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let mut document = document(args, input, context)?;
    let pointer = parse_pointer(required_string(args, "path")?)?;
    if pointer.is_empty() {
        return Err(invalid("json.delete cannot remove the document root"));
    }
    let parent = lookup_mut(&mut document, &pointer[..pointer.len() - 1])?
        .ok_or_else(|| absence("not_found", "JSON Pointer parent does not exist"))?;
    let key = pointer.last().expect("non-empty pointer");
    match parent {
        Value::Object(fields) => {
            fields
                .remove(key)
                .ok_or_else(|| absence("not_found", "JSON Pointer does not identify a value"))?;
        }
        Value::Array(items) => {
            let index =
                parse_array_index(key)?.ok_or_else(|| invalid("invalid array index for delete"))?;
            if index >= items.len() {
                return Err(absence(
                    "not_found",
                    "JSON Pointer does not identify a value",
                ));
            }
            items.remove(index);
        }
        _ => return Err(invalid("JSON Pointer parent is not an object or array")),
    }
    check_size_and_depth(&document, context)?;
    Ok(document)
}

fn lookup_mut<'a>(
    root: &'a mut Value,
    pointer: &[String],
) -> Result<Option<&'a mut Value>, AppletError> {
    let mut current = root;
    for segment in pointer {
        current = match current {
            Value::Object(fields) => match fields.get_mut(segment) {
                Some(value) => value,
                None => return Ok(None),
            },
            Value::Array(items) => match parse_array_index(segment)? {
                Some(i) => match items.get_mut(i) {
                    Some(value) => value,
                    None => return Ok(None),
                },
                None => return Ok(None),
            },
            _ => return Ok(None),
        };
    }
    Ok(Some(current))
}

fn lookup_mut_checked<'a>(
    root: &'a mut Value,
    pointer: &[String],
) -> Result<Option<&'a mut Value>, AppletError> {
    let mut current = root;
    for segment in pointer {
        current = match current {
            Value::Object(fields) => match fields.get_mut(segment) {
                Some(value) => value,
                None => return Ok(None),
            },
            // Mirrors `lookup`: a name on an array is absent; a malformed number (`01`) is an error.
            Value::Array(items) => match parse_array_index(segment) {
                Err(error)
                    if !segment.is_empty() && segment.bytes().all(|byte| byte.is_ascii_digit()) =>
                {
                    return Err(error)
                }
                Err(_) => return Ok(None),
                Ok(Some(index)) => match items.get_mut(index) {
                    Some(value) => value,
                    None => return Ok(None),
                },
                Ok(None) => return Ok(None),
            },
            _ => return Ok(None),
        };
    }
    Ok(Some(current))
}

/// Moves the value identified by `pointer` out of `value`, leaving `Value::Null`
/// in its place without deep-cloning. Returns `None` when the pointer does not
/// identify a value or encounters a malformed array index.
#[cfg_attr(not(test), allow(dead_code))]
fn take_pointer(value: &mut Value, pointer: &[String]) -> Option<Value> {
    take_pointer_checked(value, pointer).ok().flatten()
}

/// Like [`take_pointer`], but preserves malformed array-index errors to match [`lookup`].
fn take_pointer_checked(
    value: &mut Value,
    pointer: &[String],
) -> Result<Option<Value>, AppletError> {
    Ok(lookup_mut_checked(value, pointer)?.map(std::mem::take))
}

pub(super) fn merge(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let left = args
        .get("left")
        .and_then(Value::as_object)
        .ok_or_else(|| invalid("args.left must be an object"))?;
    let right = args
        .get("right")
        .and_then(Value::as_object)
        .ok_or_else(|| invalid("args.right must be an object"))?;
    let mut merged = left.clone();
    for (key, value) in right {
        context.checkpoint()?;
        merged.insert(key.clone(), value.clone());
    }
    let result = Value::Object(merged);
    check_size_and_depth(&result, context)?;
    Ok(result)
}

pub(super) fn length(
    args: &Map<String, Value>,
    input: &[u8],
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let document = document(args, input, context)?;
    let value = lookup(
        &document,
        &parse_pointer(optional_pointer(args, "pointer")?)?,
    )?
    .ok_or_else(|| absence("not_found", "JSON Pointer does not identify a value"))?;
    let length = match value {
        Value::Array(items) => items.len(),
        Value::Object(fields) => fields.len(),
        Value::String(text) => text.chars().count(),
        _ => return Err(invalid("json.length requires an array, object, or string")),
    };
    Ok(Value::Number(length.into()))
}

pub(super) fn pick(
    args: &Map<String, Value>,
    input: &[u8],
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    match document_ref(args, input, context)? {
        Cow::Owned(document) => pick_owned(args, document, context),
        Cow::Borrowed(document) => pick_borrowed(args, document, context),
    }
}

fn pick_owned(
    args: &Map<String, Value>,
    mut document: Value,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let object = document
        .as_object_mut()
        .ok_or_else(|| invalid("document must be an object"))?;
    let names = args
        .get("keys")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("args.keys must be an array of strings"))?;
    let mut selected = Map::new();
    for (index, name) in names.iter().enumerate() {
        checkpoint_work(context, index)?;
        let key = name
            .as_str()
            .ok_or_else(|| invalid("args.keys entries must be strings"))?;
        if let Some((owned_key, value)) = object.remove_entry(key) {
            selected.insert(owned_key, value);
        }
    }
    let result = Value::Object(selected);
    check_size_and_depth(&result, context)?;
    Ok(result)
}

fn pick_borrowed(
    args: &Map<String, Value>,
    document: &Value,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let object = document
        .as_object()
        .ok_or_else(|| invalid("document must be an object"))?;
    let names = args
        .get("keys")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("args.keys must be an array of strings"))?;
    let mut selected = Map::new();
    for (index, name) in names.iter().enumerate() {
        checkpoint_work(context, index)?;
        let key = name
            .as_str()
            .ok_or_else(|| invalid("args.keys entries must be strings"))?;
        if let Some(value) = object.get(key) {
            if !selected.contains_key(key) {
                selected.insert(key.to_owned(), value.clone());
            }
        }
    }
    let result = Value::Object(selected);
    check_size_and_depth(&result, context)?;
    Ok(result)
}

pub(super) fn values(
    args: &Map<String, Value>,
    input: &[u8],
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let document = document(args, input, context)?;
    let object = lookup(
        &document,
        &parse_pointer(optional_pointer(args, "pointer")?)?,
    )?
    .and_then(Value::as_object)
    .ok_or_else(|| invalid("the selected JSON value must be an object"))?;
    if object.len() > MAX_JSON_ITEMS {
        return Err(invalid(format!(
            "JSON object exceeds the {MAX_JSON_ITEMS} item limit"
        )));
    }
    let mut values = Vec::with_capacity(object.len());
    for (index, value) in object.values().enumerate() {
        checkpoint_work(context, index)?;
        values.push(value.clone());
    }
    Ok(Value::Array(values))
}

pub(super) fn omit(
    args: &Map<String, Value>,
    input: &[u8],
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    match document_ref(args, input, context)? {
        Cow::Owned(document) => omit_owned(args, document, context),
        Cow::Borrowed(document) => omit_borrowed(args, document, context),
    }
}

fn omit_owned(
    args: &Map<String, Value>,
    mut document: Value,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let object = document
        .as_object_mut()
        .ok_or_else(|| invalid("document must be an object"))?;
    let names = args
        .get("keys")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("args.keys must be an array of strings"))?;
    for (index, name) in names.iter().enumerate() {
        checkpoint_work(context, index)?;
        let key = name
            .as_str()
            .ok_or_else(|| invalid("args.keys entries must be strings"))?;
        object.remove(key);
    }
    check_size_and_depth(&document, context)?;
    Ok(document)
}

fn omit_borrowed(
    args: &Map<String, Value>,
    document: &Value,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let object = document
        .as_object()
        .ok_or_else(|| invalid("document must be an object"))?;
    let names = args
        .get("keys")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("args.keys must be an array of strings"))?;
    let mut omitted = std::collections::BTreeSet::new();
    for name in names {
        omitted.insert(
            name.as_str()
                .ok_or_else(|| invalid("args.keys entries must be strings"))?,
        );
    }
    let mut selected = Map::new();
    for (index, (key, value)) in object.iter().enumerate() {
        checkpoint_work(context, index)?;
        if !omitted.contains(key.as_str()) {
            selected.insert(key.clone(), value.clone());
        }
    }
    let result = Value::Object(selected);
    check_size_and_depth(&result, context)?;
    Ok(result)
}

pub(super) fn rename_keys(
    args: &Map<String, Value>,
    input: &[u8],
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let document = document(args, input, context)?;
    let object = document
        .as_object()
        .ok_or_else(|| invalid("document must be an object"))?;
    let renames = args
        .get("renames")
        .and_then(Value::as_object)
        .ok_or_else(|| invalid("args.renames must map old key names to new string names"))?;
    let mut result = Map::new();
    for (index, (key, value)) in object.iter().enumerate() {
        checkpoint_work(context, index)?;
        let target = match renames.get(key) {
            Some(Value::String(name)) => name,
            Some(_) => return Err(invalid("args.renames values must be strings")),
            None => key,
        };
        if result.insert(target.clone(), value.clone()).is_some() {
            return Err(invalid("renaming keys would create a duplicate key"));
        }
    }
    let result = Value::Object(result);
    check_size_and_depth(&result, context)?;
    Ok(result)
}

pub(super) fn concat(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let left = args
        .get("left")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("args.left must be an array"))?;
    let right = args
        .get("right")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("args.right must be an array"))?;
    if left.len().saturating_add(right.len()) > MAX_JSON_ITEMS {
        return Err(invalid(format!(
            "concatenated array exceeds the {MAX_JSON_ITEMS} item limit"
        )));
    }
    let mut combined = Vec::with_capacity(left.len() + right.len());
    for (index, value) in left.iter().chain(right).enumerate() {
        checkpoint_work(context, index)?;
        combined.push(value.clone());
    }
    let result = Value::Array(combined);
    check_size_and_depth(&result, context)?;
    Ok(result)
}

pub(super) fn edge(
    args: &Map<String, Value>,
    input: &[u8],
    context: &ExecutionContext<'_>,
    last: bool,
) -> Result<Value, AppletError> {
    let document = document(args, input, context)?;
    let value = lookup(
        &document,
        &parse_pointer(optional_pointer(args, "pointer")?)?,
    )?
    .ok_or_else(|| absence("not_found", "JSON Pointer does not identify a value"))?;
    let items = value
        .as_array()
        .ok_or_else(|| invalid("json.first and json.last require an array"))?;
    (if last { items.last() } else { items.first() })
        .cloned()
        .ok_or_else(|| absence("not_found", "cannot select from an empty array"))
}

pub(super) fn group_by(
    args: &Map<String, Value>,
    input: &[u8],
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    match document_ref(args, input, context)? {
        Cow::Owned(document) => group_by_owned(args, document, context),
        Cow::Borrowed(document) => group_by_borrowed(args, document, context),
    }
}

fn group_by_owned(
    args: &Map<String, Value>,
    document: Value,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let Value::Array(array) = document else {
        return Err(invalid("document must be an array"));
    };
    if array.len() > MAX_JSON_ITEMS {
        return Err(invalid(format!(
            "JSON array exceeds the {MAX_JSON_ITEMS} item limit"
        )));
    }
    let pointer = parse_pointer(optional_pointer(args, "pointer")?)?;
    // Keep the existing serialized-key group order using the first representative.
    let mut groups: std::collections::HashMap<Vec<u8>, (String, Vec<Value>)> =
        std::collections::HashMap::new();
    for (index, item) in array.into_iter().enumerate() {
        checkpoint_work(context, index)?;
        let key = lookup(&item, &pointer)?
            .ok_or_else(|| absence("not_found", "group_by pointer is absent from an item"))?;
        let encoded = super::shared::equality_key(key, context)?;
        let order = if groups.contains_key(&encoded) {
            None
        } else {
            Some(
                serde_json::to_string(key)
                    .map_err(|e| invalid(format!("group key cannot be serialized: {e}")))?,
            )
        };
        if let Some(order) = order {
            groups.insert(encoded, (order, vec![item]));
        } else if let Some((_, items)) = groups.get_mut(&encoded) {
            items.push(item);
        }
    }
    finish_groups(groups, context)
}

fn group_by_borrowed(
    args: &Map<String, Value>,
    document: &Value,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let array = document
        .as_array()
        .ok_or_else(|| invalid("document must be an array"))?;
    if array.len() > MAX_JSON_ITEMS {
        return Err(invalid(format!(
            "JSON array exceeds the {MAX_JSON_ITEMS} item limit"
        )));
    }
    let pointer = parse_pointer(optional_pointer(args, "pointer")?)?;
    // Keep the existing serialized-key group order using the first representative.
    let mut groups: std::collections::HashMap<Vec<u8>, (String, Vec<Value>)> =
        std::collections::HashMap::new();
    for (index, item) in array.iter().enumerate() {
        checkpoint_work(context, index)?;
        let key = lookup(item, &pointer)?
            .ok_or_else(|| absence("not_found", "group_by pointer is absent from an item"))?;
        let encoded = super::shared::equality_key(key, context)?;
        if let Some((_, items)) = groups.get_mut(&encoded) {
            items.push(item.clone());
        } else {
            let order = serde_json::to_string(key)
                .map_err(|e| invalid(format!("group key cannot be serialized: {e}")))?;
            groups.insert(encoded, (order, vec![item.clone()]));
        }
    }
    finish_groups(groups, context)
}

fn finish_groups(
    groups: std::collections::HashMap<Vec<u8>, (String, Vec<Value>)>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let mut groups: Vec<_> = groups.into_values().collect();
    let mut comparisons = 0usize;
    let mut failure = None;
    groups.sort_unstable_by(|a, b| {
        if failure.is_none() {
            if let Err(error) = checkpoint_work(context, comparisons) {
                failure = Some(error);
            }
            comparisons += 1;
        }
        a.0.cmp(&b.0)
    });
    if let Some(error) = failure {
        return Err(error);
    }
    let result = Value::Array(
        groups
            .into_iter()
            .map(|(_, items)| Value::Array(items))
            .collect(),
    );
    check_size_and_depth(&result, context)?;
    Ok(result)
}

pub(super) fn unique_by(
    args: &Map<String, Value>,
    input: &[u8],
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    match document_ref(args, input, context)? {
        Cow::Owned(document) => unique_by_owned(args, document, context),
        Cow::Borrowed(document) => unique_by_borrowed(args, document, context),
    }
}

fn unique_by_owned(
    args: &Map<String, Value>,
    document: Value,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let Value::Array(array) = document else {
        return Err(invalid("document must be an array"));
    };
    if array.len() > MAX_JSON_ITEMS {
        return Err(invalid(format!(
            "JSON array exceeds the {MAX_JSON_ITEMS} item limit"
        )));
    }
    let pointer = parse_pointer(optional_pointer(args, "pointer")?)?;
    let mut seen = std::collections::BTreeSet::new();
    let mut output = Vec::new();
    for (index, item) in array.into_iter().enumerate() {
        checkpoint_work(context, index)?;
        let is_new = {
            let key = lookup(&item, &pointer)?
                .ok_or_else(|| absence("not_found", "unique_by pointer is absent from an item"))?;
            let encoded = super::shared::equality_key(key, context)?;
            seen.insert(encoded)
        };
        if is_new {
            output.push(item);
        }
    }
    Ok(Value::Array(output))
}

fn unique_by_borrowed(
    args: &Map<String, Value>,
    document: &Value,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let array = document
        .as_array()
        .ok_or_else(|| invalid("document must be an array"))?;
    if array.len() > MAX_JSON_ITEMS {
        return Err(invalid(format!(
            "JSON array exceeds the {MAX_JSON_ITEMS} item limit"
        )));
    }
    let pointer = parse_pointer(optional_pointer(args, "pointer")?)?;
    let mut seen = std::collections::BTreeSet::new();
    let mut output = Vec::new();
    for (index, item) in array.iter().enumerate() {
        checkpoint_work(context, index)?;
        let key = lookup(item, &pointer)?
            .ok_or_else(|| absence("not_found", "unique_by pointer is absent from an item"))?;
        let encoded = super::shared::equality_key(key, context)?;
        if seen.insert(encoded) {
            output.push(item.clone());
        }
    }
    Ok(Value::Array(output))
}

pub(super) fn sum(
    args: &Map<String, Value>,
    input: &[u8],
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let document = document(args, input, context)?;
    let array = document
        .as_array()
        .ok_or_else(|| invalid("document must be an array"))?;
    let mut sum_args = Map::new();
    sum_args.insert("items".into(), Value::Array(array.clone()));
    super::aggregation::run("list.sum", &sum_args, &[], context)
}

pub(super) fn sort_by(
    args: &Map<String, Value>,
    input: &[u8],
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    match document_ref(args, input, context)? {
        Cow::Owned(document) => sort_by_owned(args, document, context),
        Cow::Borrowed(document) => sort_by_borrowed(args, document, context),
    }
}

fn sort_by_owned(
    args: &Map<String, Value>,
    document: Value,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let Value::Array(mut items) = document else {
        return Err(invalid("document must be an array"));
    };
    if items.len() > MAX_JSON_ITEMS {
        return Err(invalid(format!(
            "JSON array exceeds the {MAX_JSON_ITEMS} item limit"
        )));
    }
    let pointer = parse_pointer(optional_pointer(args, "pointer")?)?;
    let numeric = optional_bool(args, "numeric", false)?;
    validate_sort_keys(&items, &pointer, numeric, context)?;
    sort_validated_items(&mut items, &pointer, numeric, context)?;
    Ok(Value::Array(items))
}

fn sort_by_borrowed(
    args: &Map<String, Value>,
    document: &Value,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let array = document
        .as_array()
        .ok_or_else(|| invalid("document must be an array"))?;
    if array.len() > MAX_JSON_ITEMS {
        return Err(invalid(format!(
            "JSON array exceeds the {MAX_JSON_ITEMS} item limit"
        )));
    }
    let pointer = parse_pointer(optional_pointer(args, "pointer")?)?;
    let numeric = optional_bool(args, "numeric", false)?;
    validate_sort_keys(array, &pointer, numeric, context)?;
    let mut items = array.clone();
    sort_validated_items(&mut items, &pointer, numeric, context)?;
    Ok(Value::Array(items))
}

fn validate_sort_keys(
    items: &[Value],
    pointer: &[String],
    numeric: bool,
    context: &ExecutionContext<'_>,
) -> Result<(), AppletError> {
    for (index, item) in items.iter().enumerate() {
        checkpoint_work(context, index)?;
        let key = lookup(item, pointer)?
            .ok_or_else(|| absence("not_found", "sort_by pointer is absent from an item"))?;
        if (numeric && !key.is_number()) || (!numeric && !key.is_string()) {
            return Err(invalid(
                "sort_by keys must all be numbers with numeric=true or strings otherwise",
            ));
        }
    }
    Ok(())
}

fn sort_validated_items(
    items: &mut [Value],
    pointer: &[String],
    numeric: bool,
    context: &ExecutionContext<'_>,
) -> Result<(), AppletError> {
    let comparisons = std::cell::Cell::new(0usize);
    let failure = std::cell::RefCell::new(None);
    items.sort_by(|a, b| {
        if failure.borrow().is_none() {
            let work = comparisons.get();
            comparisons.set(work + 1);
            if let Err(error) = checkpoint_work(context, work) {
                *failure.borrow_mut() = Some(error);
            }
        }
        let av = lookup(a, pointer).ok().flatten();
        let bv = lookup(b, pointer).ok().flatten();
        match (av, bv, numeric) {
            (Some(Value::Number(a)), Some(Value::Number(b)), true) => {
                super::shared::numeric_order(a, b).unwrap_or(std::cmp::Ordering::Equal)
            }
            (Some(Value::String(a)), Some(Value::String(b)), false) => a.cmp(b),
            _ => std::cmp::Ordering::Equal,
        }
    });
    if let Some(error) = failure.into_inner() {
        return Err(error);
    }
    context.checkpoint()?;
    Ok(())
}

fn add_output_item_size(current: usize, value: &Value) -> Result<usize, AppletError> {
    struct Counter(usize);
    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(bytes.len());
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter(0);
    serde_json::to_writer(&mut counter, value)
        .map_err(|error| invalid(format!("JSON item cannot be serialized: {error}")))?;
    let separator = usize::from(current > 2);
    let total = current.saturating_add(separator).saturating_add(counter.0);
    if total > MAX_JSON_BYTES {
        return Err(invalid(format!(
            "JSON selection exceeds the {MAX_JSON_BYTES}-byte output limit"
        )));
    }
    Ok(total)
}

fn document(
    args: &Map<String, Value>,
    input: &[u8],
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    if let Some(value) = args.get("document") {
        check_size_and_depth(value, context)?;
        return Ok(value.clone());
    }
    let value = {
        if input.len() > MAX_JSON_BYTES {
            return Err(invalid(format!(
                "JSON input exceeds the {MAX_JSON_BYTES}-byte limit"
            )));
        }
        crate::structured::parse_json_value(input)
            .map_err(|error| invalid(format!("stdin is not valid JSON: {error:#}")))?
    };
    check_size_and_depth(&value, context)?;
    Ok(value)
}

fn document_ref<'a>(
    args: &'a Map<String, Value>,
    input: &[u8],
    context: &ExecutionContext<'_>,
) -> Result<Cow<'a, Value>, AppletError> {
    context.checkpoint()?;
    if let Some(value) = args.get("document") {
        check_size_and_depth(value, context)?;
        return Ok(Cow::Borrowed(value));
    }
    if input.len() > MAX_JSON_BYTES {
        return Err(invalid(format!(
            "JSON input exceeds the {MAX_JSON_BYTES}-byte limit"
        )));
    }
    let value = crate::structured::parse_json_value(input)
        .map_err(|error| invalid(format!("stdin is not valid JSON: {error:#}")))?;
    check_size_and_depth(&value, context)?;
    Ok(Cow::Owned(value))
}

fn optional_pointer<'a>(args: &'a Map<String, Value>, name: &str) -> Result<&'a str, AppletError> {
    match args.get(name) {
        None => Ok(""),
        Some(Value::String(pointer)) => Ok(pointer),
        Some(_) => Err(invalid(format!("args.{name} must be a string"))),
    }
}

fn parse_pointer(pointer: &str) -> Result<Vec<String>, AppletError> {
    if pointer.len() > crate::contracts::JSON_POINTER_MAX_BYTES {
        return Err(invalid(format!(
            "JSON Pointer exceeds the {}-byte limit",
            crate::contracts::JSON_POINTER_MAX_BYTES
        )));
    }
    if pointer.is_empty() {
        return Ok(Vec::new());
    }
    let Some(rest) = pointer.strip_prefix('/') else {
        return Err(invalid("JSON Pointer must be empty or start with '/'"));
    };
    let mut segments = Vec::new();
    for raw in rest.split('/') {
        let mut decoded = String::new();
        let mut chars = raw.chars();
        while let Some(character) = chars.next() {
            if character != '~' {
                decoded.push(character);
                continue;
            }
            match chars.next() {
                Some('0') => decoded.push('~'),
                Some('1') => decoded.push('/'),
                _ => return Err(invalid("JSON Pointer contains an invalid '~' escape")),
            }
        }
        segments.push(decoded);
        if segments.len() > crate::contracts::JSON_POINTER_MAX_SEGMENTS {
            return Err(invalid(format!(
                "JSON Pointer exceeds the {}-segment limit",
                crate::contracts::JSON_POINTER_MAX_SEGMENTS
            )));
        }
    }
    Ok(segments)
}

pub(super) fn validate_pointer(pointer: &str) -> Result<(), AppletError> {
    parse_pointer(pointer).map(|_| ())
}

fn lookup<'a>(root: &'a Value, pointer: &[String]) -> Result<Option<&'a Value>, AppletError> {
    let mut current = root;
    for segment in pointer {
        current = match current {
            Value::Object(fields) => match fields.get(segment) {
                Some(value) => value,
                None => return Ok(None),
            },
            // A name on an array is absent; a malformed number (`01`) is an error.
            Value::Array(items) => match parse_array_index(segment) {
                Err(error)
                    if !segment.is_empty() && segment.bytes().all(|byte| byte.is_ascii_digit()) =>
                {
                    return Err(error)
                }
                Err(_) => return Ok(None),
                Ok(Some(index)) => match items.get(index) {
                    Some(value) => value,
                    None => return Ok(None),
                },
                Ok(None) => return Ok(None),
            },
            _ => return Ok(None),
        };
    }
    Ok(Some(current))
}

fn parse_array_index(segment: &str) -> Result<Option<usize>, AppletError> {
    if segment == "-" {
        return Ok(None);
    }
    if segment.is_empty()
        || (segment.len() > 1 && segment.starts_with('0'))
        || !segment.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(invalid(format!(
            "invalid JSON Pointer array index {segment:?}"
        )));
    }
    segment.parse::<usize>().map(Some).map_err(|_| {
        invalid(format!(
            "JSON Pointer array index is too large: {segment:?}"
        ))
    })
}

fn set_at(root: &mut Value, pointer: &[String], replacement: Value) -> Result<(), AppletError> {
    if pointer.is_empty() {
        *root = replacement;
        return Ok(());
    }
    let mut current = root;
    for segment in &pointer[..pointer.len() - 1] {
        current = match current {
            Value::Object(fields) => fields.get_mut(segment).ok_or_else(|| {
                absence(
                    "not_found",
                    format!("JSON Pointer parent {segment:?} is absent"),
                )
            })?,
            Value::Array(items) => {
                let index = parse_array_index(segment)?.ok_or_else(|| {
                    invalid("'-' is only valid as the final JSON Pointer segment")
                })?;
                items.get_mut(index).ok_or_else(|| {
                    absence(
                        "not_found",
                        format!("JSON Pointer array index {index} is absent"),
                    )
                })?
            }
            _ => return Err(invalid("JSON Pointer parent is not an object or array")),
        };
    }
    let final_segment = pointer.last().expect("non-empty pointer");
    match current {
        Value::Object(fields) => {
            fields.insert(final_segment.clone(), replacement);
        }
        Value::Array(items) => {
            if final_segment == "-" {
                items.push(replacement);
            } else {
                let index = parse_array_index(final_segment)?
                    .ok_or_else(|| invalid("invalid final JSON Pointer array index"))?;
                if index == items.len() {
                    items.push(replacement);
                } else if let Some(item) = items.get_mut(index) {
                    *item = replacement;
                } else {
                    return Err(absence(
                        "not_found",
                        format!("JSON Pointer array index {index} is absent"),
                    ));
                }
            }
        }
        _ => return Err(invalid("JSON Pointer parent is not an object or array")),
    }
    Ok(())
}

#[derive(Debug)]
enum Predicate {
    Exists(Vec<String>, bool),
    Equals(Vec<String>, Value),
    NotEquals(Vec<String>, Value),
    Type(Vec<String>, String),
}

impl Predicate {
    fn matches(
        &self,
        item: &Value,
        context: &ExecutionContext<'_>,
        work: &mut usize,
    ) -> Result<bool, AppletError> {
        Ok(match self {
            Self::Exists(pointer, expected) => lookup(item, pointer)?.is_some() == *expected,
            Self::Equals(pointer, expected) => match lookup(item, pointer)? {
                Some(actual) => super::shared::json_equal(actual, expected, context, work)?,
                None => false,
            },
            // A missing value is not equal to any JSON value. This also means
            // an absent nested field naturally passes a `not_equals` filter.
            Self::NotEquals(pointer, expected) => match lookup(item, pointer)? {
                Some(actual) => !super::shared::json_equal(actual, expected, context, work)?,
                None => true,
            },
            Self::Type(pointer, expected) => {
                lookup(item, pointer)?.is_some_and(|value| json_type(value) == expected)
            }
        })
    }

    /// `matches` for an item of a bound document. The same lookups and comparisons run
    /// on the typed tree; a selected value is converted only where equality needs it.
    fn matches_typed(
        &self,
        item: &TypedValue,
        context: &ExecutionContext<'_>,
        work: &mut usize,
    ) -> Result<bool, AppletError> {
        Ok(match self {
            Self::Exists(pointer, expected) => lookup_typed(item, pointer)?.is_some() == *expected,
            Self::Equals(pointer, expected) => match lookup_typed(item, pointer)? {
                Some(actual) => {
                    let actual = typed_value_json(actual)?;
                    super::shared::json_equal(&actual, expected, context, work)?
                }
                None => false,
            },
            Self::NotEquals(pointer, expected) => match lookup_typed(item, pointer)? {
                Some(actual) => {
                    let actual = typed_value_json(actual)?;
                    !super::shared::json_equal(&actual, expected, context, work)?
                }
                None => true,
            },
            Self::Type(pointer, expected) => {
                lookup_typed(item, pointer)?.is_some_and(|value| typed_json_type(value) == expected)
            }
        })
    }
}

/// The JSON type name `json_type` gives the converted value of a typed node.
fn typed_json_type(value: &TypedValue) -> &'static str {
    match value {
        TypedValue::Null => "null",
        TypedValue::Bool(_) => "boolean",
        TypedValue::Integer(_) | TypedValue::Number(_) => "number",
        TypedValue::String(_) => "string",
        TypedValue::List(_) => "array",
        TypedValue::Record(_) => "object",
        // A checked document holds no reference; this name matches no predicate type.
        TypedValue::Reference(_) => "reference",
    }
}

fn parse_predicate(value: &Value, index: usize) -> Result<Predicate, AppletError> {
    let object = value
        .as_object()
        .ok_or_else(|| invalid(format!("args.where[{index}] must be a predicate object")))?;
    let pointer = match object.get("pointer") {
        None => Vec::new(),
        Some(Value::String(pointer)) => parse_pointer(pointer)?,
        Some(_) => {
            return Err(invalid(format!(
                "args.where[{index}].pointer must be a string"
            )));
        }
    };
    let tests = ["exists", "equals", "not_equals", "type"]
        .into_iter()
        .filter(|field| object.contains_key(*field))
        .collect::<Vec<_>>();
    if tests.len() != 1 || object.len() != tests.len() + usize::from(object.contains_key("pointer"))
    {
        return Err(invalid(format!(
            "args.where[{index}] must contain pointer and exactly one of exists, equals, not_equals, or type"
        )));
    }
    match tests[0] {
        "exists" => object
            .get("exists")
            .and_then(Value::as_bool)
            .map(|expected| Predicate::Exists(pointer, expected))
            .ok_or_else(|| invalid(format!("args.where[{index}].exists must be a boolean"))),
        "equals" => Ok(Predicate::Equals(
            pointer,
            object
                .get("equals")
                .expect("selected existing field")
                .clone(),
        )),
        "not_equals" => Ok(Predicate::NotEquals(
            pointer,
            object
                .get("not_equals")
                .expect("selected existing field")
                .clone(),
        )),
        "type" => {
            let kind = object
                .get("type")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid(format!("args.where[{index}].type must be a string")))?;
            if !["null", "boolean", "number", "string", "array", "object"].contains(&kind) {
                return Err(invalid(format!(
                    "args.where[{index}].type must be null, boolean, number, string, array, or object"
                )));
            }
            Ok(Predicate::Type(pointer, kind.to_owned()))
        }
        _ => unreachable!("predicate fields are selected from the fixed list"),
    }
}

fn json_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_pointer_parser_accepts_runtime_limits_and_rejects_the_next_byte_or_segment() {
        let at_byte_limit = format!(
            "/{}",
            "x".repeat(crate::contracts::JSON_POINTER_MAX_BYTES - 1)
        );
        assert_eq!(
            at_byte_limit.len(),
            crate::contracts::JSON_POINTER_MAX_BYTES
        );
        assert!(parse_pointer(&at_byte_limit).is_ok());
        let over_byte_limit = format!("{at_byte_limit}x");
        assert!(parse_pointer(&over_byte_limit)
            .unwrap_err()
            .message
            .contains("4096-byte limit"));

        let at_segment_limit = "/x".repeat(crate::contracts::JSON_POINTER_MAX_SEGMENTS);
        assert_eq!(
            parse_pointer(&at_segment_limit).unwrap().len(),
            crate::contracts::JSON_POINTER_MAX_SEGMENTS
        );
        let over_segment_limit = format!("{at_segment_limit}/x");
        assert!(parse_pointer(&over_segment_limit)
            .unwrap_err()
            .message
            .contains("256-segment limit"));
    }

    #[test]
    fn typed_get_matches_the_json_value_path() {
        let source = br#"{"a":[{"x":1},null],"meta":{"count":5000}}"#;
        let typed = crate::structured::parse(source).expect("typed JSON parses");
        let json: Value = serde_json::from_slice(source).expect("JSON parses");
        let args = Map::from_iter([(
            "pointer".to_owned(),
            Value::String("/meta/count".to_owned()),
        )]);
        let context = ExecutionContext::new(&|| Ok(()));

        assert_eq!(
            get_typed(&args, &typed, &context).expect("typed lookup succeeds"),
            get(
                &Map::from_iter([
                    ("document".to_owned(), json),
                    (
                        "pointer".to_owned(),
                        Value::String("/meta/count".to_owned()),
                    ),
                ]),
                &[],
                &context
            )
            .expect("JSON value lookup succeeds")
        );
    }

    #[test]
    fn typed_get_preserves_size_and_depth_failures() {
        let context = ExecutionContext::new(&|| Ok(()));
        let args = Map::from_iter([("pointer".to_owned(), Value::String(String::new()))]);
        let too_deep =
            (0..=MAX_DEPTH).fold(TypedValue::Null, |value, _| TypedValue::List(vec![value]));
        assert_eq!(
            get_typed(&args, &too_deep, &context)
                .expect_err("deep JSON is rejected")
                .to_string(),
            invalid(format!(
                "JSON value exceeds the {MAX_DEPTH}-level depth limit"
            ))
            .to_string()
        );

        let oversized = TypedValue::String("x".repeat(MAX_JSON_BYTES));
        assert_eq!(
            get_typed(&args, &oversized, &context)
                .expect_err("oversized JSON is rejected")
                .to_string(),
            invalid(format!(
                "JSON value exceeds the {MAX_JSON_BYTES}-byte limit"
            ))
            .to_string()
        );
    }

    #[test]
    fn typed_get_treats_nonnumeric_array_segments_as_absent_like_json_get() {
        let source = br#"{"x":[1,2]}"#;
        let typed = crate::structured::parse(source).expect("typed JSON parses");
        let json: Value = serde_json::from_slice(source).expect("JSON parses");
        let context = ExecutionContext::new(&|| Ok(()));
        let fallback = Value::String("fallback".to_owned());

        for pointer in ["/x/name", "/x/-", "/x/", "/x/01", "/x/1", "/x/5"] {
            for default in [None, Some(fallback.clone())] {
                let mut args =
                    Map::from_iter([("pointer".to_owned(), Value::String(pointer.to_owned()))]);
                if let Some(default) = &default {
                    args.insert("default".to_owned(), default.clone());
                }
                let mut json_args = args.clone();
                json_args.insert("document".to_owned(), json.clone());

                let typed_result = get_typed(&args, &typed, &context).map_err(|e| e.to_string());
                let json_result = get(&json_args, &[], &context).map_err(|e| e.to_string());
                assert_eq!(
                    typed_result, json_result,
                    "typed and JSON lookups differ for pointer {pointer:?} with default {default:?}"
                );
            }
        }

        let with_fallback = Map::from_iter([
            ("pointer".to_owned(), Value::String("/x/name".to_owned())),
            ("default".to_owned(), fallback.clone()),
        ]);
        assert_eq!(
            get_typed(&with_fallback, &typed, &context).expect("fallback is returned"),
            fallback
        );
        let without_fallback =
            Map::from_iter([("pointer".to_owned(), Value::String("/x/name".to_owned()))]);
        assert!(get_typed(&without_fallback, &typed, &context).is_err());
        let malformed = Map::from_iter([("pointer".to_owned(), Value::String("/x/01".to_owned()))]);
        assert!(get_typed(&malformed, &typed, &context).is_err());
    }

    /// The walked length must equal serde_json's compact encoding for every value kind,
    /// including escapes, non-ASCII text and every number form.
    #[test]
    fn walked_length_equals_the_compact_encoding() {
        let values = [
            serde_json::json!(null),
            serde_json::json!(true),
            serde_json::json!([]),
            serde_json::json!({}),
            serde_json::json!({"a": [1, -2, 3.5, 1e300, 0.1, 18446744073709551615u64, false]}),
            serde_json::json!({"quote\"key": "tab\t nl\n cr\r bell\u{7} del\u{7f} \\ \u{8}\u{c} é 日本"}),
            serde_json::json!([[[{"x": {"y": [null, "", "\u{0}\u{1f}"]}}]]]),
            serde_json::json!({"meta": {"count": 5000}, "items": [{"id": 1, "tags": ["a", "b"]}]}),
        ];
        for value in values {
            let mut pending = vec![&value];
            let mut walked = 0usize;
            while let Some(value) = pending.pop() {
                walked += match value {
                    Value::Null => 4,
                    Value::Bool(true) => 4,
                    Value::Bool(false) => 5,
                    Value::Number(number) => number_length(number),
                    Value::String(text) => escaped_length(text),
                    Value::Array(items) => {
                        pending.extend(items);
                        2 + items.len().saturating_sub(1)
                    }
                    Value::Object(fields) => {
                        pending.extend(fields.values());
                        2 + fields.len().saturating_sub(1)
                            + fields
                                .keys()
                                .map(|key| escaped_length(key) + 1)
                                .sum::<usize>()
                    }
                };
            }
            assert_eq!(walked, serde_json::to_vec(&value).unwrap().len(), "{value}");
        }
    }

    /// The vector escape counter must agree with the scalar counter and with
    /// serde_json's compact encoding for every byte class, UTF-8 text and the
    /// lengths around the vector threshold and the block sizes.
    #[test]
    fn escaped_length_vector_path_matches_scalar_and_serde_json() {
        use super::super::shared::{escape_extra_vector, ESCAPE_VECTOR_THRESHOLD};

        fn scalar_extra(bytes: &[u8]) -> usize {
            bytes
                .iter()
                .map(|byte| match byte {
                    b'"' | b'\\' | b'\x08' | b'\t' | b'\n' | b'\x0c' | b'\r' => 1,
                    0x00..=0x1f => 5,
                    _ => 0,
                })
                .sum()
        }

        // Every byte class: all ASCII bytes plus multi-byte UTF-8, padded so
        // the vector path engages.
        let mut classes: Vec<u8> = (0x00u8..=0x7fu8).collect();
        classes.extend_from_slice("é 日本\"\\\u{8}\t\n\u{c}\r\u{0}\u{1f}".as_bytes());
        let mut long_classes = classes.clone();
        while long_classes.len() < ESCAPE_VECTOR_THRESHOLD + 33 {
            long_classes.extend_from_slice(&classes);
        }
        // Boundary lengths around the threshold and both block sizes.
        let mut cases = vec![
            String::from(""),
            String::from("\"\\\u{8}\t\n\u{c}\r\u{0}\u{1f}é"),
            "a".repeat(ESCAPE_VECTOR_THRESHOLD - 1),
            "b".repeat(ESCAPE_VECTOR_THRESHOLD),
            "c".repeat(ESCAPE_VECTOR_THRESHOLD + 1),
            "d".repeat(31),
            "e".repeat(32),
            "f".repeat(33),
            "g".repeat(63),
            "h".repeat(64),
            "i".repeat(65),
        ];
        cases.push(String::from_utf8(long_classes).unwrap());
        // A deterministic long mix of quotes, backslashes, controls and UTF-8.
        let mut mixed = String::new();
        for index in 0..4096 {
            mixed.push(match index % 16 {
                0 => '"',
                1 => '\\',
                2 => '\u{8}',
                3 => '\t',
                4 => '\n',
                5 => '\u{c}',
                6 => '\r',
                7 => '\u{0}',
                8 => '\u{1f}',
                9 => 'é',
                10 => '日',
                _ => 'x',
            });
        }
        cases.push(mixed);

        for text in cases {
            let bytes = text.as_bytes();
            let expected = text.len() + scalar_extra(bytes) + 2;
            assert_eq!(escaped_length(&text), expected, "length {text:?}");
            assert_eq!(
                serde_json::to_string(&text).unwrap().len(),
                expected,
                "serde_json {text:?}"
            );
            if let Some(vector) = escape_extra_vector(bytes) {
                assert_eq!(bytes.len() + vector + 2, expected, "vector {text:?}");
            }
        }
    }

    #[test]
    fn stringify_reserves_the_checked_compact_length() {
        let context = ExecutionContext::new(&|| Ok(()));
        let value = serde_json::json!({
            "quotes": "\"\\",
            "control": "\u{1f}",
            "items": [1, 2, 3],
            "large": "x".repeat(10_000),
        });
        let args = Map::from_iter([("value".into(), value.clone())]);
        let Value::String(text) = stringify(&args, &context).expect("stringify succeeds") else {
            panic!("stringify returns text");
        };
        assert_eq!(text, serde_json::to_string(&value).unwrap());
        assert_eq!(text.len(), check_size_and_depth(&value, &context).unwrap());
        assert_eq!(text.capacity(), text.len());
    }

    fn nested_array(wraps: usize) -> Value {
        (0..wraps).fold(Value::Null, |value, _| Value::Array(vec![value]))
    }

    #[test]
    fn map_moves_selected_values_and_preserves_fallback_errors() {
        let context = ExecutionContext::new(&|| Ok(()));
        let document = serde_json::json!([
            {"nested": {"payload": ["large", {"value": 1}]}},
            {"nested": {"payload": ["small"]}},
            {"nested": {"payload": null}}
        ]);
        let args = Map::from_iter([
            ("document".into(), document),
            ("select".into(), Value::String("/nested/payload".into())),
            ("default".into(), serde_json::json!({"fallback": true})),
        ]);
        assert_eq!(
            map(&args, &[], &context).expect("selected values are moved to the result"),
            serde_json::json!([[
                "large",
                {"value": 1}
            ], ["small"], {"fallback": true}])
        );

        let args = Map::from_iter([
            ("document".into(), serde_json::json!([{"present": 1}, {}])),
            ("select".into(), Value::String("/present".into())),
        ]);
        assert_eq!(
            map(&args, &[], &context)
                .expect_err("an absent selection still fails")
                .message,
            "select pointer is absent from array item 1"
        );
    }

    #[test]
    fn filter_moves_matching_items_and_keeps_predicate_errors() {
        let context = ExecutionContext::new(&|| Ok(()));
        let args = Map::from_iter([
            (
                "document".into(),
                serde_json::json!([
                    {"keep": true, "nested": [1, {"x": "large"}]},
                    {"keep": false, "nested": [2]},
                    {"keep": true, "nested": [3]}
                ]),
            ),
            (
                "where".into(),
                serde_json::json!([{"pointer": "/keep", "equals": true}]),
            ),
        ]);
        assert_eq!(
            filter(&args, &[], &context).expect("matching items are moved to the result"),
            serde_json::json!([
                {"keep": true, "nested": [1, {"x": "large"}]},
                {"keep": true, "nested": [3]}
            ])
        );

        let args = Map::from_iter([
            ("document".into(), serde_json::json!([[1], [2]])),
            (
                "where".into(),
                serde_json::json!([{"pointer": "/01", "exists": true}]),
            ),
        ]);
        assert!(filter(&args, &[], &context)
            .expect_err("failed predicate evaluation remains an error")
            .message
            .contains("invalid JSON Pointer array index"));
    }

    #[test]
    fn map_output_limit_is_checked_after_moving_defaults() {
        let context = ExecutionContext::new(&|| Ok(()));
        let args = Map::from_iter([
            ("document".into(), serde_json::json!([{}])),
            ("select".into(), Value::String("/missing".into())),
            ("default".into(), Value::String("x".repeat(MAX_JSON_BYTES))),
        ]);
        assert!(map(&args, &[], &context)
            .expect_err("oversized mapped output is rejected")
            .message
            .contains(&format!("{MAX_JSON_BYTES}-byte output limit")));
    }

    #[test]
    fn map_and_filter_take_120000_items_and_match_the_stdin_path() {
        // Issue #262: the array applets are bounded by output bytes, not a fixed item count.
        let context = ExecutionContext::new(&|| Ok(()));
        let items: Vec<Value> = (0..120_000u64)
            .map(|id| serde_json::json!({"id": id, "name": format!("n{id}"), "keep": id % 2 == 0}))
            .collect();
        let document = serde_json::json!({ "items": items });
        let bytes = serde_json::to_vec(&document).expect("document serializes");

        let from_binding = Map::from_iter([
            ("document".into(), document.clone()),
            ("pointer".into(), Value::String("/items".into())),
            ("select".into(), Value::String("/id".into())),
        ]);
        let from_stdin = Map::from_iter([
            ("pointer".into(), Value::String("/items".into())),
            ("select".into(), Value::String("/id".into())),
        ]);
        let mapped = map(&from_binding, &[], &context).expect("120000 items map");
        assert_eq!(mapped.as_array().map(Vec::len), Some(120_000));
        assert_eq!(
            mapped,
            map(&from_stdin, &bytes, &context).expect("stdin map")
        );
        assert_eq!(mapped[119_999], serde_json::json!(119_999));

        let filter_args = Map::from_iter([
            ("document".into(), document),
            ("pointer".into(), Value::String("/items".into())),
            (
                "where".into(),
                serde_json::json!([{"pointer": "/keep", "equals": true}]),
            ),
        ]);
        let kept = filter(&filter_args, &[], &context).expect("120000 items filter");
        assert_eq!(kept.as_array().map(Vec::len), Some(60_000));
        assert_eq!(
            kept[1],
            serde_json::json!({"id": 2, "name": "n2", "keep": true})
        );
    }

    #[test]
    fn entries_output_is_checked_against_depth_and_size_limits() {
        let context = ExecutionContext::new(&|| Ok(()));
        // The object value sits one level deeper in `[ {"key":..,"value":..} ]`
        // than in the input object, so an input one level below the limit
        // produces an output at the limit, and an input at the limit exceeds it.
        for (wraps, accepted) in [(MAX_DEPTH - 2, true), (MAX_DEPTH - 1, false)] {
            let document = serde_json::json!({"k": nested_array(wraps)});
            check_size_and_depth(&document, &context).expect("input is within the limits");
            let args = Map::from_iter([("document".into(), document)]);
            let result = entries(&args, &[], &context);
            if accepted {
                let output = result.expect("entries output at the depth limit is accepted");
                let get_args = Map::from_iter([
                    ("document".into(), output),
                    ("pointer".into(), Value::String("/0/key".into())),
                ]);
                assert_eq!(
                    get(&get_args, &[], &context).expect("shallow get on entries output"),
                    Value::String("k".into())
                );
            } else {
                assert!(result
                    .expect_err("entries output beyond the depth limit is refused")
                    .message
                    .contains(&format!("{MAX_DEPTH}-level depth limit")),);
            }
        }

        // Wrapping one near-limit field adds `[{"key":"k","value":..}]` overhead
        // beyond the input `{"k":..}` encoding, pushing the output over the size limit.
        let document = serde_json::json!({"k": "x".repeat(MAX_JSON_BYTES - 8)});
        assert_eq!(
            check_size_and_depth(&document, &context).expect("input is within the limits"),
            MAX_JSON_BYTES
        );
        let args = Map::from_iter([("document".into(), document)]);
        assert!(entries(&args, &[], &context)
            .expect_err("entries output beyond the size limit is refused")
            .message
            .contains(&format!("{MAX_JSON_BYTES}-byte limit")),);
    }

    #[test]
    fn get_default_is_checked_against_depth_and_size_limits() {
        let context = ExecutionContext::new(&|| Ok(()));
        let typed = crate::structured::parse(br#"{"present":null}"#).expect("typed JSON parses");
        // Both the absent-pointer and null-selection fallbacks return args.default.
        for pointer in ["/missing", "/present"] {
            for wraps in [MAX_DEPTH, MAX_DEPTH + 1] {
                let default = nested_array(wraps);
                let mut args = Map::from_iter([
                    ("pointer".into(), Value::String(pointer.into())),
                    ("default".into(), default.clone()),
                ]);
                let typed_result = get_typed(&args, &typed, &context);
                args.insert("document".into(), serde_json::json!({"present": null}));
                let result = get(&args, &[], &context);
                if wraps == MAX_DEPTH {
                    assert_eq!(
                        result.expect("default at the depth limit is accepted"),
                        default
                    );
                    assert_eq!(
                        typed_result.expect("typed default at the depth limit is accepted"),
                        default
                    );
                } else {
                    for error in [
                        result.expect_err("default beyond the depth limit is refused"),
                        typed_result.expect_err("typed default beyond the depth limit is refused"),
                    ] {
                        assert!(
                            error
                                .message
                                .contains(&format!("{MAX_DEPTH}-level depth limit")),
                            "{}",
                            error.message
                        );
                    }
                }
            }
        }

        let oversized = Value::String("x".repeat(MAX_JSON_BYTES));
        let mut args = Map::from_iter([
            ("pointer".into(), Value::String("/missing".into())),
            ("default".into(), oversized),
        ]);
        assert!(get_typed(&args, &typed, &context)
            .expect_err("typed default beyond the size limit is refused")
            .message
            .contains(&format!("{MAX_JSON_BYTES}-byte limit")),);
        args.insert("document".into(), serde_json::json!({"present": null}));
        assert!(get(&args, &[], &context)
            .expect_err("default beyond the size limit is refused")
            .message
            .contains(&format!("{MAX_JSON_BYTES}-byte limit")),);
    }

    /// `parse` followed by `get_typed`, with errors rendered as the runtime reports them.
    fn parse_then_get(
        bytes: &[u8],
        pointer: &str,
        default: Option<&Value>,
        context: &ExecutionContext<'_>,
    ) -> Result<Value, String> {
        let typed = crate::structured::parse(bytes).map_err(|error| format!("{error:#}"))?;
        let mut args = Map::from_iter([("pointer".to_owned(), Value::String(pointer.to_owned()))]);
        if let Some(default) = default {
            args.insert("default".to_owned(), default.clone());
        }
        get_typed(&args, &typed, context).map_err(|error| error.to_string())
    }

    fn while_parsing(
        bytes: &[u8],
        pointer: &str,
        default: Option<&Value>,
        context: &ExecutionContext<'_>,
    ) -> Result<Value, String> {
        match get_while_parsing(bytes, pointer, default, context) {
            Ok(result) => result.map_err(|error| error.to_string()),
            Err(error) => Err(format!("{error:#}")),
        }
    }

    /// Both paths must return the same value, or the same error text.
    fn assert_parity(
        bytes: &[u8],
        pointer: &str,
        default: Option<&Value>,
    ) -> Result<Value, String> {
        let context = ExecutionContext::new(&|| Ok(()));
        let expected = parse_then_get(bytes, pointer, default, &context);
        let actual = while_parsing(bytes, pointer, default, &context);
        let shown = String::from_utf8_lossy(&bytes[..bytes.len().min(80)]).into_owned();
        assert_eq!(actual, expected, "pointer {pointer:?} over {shown:?}");
        expected
    }

    fn nested_bytes(depth: usize) -> Vec<u8> {
        let mut bytes = vec![b'['; depth];
        bytes.push(b'0');
        bytes.extend(std::iter::repeat_n(b']', depth));
        bytes
    }

    #[test]
    fn fused_pointer_resolution_matches_parse_then_get() {
        let document = br#"{"a":{"b":[1,{"c":"x"},null]},"n":null,"s":"text","\u00e9":{"\u65e5":true},"z":{"b":2,"a":1}}"#;
        let fallback = Value::String("fallback".to_owned());
        let pointers = [
            "/a/b/1/c",
            "/a",
            "/a/b/0",
            "/a/b/2",
            "/n",
            "/s/x",
            "/é/日",
            "/z",
            "",
            "/a/b/-",
            "/a/b/5",
            "/a/b/01",
            "/a/b/x",
            "/a/b/99999999999999999999999",
            "/a/b/1/c/deeper",
            "/missing",
            "a",
            "/a~2",
        ];
        for pointer in pointers {
            let _ = assert_parity(document, pointer, None);
            let _ = assert_parity(document, pointer, Some(&fallback));
        }
        assert_eq!(
            assert_parity(document, "/a/b/1/c", None),
            Ok(Value::String("x".to_owned()))
        );
        assert_eq!(assert_parity(document, "/n", None), Ok(Value::Null));
        assert_eq!(
            assert_parity(document, "/n", Some(&fallback)),
            Ok(fallback.clone())
        );
        assert_eq!(
            assert_parity(document, "/missing", Some(&fallback)),
            Ok(fallback.clone())
        );
        assert!(assert_parity(document, "/missing", None)
            .unwrap_err()
            .contains("not_found"));
    }

    #[test]
    fn fused_pointer_unescapes_segments_like_the_applet() {
        let document = br#"{"a/b":{"m~n":{"":5}},"x\"y":1}"#;
        assert_eq!(
            assert_parity(document, "/a~1b/m~0n/", None),
            Ok(serde_json::json!(5))
        );
        assert_eq!(
            assert_parity(document, "/x\"y", None),
            Ok(serde_json::json!(1))
        );
        assert_eq!(
            assert_parity(document, "/a~1b/m~0n", None).map(|value| value.to_string()),
            Ok(r#"{"":5}"#.to_owned())
        );
    }

    #[test]
    fn fused_pointer_reports_duplicate_keys_wherever_they_occur() {
        let documents: [&[u8]; 7] = [
            br#"{"a":1,"a":2}"#,
            br#"{"skip":{"x":1,"x":2},"a":1}"#,
            br#"{"a":1,"skip":[{"y":1,"y":2}]}"#,
            br#"{"a":1,"b":2,"a":3}"#,
            br#"{"a":{"x":1,"x":2}}"#,
            br#"{"a":1,"a":2}"#,
            br#"{"x":{"k":1},"x":{"k":1}}"#,
        ];
        for document in documents {
            for pointer in ["/a", "/x", ""] {
                let result = assert_parity(document, pointer, None);
                assert!(
                    result.clone().unwrap_err().contains("duplicate key"),
                    "{pointer:?} over {document:?}: {result:?}"
                );
            }
        }
    }

    #[test]
    fn fused_pointer_reports_malformed_input_and_tails_like_parse() {
        let documents: [&[u8]; 8] = [
            br#"{"a":1} x"#,
            br#"{"a":1,"b":[1,}"#,
            br#"{"a":1"#,
            br#"{"a":1}}"#,
            br#"{"a":1,"b":tru}"#,
            br#"{"a":1,"b":1e400}"#,
            b"",
            b"   ",
        ];
        for document in documents {
            for pointer in ["/a", ""] {
                assert!(assert_parity(document, pointer, None).is_err());
            }
        }
        assert_eq!(
            assert_parity(br#"{"a":1}   "#, "/a", None),
            Ok(serde_json::json!(1))
        );
        assert_eq!(
            assert_parity(b"\xef\xbb\xbf{\"a\":1}", "/a", None),
            Ok(serde_json::json!(1))
        );
    }

    #[test]
    fn fused_pointer_applies_the_depth_limit_as_parse_does() {
        // serde_json's recursion limit (127 nested containers) decides these before the
        // walk measures depth, and the fused walk reports the same error.
        assert!(assert_parity(&nested_bytes(MAX_DEPTH - 1), "", None).is_ok());
        assert!(assert_parity(&nested_bytes(MAX_DEPTH), "", None)
            .unwrap_err()
            .contains("recursion limit"));
        assert!(assert_parity(&nested_bytes(MAX_DEPTH + 1), "", None)
            .unwrap_err()
            .contains("recursion limit"));
        let mut document = br#"{"a":1,"deep":"#.to_vec();
        document.extend(nested_bytes(MAX_DEPTH + 1));
        document.push(b'}');
        assert!(assert_parity(&document, "/a", None)
            .unwrap_err()
            .contains("recursion limit"));
    }

    #[test]
    fn fused_pointer_applies_the_size_limit_to_the_whole_document() {
        let oversized = format!(r#"{{"a":1,"big":"{}"}}"#, "x".repeat(MAX_JSON_BYTES));
        for pointer in ["/a", "/big", ""] {
            assert!(assert_parity(oversized.as_bytes(), pointer, None)
                .unwrap_err()
                .contains(&format!("{MAX_JSON_BYTES}-byte limit")));
        }

        // The limit is the compact encoding, so a document with more raw bytes than the
        // limit is accepted when its compact form fits.
        let mut padded = br#"{"a":1"#.to_vec();
        padded.extend(std::iter::repeat_n(b' ', MAX_JSON_BYTES));
        padded.push(b'}');
        assert_eq!(assert_parity(&padded, "/a", None), Ok(serde_json::json!(1)));

        // Exactly at the compact limit is accepted; one byte more is refused.
        let base = serde_json::to_vec(&serde_json::json!({"a": 1, "big": ""}))
            .expect("base encodes")
            .len();
        let at_limit = format!(r#"{{"a":1,"big":"{}"}}"#, "x".repeat(MAX_JSON_BYTES - base));
        assert!(assert_parity(at_limit.as_bytes(), "/a", None).is_ok());
        let over_limit = format!(
            r#"{{"a":1,"big":"{}"}}"#,
            "x".repeat(MAX_JSON_BYTES - base + 1)
        );
        assert!(assert_parity(over_limit.as_bytes(), "/a", None).is_err());
    }

    #[test]
    fn fused_pointer_orders_parse_size_pointer_and_lookup_errors_like_get_typed() {
        let context = ExecutionContext::new(&|| Ok(()));
        let oversized = format!(r#"{{"a":1,"big":"{}"}}"#, "x".repeat(MAX_JSON_BYTES));
        let fallback = Value::String("fallback".to_owned());
        // Parse errors come before a malformed pointer.
        assert_eq!(
            parse_then_get(br#"{"a":1"#, "a", None, &context),
            while_parsing(br#"{"a":1"#, "a", None, &context)
        );
        assert!(assert_parity(br#"{"a":1"#, "a", None).is_err());
        // A malformed pointer comes before the lookup but after the document checks.
        assert!(assert_parity(br#"{"a":1}"#, "a", None)
            .unwrap_err()
            .contains("must be empty or start with"));
        assert!(assert_parity(oversized.as_bytes(), "a", None)
            .unwrap_err()
            .contains("byte limit"));
        // The size check runs before the default is consulted.
        assert!(
            assert_parity(oversized.as_bytes(), "/missing", Some(&fallback))
                .unwrap_err()
                .contains("byte limit")
        );
        // A default that cannot be returned is refused only when it would be used.
        let deep_default = nested_array(MAX_DEPTH + 1);
        assert!(
            assert_parity(br#"{"a":1}"#, "/missing", Some(&deep_default))
                .unwrap_err()
                .contains("level depth limit")
        );
        assert_eq!(
            assert_parity(br#"{"a":1}"#, "/a", Some(&deep_default)),
            Ok(serde_json::json!(1))
        );
        let oversized_default = Value::String("x".repeat(MAX_JSON_BYTES));
        assert!(
            assert_parity(br#"{"a":null}"#, "/a", Some(&oversized_default))
                .unwrap_err()
                .contains("byte limit")
        );
        // A lookup error through a list is reported, not replaced by the default.
        assert!(assert_parity(br#"{"x":[1]}"#, "/x/01", Some(&fallback))
            .unwrap_err()
            .contains("invalid JSON Pointer array index"));
    }

    #[test]
    fn fused_pointer_checks_cancellation_after_a_successful_parse_only() {
        let cancelled =
            ExecutionContext::new(&|| Err(crate::applets::ExecutionBudgetExceeded::Cancelled));
        let documents: [&[u8]; 2] = [br#"{"a":1}"#, br#"{"a":1"#];
        for bytes in documents {
            assert_eq!(
                while_parsing(bytes, "/a", None, &cancelled),
                parse_then_get(bytes, "/a", None, &cancelled)
            );
        }
        assert!(while_parsing(br#"{"a":1}"#, "/a", None, &cancelled).is_err());
    }

    #[test]
    fn fused_pointer_selects_numbers_and_key_order_like_the_typed_tree() {
        let document =
            br#"{"n":[18446744073709551615,-0,1.0,-2.5e3,-9223372036854775808],"z":{"b":1,"a":2}}"#;
        for pointer in ["/n", "/z", "", "/n/2", "/n/4"] {
            assert!(assert_parity(document, pointer, None).is_ok());
        }
        assert_eq!(
            assert_parity(document, "/z", None).map(|value| value.to_string()),
            Ok(r#"{"a":2,"b":1}"#.to_owned())
        );
    }

    /// The walk's measured size and depth equal the applet's measurement of the same value.
    #[test]
    fn walked_size_and_depth_equal_the_measured_value() {
        let context = ExecutionContext::new(&|| Ok(()));
        let documents: Vec<Vec<u8>> = vec![
            b"null".to_vec(),
            br#"{"a":[1,-2,3.5,1e300,0.1,18446744073709551615,false,{}]}"#.to_vec(),
            br#"{"quote\"key":"tab\t nl\n cr\r bell\u0007 \\ \u0008\u000c \u00e9 \u65e5\u672c"}"#
                .to_vec(),
            br#"[[[{"x":{"y":[null,"","\u0000\u001f"]}}]]]"#.to_vec(),
            br#"{"meta":{"count":5000},"items":[{"id":1,"tags":["a","b"]}]}"#.to_vec(),
            nested_bytes(MAX_DEPTH - 1),
        ];
        for bytes in documents {
            let value: Value = serde_json::from_slice(&bytes).expect("document parses");
            let measured = check_size_and_depth(&value, &context).expect("value is within limits");
            for segments in [Vec::new(), vec!["a".to_owned()]] {
                let walk = crate::structured::walk_pointer(&bytes, &segments)
                    .expect("walk parses the document");
                assert_eq!(walk.encoded_bytes, measured, "{value}");
                assert_eq!(
                    walk.encoded_bytes,
                    serde_json::to_vec(&value).unwrap().len()
                );
            }
        }
        let walk = crate::structured::walk_pointer(&nested_bytes(MAX_DEPTH - 1), &[])
            .expect("walk parses the document");
        assert_eq!(walk.max_depth, MAX_DEPTH - 1);
    }

    /// Runs `json.map` or `json.filter` over `typed` on both paths. The converted path gets
    /// the document as a serde tree, as the runtime passes it without a typed parameter.
    /// Returns the converted outcome, then the typed one, as the runtime reports them.
    fn applet_both_ways(
        applet: &str,
        args: &Map<String, Value>,
        typed: &TypedValue,
        context: &ExecutionContext<'_>,
    ) -> (Result<Value, String>, Result<Value, String>) {
        let mut converted_args = args.clone();
        converted_args.insert(
            "document".to_owned(),
            crate::structured::to_json(typed).expect("document converts"),
        );
        let (converted, typed_result) = match applet {
            "json.map" => (
                map(&converted_args, &[], context),
                map_typed(args, typed, context),
            ),
            "json.filter" => (
                filter(&converted_args, &[], context),
                filter_typed(args, typed, context),
            ),
            other => panic!("{other} has no typed path"),
        };
        (
            converted.map_err(|error| error.to_string()),
            typed_result.map_err(|error| error.to_string()),
        )
    }

    /// The same document as the runtime may bind it: parsed into the typed tree, and built
    /// from a serde tree.
    fn typed_forms(bytes: &[u8]) -> [TypedValue; 2] {
        let json: Value = serde_json::from_slice(bytes).expect("document is JSON");
        [
            crate::structured::parse(bytes).expect("typed parse succeeds"),
            crate::structured::from_json(json),
        ]
    }

    fn argument_objects(values: Vec<Value>) -> Vec<Map<String, Value>> {
        values
            .into_iter()
            .map(|value| value.as_object().cloned().expect("arguments are an object"))
            .collect()
    }

    fn map_arguments() -> Vec<Map<String, Value>> {
        argument_objects(vec![
            serde_json::json!({"select": "/id"}),
            serde_json::json!({"pointer": "/items", "select": "/id"}),
            serde_json::json!({"pointer": "/items", "select": "/tags/0"}),
            serde_json::json!({"pointer": "/items", "select": "/name", "default": "none"}),
            serde_json::json!({"select": "/v", "default": 0}),
            serde_json::json!({"select": "/missing"}),
            serde_json::json!({"select": "/missing", "default": null}),
            serde_json::json!({"select": ""}),
            serde_json::json!({"select": "/0"}),
            serde_json::json!({"select": "/a~1b"}),
            serde_json::json!({"select": "/ok", "default": {"x": [1, 2.5]}}),
            serde_json::json!({"select": "/n"}),
            serde_json::json!({"pointer": "/items/01", "select": "/id"}),
            serde_json::json!({"pointer": "items", "select": "/id"}),
            serde_json::json!({"pointer": "/missing/x", "select": "/id"}),
            serde_json::json!({"pointer": "/n", "select": "/id"}),
            serde_json::json!({"pointer": "/items/-", "select": "/id"}),
            serde_json::json!({"select": 5}),
            serde_json::json!({}),
        ])
    }

    fn filter_arguments() -> Vec<Map<String, Value>> {
        argument_objects(vec![
            serde_json::json!({"where": []}),
            serde_json::json!({"where": [{"pointer": "/ok", "equals": true}]}),
            serde_json::json!({"where": [{"pointer": "/name", "exists": false}]}),
            serde_json::json!({"where": [{"pointer": "/tags/0", "exists": true}]}),
            serde_json::json!({"where": [{"pointer": "/v", "equals": 1.5}]}),
            serde_json::json!({"where": [{"pointer": "/v", "equals": 1}]}),
            serde_json::json!({"where": [{"pointer": "/id", "not_equals": 1}]}),
            serde_json::json!({"where": [{"pointer": "/k", "type": "number"}]}),
            serde_json::json!({"where": [{"pointer": "/n", "type": "number"}]}),
            serde_json::json!({"where": [{"pointer": "/0", "type": "string"}]}),
            serde_json::json!({"where": [{"equals": {"a": 1}}]}),
            serde_json::json!({"where": [{"equals": null}]}),
            serde_json::json!({"where": [{"pointer": "/tags/x", "exists": true}]}),
            serde_json::json!({"where": [{"pointer": "/tags/01", "exists": true}]}),
            serde_json::json!({"where": [{"pointer": "bad", "exists": true}]}),
            serde_json::json!({"where": "nope"}),
            serde_json::json!({}),
            serde_json::json!({"where": [{"pointer": "/ok"}]}),
            serde_json::json!({"where": [{"exists": true}, {"pointer": "/id", "exists": "yes"}]}),
            serde_json::json!({"where": [{"pointer": "/id", "type": "bogus"}]}),
            serde_json::json!({"pointer": "/items", "where": [{"pointer": "/ok", "equals": true}]}),
            serde_json::json!({"pointer": "/missing", "where": []}),
            serde_json::json!({"pointer": "/items/01", "where": []}),
            serde_json::json!({"pointer": "/n", "where": [{"exists": true}]}),
            serde_json::json!({"where": vec![serde_json::json!({"exists": true}); MAX_FILTER_CLAUSES + 1]}),
        ])
    }

    /// Documents with edge shapes: empty containers, duplicate-looking and unusual keys,
    /// numbers the typed tree and serde represent differently, and escapes.
    const PARITY_DOCUMENTS: [&str; 11] = [
        r#"[]"#,
        r#"{}"#,
        r#"[{}]"#,
        r#"{"items":[]}"#,
        r#"{"items":[{"id":1,"name":"a","tags":["x","y"],"v":1.5,"ok":true},{"id":2,"name":null,"tags":[],"v":-0.0,"ok":false}],"n":5}"#,
        r#"{"a":1,"a ":2,"":3,"A":4,"a/b":5,"a~b":6,"0":7,"-":8,"é":9,"é":10,"ok":{"a":1}}"#,
        r#"[{"0":"zero","1":"one"},["a","b"],"s",7,null,true]"#,
        r#"{"items":[{"n":18446744073709551615},{"n":-9223372036854775808},{"n":9223372036854775807},{"n":1e2},{"n":-0},{"n":-0.0},{"n":1E-7},{"n":0.1},{"n":2.5e300}]}"#,
        r#"{"items":[{"k":"\u0000 nul"},{"k":"tab\tquote\"back\\slash"},{"k":"😀"}]}"#,
        r#"{"items":[{"k":1},{"k":1.0},{"k":"1"},{"k":[1]},{"k":{"1":1}}]}"#,
        r#"{"items":[{"id":1,"tags":["a"]},{"name":"x","tags":[],"ok":false},{"id":3,"tags":{"0":"object"}}],"n":"text"}"#,
    ];

    #[test]
    fn typed_map_and_filter_match_the_converted_path_on_every_shape() {
        let context = ExecutionContext::new(&|| Ok(()));
        let mut successes = 0usize;
        let mut failures = 0usize;
        for bytes in PARITY_DOCUMENTS {
            for typed in typed_forms(bytes.as_bytes()) {
                for (applet, arguments) in [
                    ("json.map", map_arguments()),
                    ("json.filter", filter_arguments()),
                ] {
                    for args in arguments {
                        let (converted, typed_result) =
                            applet_both_ways(applet, &args, &typed, &context);
                        assert_eq!(typed_result, converted, "{applet} {args:?} over {}", bytes);
                        if converted.is_ok() {
                            successes += 1;
                        } else {
                            failures += 1;
                        }
                    }
                }
            }
        }
        assert!(successes > 0 && failures > 0, "both outcomes are covered");
    }

    #[test]
    fn typed_map_and_filter_match_the_converted_path_on_a_120000_item_array() {
        let context = ExecutionContext::new(&|| Ok(()));
        let items: Vec<Value> = (0..120_000u64)
            .map(|index| {
                serde_json::json!({
                    "id": index,
                    "name": format!("n{index}"),
                    "tags": ["a", "b"],
                    "v": index as f64 * 1.5,
                })
            })
            .collect();
        let typed = crate::structured::from_json(serde_json::json!({"items": items}));
        // Each case names the applet, its arguments and the length of its result.
        let cases = [
            (
                "json.map",
                serde_json::json!({"pointer": "/items", "select": "/id"}),
                120_000,
            ),
            (
                "json.map",
                serde_json::json!({"pointer": "/items", "select": "/tags/1"}),
                120_000,
            ),
            (
                "json.map",
                serde_json::json!({"pointer": "/items", "select": "/missing", "default": 0}),
                120_000,
            ),
            (
                "json.filter",
                serde_json::json!({"pointer": "/items", "where": [{"pointer": "/id", "equals": 119_999}]}),
                1,
            ),
            (
                "json.filter",
                serde_json::json!({"pointer": "/items", "where": [
                    {"pointer": "/name", "exists": true},
                    {"pointer": "/v", "type": "number"}
                ]}),
                120_000,
            ),
            (
                "json.filter",
                serde_json::json!({"pointer": "/items", "where": [{"pointer": "/tags/0", "equals": "a"}]}),
                120_000,
            ),
        ];
        for (applet, value, length) in cases {
            let args = value.as_object().cloned().expect("arguments are an object");
            let (converted, typed_result) = applet_both_ways(applet, &args, &typed, &context);
            assert_eq!(typed_result, converted, "{applet} {args:?}");
            let result = converted.expect("the 120000-item case succeeds");
            assert_eq!(
                result.as_array().map(Vec::len),
                Some(length),
                "{applet} {args:?}"
            );
        }
    }

    #[test]
    fn typed_map_and_filter_report_the_converted_paths_errors() {
        let context = ExecutionContext::new(&|| Ok(()));
        let typed =
            crate::structured::parse(br#"{"items":[{"id":1,"tags":["a"]},{"name":"x"}],"n":5}"#)
                .expect("typed JSON parses");
        let cases = [
            (
                "json.map",
                serde_json::json!({"pointer": "/items", "select": "/id"}),
                "select pointer is absent from array item 1",
            ),
            (
                "json.map",
                serde_json::json!({"pointer": "/n", "select": "/id"}),
                "the selected JSON value must be an array",
            ),
            (
                "json.map",
                serde_json::json!({"pointer": "/missing", "select": "/id"}),
                "the selected JSON value must be an array",
            ),
            (
                "json.map",
                serde_json::json!({"pointer": "/items/01", "select": "/id"}),
                "invalid JSON Pointer array index",
            ),
            (
                "json.map",
                serde_json::json!({"pointer": "items", "select": "/id"}),
                "JSON Pointer must be empty or start with '/'",
            ),
            (
                "json.filter",
                serde_json::json!({"pointer": "/items", "where": [{"pointer": "/id", "type": "bogus"}]}),
                "must be null, boolean, number, string, array, or object",
            ),
            (
                "json.filter",
                serde_json::json!({"pointer": "/items", "where": [{"pointer": "/tags/01", "exists": true}]}),
                "invalid JSON Pointer array index",
            ),
            (
                "json.filter",
                serde_json::json!({"pointer": "/n"}),
                "the selected JSON value must be an array",
            ),
            (
                "json.filter",
                serde_json::json!({"pointer": "/items"}),
                "args.where must be an array of predicate objects",
            ),
            (
                "json.filter",
                serde_json::json!({"pointer": "/items", "where": [{"exists": true}, {"pointer": "/id", "exists": "yes"}]}),
                "args.where[1].exists must be a boolean",
            ),
        ];
        for (applet, value, expected) in cases {
            let args = value.as_object().cloned().expect("arguments are an object");
            let (converted, typed_result) = applet_both_ways(applet, &args, &typed, &context);
            assert_eq!(typed_result, converted, "{applet} {args:?}");
            let error = converted.expect_err("the case is refused");
            assert!(
                error.contains(expected),
                "{error} does not contain {expected}"
            );
        }

        // A document that is both too deep and given a malformed pointer reports the depth
        // first, on both paths, as the converted path checks the document before the pointer.
        let too_deep =
            (0..=MAX_DEPTH).fold(TypedValue::Null, |value, _| TypedValue::List(vec![value]));
        let args = Map::from_iter([("pointer".to_owned(), Value::String("x".to_owned()))]);
        let (converted, typed_result) = applet_both_ways("json.map", &args, &too_deep, &context);
        assert_eq!(typed_result, converted);
        assert!(converted
            .expect_err("deep JSON is refused")
            .contains("depth limit"));
        let (converted, typed_result) = applet_both_ways("json.filter", &args, &too_deep, &context);
        assert_eq!(typed_result, converted);
        assert!(converted
            .expect_err("deep JSON is refused")
            .contains("depth limit"));
    }

    /// The typed tree and serde agree on every edge number that JSON text can hold, so
    /// the converted path and the typed path see the same values.
    #[test]
    fn typed_numbers_at_the_edges_match_the_converted_path() {
        let context = ExecutionContext::new(&|| Ok(()));
        let literals = [
            "18446744073709551615",
            "-9223372036854775808",
            "9223372036854775807",
            "1e2",
            "-0",
            "-0.0",
            "1E-7",
            "0.1",
            "2.5e300",
            "1.0",
            "100",
        ];
        for literal in literals {
            let bytes = format!(r#"{{"items":[{{"n":{literal}}},{{"n":100}}]}}"#);
            let json: Value = serde_json::from_str(&bytes).expect("literal is JSON");
            for typed in typed_forms(bytes.as_bytes()) {
                assert_eq!(
                    crate::structured::to_json(&typed).expect("document converts"),
                    json,
                    "typed tree for {literal}"
                );
                let number = json["items"][0]["n"].clone();
                for (applet, value) in [
                    (
                        "json.filter",
                        serde_json::json!({"pointer": "/items", "where": [{"pointer": "/n", "equals": number}]}),
                    ),
                    (
                        "json.filter",
                        serde_json::json!({"pointer": "/items", "where": [{"pointer": "/n", "not_equals": 100}]}),
                    ),
                    (
                        "json.filter",
                        serde_json::json!({"pointer": "/items", "where": [{"pointer": "/n", "type": "number"}]}),
                    ),
                    (
                        "json.map",
                        serde_json::json!({"pointer": "/items", "select": "/n"}),
                    ),
                ] {
                    let args = value.as_object().cloned().expect("arguments are an object");
                    let (converted, typed_result) =
                        applet_both_ways(applet, &args, &typed, &context);
                    assert_eq!(typed_result, converted, "{applet} {args:?} for {literal}");
                    assert!(converted.is_ok(), "{literal}");
                }
            }
        }
    }

    #[test]
    fn take_pointer_moves_subtrees_without_cloning_and_leaves_null() {
        let payload = "x".repeat(64 * 1024);
        let mut document = serde_json::json!({
            "nested": {"items": [1, {"big": payload}]},
            "keep": true
        });
        let payload_ptr = document["nested"]["items"][1]["big"]
            .as_str()
            .unwrap()
            .as_ptr();
        let moved = take_pointer(
            &mut document,
            &[
                "nested".to_owned(),
                "items".to_owned(),
                "1".to_owned(),
                "big".to_owned(),
            ],
        )
        .expect("pointer resolves");
        let Value::String(moved_str) = moved else {
            panic!("expected string payload");
        };
        assert_eq!(moved_str.as_ptr(), payload_ptr);
        assert_eq!(document["nested"]["items"][1]["big"], Value::Null);
        assert_eq!(document["keep"], Value::Bool(true));

        assert_eq!(take_pointer(&mut document, &["missing".to_owned()]), None);
        assert_eq!(
            take_pointer(
                &mut document,
                &["nested".to_owned(), "items".to_owned(), "name".to_owned()]
            ),
            None
        );
        assert_eq!(
            take_pointer(
                &mut document,
                &["nested".to_owned(), "items".to_owned(), "-".to_owned()]
            ),
            None
        );
        assert_eq!(
            take_pointer(
                &mut document,
                &["nested".to_owned(), "items".to_owned(), "01".to_owned()]
            ),
            None
        );
        assert_eq!(
            take_pointer(
                &mut document,
                &["nested".to_owned(), "items".to_owned(), "9".to_owned()]
            ),
            None
        );

        let root = take_pointer(&mut document, &[]).expect("root pointer resolves");
        assert_eq!(document, Value::Null);
        assert_eq!(root["keep"], Value::Bool(true));
    }

    #[test]
    fn owned_fast_paths_move_large_string_buffers_in_place() {
        let context = ExecutionContext::new(&|| Ok(()));

        // get_from_pointers_owned
        let s = "g".repeat(32 * 1024);
        let mut doc = serde_json::json!({"n": null, "target": s});
        let ptr = doc["target"].as_str().unwrap().as_ptr();
        let args = Map::from_iter([(
            "pointers".to_owned(),
            serde_json::json!(["/missing", "/n", "/target", "/target"]),
        )]);
        let Some(Value::String(got)) = get_from_pointers_owned(&mut doc, &args).unwrap() else {
            panic!("expected string");
        };
        assert_eq!(got.as_ptr(), ptr);

        // map_owned
        let s = "m".repeat(32 * 1024);
        let doc = serde_json::json!({"items": [{"v": s}, {"v": null}]});
        let ptr = doc["items"][0]["v"].as_str().unwrap().as_ptr();
        let args = Map::from_iter([
            ("pointer".to_owned(), Value::String("/items".to_owned())),
            ("select".to_owned(), Value::String("/v".to_owned())),
            ("default".to_owned(), Value::String("fallback".to_owned())),
        ]);
        let mapped = map_owned(&args, doc, &context).unwrap();
        let Value::String(first) = &mapped[0] else {
            panic!("expected string");
        };
        assert_eq!(first.as_ptr(), ptr);
        assert_eq!(mapped[1], Value::String("fallback".to_owned()));

        // filter_owned
        let s = "f".repeat(32 * 1024);
        let doc =
            serde_json::json!({"items": [{"keep": true, "v": s}, {"keep": false, "v": "drop"}]});
        let ptr = doc["items"][0]["v"].as_str().unwrap().as_ptr();
        let args = Map::from_iter([
            ("pointer".to_owned(), Value::String("/items".to_owned())),
            (
                "where".to_owned(),
                serde_json::json!([{"pointer": "/keep", "equals": true}]),
            ),
        ]);
        let filtered = filter_owned(&args, doc, &context).unwrap();
        let Value::String(kept) = &filtered[0]["v"] else {
            panic!("expected string");
        };
        assert_eq!(kept.as_ptr(), ptr);

        // pick_owned
        let s = "p".repeat(32 * 1024);
        let doc = serde_json::json!({"a": s, "b": "drop"});
        let ptr = doc["a"].as_str().unwrap().as_ptr();
        let args = Map::from_iter([("keys".to_owned(), serde_json::json!(["a", "a", "missing"]))]);
        let picked = pick_owned(&args, doc, &context).unwrap();
        let Value::String(picked_s) = &picked["a"] else {
            panic!("expected string");
        };
        assert_eq!(picked_s.as_ptr(), ptr);

        // omit_owned
        let s = "o".repeat(32 * 1024);
        let doc = serde_json::json!({"a": s, "b": "drop"});
        let ptr = doc["a"].as_str().unwrap().as_ptr();
        let args = Map::from_iter([("keys".to_owned(), serde_json::json!(["b", "b", "missing"]))]);
        let omitted = omit_owned(&args, doc, &context).unwrap();
        let Value::String(omitted_s) = &omitted["a"] else {
            panic!("expected string");
        };
        assert_eq!(omitted_s.as_ptr(), ptr);

        // unique_by_owned
        let s = "u".repeat(32 * 1024);
        let doc = serde_json::json!([{"k": 1, "v": s}, {"k": 1.0, "v": "dup"}]);
        let ptr = doc[0]["v"].as_str().unwrap().as_ptr();
        let args = Map::from_iter([("pointer".to_owned(), Value::String("/k".to_owned()))]);
        let unique = unique_by_owned(&args, doc, &context).unwrap();
        assert_eq!(unique.as_array().map(Vec::len), Some(1));
        let Value::String(unique_s) = &unique[0]["v"] else {
            panic!("expected string");
        };
        assert_eq!(unique_s.as_ptr(), ptr);

        // group_by_owned
        let s = "r".repeat(32 * 1024);
        let doc = serde_json::json!([{"k": "a", "v": s}, {"k": "b", "v": "other"}]);
        let ptr = doc[0]["v"].as_str().unwrap().as_ptr();
        let args = Map::from_iter([("pointer".to_owned(), Value::String("/k".to_owned()))]);
        let grouped = group_by_owned(&args, doc, &context).unwrap();
        let Value::String(grouped_s) = &grouped[0][0]["v"] else {
            panic!("expected string");
        };
        assert_eq!(grouped_s.as_ptr(), ptr);

        // sort_by_owned
        let s = "s".repeat(32 * 1024);
        let doc = serde_json::json!([{"k": 2, "v": "second"}, {"k": 1, "v": s}]);
        let ptr = doc[1]["v"].as_str().unwrap().as_ptr();
        let args = Map::from_iter([
            ("pointer".to_owned(), Value::String("/k".to_owned())),
            ("numeric".to_owned(), Value::Bool(true)),
        ]);
        let sorted = sort_by_owned(&args, doc, &context).unwrap();
        let Value::String(sorted_s) = &sorted[0]["v"] else {
            panic!("expected string");
        };
        assert_eq!(sorted_s.as_ptr(), ptr);
    }

    #[test]
    fn owned_map_and_filter_match_borrowed_errors_and_output_limits() {
        let context = ExecutionContext::new(&|| Ok(()));

        // map_owned malformed index error
        let doc = serde_json::json!({"items": [[1], [2]]});
        let args = Map::from_iter([
            ("pointer".to_owned(), Value::String("/items".to_owned())),
            ("select".to_owned(), Value::String("/01".to_owned())),
        ]);
        let mut borrowed_args = args.clone();
        borrowed_args.insert("document".to_owned(), doc.clone());
        assert_eq!(
            map_owned(&args, doc, &context).unwrap_err().to_string(),
            map(&borrowed_args, &[], &context).unwrap_err().to_string()
        );

        // map_owned output size limit
        let doc = serde_json::json!([{}]);
        let args = Map::from_iter([
            ("select".to_owned(), Value::String("/missing".to_owned())),
            (
                "default".to_owned(),
                Value::String("x".repeat(MAX_JSON_BYTES)),
            ),
        ]);
        let mut borrowed_args = args.clone();
        borrowed_args.insert("document".to_owned(), doc.clone());
        assert_eq!(
            map_owned(&args, doc, &context).unwrap_err().to_string(),
            map(&borrowed_args, &[], &context).unwrap_err().to_string()
        );

        // filter_owned predicate error
        let doc = serde_json::json!([[1], [2]]);
        let args = Map::from_iter([(
            "where".to_owned(),
            serde_json::json!([{"pointer": "/01", "exists": true}]),
        )]);
        let mut borrowed_args = args.clone();
        borrowed_args.insert("document".to_owned(), doc.clone());
        assert_eq!(
            filter_owned(&args, doc, &context).unwrap_err().to_string(),
            filter(&borrowed_args, &[], &context)
                .unwrap_err()
                .to_string()
        );
    }

    #[test]
    fn fused_value_type_matches_document_path_across_types_and_errors() {
        let context = ExecutionContext::new(&|| Ok(()));
        let raw = br#"{"n":null,"b":true,"f":false,"i":42,"d":3.5,"s":"hello","a":[1,{"k":2}],"o":{"x":1},"a/b":{"c~d":9}}"#;
        let doc: Value = serde_json::from_slice(raw).expect("valid JSON");
        let text = std::str::from_utf8(raw).expect("utf8");

        let cases = [
            ("", Ok(Value::String("object".to_owned()))),
            ("/n", Ok(Value::String("null".to_owned()))),
            ("/b", Ok(Value::String("boolean".to_owned()))),
            ("/f", Ok(Value::String("boolean".to_owned()))),
            ("/i", Ok(Value::String("number".to_owned()))),
            ("/d", Ok(Value::String("number".to_owned()))),
            ("/s", Ok(Value::String("string".to_owned()))),
            ("/a", Ok(Value::String("array".to_owned()))),
            ("/a/0", Ok(Value::String("number".to_owned()))),
            ("/a/1", Ok(Value::String("object".to_owned()))),
            ("/o", Ok(Value::String("object".to_owned()))),
            ("/a~1b/c~0d", Ok(Value::String("number".to_owned()))),
        ];

        for (pointer, expected) in cases {
            let stdin_args =
                Map::from_iter([("pointer".to_owned(), Value::String(pointer.into()))]);
            let mut text_args = stdin_args.clone();
            text_args.insert("text".to_owned(), Value::String(text.to_owned()));
            let mut doc_args = stdin_args.clone();
            doc_args.insert("document".to_owned(), doc.clone());

            let from_stdin = value_type(&stdin_args, raw, &context).map_err(|e| e.to_string());
            let from_text = value_type(&text_args, &[], &context).map_err(|e| e.to_string());
            let from_doc = value_type(&doc_args, &[], &context).map_err(|e| e.to_string());
            let want = expected.map_err(|e: AppletError| e.to_string());

            assert_eq!(from_stdin, want, "stdin pointer {pointer:?}");
            assert_eq!(from_text, want, "text pointer {pointer:?}");
            assert_eq!(from_doc, want, "doc pointer {pointer:?}");
        }

        // Absent, invalid array index, invalid pointer, duplicate key, malformed tail, limits.
        for pointer in ["/missing", "/a/5", "/a/-", "/a/x", "/a/01", "bad", "/a~2"] {
            let stdin_args =
                Map::from_iter([("pointer".to_owned(), Value::String(pointer.into()))]);
            let mut doc_args = stdin_args.clone();
            doc_args.insert("document".to_owned(), doc.clone());
            assert_eq!(
                value_type(&stdin_args, raw, &context).map_err(|e| e.to_string()),
                value_type(&doc_args, &[], &context).map_err(|e| e.to_string()),
                "pointer {pointer:?}"
            );
        }

        let dup = br#"{"keep":{"x":1},"skip":{"d":1,"d":2}}"#;
        let args = Map::from_iter([("pointer".to_owned(), Value::String("/keep".into()))]);
        assert!(value_type(&args, dup, &context)
            .unwrap_err()
            .message
            .contains("duplicate key"));

        assert!(value_type(&args, br#"{"keep":1} trailing"#, &context)
            .unwrap_err()
            .message
            .contains("stdin is not valid JSON"));

        let too_deep = nested_bytes(MAX_DEPTH + 1);
        let root_args = Map::from_iter([("pointer".to_owned(), Value::String(String::new()))]);
        assert!(value_type(&root_args, &too_deep, &context)
            .unwrap_err()
            .message
            .contains("recursion limit"));

        let oversized = format!(r#"{{"keep":1,"big":"{}"}}"#, "x".repeat(MAX_JSON_BYTES));
        assert!(value_type(&args, oversized.as_bytes(), &context)
            .unwrap_err()
            .message
            .contains(&format!("{MAX_JSON_BYTES}-byte limit")));

        // Cancellation is honored.
        let cancelled =
            ExecutionContext::new(&|| Err(crate::applets::ExecutionBudgetExceeded::Cancelled));
        assert!(value_type(&args, raw, &cancelled).is_err());

        // Document errors take precedence over malformed pointer arguments.
        let bad_ptr = Map::from_iter([("pointer".to_owned(), Value::String("bad".into()))]);
        assert!(value_type(&bad_ptr, br#"{"a":1"#, &context)
            .unwrap_err()
            .message
            .contains("stdin is not valid JSON"));
    }

    #[test]
    fn fused_multi_pointer_and_has_match_document_path_across_edge_cases() {
        let context = ExecutionContext::new(&|| Ok(()));
        let raw = br#"{"c":"third","b":{"x":1,"y":[10,null,30]},"a":null,"p/q":{"r~s":7}}"#;
        let doc: Value = serde_json::from_slice(raw).expect("valid JSON");
        let text = std::str::from_utf8(raw).expect("utf8");
        let fallback = Value::String("fallback".to_owned());

        let pointer_lists = [
            serde_json::json!([]),
            serde_json::json!(["/missing"]),
            serde_json::json!(["/a"]),
            serde_json::json!(["/a", "/missing"]),
            serde_json::json!(["/missing", "/a"]),
            serde_json::json!(["/a", "/b/x"]),
            serde_json::json!(["/b/x", "/c"]),
            serde_json::json!(["/b/y/1", "/b/y/2"]),
            serde_json::json!(["/b/y/01", "/c"]),
            serde_json::json!(["/c", "/b/y/01"]),
            serde_json::json!(["/a", "/b/y/01"]),
            serde_json::json!(["/b/x", "/b"]),
            serde_json::json!(["/b", "/b/x"]),
            serde_json::json!(["/b/y/1", "/b"]),
            serde_json::json!(["/b/y/01", "/b"]),
            serde_json::json!(["/b", "/b"]),
            serde_json::json!(["/a", "/a"]),
            serde_json::json!(["", "/b/y/01"]),
            serde_json::json!(["/b/y/01", ""]),
            serde_json::json!(["/p~1q/r~0s", "/c"]),
            serde_json::json!(["/b/y/name", "/b/y/-", "/b/y/0"]),
            serde_json::json!(["/b/y/99", "/c"]),
        ];

        for pointers in pointer_lists {
            for default in [None, Some(fallback.clone())] {
                let mut stdin_args = Map::from_iter([("pointers".to_owned(), pointers.clone())]);
                if let Some(default) = &default {
                    stdin_args.insert("default".to_owned(), default.clone());
                }
                let mut text_args = stdin_args.clone();
                text_args.insert("text".to_owned(), Value::String(text.to_owned()));
                let mut doc_args = stdin_args.clone();
                doc_args.insert("document".to_owned(), doc.clone());

                let from_doc = get(&doc_args, &[], &context).map_err(|e| e.to_string());
                let from_stdin = get(&stdin_args, raw, &context).map_err(|e| e.to_string());
                let from_text = get(&text_args, &[], &context).map_err(|e| e.to_string());

                assert_eq!(
                    from_stdin, from_doc,
                    "stdin pointers={pointers} default={default:?}"
                );
                assert_eq!(
                    from_text, from_doc,
                    "text pointers={pointers} default={default:?}"
                );
            }
        }

        // Duplicate keys in skipped branches still fail for multi-pointer get and has.
        let dup = br#"{"a":1,"skip":{"x":1,"x":2}}"#;
        let multi_args =
            Map::from_iter([("pointers".to_owned(), serde_json::json!(["/a", "/skip"]))]);
        assert!(get(&multi_args, dup, &context)
            .unwrap_err()
            .message
            .contains("duplicate key"));
        let has_args = Map::from_iter([("path".to_owned(), Value::String("/a".into()))]);
        assert!(has(&has_args, dup, &context)
            .unwrap_err()
            .message
            .contains("duplicate key"));

        // json.has over stdin, text, and document agree on null, missing, escaped, and invalid.
        for path in [
            "",
            "/a",
            "/b/y/1",
            "/b/y/2",
            "/b/y/3",
            "/b/y/-",
            "/b/y/name",
            "/b/y/01",
            "/p~1q/r~0s",
            "/missing",
            "bad",
            "/a~2",
        ] {
            let stdin_args = Map::from_iter([("path".to_owned(), Value::String(path.into()))]);
            let mut text_args = stdin_args.clone();
            text_args.insert("text".to_owned(), Value::String(text.to_owned()));
            let mut doc_args = stdin_args.clone();
            doc_args.insert("document".to_owned(), doc.clone());

            let from_doc = has(&doc_args, &[], &context).map_err(|e| e.to_string());
            let from_stdin = has(&stdin_args, raw, &context).map_err(|e| e.to_string());
            let from_text = has(&text_args, &[], &context).map_err(|e| e.to_string());
            assert_eq!(from_stdin, from_doc, "has stdin path={path:?}");
            assert_eq!(from_text, from_doc, "has text path={path:?}");
        }
    }
}
