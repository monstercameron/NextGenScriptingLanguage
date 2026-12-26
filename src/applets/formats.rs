//! First-class data format helpers for JSONL, TSV, and env serialization.
//!
//! All three follow the repository's shared format policy:
//! - One leading UTF-8 BOM (`\xef\xbb\xbf`) is stripped on parse.
//! - Both LF and CRLF line endings are accepted on parse.
//! - Invalid UTF-8, disallowed control characters, duplicate keys/headers, and
//!   malformed records fail closed without guessing types.
//! - Work is bounded by the shared size, item, column, cell, and depth limits
//!   and checks cooperative cancellation checkpoints.

use super::{checkpoint_work, invalid, AppletError, ExecutionContext};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashSet};

const MAX_BYTES: usize = super::shared::MAX_BYTES;
const MAX_ITEMS: usize = super::list::ITEM_LIMIT;
const MAX_TSV_COLUMNS: usize = 16_384;
const MAX_TSV_CELLS: usize = 1_000_000;

/// Characters that `env.load` refuses in unquoted values.
const ENV_UNQUOTED_REFUSED: &[char] = &[
    '$', '`', '\\', '"', '\'', '(', ')', ';', '&', '|', '<', '>', '*', '?', '[', ']', '{', '}',
    '~', '!', '#',
];

/// Parse newline-delimited JSON (JSONL/NDJSON) into a JSON array of values.
///
/// Strips one leading UTF-8 BOM on the document, accepts LF and CRLF line
/// endings, skips blank lines, rejects duplicate object keys, and rejects a
/// BOM on subsequent lines.
pub(super) fn jsonl_parse(
    args: &Map<String, Value>,
    input: &[u8],
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let bytes = match args.get("text") {
        Some(Value::String(text)) => text.as_bytes(),
        Some(_) => return Err(invalid("args.text must be a string")),
        None => input,
    };
    let bytes = crate::structured::strip_utf8_bom(bytes);
    if bytes.len() > MAX_BYTES {
        return Err(invalid(format!(
            "JSONL input exceeds the {MAX_BYTES}-byte limit"
        )));
    }
    let text = std::str::from_utf8(bytes)
        .map_err(|error| invalid(format!("JSONL input is not valid UTF-8: {error}")))?;
    let mut records = Vec::new();
    for (index, raw) in text.split('\n').enumerate() {
        checkpoint_work(context, index)?;
        let line_no = index + 1;
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if line.starts_with('\u{feff}') || trimmed.starts_with('\u{feff}') {
            return Err(invalid(format!(
                "jsonl line {line_no}: unexpected UTF-8 BOM after start of input"
            )));
        }
        if records.len() >= MAX_ITEMS {
            return Err(invalid(format!(
                "JSONL input exceeds the {MAX_ITEMS}-item limit"
            )));
        }
        let value = crate::structured::parse_json_value(trimmed.as_bytes())
            .map_err(|error| invalid(format!("jsonl line {line_no}: {error:#}")))?;
        records.push(value);
    }
    let result = Value::Array(records);
    super::shared::check_size_and_depth(&result, context)?;
    Ok(result)
}

/// Serialize a JSON array as compact, LF-terminated JSONL lines.
pub(super) fn jsonl_stringify(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let value = args
        .get("value")
        .ok_or_else(|| invalid("args.value is required"))?;
    let items = value
        .as_array()
        .ok_or_else(|| invalid("args.value must be a JSON array"))?;
    if items.len() > MAX_ITEMS {
        return Err(invalid(format!(
            "JSONL value exceeds the {MAX_ITEMS}-item limit"
        )));
    }
    super::shared::check_size_and_depth(value, context)?;
    let mut output = Vec::new();
    for (index, item) in items.iter().enumerate() {
        checkpoint_work(context, index)?;
        serde_json::to_writer(&mut output, item).map_err(|error| {
            invalid(format!("JSONL item {index} cannot be serialized: {error}"))
        })?;
        output.push(b'\n');
        if output.len() > MAX_BYTES {
            return Err(invalid(format!(
                "JSONL output exceeds the {MAX_BYTES}-byte limit"
            )));
        }
    }
    let text = String::from_utf8(output)
        .map_err(|error| invalid(format!("JSONL output is not valid UTF-8: {error}")))?;
    Ok(Value::String(text))
}

/// Parse tab-separated values (TSV) into a `{ headers, rows }` table of strings.
///
/// Matches `csv.parse` output shape and limits. Strips one leading UTF-8 BOM,
/// accepts LF and CRLF line endings, rejects bare CR and disallowed control
/// bytes, rejects duplicate headers, and enforces rectangular rows. For
/// multi-column tables one physically blank final line is ignored; for
/// single-column tables a blank final line is preserved as an empty cell so
/// `{"headers":["a"],"rows":[[""]]}` round-trips cleanly.
pub(super) fn tsv_parse(
    args: &Map<String, Value>,
    input: &[u8],
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let bytes = match args.get("text") {
        Some(Value::String(text)) => text.as_bytes(),
        Some(_) => return Err(invalid("args.text must be a string")),
        None => input,
    };
    let bytes = crate::structured::strip_utf8_bom(bytes);
    if bytes.len() > MAX_BYTES {
        return Err(invalid(format!(
            "TSV input exceeds the {MAX_BYTES}-byte limit"
        )));
    }
    std::str::from_utf8(bytes)
        .map_err(|error| invalid(format!("TSV input is not valid UTF-8: {error}")))?;
    let has_headers = match args.get("has_headers") {
        None => true,
        Some(Value::Bool(value)) => *value,
        Some(_) => return Err(invalid("args.has_headers must be a boolean")),
    };

    let max_records = if has_headers {
        MAX_ITEMS + 1
    } else {
        MAX_ITEMS
    };
    let mut records: Vec<Vec<String>> = Vec::new();
    let mut total_cells = 0usize;
    let mut offset = 0usize;
    let mut line_no = 0usize;
    while offset < bytes.len() {
        checkpoint_work(context, line_no)?;
        line_no += 1;
        let rest = &bytes[offset..];
        let (line_bytes, consumed) = match rest.iter().position(|&b| b == b'\n') {
            Some(lf) => {
                let raw = &rest[..lf];
                let stripped = raw.strip_suffix(b"\r").unwrap_or(raw);
                (stripped, lf + 1)
            }
            None => (rest, rest.len()),
        };
        if line_bytes.is_empty()
            && offset + consumed == bytes.len()
            && consumed > 0
            && records.first().is_some_and(|first| first.len() > 1)
        {
            break;
        }
        if line_bytes.contains(&b'\r') {
            return Err(invalid(format!(
                "bare carriage return in TSV field at line {line_no}"
            )));
        }
        if let Some(pos) = line_bytes
            .iter()
            .position(|&b| (b < 0x20 && b != b'\t') || b == 0x7f)
        {
            return Err(invalid(format!(
                "unsupported control byte in TSV field at line {line_no}, column {}",
                pos + 1
            )));
        }
        if records.len() >= max_records {
            return Err(invalid(format!(
                "TSV input exceeds the {MAX_ITEMS}-row table limit"
            )));
        }
        let line_str = std::str::from_utf8(line_bytes)
            .map_err(|error| invalid(format!("TSV line {line_no} is not valid UTF-8: {error}")))?;
        let mut row = Vec::new();
        for cell in line_str.split('\t') {
            if row.len() >= MAX_TSV_COLUMNS {
                return Err(invalid(format!(
                    "TSV record exceeds the {MAX_TSV_COLUMNS}-column limit"
                )));
            }
            total_cells = checked_tsv_cells(total_cells, 1)?;
            row.push(cell.to_owned());
        }
        records.push(row);
        offset += consumed;
    }

    let headers = if has_headers && !records.is_empty() {
        records.remove(0)
    } else {
        Vec::new()
    };
    validate_tsv_table(&headers, &records, context)?;

    let value = Value::Object(Map::from_iter([
        (
            "headers".to_owned(),
            Value::Array(headers.into_iter().map(Value::String).collect()),
        ),
        (
            "rows".to_owned(),
            Value::Array(
                records
                    .into_iter()
                    .map(|row| Value::Array(row.into_iter().map(Value::String).collect()))
                    .collect(),
            ),
        ),
    ]));
    check_json_size(&value, context, "parsed TSV table")?;
    Ok(value)
}

/// Serialize a rectangular `{ headers, rows }` table of strings as LF-terminated TSV.
pub(super) fn tsv_stringify(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let table = args
        .get("table")
        .and_then(Value::as_object)
        .ok_or_else(|| invalid("args.table must be an object with headers and rows"))?;
    if table.len() != 2 || !table.contains_key("headers") || !table.contains_key("rows") {
        return Err(invalid(
            "args.table must contain exactly the headers and rows fields",
        ));
    }
    let header_values = table["headers"]
        .as_array()
        .ok_or_else(|| invalid("args.table.headers must be an array of strings"))?;
    if header_values.len() > MAX_TSV_COLUMNS {
        return Err(invalid(format!(
            "TSV table exceeds the {MAX_TSV_COLUMNS}-column limit"
        )));
    }
    let mut source_bytes = 0usize;
    let mut source_cells = 0usize;
    let mut headers = Vec::with_capacity(header_values.len());
    for (index, value) in header_values.iter().enumerate() {
        checkpoint_work(context, source_cells)?;
        let header = value
            .as_str()
            .ok_or_else(|| invalid(format!("args.table.headers[{index}] must be a string")))?;
        source_bytes = checked_source_bytes(source_bytes, header.len())?;
        source_cells = checked_tsv_cells(source_cells, 1)?;
        headers.push(header);
    }
    let row_values = table["rows"]
        .as_array()
        .ok_or_else(|| invalid("args.table.rows must be an array of string arrays"))?;
    if row_values.len() > MAX_ITEMS {
        return Err(invalid(format!(
            "TSV table exceeds the {MAX_ITEMS}-row limit"
        )));
    }
    let mut rows = Vec::with_capacity(row_values.len());
    for (row_index, row_value) in row_values.iter().enumerate() {
        checkpoint_work(context, source_cells)?;
        let cells = row_value.as_array().ok_or_else(|| {
            invalid(format!(
                "args.table.rows[{row_index}] must be an array of strings"
            ))
        })?;
        if cells.len() > MAX_TSV_COLUMNS {
            return Err(invalid(format!(
                "TSV row {row_index} exceeds the {MAX_TSV_COLUMNS}-column limit"
            )));
        }
        let mut row = Vec::with_capacity(cells.len());
        for (col_index, value) in cells.iter().enumerate() {
            checkpoint_work(context, source_cells)?;
            let cell = value.as_str().ok_or_else(|| {
                invalid(format!(
                    "args.table.rows[{row_index}][{col_index}] must be a string"
                ))
            })?;
            source_bytes = checked_source_bytes(source_bytes, cell.len())?;
            source_cells = checked_tsv_cells(source_cells, 1)?;
            row.push(cell);
        }
        rows.push(row);
    }
    validate_tsv_table(&headers, &rows, context)?;

    let mut output = String::new();
    let mut work = 0usize;
    if !headers.is_empty() {
        write_tsv_record(&headers, &mut output, &mut work, context)?;
    }
    for row in &rows {
        checkpoint_work(context, work)?;
        work = work.saturating_add(1);
        write_tsv_record(row, &mut output, &mut work, context)?;
    }
    let value = Value::String(output);
    check_json_size(&value, context, "serialized TSV text")?;
    Ok(value)
}

/// Serialize a JSON object of string values into `KEY=VALUE` lines readable by `env.load`.
///
/// Keys are written in deterministic sorted order and validated with the same
/// identifier rule as `env.load`. Values must be single-line strings without
/// NUL, LF, or CR; values containing whitespace or shell metacharacters are
/// double-quoted with `\\`, `\"`, `\$`, and `` \` `` escapes so `env.load`
/// parses every value back unchanged.
pub(super) fn env_stringify(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let map = args
        .get("value")
        .and_then(Value::as_object)
        .ok_or_else(|| invalid("env.stringify requires args.value to be a JSON object"))?;
    let sorted: BTreeMap<&str, &Value> = map.iter().map(|(k, v)| (k.as_str(), v)).collect();
    let mut out = String::new();
    for (index, (key, value)) in sorted.into_iter().enumerate() {
        checkpoint_work(context, index)?;
        if !is_env_name(key) {
            return Err(invalid(format!(
                "env.stringify invalid variable name {key:?}"
            )));
        }
        let text = value.as_str().ok_or_else(|| {
            invalid(format!(
                "env.stringify value for key {key:?} must be a string"
            ))
        })?;
        if text.contains(['\n', '\r', '\0']) {
            return Err(invalid(format!(
                "env.stringify value for key {key:?} cannot contain line breaks or NUL bytes"
            )));
        }
        out.push_str(key);
        out.push('=');
        if text.is_empty() || !needs_env_quoting(text) {
            out.push_str(text);
        } else {
            out.push('"');
            for ch in text.chars() {
                if matches!(ch, '\\' | '"' | '$' | '`') {
                    out.push('\\');
                }
                out.push(ch);
                if out.len() > MAX_BYTES {
                    return Err(invalid(format!(
                        "env output exceeds the {MAX_BYTES}-byte limit"
                    )));
                }
            }
            out.push('"');
        }
        out.push('\n');
        if out.len() > MAX_BYTES {
            return Err(invalid(format!(
                "env output exceeds the {MAX_BYTES}-byte limit"
            )));
        }
    }
    super::shared::check_bytes(out.len())?;
    Ok(Value::String(out))
}

fn is_env_name(name: &str) -> bool {
    let mut characters = name.chars();
    matches!(characters.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && characters.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn needs_env_quoting(value: &str) -> bool {
    value
        .chars()
        .any(|c| c.is_whitespace() || ENV_UNQUOTED_REFUSED.contains(&c))
}

fn validate_tsv_table<H, C>(
    headers: &[H],
    rows: &[Vec<C>],
    context: &ExecutionContext<'_>,
) -> Result<(), AppletError>
where
    H: AsRef<str>,
    C: AsRef<str>,
{
    if headers.len() > MAX_TSV_COLUMNS {
        return Err(invalid(format!(
            "TSV table exceeds the {MAX_TSV_COLUMNS}-column limit"
        )));
    }
    if rows.len() > MAX_ITEMS {
        return Err(invalid(format!(
            "TSV table exceeds the {MAX_ITEMS}-row limit"
        )));
    }
    let mut seen = HashSet::with_capacity(headers.len());
    for (index, header) in headers.iter().enumerate() {
        checkpoint_work(context, index)?;
        if !seen.insert(header.as_ref()) {
            return Err(invalid(format!(
                "TSV header {:?} is duplicated at column {index}",
                header.as_ref()
            )));
        }
    }
    let expected_columns = if headers.is_empty() {
        rows.first().map_or(0, Vec::len)
    } else {
        headers.len()
    };
    let mut cell_count = headers.len();
    for (row_index, row) in rows.iter().enumerate() {
        checkpoint_work(context, row_index)?;
        if row.is_empty() {
            return Err(invalid(format!(
                "TSV row {row_index} must contain at least one field"
            )));
        }
        if row.len() > MAX_TSV_COLUMNS {
            return Err(invalid(format!(
                "TSV row {row_index} exceeds the {MAX_TSV_COLUMNS}-column limit"
            )));
        }
        if row.len() != expected_columns {
            return Err(invalid(format!(
                "TSV row {row_index} has {} fields; expected {expected_columns}",
                row.len()
            )));
        }
        cell_count = checked_tsv_cells(cell_count, row.len())?;
    }
    context.checkpoint()?;
    Ok(())
}

fn write_tsv_record<C: AsRef<str>>(
    row: &[C],
    output: &mut String,
    work: &mut usize,
    context: &ExecutionContext<'_>,
) -> Result<(), AppletError> {
    for (index, field) in row.iter().enumerate() {
        checkpoint_work(context, *work)?;
        *work = work.saturating_add(1);
        if index > 0 {
            output.push('\t');
            check_tsv_output_size(output)?;
        }
        let text = field.as_ref();
        if text
            .bytes()
            .any(|b| b == b'\t' || b == b'\r' || b == b'\n' || b < 0x20 || b == 0x7f)
        {
            return Err(invalid(
                "TSV fields cannot contain tabs, line breaks, or control characters",
            ));
        }
        output.push_str(text);
        check_tsv_output_size(output)?;
    }
    output.push('\n');
    check_tsv_output_size(output)
}

fn checked_tsv_cells(total: usize, added: usize) -> Result<usize, AppletError> {
    let next = total
        .checked_add(added)
        .ok_or_else(|| invalid("TSV cell count overflowed"))?;
    if next > MAX_TSV_CELLS {
        return Err(invalid(format!(
            "TSV input exceeds the {MAX_TSV_CELLS}-cell limit"
        )));
    }
    Ok(next)
}

fn checked_source_bytes(total: usize, added: usize) -> Result<usize, AppletError> {
    let next = total
        .checked_add(added)
        .ok_or_else(|| invalid("TSV table byte count overflowed"))?;
    if next > MAX_BYTES {
        return Err(invalid(format!(
            "TSV table fields exceed the {MAX_BYTES}-byte limit"
        )));
    }
    Ok(next)
}

fn check_tsv_output_size(output: &str) -> Result<(), AppletError> {
    if output.len() > MAX_BYTES {
        return Err(invalid(format!(
            "TSV output exceeds the {MAX_BYTES}-byte limit"
        )));
    }
    Ok(())
}

fn check_json_size(
    value: &Value,
    context: &ExecutionContext<'_>,
    description: &str,
) -> Result<(), AppletError> {
    let encoded_len = match super::shared::check_size_and_depth(value, context) {
        Ok(length) => length,
        Err(error) if error.code == "invalid_request" => {
            return Err(invalid(format!(
                "{description} and its output newline exceed the {MAX_BYTES}-byte JSON limit"
            )));
        }
        Err(error) => return Err(error),
    };
    if encoded_len.saturating_add(1) > MAX_BYTES {
        return Err(invalid(format!(
            "{description} and its output newline exceed the {MAX_BYTES}-byte JSON limit"
        )));
    }
    context.checkpoint()?;
    Ok(())
}
