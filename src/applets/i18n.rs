//! `i18n.t` and `i18n.number`: applet wrappers over the catalog engine in `crate::i18n`.
//!
//! `i18n.t` reads `<locale>.json` (or `<locale>.mo`) catalogs from `catalog_dir` through
//! the bounded process-local cache keyed by `(canonical_path, mtime, len)`. It reads only
//! regular files directly inside that directory whose names are a locale tag plus `.json`
//! or `.mo`, and only the catalogs on the resolved fallback chain (requested language,
//! its base language, then `en`). When both exist for the same locale, `.json` takes
//! precedence. Each read is bounded by the library's catalog size limit. Nothing is
//! executed and nothing is written.
//!
//! `i18n.number` formats a decimal number string using locale separators and optional
//! currency, percent, rounding precision, and grouping rules without floating-point rounding.

use super::{failed, invalid, io_error, required_string, AppletError, ExecutionContext};
use crate::i18n::{self, Catalog, I18nError, NumberFormatOptions, NumberStyle};
use serde_json::{Map, Value};
use std::path::Path;
use std::sync::Arc;

/// The fallback language every lookup ends with, after the requested chain.
const DEFAULT_LANGUAGE: &str = "en";

pub(super) fn translate(
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let directory = super::filesystem::resolve_path(required_string(args, "catalog_dir")?, cwd);
    let key = required_string(args, "key")?;
    let language = optional_string(args, "language", "args.language")?;
    let context_name = optional_string(args, "context", "args.context")?;
    let plural = plural_arguments(args)?;
    let values = scalar_values(args)?;

    let available = locale_catalogs(&directory)?;
    let tags: Vec<&str> = available.iter().map(|(tag, _)| tag.as_str()).collect();
    let chain_indexes = i18n::resolve_catalogs(language, &tags, DEFAULT_LANGUAGE);
    let mut catalogs: Vec<Arc<Catalog>> = Vec::with_capacity(chain_indexes.len());
    for index in chain_indexes {
        context.checkpoint()?;
        let Some((_, file_name)) = available.get(index) else {
            continue;
        };
        catalogs.push(load_catalog(&directory.join(file_name), file_name)?);
    }
    context.checkpoint()?;

    let chain: Vec<&Catalog> = catalogs.iter().map(Arc::as_ref).collect();
    let plural_view = plural.as_ref().map(|(text, count)| (text.as_str(), *count));
    let value_pairs: Vec<(&str, &str)> = values
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    let text = i18n::message(&chain, context_name, key, plural_view, &value_pairs)
        .map_err(|error| invalid(format!("i18n.t: {error}")))?;
    context.checkpoint()?;
    Ok(Value::String(text))
}

pub(super) fn number(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let value = required_string(args, "value")?;
    let language = optional_string(args, "language", "args.language")?;
    let style_name = optional_string(args, "style", "args.style")?;
    let currency = match args.get("currency") {
        None | Some(Value::Null) => None,
        Some(Value::String(code)) => Some(code.as_str()),
        Some(_) => return Err(invalid("args.currency must be a string")),
    };
    let style = match (style_name, currency) {
        ("", None) | ("decimal", None) => NumberStyle::Decimal,
        ("percent", None) => NumberStyle::Percent,
        ("currency", Some(code)) => NumberStyle::Currency(code.to_string()),
        ("currency", None) => {
            return Err(invalid(
                "args.currency is required when args.style is \"currency\"",
            ));
        }
        (_, Some(_)) => {
            return Err(invalid(
                "args.currency is only valid when args.style is \"currency\"",
            ));
        }
        (other, _) => {
            return Err(invalid(format!(
                "args.style must be decimal, currency or percent, got {other:?}"
            )));
        }
    };
    let decimals = match args.get("decimals") {
        None | Some(Value::Null) => None,
        Some(raw) => {
            let value = raw
                .as_u64()
                .ok_or_else(|| invalid("args.decimals must be a nonnegative integer"))?;
            Some(usize::try_from(value).map_err(|_| invalid("args.decimals is too large"))?)
        }
    };
    let grouping = match args.get("grouping") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return Err(invalid("args.grouping must be a boolean")),
    };
    let options = NumberFormatOptions {
        style,
        decimals,
        grouping,
    };
    let formatted = i18n::format_number_with_options(value, language, &options)
        .map_err(|error| invalid(format!("i18n.number: {error}")))?;
    context.checkpoint()?;
    Ok(Value::String(formatted))
}

fn optional_string<'a>(
    args: &'a Map<String, Value>,
    field: &str,
    label: &str,
) -> Result<&'a str, AppletError> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(""),
        Some(Value::String(text)) => Ok(text.as_str()),
        Some(_) => Err(invalid(format!("{label} must be a string"))),
    }
}

/// The optional `plural_key` and `count` pair. Either both are present or neither.
fn plural_arguments(args: &Map<String, Value>) -> Result<Option<(String, u64)>, AppletError> {
    match (args.get("plural_key"), args.get("count")) {
        (None | Some(Value::Null), None | Some(Value::Null)) => Ok(None),
        (Some(Value::String(plural_key)), Some(count)) => {
            let count = count
                .as_u64()
                .ok_or_else(|| invalid("args.count must be a nonnegative integer"))?;
            Ok(Some((plural_key.clone(), count)))
        }
        _ => Err(invalid(
            "args.plural_key and args.count must be given together, plural_key as a string",
        )),
    }
}

/// The optional `values` record. Each value is a string, number or boolean.
fn scalar_values(args: &Map<String, Value>) -> Result<Vec<(String, String)>, AppletError> {
    let object = match args.get("values") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Object(object)) => object,
        Some(_) => return Err(invalid("args.values must be a record of scalar values")),
    };
    object
        .iter()
        .map(|(name, value)| match value {
            Value::String(text) => Ok((name.clone(), text.clone())),
            Value::Number(number) => Ok((name.clone(), number.to_string())),
            Value::Bool(flag) => Ok((name.clone(), flag.to_string())),
            _ => Err(invalid(format!(
                "args.values.{name} must be a string, number or boolean"
            ))),
        })
        .collect()
}

/// Lists the catalogs in `directory` as `(locale tag, file name)` pairs. Only regular
/// files named `<locale tag>.json` or `<locale tag>.mo` qualify; anything else in the
/// directory is ignored and never opened. Sorted so `.json` precedes `.mo` for the same tag.
fn locale_catalogs(directory: &Path) -> Result<Vec<(String, String)>, AppletError> {
    let entries = std::fs::read_dir(directory)
        .map_err(|error| io_error(error, format!("reading {}", directory.display())))?;
    let mut found: Vec<(String, u8, String)> = Vec::new();
    for entry in entries {
        let entry =
            entry.map_err(|error| io_error(error, format!("reading {}", directory.display())))?;
        let Ok(file_name) = entry.file_name().into_string() else {
            continue;
        };
        let (tag, priority) = if let Some(tag) = file_name.strip_suffix(".json") {
            (tag, 0u8)
        } else if let Some(tag) = file_name.strip_suffix(".mo") {
            (tag, 1u8)
        } else {
            continue;
        };
        if !is_locale_stem(tag) {
            continue;
        }
        let is_regular = entry.file_type().is_ok_and(|kind| kind.is_file());
        if is_regular {
            found.push((tag.to_string(), priority, file_name));
        }
    }
    found.sort_by(|left, right| {
        left.0
            .cmp(&right.0)
            .then_with(|| left.1.cmp(&right.1))
            .then_with(|| left.2.cmp(&right.2))
    });
    Ok(found
        .into_iter()
        .map(|(tag, _, file_name)| (tag, file_name))
        .collect())
}

/// A file-name stem that is a locale tag: ASCII letters, digits, `_` and `-`, and a
/// tag the library can normalise. A path separator, a dot or a modifier never passes.
fn is_locale_stem(stem: &str) -> bool {
    !stem.is_empty()
        && stem
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        && i18n::normalise_locale(stem).is_some()
}

/// Loads one catalog through the bounded process-local cache keyed by
/// `(canonical_path, mtime, len)`.
fn load_catalog(path: &Path, file_name: &str) -> Result<Arc<Catalog>, AppletError> {
    i18n::load_catalog_cached(path).map_err(|error| match error {
        I18nError::Io(message) => io_error(
            std::io::Error::other(message),
            format!("reading {file_name}"),
        ),
        other => failed("invalid_catalog", format!("{file_name}: {other}")),
    })
}
