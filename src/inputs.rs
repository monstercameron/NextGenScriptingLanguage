//! Declared program inputs: one schema for CLI values, runtime calls and live edits.
use crate::ast::{InputDeclaration, InputSource, InputType, OutputDeclaration, Value};
use anyhow::{anyhow, bail, Context, Result};
use std::collections::{BTreeMap, BTreeSet};

impl std::fmt::Display for InputType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Text => "text",
            Self::Path => "path",
            Self::File => "file",
            Self::Directory => "directory",
            Self::Integer => "integer",
            Self::UnsignedInteger => "unsigned integer",
            Self::Usize => "usize",
            Self::Boolean => "boolean",
            Self::TextList => "list of text",
            Self::IntegerList => "list of integer",
            Self::UnsignedIntegerList => "list of unsigned integer",
            Self::UsizeList => "list of usize",
            Self::JsonList => "list of json",
            Self::Json => "json",
            Self::Never => "uninhabited empty-list item",
            Self::Bytes => "bytes",
        })
    }
}

fn input_value_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Integer(_) | Value::Number(_) => "number",
        Value::String(_) => "text",
        Value::List(_) => "list",
        Value::Record(_) => "object",
        Value::Reference(_) => "binding reference",
    }
}

impl InputDeclaration {
    pub fn validate_value(&self, value: &Value) -> Result<()> {
        let valid = match (self.kind, value) {
            (InputType::Text, Value::String(s)) => !s.contains('\0'),
            (InputType::Path | InputType::File | InputType::Directory, Value::String(s)) => {
                !s.is_empty() && !s.contains('\0')
            }
            (InputType::Integer, Value::Integer(_)) | (InputType::Boolean, Value::Bool(_)) => true,
            (InputType::UnsignedInteger, Value::Integer(value)) => *value >= 0,
            (InputType::UnsignedInteger, Value::Number(value)) => value.as_u64().is_some(),
            (InputType::Usize, Value::Integer(value)) => {
                *value >= 0 && *value as u64 <= usize::MAX as u64
            }
            (InputType::Usize, Value::Number(value)) => value
                .as_u64()
                .is_some_and(|value| value <= usize::MAX as u64),
            (InputType::TextList, Value::List(items)) => items
                .iter()
                .all(|v| matches!(v, Value::String(s) if !s.contains('\0'))),
            (InputType::IntegerList, Value::List(items)) => {
                items.iter().all(|v| matches!(v, Value::Integer(_)))
            }
            (InputType::UnsignedIntegerList, Value::List(items)) => items.iter().all(|item| {
                matches!(item, Value::Integer(value) if *value >= 0)
                    || matches!(item, Value::Number(value) if value.as_u64().is_some())
            }),
            (InputType::UsizeList, Value::List(items)) => items.iter().all(|item| {
                matches!(item, Value::Integer(value) if *value >= 0 && *value as u64 <= usize::MAX as u64)
                    || matches!(item, Value::Number(value) if value.as_u64().is_some_and(|value| value <= usize::MAX as u64))
            }),
            (InputType::JsonList, Value::List(items)) => {
                items.iter().all(crate::structured::literal)
            }
            (InputType::Json, value) => crate::structured::literal(value),
            _ => false,
        };
        if !valid {
            match (self.kind, value) {
                (InputType::Text, Value::String(_)) => {
                    bail!(
                        "line {}: input {:?} contains a NUL byte",
                        self.line,
                        self.name
                    )
                }
                (InputType::Path | InputType::File | InputType::Directory, Value::String(text)) => {
                    if text.is_empty() {
                        bail!(
                            "line {}: input {:?} must be a nonempty {}",
                            self.line,
                            self.name,
                            self.kind
                        )
                    }
                    bail!(
                        "line {}: input {:?} contains a NUL byte",
                        self.line,
                        self.name
                    )
                }
                (InputType::TextList, Value::List(items))
                    if items.iter().all(|item| matches!(item, Value::String(_))) =>
                {
                    bail!(
                        "line {}: input {:?} contains a NUL byte",
                        self.line,
                        self.name
                    )
                }
                (
                    InputType::IntegerList
                    | InputType::UnsignedIntegerList
                    | InputType::UsizeList
                    | InputType::JsonList,
                    Value::List(_),
                ) => bail!(
                    "line {}: input {:?} contains an item of the wrong type",
                    self.line,
                    self.name
                ),
                (InputType::Json, _) => bail!(
                    "line {}: input {:?} expects a literal JSON value",
                    self.line,
                    self.name
                ),
                (InputType::Integer, Value::Number(number)) if number.as_i64().is_none() => {
                    bail!(
                        "line {}: input {:?} does not fit in a 64-bit integer",
                        self.line,
                        self.name
                    )
                }
                (_, value) => bail!(
                    "line {}: input {:?} expects {}, got {}",
                    self.line,
                    self.name,
                    self.kind,
                    input_value_type(value)
                ),
            }
        }
        // Checked for every value path (CLI, runtime and live edits), before any effect.
        if let (Some(choices), Value::String(text)) = (&self.choices, value) {
            if !choices.contains(text) {
                if crate::ast::is_sensitive(self) {
                    bail!(
                        "line {}: input {:?} must be one of {}; the supplied value is not shown",
                        self.line,
                        self.name,
                        crate::parser::quoted_list(choices)
                    );
                }
                bail!(
                    "line {}: input {:?} must be one of {}; got {text:?}",
                    self.line,
                    self.name,
                    crate::parser::quoted_list(choices)
                );
            }
        }
        Ok(())
    }

    /// Checks a `file` or `directory` input against the filesystem, following symlinks.
    /// Only `resolve` calls this, once the value is known and before any step runs.
    /// Static checks never reach it, so a missing default is not a check error.
    pub(crate) fn check_path_on_disk(&self, value: &Value) -> Result<()> {
        let wanted = match self.kind {
            InputType::File => "a regular file",
            InputType::Directory => "a directory",
            _ => return Ok(()),
        };
        let Value::String(text) = value else {
            return Ok(());
        };
        if text.is_empty() {
            bail!(
                "line {}: input {:?} must be a nonempty {}",
                self.line,
                self.name,
                self.kind
            );
        }
        if text.contains('\0') {
            bail!(
                "line {}: input {:?} contains a NUL byte",
                self.line,
                self.name
            );
        }
        let problem = match std::fs::metadata(text) {
            Ok(metadata) => {
                let found = if self.kind == InputType::File {
                    metadata.is_file()
                } else {
                    metadata.is_dir()
                };
                if found {
                    return Ok(());
                }
                if self.kind == InputType::File && metadata.is_dir() {
                    format!("is not {wanted} (found a directory)")
                } else if self.kind == InputType::Directory && metadata.is_file() {
                    format!("is not {wanted} (found a regular file)")
                } else {
                    format!("is not {wanted}")
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if std::fs::symlink_metadata(text).is_ok_and(|meta| meta.file_type().is_symlink()) {
                    "is a broken symlink (target does not exist)".to_owned()
                } else {
                    "does not exist".to_owned()
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotADirectory => {
                "has a parent component that is not a directory".to_owned()
            }
            Err(error) => format!("could not be inspected ({})", error.kind()),
        };
        if crate::ast::is_sensitive(self) {
            bail!(
                "line {}: input {:?} must name {wanted}; the supplied value is not shown ({problem})",
                self.line,
                self.name
            );
        }
        bail!(
            "line {}: input {:?} must name {wanted}; {text:?} {problem}",
            self.line,
            self.name
        );
    }

    pub fn parse_cli(&self, text: &str) -> Result<Value> {
        let value = match self.kind {
            InputType::Text | InputType::Path | InputType::File | InputType::Directory => {
                Value::String(text.into())
            }
            InputType::Integer => Value::Integer(
                text.parse()
                    .with_context(|| format!("input {:?} requires an integer", self.name))?,
            ),
            InputType::UnsignedInteger => Value::Number(
                text.parse::<u64>()
                    .with_context(|| {
                        format!("input {:?} requires a nonnegative integer", self.name)
                    })?
                    .into(),
            ),
            InputType::Usize => Value::Number(
                (usize::try_from(
                    text.parse::<u64>()
                        .with_context(|| format!("input {:?} requires an integer", self.name))?,
                )
                .context("input does not fit in usize")? as u64)
                    .into(),
            ),
            InputType::Boolean => match text {
                "true" => Value::Bool(true),
                "false" => Value::Bool(false),
                _ => bail!("input {:?} requires true or false", self.name),
            },
            InputType::Bytes => bail!(
                "input {:?} cannot be a byte capture; byte captures come from `then capture bytes`",
                self.name
            ),
            InputType::Never => bail!(
                "input {:?} cannot use the internal empty-loop item type",
                self.name
            ),
            InputType::TextList => {
                let items: Vec<String> = serde_json::from_str(text).with_context(|| {
                    format!("input {:?} requires a JSON list of text", self.name)
                })?;
                Value::List(items.into_iter().map(Value::String).collect())
            }
            InputType::IntegerList
            | InputType::UnsignedIntegerList
            | InputType::UsizeList
            | InputType::JsonList => {
                let value = crate::structured::parse(text.as_bytes())
                    .with_context(|| format!("input {:?} requires a JSON list", self.name))?;
                let Value::List(_) = value else {
                    bail!("input {:?} requires a JSON list", self.name);
                };
                value
            }
            InputType::Json => crate::structured::parse(text.as_bytes())
                .with_context(|| format!("input {:?} requires JSON", self.name))?,
        };
        self.validate_value(&value)?;
        Ok(value)
    }

    #[cfg(all(feature = "live", not(target_arch = "wasm32")))]
    pub(crate) fn parse_json(&self, value: &serde_json::Value) -> Result<Value> {
        let result = match (self.kind, value) {
            (InputType::Json, value) => crate::structured::from_json(value.clone()),
            (
                InputType::Text | InputType::Path | InputType::File | InputType::Directory,
                serde_json::Value::String(s),
            ) => Value::String(s.clone()),
            (InputType::Integer, serde_json::Value::Number(n)) if n.as_i64().is_some() => {
                Value::Integer(n.as_i64().unwrap())
            }
            (InputType::UnsignedInteger, serde_json::Value::Number(n)) if n.as_u64().is_some() => {
                Value::Number(n.clone())
            }
            (InputType::Usize, serde_json::Value::Number(n))
                if n.as_u64().is_some_and(|value| value <= usize::MAX as u64) =>
            {
                Value::Number(n.clone())
            }
            (InputType::Boolean, serde_json::Value::Bool(b)) => Value::Bool(*b),
            (InputType::TextList, serde_json::Value::Array(items))
                if items.iter().all(serde_json::Value::is_string) =>
            {
                Value::List(
                    items
                        .iter()
                        .map(|v| Value::String(v.as_str().unwrap().into()))
                        .collect(),
                )
            }
            (InputType::IntegerList, serde_json::Value::Array(items))
                if items.iter().all(|item| item.as_i64().is_some()) =>
            {
                Value::List(
                    items
                        .iter()
                        .map(|item| Value::Integer(item.as_i64().unwrap()))
                        .collect(),
                )
            }
            (InputType::UnsignedIntegerList, serde_json::Value::Array(items))
                if items.iter().all(|item| item.as_u64().is_some()) =>
            {
                Value::List(
                    items
                        .iter()
                        .map(|item| {
                            Value::Number(
                                item.as_number()
                                    .expect("validated unsigned integer array")
                                    .clone(),
                            )
                        })
                        .collect(),
                )
            }
            (InputType::UsizeList, serde_json::Value::Array(items))
                if items.iter().all(|item| {
                    item.as_u64()
                        .is_some_and(|value| value <= usize::MAX as u64)
                }) =>
            {
                Value::List(
                    items
                        .iter()
                        .map(|item| {
                            Value::Number(item.as_number().expect("validated usize array").clone())
                        })
                        .collect(),
                )
            }
            (InputType::JsonList, serde_json::Value::Array(items)) => Value::List(
                items
                    .iter()
                    .cloned()
                    .map(crate::structured::from_json)
                    .collect(),
            ),
            _ => bail!(
                "line {}: input {:?} expects {}",
                self.line,
                self.name,
                self.kind
            ),
        };
        self.validate_value(&result)?;
        Ok(result)
    }
}

pub fn validate(declarations: &[InputDeclaration]) -> Result<()> {
    if declarations.len() <= 1 {
        // A singleton cannot duplicate a name; retain every other schema check.
        return validate_schema(declarations, |_| true);
    }
    let mut names = BTreeSet::new();
    validate_schema(declarations, |input| names.insert(input.name.as_str()))
}

enum ValidatedSpecs<'a> {
    Small(&'a [InputDeclaration]),
    Indexed(BTreeMap<&'a str, &'a InputDeclaration>),
}
impl<'a> ValidatedSpecs<'a> {
    fn get(&self, name: &str) -> Option<&'a InputDeclaration> {
        match self {
            Self::Small(declarations) => declarations.iter().find(|input| input.name == name),
            Self::Indexed(specs) => specs.get(name).copied(),
        }
    }
}

fn validated_specs(declarations: &[InputDeclaration]) -> Result<ValidatedSpecs<'_>> {
    // Small interfaces do not amortize the wider lookup-index nodes.
    if declarations.len() <= 8 {
        validate(declarations)?;
        return Ok(ValidatedSpecs::Small(declarations));
    }
    let mut specs = BTreeMap::new();
    validate_schema(declarations, |input| {
        specs.insert(input.name.as_str(), input).is_none()
    })?;
    Ok(ValidatedSpecs::Indexed(specs))
}

fn validate_environment_name(name: &str, line: usize) -> Result<()> {
    let mut bytes = name.bytes();
    if !bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        || !bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        bail!("line {line}: environment name must be an ASCII identifier");
    }
    Ok(())
}

/// Validate syntactic path text (nonempty and NUL-free) without touching the filesystem.
pub fn validate_path_text(value: &str) -> Result<()> {
    if value.is_empty() {
        bail!("path must be nonempty");
    }
    if value.contains('\0') {
        bail!("path must not contain a NUL byte");
    }
    Ok(())
}

/// Validate a safe single path component (no separators, traversal, or control characters).
pub fn validate_basename(value: &str) -> Result<()> {
    if value.is_empty() {
        bail!("basename must be nonempty");
    }
    if value.len() > 255 {
        bail!("basename must be at most 255 bytes");
    }
    if value == "." || value == ".." {
        bail!("basename must not be '.' or '..'");
    }
    if value.chars().any(char::is_control) {
        bail!("basename must not contain control characters");
    }
    if value.contains('/') || value.contains('\\') {
        bail!("basename must not contain path separators");
    }
    Ok(())
}

fn parse_ascii_digits(bytes: &[u8]) -> Option<u32> {
    bytes.iter().try_fold(0u32, |acc, &b| {
        b.is_ascii_digit().then_some(acc * 10 + u32::from(b - b'0'))
    })
}

fn is_leap_year(year: u32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: u32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

fn validate_domain_label(label: &str, kind: &str) -> Result<()> {
    if label.is_empty() || label.len() > 63 {
        bail!("{kind} label length must be between 1 and 63 bytes");
    }
    let bytes = label.as_bytes();
    if bytes[0] == b'-' || bytes[bytes.len() - 1] == b'-' {
        bail!("{kind} label must not start or end with '-'");
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
    {
        bail!("{kind} label must contain only ASCII letters, digits, or '-'");
    }
    Ok(())
}

fn has_valid_percent_encoding(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if !bytes.get(index + 1).is_some_and(u8::is_ascii_hexdigit)
                || !bytes.get(index + 2).is_some_and(u8::is_ascii_hexdigit)
            {
                return false;
            }
            index += 3;
        } else {
            index += 1;
        }
    }
    true
}

/// Validate a strict dotted-quad IPv4 address without leading zeros or whitespace.
pub fn validate_ipv4(value: &str) -> Result<()> {
    if value.is_empty() {
        bail!("ipv4 address must be nonempty");
    }
    let mut count = 0usize;
    for part in value.split('.') {
        count += 1;
        if count > 4 {
            bail!("ipv4 address must have exactly four octets");
        }
        if part.is_empty() || part.len() > 3 || !part.bytes().all(|b| b.is_ascii_digit()) {
            bail!("ipv4 octet must be 1 to 3 ASCII digits");
        }
        if part.len() > 1 && part.starts_with('0') {
            bail!("ipv4 octet must not have leading zeros");
        }
        if part.parse::<u8>().is_err() {
            bail!("ipv4 octet must be between 0 and 255");
        }
    }
    if count != 4 {
        bail!("ipv4 address must have exactly four octets");
    }
    Ok(())
}

/// Validate a canonical hyphenated UUID (`8-4-4-4-12` ASCII hex digits).
pub fn validate_uuid(value: &str) -> Result<()> {
    let bytes = value.as_bytes();
    if bytes.len() != 36 {
        bail!("uuid must be 36 characters in 8-4-4-4-12 form");
    }
    for (index, &byte) in bytes.iter().enumerate() {
        if matches!(index, 8 | 13 | 18 | 23) {
            if byte != b'-' {
                bail!("uuid must use '-' separators in 8-4-4-4-12 form");
            }
        } else if !byte.is_ascii_hexdigit() {
            bail!("uuid must contain only ASCII hex digits and '-' separators");
        }
    }
    Ok(())
}

/// Validate a strict ISO 8601 calendar date (`YYYY-MM-DD`, years `0001..=9999`).
pub fn validate_date(value: &str) -> Result<()> {
    let bytes = value.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        bail!("date must be in YYYY-MM-DD format");
    }
    let year =
        parse_ascii_digits(&bytes[0..4]).ok_or_else(|| anyhow!("date year must be 4 digits"))?;
    let month =
        parse_ascii_digits(&bytes[5..7]).ok_or_else(|| anyhow!("date month must be 2 digits"))?;
    let day =
        parse_ascii_digits(&bytes[8..10]).ok_or_else(|| anyhow!("date day must be 2 digits"))?;
    if !(1..=9999).contains(&year) {
        bail!("date year must be between 0001 and 9999");
    }
    if !(1..=12).contains(&month) {
        bail!("date month must be between 01 and 12");
    }
    let max_day = days_in_month(year, month);
    if !(1..=max_day).contains(&day) {
        bail!("date day is out of range for the given month and year");
    }
    Ok(())
}

/// Validate an RFC 3339 timestamp with explicit timezone offset (`Z` or `(+|-)HH:MM`).
pub fn validate_datetime(value: &str) -> Result<()> {
    let bytes = value.as_bytes();
    if bytes.len() < 20 || !value.is_ascii() {
        bail!("datetime must be in RFC 3339 format (YYYY-MM-DDTHH:MM:SSZ)");
    }
    validate_date(&value[..10])?;
    if !matches!(bytes[10], b'T' | b't') {
        bail!("datetime must separate date and time with 'T'");
    }
    if bytes[13] != b':' || bytes[16] != b':' {
        bail!("datetime time must be in HH:MM:SS format");
    }
    let hour = parse_ascii_digits(&bytes[11..13])
        .ok_or_else(|| anyhow!("datetime hour must be 2 digits"))?;
    let minute = parse_ascii_digits(&bytes[14..16])
        .ok_or_else(|| anyhow!("datetime minute must be 2 digits"))?;
    let second = parse_ascii_digits(&bytes[17..19])
        .ok_or_else(|| anyhow!("datetime second must be 2 digits"))?;
    if hour > 23 {
        bail!("datetime hour must be between 00 and 23");
    }
    if minute > 59 {
        bail!("datetime minute must be between 00 and 59");
    }
    if second > 59 {
        bail!("datetime second must be between 00 and 59");
    }
    let mut rest = &bytes[19..];
    if let Some(after_dot) = rest.strip_prefix(b".") {
        let digits = after_dot.iter().take_while(|b| b.is_ascii_digit()).count();
        if digits == 0 || digits > 9 {
            bail!("datetime fractional seconds must contain 1 to 9 digits");
        }
        rest = &after_dot[digits..];
    }
    match rest {
        [b'Z' | b'z'] => Ok(()),
        [b'+' | b'-', h1, h2, b':', m1, m2] => {
            let offset_hour = parse_ascii_digits(&[*h1, *h2])
                .ok_or_else(|| anyhow!("datetime timezone hour must be 2 digits"))?;
            let offset_minute = parse_ascii_digits(&[*m1, *m2])
                .ok_or_else(|| anyhow!("datetime timezone minute must be 2 digits"))?;
            if offset_hour > 23 || offset_minute > 59 {
                bail!("datetime timezone offset is out of range");
            }
            Ok(())
        }
        _ => bail!("datetime must end with 'Z' or a timezone offset (+HH:MM or -HH:MM)"),
    }
}

/// Validate a practical single email address (`local@domain.tld`).
pub fn validate_email(value: &str) -> Result<()> {
    if value.is_empty() {
        bail!("email address must be nonempty");
    }
    if value.len() > 254 {
        bail!("email address must be at most 254 bytes");
    }
    if value.chars().any(|c| c.is_control() || c.is_whitespace()) {
        bail!("email address must not contain whitespace or control characters");
    }
    let (local, domain) = value
        .split_once('@')
        .ok_or_else(|| anyhow!("email address must contain exactly one '@'"))?;
    if domain.contains('@') {
        bail!("email address must contain exactly one '@'");
    }
    if local.is_empty() || local.len() > 64 {
        bail!("email local part length must be between 1 and 64 bytes");
    }
    if local.starts_with('.') || local.ends_with('.') || local.contains("..") {
        bail!("email local part must not start or end with '.' or contain '..'");
    }
    if !local
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b".!#$%&'*+/=?^_`{|}~-".contains(&b))
    {
        bail!("email local part contains an invalid character");
    }
    if domain.is_empty() || domain.len() > 253 {
        bail!("email domain length must be between 1 and 253 bytes");
    }
    let labels: Vec<&str> = domain.split('.').collect();
    if labels.len() < 2 {
        bail!("email domain must include a dot");
    }
    for label in &labels {
        validate_domain_label(label, "email domain")?;
    }
    if let Some(tld) = labels.last() {
        if tld.len() < 2 || !tld.bytes().all(|b| b.is_ascii_alphabetic()) {
            bail!("email domain must end with a valid top-level domain");
        }
    }
    Ok(())
}

/// Validate an HTTP or HTTPS URL with a valid host, optional port, and safe syntax.
pub fn validate_url(value: &str) -> Result<()> {
    if value.is_empty() {
        bail!("url must be nonempty");
    }
    if value.chars().any(|c| c.is_control() || c.is_whitespace()) {
        bail!("url must not contain whitespace or control characters");
    }
    let (scheme, rest) = value
        .split_once("://")
        .ok_or_else(|| anyhow!("url must include a scheme separated by \"://\""))?;
    let mut scheme_bytes = scheme.bytes();
    if !scheme_bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
        || !scheme_bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        bail!("url contains an invalid scheme");
    }
    if !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https") {
        bail!("url must use http:// or https:// scheme");
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, remainder) = rest.split_at(authority_end);
    if authority.is_empty() {
        bail!("url must include a host");
    }
    if authority.contains('\\') {
        bail!("url authority must not contain backslashes");
    }
    let host_port = if let Some((userinfo, host_port)) = authority.rsplit_once('@') {
        if userinfo.is_empty() || userinfo.contains('@') {
            bail!("url userinfo is invalid");
        }
        if !has_valid_percent_encoding(userinfo) {
            bail!("url userinfo contains invalid percent-encoding");
        }
        host_port
    } else {
        authority
    };
    let (host, port) = if let Some(after_open) = host_port.strip_prefix('[') {
        let (addr, after_close) = after_open
            .split_once(']')
            .ok_or_else(|| anyhow!("url IPv6 host is missing closing ']'"))?;
        addr.parse::<std::net::Ipv6Addr>()
            .map_err(|_| anyhow!("url contains an invalid IPv6 host"))?;
        let port = if after_close.is_empty() {
            None
        } else if let Some(port_text) = after_close.strip_prefix(':') {
            Some(port_text)
        } else {
            bail!("url contains unexpected characters after IPv6 host");
        };
        (addr, port)
    } else if let Some((host, port_text)) = host_port.split_once(':') {
        if port_text.contains(':') {
            bail!("url host contains multiple ':' characters");
        }
        (host, Some(port_text))
    } else {
        (host_port, None)
    };
    if !host_port.starts_with('[') {
        if host.is_empty() {
            bail!("url host must be nonempty");
        }
        if host.contains('%') {
            bail!("url host must not contain percent-encoding");
        }
        if host.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
            validate_ipv4(host).context("url contains an invalid IPv4 host")?;
        } else {
            let trimmed = host.strip_suffix('.').unwrap_or(host);
            if trimmed.is_empty() || trimmed.len() > 253 {
                bail!("url host length must be between 1 and 253 bytes");
            }
            for label in trimmed.split('.') {
                validate_domain_label(label, "url host")?;
            }
        }
    }
    if let Some(port_text) = port {
        if port_text.is_empty() || !port_text.bytes().all(|b| b.is_ascii_digit()) {
            bail!("url port must be ASCII digits");
        }
        let number: u16 = port_text
            .parse()
            .map_err(|_| anyhow!("url port must be between 1 and 65535"))?;
        if number == 0 {
            bail!("url port must be between 1 and 65535");
        }
    }
    if !has_valid_percent_encoding(remainder) {
        bail!("url contains invalid percent-encoding");
    }
    Ok(())
}

/// Validate a text value against a named input format (`path`, `basename`,
/// `url`, `email`, `uuid`, `ipv4`, `date`, or `datetime`).
pub fn validate_text_format(format: &str, value: &str) -> Result<()> {
    match format {
        "path" => validate_path_text(value),
        "basename" => validate_basename(value),
        "url" => validate_url(value),
        "email" => validate_email(value),
        "uuid" => validate_uuid(value),
        "ipv4" => validate_ipv4(value),
        "date" => validate_date(value),
        "datetime" => validate_datetime(value),
        other => bail!("unknown input format {other:?}"),
    }
}

// Collect the lookup index during the existing duplicate-name check. Keep all
// declaration checks in their original order, before inspecting supplied keys.
fn validate_schema<'a>(
    declarations: &'a [InputDeclaration],
    mut insert: impl FnMut(&'a InputDeclaration) -> bool,
) -> Result<()> {
    let mut spellings: BTreeSet<&str> = BTreeSet::new();
    for input in declarations {
        if input.kind == InputType::Never {
            bail!(
                "line {}: the internal empty-loop item type cannot be declared as a program input",
                input.line
            );
        }
        if !crate::parser::is_identifier(&input.name)
            || matches!(input.name.as_str(), "true" | "false" | "null")
        {
            bail!("line {}: invalid input name {:?}", input.line, input.name);
        }
        if !insert(input) {
            bail!("line {}: duplicate input {:?}", input.line, input.name);
        }
        if input.choices.is_some() && input.kind != InputType::Text {
            bail!(
                "line {}: `one of` requires a text input, not {}",
                input.line,
                input.kind
            );
        }
        if let Some(default) = &input.default {
            input.validate_value(default)?;
        }
        match &input.source {
            Some(InputSource::Environment(name)) => {
                validate_environment_name(name, input.line)?;
            }
            Some(InputSource::Flag { env, .. } | InputSource::Option { env, .. }) => {
                if let Some(name) = env {
                    validate_environment_name(name, input.line)?;
                }
                validate_flag_spelling(input, &mut spellings)?;
            }
            Some(InputSource::Argument(position)) if !(1..=1_000_000).contains(position) => {
                bail!(
                    "line {}: argument position must be between 1 and 1000000",
                    input.line
                );
            }
            Some(InputSource::Arguments) if input.kind != InputType::TextList => {
                bail!(
                    "line {}: `from arguments` requires list of text",
                    input.line
                );
            }
            Some(InputSource::Arguments) if input.default.is_some() => {
                bail!(
                    "line {}: `from arguments` always supplies a list; omit its default",
                    input.line
                );
            }
            _ => {}
        }
    }
    for input in declarations {
        if let Some(InputSource::Flag { name, .. }) = &input.source {
            if let Some(rest) = name.strip_prefix("--") {
                if !rest.starts_with("no-") {
                    let negated = format!("--no-{rest}");
                    if spellings.contains(negated.as_str()) {
                        bail!(
                            "line {}: flag {name:?} conflicts with explicit declaration {negated:?}",
                            input.line
                        );
                    }
                }
            }
        }
    }
    Ok(())
}

/// The values with every sensitive input removed, for display.
pub(crate) fn without_secret_answers(
    declarations: &[InputDeclaration],
    mut values: BTreeMap<String, Value>,
) -> BTreeMap<String, Value> {
    for declaration in declarations {
        if crate::ast::is_sensitive(declaration) {
            values.remove(&declaration.name);
        }
    }
    values
}

/// Return resolved declared values. `allow_extra` permits host-provided local
/// bindings; the returned map still contains declared inputs only.
pub fn resolve(
    declarations: &[InputDeclaration],
    supplied: &BTreeMap<String, Value>,
    allow_extra: bool,
) -> Result<BTreeMap<String, Value>> {
    if allow_extra {
        validate(declarations)?;
    } else {
        let specs = validated_specs(declarations)?;
        for name in supplied.keys() {
            if specs.get(name.as_str()).is_none() {
                bail!("unknown program input {name:?}");
            }
        }
    }
    declarations
        .iter()
        .map(|input| {
            let environment = if supplied.contains_key(&input.name) {
                None
            } else if let Some(name) = input.source.as_ref().and_then(InputSource::environment_name)
            {
                match std::env::var_os(name) {
                    Some(value) => {
                        let text = value.into_string().map_err(|_| {
                            anyhow!(
                                "line {}: environment input {:?} is not valid UTF-8",
                                input.line,
                                input.name
                            )
                        })?;
                        Some(input.parse_cli(&text).with_context(|| {
                            format!(
                                "line {}: invalid environment input {:?}",
                                input.line, input.name
                            )
                        })?)
                    }
                    None => None,
                }
            } else {
                matches!(input.source, Some(InputSource::Arguments))
                    .then(|| Value::List(Vec::new()))
            };
            let implicit_flag = (matches!(input.source, Some(InputSource::Flag { .. }))
                && input.default.is_none())
            .then_some(Value::Bool(false));
            let value = supplied
                .get(&input.name)
                .or(environment.as_ref())
                .or(input.default.as_ref())
                .or(implicit_flag.as_ref())
                .ok_or_else(|| match &input.source {
                    Some(InputSource::Prompt { question, .. }) => anyhow!(
                        "line {}: input {:?} needs an answer to the prompt {question:?}; answer it on a terminal or supply --input {}=VALUE",
                        input.line,
                        input.name,
                        input.name
                    ),
                    _ => anyhow!(
                        "line {}: missing required input {:?}; supply --input {}=VALUE",
                        input.line,
                        input.name,
                        input.name
                    ),
                })?;
            input.validate_value(value)?;
            input.check_path_on_disk(value)?;
            Ok((input.name.clone(), value.clone()))
        })
        .collect()
}

/// CLI checks/explanations validate provided values but may leave required inputs
/// absent, allowing agents to inspect a program before choosing its arguments.
pub fn parse_cli(
    declarations: &[InputDeclaration],
    supplied: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, Value>> {
    let specs = validated_specs(declarations)?;
    supplied
        .iter()
        .map(|(name, text)| {
            let spec = specs
                .get(name.as_str())
                .ok_or_else(|| anyhow!("unknown program input {name:?}"))?;
            Ok((name.clone(), spec.parse_cli(text)?))
        })
        .collect()
}

fn parse_list_item(spec: &InputDeclaration, text: &str) -> Result<Value> {
    let item = match spec.kind {
        InputType::TextList => Value::String(text.into()),
        InputType::IntegerList => Value::Integer(
            text.parse()
                .with_context(|| format!("input {:?} requires an integer", spec.name))?,
        ),
        InputType::UnsignedIntegerList => Value::Number(
            text.parse::<u64>()
                .with_context(|| format!("input {:?} requires a nonnegative integer", spec.name))?
                .into(),
        ),
        InputType::UsizeList => Value::Number(
            (usize::try_from(
                text.parse::<u64>()
                    .with_context(|| format!("input {:?} requires an integer", spec.name))?,
            )
            .context("input does not fit in usize")? as u64)
                .into(),
        ),
        InputType::JsonList => crate::structured::parse(text.as_bytes())
            .with_context(|| format!("input {:?} requires JSON", spec.name))?,
        _ => bail!("duplicate program input {:?}", spec.name),
    };
    Ok(item)
}

fn is_list_type(kind: InputType) -> bool {
    matches!(
        kind,
        InputType::TextList
            | InputType::IntegerList
            | InputType::UnsignedIntegerList
            | InputType::UsizeList
            | InputType::JsonList
    )
}

/// Like `parse_cli`, but accepts repeated `(name, value)` pairs for `list of ...`
/// inputs in order. A single occurrence still parses JSON list syntax as before.
pub fn parse_cli_pairs(
    declarations: &[InputDeclaration],
    supplied: &[(String, String)],
) -> Result<BTreeMap<String, Value>> {
    let specs = validated_specs(declarations)?;
    let mut grouped: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (name, text) in supplied {
        let spec = specs
            .get(name.as_str())
            .ok_or_else(|| anyhow!("unknown program input {name:?}"))?;
        let entries = grouped.entry(name.as_str()).or_default();
        if !entries.is_empty() && !is_list_type(spec.kind) {
            bail!("duplicate program input {name:?}");
        }
        entries.push(text.as_str());
    }
    grouped
        .into_iter()
        .map(|(name, entries)| {
            let spec = specs
                .get(name)
                .ok_or_else(|| anyhow!("unknown program input {name:?}"))?;
            let value = if entries.len() == 1 {
                spec.parse_cli(entries[0])?
            } else {
                let items = entries
                    .into_iter()
                    .map(|text| parse_list_item(spec, text))
                    .collect::<Result<Vec<_>>>()?;
                let list = Value::List(items);
                spec.validate_value(&list)?;
                list
            };
            Ok((name.to_owned(), value))
        })
        .collect()
}

/// Bind the explicit Unix argv tail once at the process boundary. Named CLI
/// values take precedence, and runtime/checkpoint APIs receive ordinary inputs.
pub fn parse_cli_arguments(
    declarations: &[InputDeclaration],
    supplied: &BTreeMap<String, String>,
    arguments: &[String],
) -> Result<BTreeMap<String, Value>> {
    let values = parse_cli(declarations, supplied)?;
    bind_cli_arguments(declarations, values, arguments)
}

/// Like `parse_cli_arguments`, but accepts repeated `--input name=value` pairs for
/// `list of ...` inputs in order.
pub fn parse_cli_arguments_pairs(
    declarations: &[InputDeclaration],
    supplied: &[(String, String)],
    arguments: &[String],
) -> Result<BTreeMap<String, Value>> {
    let values = parse_cli_pairs(declarations, supplied)?;
    bind_cli_arguments(declarations, values, arguments)
}

fn bind_cli_arguments(
    declarations: &[InputDeclaration],
    mut values: BTreeMap<String, Value>,
    arguments: &[String],
) -> Result<BTreeMap<String, Value>> {
    let SplitArguments {
        flagged,
        positional: arguments,
    } = split_flags(declarations, arguments)?;
    // Precedence: explicit `--input NAME=VAL` wins over CLI flags and options.
    for (name, value) in flagged {
        values.entry(name).or_insert(value);
    }
    let variadic = declarations
        .iter()
        .any(|d| d.source == Some(InputSource::Arguments));
    let maximum = declarations
        .iter()
        .filter_map(|d| match d.source {
            Some(InputSource::Argument(position)) => Some(position),
            _ => None,
        })
        .max()
        .unwrap_or(0);
    if !variadic && arguments.len() > maximum {
        bail!(
            "program accepts at most {maximum} positional arguments; received {}",
            arguments.len()
        );
    }
    for input in declarations {
        if values.contains_key(&input.name) {
            continue;
        }
        let value = match input.source {
            Some(InputSource::Argument(position)) => arguments
                .get(position - 1)
                .map(|value| input.parse_cli(value))
                .transpose()?,
            Some(InputSource::Arguments) => Some(Value::List(
                arguments
                    .iter()
                    .map(|value| Value::String(value.clone()))
                    .collect(),
            )),
            _ => None,
        };
        if let Some(value) = value {
            input.validate_value(&value)?;
            values.insert(input.name.clone(), value);
        }
    }
    // An absent flag is false unless the program gives it a default or a fallback
    // environment variable (which `resolve` reads before falling back to false).
    for input in declarations {
        if matches!(input.source, Some(InputSource::Flag { env: None, .. }))
            && input.default.is_none()
            && !values.contains_key(&input.name)
        {
            values.insert(input.name.clone(), Value::Bool(false));
        }
    }
    Ok(values)
}

/// A flag or option spelling: `--` then a lowercase letter or digit, then lowercase
/// letters, digits or hyphens.
fn is_long_spelling(spelling: &str) -> bool {
    spelling.strip_prefix("--").is_some_and(|rest| {
        rest.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
            && rest
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    })
}

/// An alias: one dash and one letter or digit.
fn is_short_spelling(spelling: &str) -> bool {
    matches!(spelling.as_bytes(), [b'-', letter] if letter.is_ascii_alphanumeric())
}

/// Checks a flag or option declaration: its type, its spellings, and that no spelling
/// is declared twice. `--help` and `-h` belong to the generated help.
fn validate_flag_spelling<'a>(
    input: &'a InputDeclaration,
    spellings: &mut BTreeSet<&'a str>,
) -> Result<()> {
    let (name, alias) = match &input.source {
        Some(InputSource::Flag { name, alias, .. })
        | Some(InputSource::Option { name, alias, .. }) => (name.as_str(), alias.as_deref()),
        _ => return Ok(()),
    };
    match &input.source {
        Some(InputSource::Flag { .. }) if input.kind != InputType::Boolean => {
            bail!("line {}: flag {name:?} must be a boolean input", input.line)
        }
        Some(InputSource::Option { .. })
            if !matches!(
                input.kind,
                InputType::Text
                    | InputType::Path
                    | InputType::File
                    | InputType::Directory
                    | InputType::Integer
                    | InputType::UnsignedInteger
                    | InputType::Usize
                    | InputType::TextList
            ) =>
        {
            bail!(
                "line {}: option {name:?} must be a text or integer input",
                input.line
            )
        }
        _ => {}
    }
    if !is_long_spelling(name) {
        bail!(
            "line {}: flag or option name {name:?} must start with -- and use lowercase letters, digits or hyphens",
            input.line
        );
    }
    if name == "--help" || alias == Some("-h") {
        bail!(
            "line {}: --help and -h are reserved for the generated help",
            input.line
        );
    }
    if !spellings.insert(name) {
        bail!(
            "line {}: flag or option {name:?} is declared more than once",
            input.line
        );
    }
    if let Some(alias) = alias {
        if !is_short_spelling(alias) {
            bail!(
                "line {}: alias {alias:?} must be one dash and one letter or digit",
                input.line
            );
        }
        if !spellings.insert(alias) {
            bail!(
                "line {}: alias {alias:?} is declared more than once",
                input.line
            );
        }
    }
    Ok(())
}

/// The flag and option spellings a program declares, each mapped to its input.
struct FlagTable<'a> {
    by_spelling: BTreeMap<&'a str, &'a InputDeclaration>,
}

impl<'a> FlagTable<'a> {
    fn new(declarations: &'a [InputDeclaration]) -> Self {
        let mut by_spelling = BTreeMap::new();
        for input in declarations {
            if let Some(InputSource::Flag { name, alias, .. })
            | Some(InputSource::Option { name, alias, .. }) = &input.source
            {
                by_spelling.insert(name.as_str(), input);
                if let Some(alias) = alias {
                    by_spelling.insert(alias.as_str(), input);
                }
            }
        }
        Self { by_spelling }
    }

    fn is_empty(&self) -> bool {
        self.by_spelling.is_empty()
    }

    fn find(&self, spelling: &str) -> Option<&'a InputDeclaration> {
        self.by_spelling.get(spelling).copied()
    }

    fn known(&self) -> String {
        self.by_spelling
            .keys()
            .copied()
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Separates the declared flags and options from the positional arguments. A program
/// with no flags or options keeps every argument positional.
/// The declared flag and option values, and the arguments that stay positional.
struct SplitArguments {
    flagged: Vec<(String, Value)>,
    positional: Vec<String>,
}

/// Splits a cluster of single-letter flag aliases: `-vq` becomes `-v -q` when `-v` is a
/// declared flag. A dash-led argument whose first letter is not a declared flag alias is
/// kept as it is, so values such as `-1` stay positional. The argument after a bare option
/// spelling is that option's value and is never split.
fn expand_clusters(table: &FlagTable<'_>, arguments: &[String]) -> Result<Vec<String>> {
    let is_flag = |input: &InputDeclaration| matches!(input.source, Some(InputSource::Flag { .. }));
    let mut expanded = Vec::with_capacity(arguments.len());
    let mut value_next = false;
    let mut rest_positional = false;
    for argument in arguments {
        if rest_positional {
            expanded.push(argument.clone());
            continue;
        }
        if std::mem::take(&mut value_next) {
            expanded.push(argument.clone());
            continue;
        }
        if argument == "--" {
            rest_positional = true;
            expanded.push(argument.clone());
            continue;
        }
        if let Some(input) = table.find(argument) {
            value_next = !is_flag(input);
            expanded.push(argument.clone());
            continue;
        }
        let letters: Vec<char> = match argument.strip_prefix('-') {
            Some(rest) if !rest.starts_with('-') && !rest.contains('=') => rest.chars().collect(),
            _ => Vec::new(),
        };
        let leads_with_flag = letters
            .first()
            .is_some_and(|letter| table.find(&format!("-{letter}")).is_some_and(is_flag));
        if letters.len() < 2 || !leads_with_flag {
            expanded.push(argument.clone());
            continue;
        }
        for letter in letters {
            let spelling = format!("-{letter}");
            match table.find(&spelling) {
                Some(input) if is_flag(input) => expanded.push(spelling),
                Some(_) => {
                    bail!("{spelling} in {argument:?} is an option; a cluster combines flags")
                }
                None => bail!(
                    "unknown flag {spelling:?} in {argument:?}; the program declares {}",
                    table.known()
                ),
            }
        }
    }
    Ok(expanded)
}

fn split_flags(declarations: &[InputDeclaration], arguments: &[String]) -> Result<SplitArguments> {
    let table = FlagTable::new(declarations);
    if table.is_empty() {
        return Ok(SplitArguments {
            flagged: Vec::new(),
            positional: arguments.to_vec(),
        });
    }
    let expanded = expand_clusters(&table, arguments)?;
    // Tracks (input name, value, flag polarity where Some(true) = --flag and Some(false) = --no-flag).
    let mut found: Vec<(String, Value, Option<bool>)> = Vec::new();
    let mut positional = Vec::new();
    let mut remaining = expanded.iter();
    while let Some(argument) = remaining.next() {
        if argument == "--" {
            positional.extend(remaining.cloned());
            break;
        }
        // `--name=value` carries its value; a bare spelling takes the next argument.
        let (spelling, inline) = match argument.split_once('=') {
            Some((head, value)) if head.starts_with("--") => (head, Some(value)),
            _ => (argument.as_str(), None),
        };
        let Some(input) = table.find(spelling) else {
            if let Some(base) = spelling.strip_prefix("--no-") {
                let target_spelling = format!("--{base}");
                if let Some(target) = table.find(&target_spelling) {
                    match &target.source {
                        Some(InputSource::Flag { .. }) if !target_spelling.starts_with("--no-") => {
                            if inline.is_some() {
                                bail!("{spelling} takes no value");
                            }
                            match found.iter_mut().find(|(name, _, _)| *name == target.name) {
                                Some((_, _, Some(false))) => {
                                    bail!("{spelling} is given more than once");
                                }
                                Some((_, value, polarity)) => {
                                    // Last-flag-wins between `--flag` and `--no-flag`.
                                    *value = Value::Bool(false);
                                    *polarity = Some(false);
                                }
                                None => {
                                    found.push((
                                        target.name.clone(),
                                        Value::Bool(false),
                                        Some(false),
                                    ));
                                }
                            }
                            continue;
                        }
                        Some(InputSource::Option { .. }) => {
                            bail!(
                                "cannot negate option {target_spelling:?} with {spelling:?}; negation applies only to boolean flags"
                            );
                        }
                        _ => {}
                    }
                }
            }
            if argument.starts_with("--") {
                bail!(
                    "unknown flag {spelling:?}; the program declares {}",
                    table.known()
                );
            }
            positional.push(argument.clone());
            continue;
        };
        let earlier = found.iter().position(|(name, _, _)| *name == input.name);
        match &input.source {
            Some(InputSource::Flag { .. }) => {
                if inline.is_some() {
                    bail!("{spelling} takes no value");
                }
                match earlier.and_then(|index| found.get_mut(index)) {
                    Some((_, _, Some(true))) => {
                        bail!("{spelling} is given more than once");
                    }
                    Some((_, value, polarity)) => {
                        // Last-flag-wins between `--no-flag` and `--flag`.
                        *value = Value::Bool(true);
                        *polarity = Some(true);
                    }
                    None => found.push((input.name.clone(), Value::Bool(true), Some(true))),
                }
            }
            _ => {
                // A `list of text` option repeats: each occurrence adds one item, in order.
                if earlier.is_some() && input.kind != InputType::TextList {
                    bail!("{spelling} is given more than once");
                }
                let text = match inline {
                    Some(text) => text.to_owned(),
                    None => remaining
                        .next()
                        .with_context(|| format!("{spelling} needs a value"))?
                        .clone(),
                };
                if input.kind == InputType::TextList {
                    if text.contains('\0') {
                        bail!("input {:?} contains a NUL byte", input.name);
                    }
                    let item = Value::String(text);
                    match earlier.and_then(|index| found.get_mut(index)) {
                        Some((_, Value::List(items), _)) => items.push(item),
                        _ => found.push((input.name.clone(), Value::List(vec![item]), None)),
                    }
                } else {
                    found.push((input.name.clone(), input.parse_cli(&text)?, None));
                }
            }
        }
    }
    Ok(SplitArguments {
        flagged: found
            .into_iter()
            .map(|(name, value, _)| (name, value))
            .collect(),
        positional,
    })
}

/// Whether the program declares any flag or option.
pub fn declares_flags(declarations: &[InputDeclaration]) -> bool {
    !FlagTable::new(declarations).is_empty()
}

/// Whether the arguments ask for the generated help. `--help` does for any program;
/// `-h` only for programs that declare flags or options, since it is otherwise a value.
pub fn is_help_request(declarations: &[InputDeclaration], arguments: &[String]) -> bool {
    match arguments.first().map(String::as_str) {
        Some("--help") => true,
        Some("-h") => declares_flags(declarations),
        _ => false,
    }
}

/// Describe a partial input interface without requiring values or running effects.
/// Types use language spellings; defaults and effective values use native JSON.
pub fn describe(
    declarations: &[InputDeclaration],
    supplied: &BTreeMap<String, Value>,
) -> Result<serde_json::Value> {
    describe_with_output(declarations, supplied, None)
}

/// `describe` for a whole program: the same input description, plus an `output` object
/// when the program declares its result with `produce`. Without a declaration the
/// object has no `output` key, so its output is unchanged.
pub fn describe_with_output(
    declarations: &[InputDeclaration],
    supplied: &BTreeMap<String, Value>,
    output: Option<&OutputDeclaration>,
) -> Result<serde_json::Value> {
    let known = known_values(declarations, supplied)?;
    let mut inputs = Vec::with_capacity(declarations.len());
    let mut missing = Vec::new();
    for input in declarations {
        let mut spec = serde_json::json!({
            "name": input.name, "type": input.kind.to_string(),
            "line": input.line, "required": input.default.is_none()
        });
        if let Some(default) = &input.default {
            spec["default"] = literal_json(default)?;
        }
        match &input.source {
            Some(InputSource::Environment(name)) => {
                spec["source"] = if input.public {
                    serde_json::json!({"kind":"environment", "name":name, "public":true})
                } else {
                    serde_json::json!({"kind":"environment", "name":name})
                };
            }
            Some(InputSource::Argument(position)) => {
                spec["source"] = serde_json::json!({"kind":"argument", "position":position});
            }
            Some(InputSource::Arguments) => {
                spec["source"] = serde_json::json!({"kind":"arguments"});
            }
            Some(InputSource::ProgramDirectory) => {
                spec["source"] = serde_json::json!({"kind":"program_directory"});
            }
            Some(InputSource::ProgramPath) => {
                spec["source"] = serde_json::json!({"kind":"program_path"});
            }
            Some(InputSource::Prompt { question, secret }) => {
                spec["source"] =
                    serde_json::json!({"kind":"prompt", "question":question, "secret":secret});
            }
            Some(InputSource::Flag { name, alias, env }) => {
                let mut source = serde_json::json!({"kind":"flag", "name":name, "alias":alias});
                if let Some(env) = env {
                    source["env"] = env.clone().into();
                    if input.public {
                        source["public"] = true.into();
                    }
                }
                spec["source"] = source;
            }
            Some(InputSource::Option { name, alias, env }) => {
                let mut source = serde_json::json!({"kind":"option", "name":name, "alias":alias});
                if let Some(env) = env {
                    source["env"] = env.clone().into();
                    if input.public {
                        source["public"] = true.into();
                    }
                }
                spec["source"] = source;
            }
            None => {}
        }
        if let Some(text) = &input.description {
            spec["description"] = text.clone().into();
        }
        if let Some(choices) = &input.choices {
            spec["choices"] = choices.clone().into();
        }
        // A sensitive input's value is never printed, so it is withheld, not shown.
        let secret = crate::ast::is_sensitive(input);
        if let Some(value) = known.get(&input.name) {
            if secret {
                spec["value_withheld"] = true.into();
            } else {
                spec["value"] = literal_json(value)?;
            }
        } else {
            missing.push(&input.name);
        }
        inputs.push(spec);
    }
    let mut description = serde_json::json!({
        "protocol": "execute.inspect/1", "validation": "static",
        "language_version": crate::parser::LANGUAGE_VERSION,
        "inputs": inputs, "inputs_complete": missing.is_empty(), "missing_inputs": missing
    });
    if let Some(output) = output {
        description["output"] = output_description(output);
    }
    Ok(description)
}

fn output_description(output: &OutputDeclaration) -> serde_json::Value {
    let mut spec = serde_json::json!({"type": output.kind.label(), "line": output.line});
    if let Some(text) = &output.description {
        spec["description"] = text.clone().into();
    }
    spec
}

pub(crate) fn literal_json(value: &Value) -> Result<serde_json::Value> {
    crate::structured::to_json(value).context("input inspection requires literal values")
}

pub(crate) fn known_values(
    declarations: &[InputDeclaration],
    supplied: &BTreeMap<String, Value>,
) -> Result<BTreeMap<String, Value>> {
    let specs = validated_specs(declarations)?;
    let mut values = declarations
        .iter()
        .filter_map(|d| {
            d.default
                .as_ref()
                .map(|value| (d.name.clone(), value.clone()))
        })
        .collect::<BTreeMap<_, _>>();
    for (name, value) in supplied {
        let input = specs
            .get(name.as_str())
            .ok_or_else(|| anyhow!("unknown program input {name:?}"))?;
        input.validate_value(value)?;
        values.insert(name.clone(), value.clone());
    }
    Ok(values)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn declaration(kind: InputType) -> InputDeclaration {
        InputDeclaration {
            name: "answer".into(),
            kind,
            default: None,
            source: None,
            public: false,
            line: 1,
            description: None,
            choices: None,
            schema_path: None,
        }
    }

    #[test]
    fn input_validation_distinguishes_type_overflow_and_nul() {
        let wrong_type = declaration(InputType::Text).validate_value(&Value::Integer(5));
        assert!(wrong_type.unwrap_err().to_string().contains("got number"));
        let overflow = declaration(InputType::Integer).validate_value(&Value::Number(
            serde_json::Number::from(9_223_372_036_854_775_808u64),
        ));
        assert!(overflow.unwrap_err().to_string().contains("64-bit integer"));
        let nul = declaration(InputType::Text).validate_value(&Value::String("x\0y".into()));
        assert!(nul.unwrap_err().to_string().contains("NUL byte"));
    }

    #[cfg(all(feature = "live", not(target_arch = "wasm32")))]
    #[test]
    fn live_unsigned_integer_lists_preserve_exact_json_numbers() {
        let cases = [
            (InputType::UnsignedIntegerList, u64::MAX),
            (InputType::UsizeList, 42),
        ];

        for (kind, value) in cases {
            let parsed = declaration(kind)
                .parse_json(&serde_json::json!([value]))
                .unwrap();
            assert_eq!(
                parsed,
                Value::List(vec![Value::Number(serde_json::Number::from(value))])
            );
        }
    }

    #[test]
    fn null_is_reserved_as_an_input_name() {
        let mut input = declaration(InputType::Text);
        input.name = "null".into();
        assert!(validate(&[input])
            .unwrap_err()
            .to_string()
            .contains("invalid input name"));
    }
}
