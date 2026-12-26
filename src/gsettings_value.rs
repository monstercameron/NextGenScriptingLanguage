//! Parser for the GVariant text that `gsettings get` prints (issue #413).
//!
//! `gsettings get` prints values in GVariant text form: `'dark'`, `true`, `1.5`,
//! `uint32 7`, `['a', 'b']`, `(1, 'x')`, `@a{sv} {'k': <1>}`. [`parse_gvariant_text`]
//! maps that text to a `serde_json::Value`. It starts no process and reads no file.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// Maximum accepted length for a GSettings schema ID.
const MAX_SCHEMA_LEN: usize = 255;
/// Maximum accepted length for a GSettings key name.
const MAX_KEY_LEN: usize = 128;
/// Maximum accepted length for a dconf path prefix or section path.
const MAX_DCONF_PATH_LEN: usize = 512;
/// Maximum accepted length for a GNOME Shell extension UUID.
const MAX_EXTENSION_UUID_LEN: usize = 255;
/// Epsilon used when matching Mutter fractional monitor scales.
const SCALE_EPSILON: f64 = 1e-4;

/// Mutter `ApplyMonitorsConfig` method `0`: verify config without applying.
pub const MUTTER_METHOD_VERIFY: u32 = 0;
/// Mutter `ApplyMonitorsConfig` method `1`: apply temporarily (revert unless confirmed).
pub const MUTTER_METHOD_TEMPORARY: u32 = 1;
/// Mutter `ApplyMonitorsConfig` method `2`: apply persistently.
pub const MUTTER_METHOD_PERSISTENT: u32 = 2;

/// Nesting limit for arrays, tuples, dictionaries and variants.
const MAX_DEPTH: usize = 128;

/// A parse failure, with the byte offset in the input where it was detected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GVariantError {
    pub offset: usize,
    pub message: String,
}

impl fmt::Display for GVariantError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "invalid GVariant text at byte {}: {}",
            self.offset, self.message
        )
    }
}

impl std::error::Error for GVariantError {}

/// Parses one GVariant text value, as printed by `gsettings get`.
///
/// Booleans, strings, integers and doubles map to JSON scalars. Arrays and tuples
/// map to JSON arrays, and dictionaries with string keys map to JSON objects. Variant
/// wrappers `<...>` and type annotations (`@as`, `uint32 7`) are unwrapped. Values
/// JSON cannot hold (non-finite doubles, `nothing`, `just`, non-string dictionary
/// keys) and malformed text return a [`GVariantError`].
pub fn parse_gvariant_text(text: &str) -> Result<Value, GVariantError> {
    let mut parser = Parser {
        src: text,
        pos: 0,
        depth: 0,
    };
    let value = parser.value()?;
    parser.skip_ws();
    if parser.pos != text.len() {
        return Err(parser.error("unexpected text after the value"));
    }
    Ok(value)
}

#[derive(Debug, Clone, Copy)]
enum Num {
    Int(i128),
    Float(f64),
}

struct Parser<'a> {
    src: &'a str,
    pos: usize,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn error(&self, message: impl Into<String>) -> GVariantError {
        GVariantError {
            offset: self.pos,
            message: message.into(),
        }
    }

    fn peek(&self) -> Option<char> {
        self.src[self.pos..].chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += c.len_utf8();
        Some(c)
    }

    fn skip_ws(&mut self) {
        while self.peek().is_some_and(char::is_whitespace) {
            self.bump();
        }
    }

    fn take_while(&mut self, keep: impl Fn(char) -> bool) -> &'a str {
        let src: &'a str = self.src;
        let start = self.pos;
        while let Some(c) = self.peek() {
            if !keep(c) {
                break;
            }
            self.pos += c.len_utf8();
        }
        &src[start..self.pos]
    }

    fn expect(&mut self, want: char) -> Result<(), GVariantError> {
        match self.peek() {
            Some(c) if c == want => {
                self.bump();
                Ok(())
            }
            Some(c) => Err(self.error(format!("expected '{want}', found '{c}'"))),
            None => Err(self.error(format!("expected '{want}', found end of input"))),
        }
    }

    fn value(&mut self) -> Result<Value, GVariantError> {
        if self.depth >= MAX_DEPTH {
            return Err(self.error("value nests too deeply"));
        }
        self.depth += 1;
        let result = self.value_inner();
        self.depth -= 1;
        result
    }

    fn value_inner(&mut self) -> Result<Value, GVariantError> {
        self.skip_ws();
        match self.peek() {
            None => Err(self.error("expected a value, found end of input")),
            Some('@') => {
                // A type annotation such as `@as` or `@a{sv}` is implied by the value
                // that follows, so the annotation is skipped.
                self.bump();
                if self.take_while(|c| !c.is_whitespace()).is_empty() {
                    return Err(self.error("expected a type after '@'"));
                }
                self.value()
            }
            Some('<') => {
                self.bump();
                let value = self.value()?;
                self.skip_ws();
                self.expect('>')?;
                Ok(value)
            }
            Some('\'' | '"') => self.string().map(Value::String),
            Some('[') => {
                self.expect('[')?;
                Ok(Value::Array(self.sequence(']', false)?))
            }
            Some('(') => {
                self.expect('(')?;
                Ok(Value::Array(self.sequence(')', true)?))
            }
            Some('{') => self.dict(),
            Some(c) if c == '-' || c.is_ascii_digit() => {
                let n = self.number()?;
                self.json_number(n)
            }
            Some(c) if c.is_ascii_alphabetic() => self.keyword(),
            Some(c) => Err(self.error(format!("unexpected character '{c}'"))),
        }
    }

    /// Parses `value, value, ...` up to `close`, which is consumed.
    fn sequence(&mut self, close: char, trailing_comma: bool) -> Result<Vec<Value>, GVariantError> {
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(close) {
            self.bump();
            return Ok(items);
        }
        loop {
            items.push(self.value()?);
            self.skip_ws();
            match self.peek() {
                Some(',') => {
                    self.bump();
                    self.skip_ws();
                    if trailing_comma && self.peek() == Some(close) {
                        self.bump();
                        return Ok(items);
                    }
                }
                Some(c) if c == close => {
                    self.bump();
                    return Ok(items);
                }
                _ => return Err(self.error(format!("expected ',' or '{close}'"))),
            }
        }
    }

    /// Parses `{key: value, ...}`. Keys must be strings, and repeated keys are rejected.
    fn dict(&mut self) -> Result<Value, GVariantError> {
        self.expect('{')?;
        let mut map = serde_json::Map::new();
        self.skip_ws();
        if self.peek() == Some('}') {
            self.bump();
            return Ok(Value::Object(map));
        }
        loop {
            self.skip_ws();
            let key_offset = self.pos;
            let key = match self.value()? {
                Value::String(s) => s,
                _ => {
                    return Err(GVariantError {
                        offset: key_offset,
                        message: "dictionary keys must be strings".to_string(),
                    })
                }
            };
            if map.contains_key(&key) {
                return Err(GVariantError {
                    offset: key_offset,
                    message: format!("duplicate dictionary key '{key}'"),
                });
            }
            self.skip_ws();
            self.expect(':')?;
            let value = self.value()?;
            map.insert(key, value);
            self.skip_ws();
            match self.peek() {
                Some(',') => {
                    self.bump();
                }
                Some('}') => {
                    self.bump();
                    return Ok(Value::Object(map));
                }
                _ => return Err(self.error("expected ',' or '}' in dictionary")),
            }
        }
    }

    /// Parses a quoted string. GVariant text uses single quotes; double quotes are also accepted.
    fn string(&mut self) -> Result<String, GVariantError> {
        let quote = self.bump().ok_or_else(|| self.error("expected a quote"))?;
        let mut out = String::new();
        loop {
            match self.bump() {
                None => return Err(self.error("unterminated string")),
                Some(c) if c == quote => return Ok(out),
                Some('\\') => {
                    let c = self.escape()?;
                    out.push(c);
                }
                Some(c) => out.push(c),
            }
        }
    }

    fn escape(&mut self) -> Result<char, GVariantError> {
        let c = self
            .bump()
            .ok_or_else(|| self.error("unterminated escape sequence"))?;
        let decoded = match c {
            '\\' | '\'' | '"' => c,
            'a' => '\u{7}',
            'b' => '\u{8}',
            'f' => '\u{c}',
            'n' => '\n',
            'r' => '\r',
            't' => '\t',
            'v' => '\u{b}',
            'u' | 'U' => {
                let width = if c == 'u' { 4 } else { 8 };
                let mut code: u32 = 0;
                for _ in 0..width {
                    let digit = self
                        .bump()
                        .and_then(|d| d.to_digit(16))
                        .ok_or_else(|| self.error("expected hex digits in escape"))?;
                    code = code * 16 + digit;
                }
                char::from_u32(code).ok_or_else(|| self.error("escape is not a valid character"))?
            }
            _ => return Err(self.error(format!("unknown escape '\\{c}'"))),
        };
        Ok(decoded)
    }

    /// Parses a number: an optionally negative integer, a decimal or exponent form
    /// (a double), or a `0x` hex integer as GVariant prints bytes.
    fn number(&mut self) -> Result<Num, GVariantError> {
        let src: &'a str = self.src;
        let start = self.pos;
        if src[self.pos..].starts_with("0x") {
            self.pos += 2;
            let digits = self.take_while(|c| c.is_ascii_hexdigit());
            if digits.is_empty() {
                return Err(self.error("expected hex digits after '0x'"));
            }
            let value = u64::from_str_radix(digits, 16)
                .map_err(|_| self.error("hex number out of range"))?;
            return Ok(Num::Int(i128::from(value)));
        }
        if self.peek() == Some('-') {
            self.bump();
        }
        if self.take_while(|c| c.is_ascii_digit()).is_empty() {
            return Err(self.error("expected a number"));
        }
        let mut is_float = false;
        if self.peek() == Some('.') {
            is_float = true;
            self.bump();
            if self.take_while(|c| c.is_ascii_digit()).is_empty() {
                return Err(self.error("expected digits after '.'"));
            }
        }
        if matches!(self.peek(), Some('e' | 'E')) {
            is_float = true;
            self.bump();
            if matches!(self.peek(), Some('+' | '-')) {
                self.bump();
            }
            if self.take_while(|c| c.is_ascii_digit()).is_empty() {
                return Err(self.error("expected digits in exponent"));
            }
        }
        let text = &src[start..self.pos];
        if is_float {
            let f: f64 = text
                .parse()
                .map_err(|_| self.error("invalid floating-point number"))?;
            Ok(Num::Float(f))
        } else {
            let i: i128 = text
                .parse()
                .map_err(|_| self.error("integer out of range"))?;
            Ok(Num::Int(i))
        }
    }

    fn json_number(&self, n: Num) -> Result<Value, GVariantError> {
        match n {
            Num::Int(i) => {
                if let Ok(u) = u64::try_from(i) {
                    Ok(Value::from(u))
                } else if let Ok(s) = i64::try_from(i) {
                    Ok(Value::from(s))
                } else {
                    Err(self.error("integer out of range"))
                }
            }
            Num::Float(f) => serde_json::Number::from_f64(f)
                .map(Value::Number)
                .ok_or_else(|| self.error("floating-point number is not finite")),
        }
    }

    /// Parses `true`, `false`, or a typed number such as `uint32 7` or `double 1.5`.
    fn keyword(&mut self) -> Result<Value, GVariantError> {
        let start = self.pos;
        let word = self.take_while(|c| c.is_ascii_alphanumeric());
        match word {
            "true" => Ok(Value::Bool(true)),
            "false" => Ok(Value::Bool(false)),
            "double" | "byte" | "int16" | "uint16" | "int32" | "uint32" | "int64" | "uint64"
            | "handle" => {
                self.skip_ws();
                let at = self.pos;
                let n = self.number()?;
                let typed = if word == "double" {
                    match n {
                        Num::Float(f) => Num::Float(f),
                        Num::Int(i) => Num::Float(i as f64),
                    }
                } else {
                    match n {
                        Num::Int(i) => {
                            let (min, max) = integer_range(word);
                            if i < min || i > max {
                                return Err(GVariantError {
                                    offset: at,
                                    message: format!("{i} is out of range for {word}"),
                                });
                            }
                            Num::Int(i)
                        }
                        Num::Float(_) => {
                            return Err(GVariantError {
                                offset: at,
                                message: format!("{word} needs an integer"),
                            })
                        }
                    }
                };
                self.json_number(typed)
            }
            other => Err(GVariantError {
                offset: start,
                message: format!("unsupported value '{other}'"),
            }),
        }
    }
}

/// Inclusive bounds for a GVariant integer type name.
fn integer_range(ty: &str) -> (i128, i128) {
    match ty {
        "byte" => (0, 255),
        "int16" => (i16::MIN.into(), i16::MAX.into()),
        "uint16" => (0, u16::MAX.into()),
        "int32" | "handle" => (i32::MIN.into(), i32::MAX.into()),
        "uint32" => (0, u32::MAX.into()),
        "int64" => (i64::MIN.into(), i64::MAX.into()),
        _ => (0, u64::MAX.into()),
    }
}

/// Formats a `serde_json::Value` as GVariant text suitable for `gsettings set`.
///
/// JSON `null` has no GVariant counterpart here and returns a [`GVariantError`].
/// Strings are single-quoted with GVariant escapes, arrays become `[...]`, and
/// objects become `{ 'key': value }`.
pub fn format_gvariant_text(value: &Value) -> Result<String, GVariantError> {
    let mut out = String::new();
    format_value(value, 0, &mut out)?;
    Ok(out)
}

fn format_value(value: &Value, depth: usize, out: &mut String) -> Result<(), GVariantError> {
    if depth >= MAX_DEPTH {
        return Err(GVariantError {
            offset: 0,
            message: "value nests too deeply".to_string(),
        });
    }
    match value {
        Value::Null => Err(GVariantError {
            offset: 0,
            message: "null cannot be formatted as GVariant text".to_string(),
        }),
        Value::Bool(b) => {
            out.push_str(if *b { "true" } else { "false" });
            Ok(())
        }
        Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                out.push_str(&u.to_string());
                Ok(())
            } else if let Some(i) = n.as_i64() {
                out.push_str(&i.to_string());
                Ok(())
            } else if let Some(f) = n.as_f64() {
                if !f.is_finite() {
                    return Err(GVariantError {
                        offset: 0,
                        message: "floating-point number is not finite".to_string(),
                    });
                }
                let formatted = f.to_string();
                out.push_str(&formatted);
                if !formatted.contains('.') && !formatted.contains('e') && !formatted.contains('E')
                {
                    out.push_str(".0");
                }
                Ok(())
            } else {
                Err(GVariantError {
                    offset: 0,
                    message: "number is out of range".to_string(),
                })
            }
        }
        Value::String(s) => {
            format_string(s, out);
            Ok(())
        }
        Value::Array(items) => {
            out.push('[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push_str(", ");
                }
                format_value(item, depth + 1, out)?;
            }
            out.push(']');
            Ok(())
        }
        Value::Object(map) => {
            out.push('{');
            for (idx, (k, v)) in map.iter().enumerate() {
                if idx > 0 {
                    out.push_str(", ");
                }
                format_string(k, out);
                out.push_str(": ");
                format_value(v, depth + 1, out)?;
            }
            out.push('}');
            Ok(())
        }
    }
}

fn format_string(s: &str, out: &mut String) {
    out.push('\'');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\u{7}' => out.push_str("\\a"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{b}' => out.push_str("\\v"),
            c if c.is_control() => {
                let code = c as u32;
                if code <= 0xffff {
                    out.push_str(&format!("\\u{code:04x}"));
                } else {
                    out.push_str(&format!("\\U{code:08x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('\'');
}

fn invalid_at(offset: usize, message: impl Into<String>) -> GVariantError {
    GVariantError {
        offset,
        message: message.into(),
    }
}

/// Validates a GSettings schema ID such as `org.gnome.desktop.interface`.
///
/// Requires at least two dot-separated segments starting with an ASCII letter,
/// containing only ASCII alphanumerics, `_`, or `-`, and not ending in `-`.
pub fn validate_schema_id(schema: &str) -> Result<(), GVariantError> {
    if schema.is_empty() {
        return Err(invalid_at(0, "schema ID must not be empty"));
    }
    if schema.len() > MAX_SCHEMA_LEN {
        return Err(invalid_at(
            0,
            format!("schema ID exceeds {MAX_SCHEMA_LEN} bytes"),
        ));
    }
    if schema.starts_with('-') {
        return Err(invalid_at(0, "schema ID must not start with '-'"));
    }
    let mut offset = 0usize;
    let mut count = 0usize;
    for segment in schema.split('.') {
        count += 1;
        if segment.is_empty() {
            return Err(invalid_at(offset, "schema ID contains an empty segment"));
        }
        let mut chars = segment.chars();
        let first = chars.next().expect("non-empty segment");
        if !first.is_ascii_alphabetic() {
            return Err(invalid_at(
                offset,
                format!("schema ID segment '{segment}' must start with an ASCII letter"),
            ));
        }
        let mut seg_offset = offset + first.len_utf8();
        for ch in chars {
            if !(ch.is_ascii_alphanumeric() || ch == '_' || ch == '-') {
                return Err(invalid_at(
                    seg_offset,
                    format!("invalid character '{ch}' in schema ID"),
                ));
            }
            seg_offset += ch.len_utf8();
        }
        if segment.ends_with('-') {
            return Err(invalid_at(
                offset + segment.len().saturating_sub(1),
                format!("schema ID segment '{segment}' must not end with '-'"),
            ));
        }
        offset += segment.len() + 1;
    }
    if count < 2 {
        return Err(invalid_at(
            0,
            "schema ID must contain at least two dot-separated segments",
        ));
    }
    Ok(())
}

/// Validates a GSettings key name such as `color-scheme`.
///
/// Follows the GLib GSettings schema rules: lowercase ASCII letter first,
/// remaining characters in `[a-z0-9-]`, no trailing `-`, and no `--`.
pub fn validate_key_name(key: &str) -> Result<(), GVariantError> {
    if key.is_empty() {
        return Err(invalid_at(0, "key name must not be empty"));
    }
    if key.len() > MAX_KEY_LEN {
        return Err(invalid_at(
            0,
            format!("key name exceeds {MAX_KEY_LEN} bytes"),
        ));
    }
    let mut chars = key.chars();
    let first = chars.next().expect("non-empty key");
    if !first.is_ascii_lowercase() {
        return Err(invalid_at(
            0,
            "key name must start with a lowercase ASCII letter",
        ));
    }
    let mut prev = first;
    let mut offset = first.len_utf8();
    for ch in chars {
        if !(ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-') {
            return Err(invalid_at(
                offset,
                format!("invalid character '{ch}' in key name"),
            ));
        }
        if ch == '-' && prev == '-' {
            return Err(invalid_at(
                offset,
                "key name must not contain consecutive hyphens",
            ));
        }
        prev = ch;
        offset += ch.len_utf8();
    }
    if key.ends_with('-') {
        return Err(invalid_at(
            key.len().saturating_sub(1),
            "key name must not end with '-'",
        ));
    }
    Ok(())
}

fn validate_path_segment(segment: &str, offset: usize, label: &str) -> Result<(), GVariantError> {
    if segment.is_empty() {
        return Err(invalid_at(
            offset,
            format!("{label} contains an empty segment"),
        ));
    }
    if segment == "." || segment == ".." {
        return Err(invalid_at(
            offset,
            format!("{label} must not contain '{segment}' traversal segments"),
        ));
    }
    if segment.starts_with('-') {
        return Err(invalid_at(
            offset,
            format!("{label} segment '{segment}' must not start with '-'"),
        ));
    }
    let mut pos = offset;
    for ch in segment.chars() {
        if !(ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-')) {
            return Err(invalid_at(
                pos,
                format!("invalid character '{ch}' in {label}"),
            ));
        }
        pos += ch.len_utf8();
    }
    Ok(())
}

/// Validates a dconf directory path prefix such as `/` or `/org/gnome/desktop/interface/`.
pub fn validate_dconf_path(path: &str) -> Result<(), GVariantError> {
    if path.is_empty() {
        return Err(invalid_at(0, "dconf path must not be empty"));
    }
    if path.len() > MAX_DCONF_PATH_LEN {
        return Err(invalid_at(
            0,
            format!("dconf path exceeds {MAX_DCONF_PATH_LEN} bytes"),
        ));
    }
    if !path.starts_with('/') {
        return Err(invalid_at(0, "dconf path must start with '/'"));
    }
    if !path.ends_with('/') {
        return Err(invalid_at(
            path.len().saturating_sub(1),
            "dconf path must end with '/'",
        ));
    }
    if path == "/" {
        return Ok(());
    }
    let inner = &path[1..path.len() - 1];
    let mut offset = 1usize;
    for segment in inner.split('/') {
        validate_path_segment(segment, offset, "dconf path")?;
        offset += segment.len() + 1;
    }
    Ok(())
}

fn validate_dconf_section_path(section: &str, line_offset: usize) -> Result<(), GVariantError> {
    if section.is_empty() {
        return Err(invalid_at(line_offset, "dconf section must not be empty"));
    }
    if section.len() > MAX_DCONF_PATH_LEN {
        return Err(invalid_at(
            line_offset,
            format!("dconf section exceeds {MAX_DCONF_PATH_LEN} bytes"),
        ));
    }
    if section == "/" {
        return Ok(());
    }
    if section.starts_with('/') || section.ends_with('/') {
        return Err(invalid_at(
            line_offset,
            format!(
                "dconf section '{section}' must be '/' or relative without leading/trailing '/'"
            ),
        ));
    }
    let mut offset = line_offset;
    for segment in section.split('/') {
        validate_path_segment(segment, offset, "dconf section")?;
        offset += segment.len() + 1;
    }
    Ok(())
}

/// Validates a GNOME Shell extension UUID such as `ubuntu-dock@ubuntu.com`
/// or `blur-my-shell@aunetx`.
pub fn validate_extension_uuid(uuid: &str) -> Result<(), GVariantError> {
    if uuid.is_empty() {
        return Err(invalid_at(0, "extension UUID must not be empty"));
    }
    if uuid.len() > MAX_EXTENSION_UUID_LEN {
        return Err(invalid_at(
            0,
            format!("extension UUID exceeds {MAX_EXTENSION_UUID_LEN} bytes"),
        ));
    }
    if uuid.starts_with('-') {
        return Err(invalid_at(0, "extension UUID must not start with '-'"));
    }
    let Some((local, domain)) = uuid.split_once('@') else {
        return Err(invalid_at(0, "extension UUID must contain '@'"));
    };
    if domain.contains('@') {
        return Err(invalid_at(
            local.len() + 1,
            "extension UUID must contain exactly one '@'",
        ));
    }
    if local.is_empty() {
        return Err(invalid_at(0, "extension UUID local part must not be empty"));
    }
    let mut pos = 0usize;
    for ch in local.chars() {
        if !(ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '+' | '-')) {
            return Err(invalid_at(
                pos,
                format!("invalid character '{ch}' in extension UUID"),
            ));
        }
        pos += ch.len_utf8();
    }
    if domain.is_empty() {
        return Err(invalid_at(
            local.len() + 1,
            "extension UUID domain part must not be empty",
        ));
    }
    let mut dom_offset = local.len() + 1;
    for label in domain.split('.') {
        if label.is_empty() {
            return Err(invalid_at(
                dom_offset,
                "extension UUID domain contains an empty label",
            ));
        }
        if label.starts_with('-') || label.ends_with('-') {
            return Err(invalid_at(
                dom_offset,
                format!("extension UUID domain label '{label}' must not start or end with '-'"),
            ));
        }
        let mut lpos = dom_offset;
        for ch in label.chars() {
            if !(ch.is_ascii_alphanumeric() || ch == '-') {
                return Err(invalid_at(
                    lpos,
                    format!("invalid character '{ch}' in extension UUID domain"),
                ));
            }
            lpos += ch.len_utf8();
        }
        dom_offset += label.len() + 1;
    }
    Ok(())
}

/// One decoded row from `gsettings list-recursively`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GSettingsEntry {
    pub schema: String,
    pub key: String,
    pub raw: String,
    pub value: Value,
}

/// Parses lines from `gsettings list-recursively <schema>` (or `<key> <value>` pairs
/// scoped to `schema`) into typed [`GSettingsEntry`] items.
pub fn parse_gsettings_list(
    schema: &str,
    text: &str,
) -> Result<Vec<GSettingsEntry>, GVariantError> {
    validate_schema_id(schema)?;
    let mut entries = Vec::new();
    let mut line_offset = 0usize;
    for line in text.split('\n') {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            let Some((first, rest)) = trimmed.split_once(char::is_whitespace) else {
                return Err(invalid_at(
                    line_offset,
                    format!(
                        "expected '<key> <value>' or '<schema> <key> <value>', got '{trimmed}'"
                    ),
                ));
            };
            let rest = rest.trim_start();
            let (entry_schema, key, raw_value) = if first == schema {
                let Some((k, v)) = rest.split_once(char::is_whitespace) else {
                    return Err(invalid_at(
                        line_offset,
                        format!("missing GVariant value for key in '{trimmed}'"),
                    ));
                };
                (first, k, v.trim_start())
            } else if first.contains('.') {
                return Err(invalid_at(
                    line_offset,
                    format!("entry schema '{first}' does not match requested schema '{schema}'"),
                ));
            } else {
                (schema, first, rest)
            };
            validate_key_name(key)?;
            let value = parse_gvariant_text(raw_value).map_err(|err| GVariantError {
                offset: line_offset + err.offset,
                message: err.message,
            })?;
            entries.push(GSettingsEntry {
                schema: entry_schema.to_string(),
                key: key.to_string(),
                raw: raw_value.to_string(),
                value,
            });
        }
        line_offset += line.len() + 1;
    }
    Ok(entries)
}

/// One INI stanza from a `dconf dump` output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DconfSection {
    pub path: String,
    pub entries: BTreeMap<String, String>,
}

/// Parsed representation of a `dconf dump` INI stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DconfDump {
    pub sections: Vec<DconfSection>,
}

impl DconfDump {
    /// Total number of key-value entries across all sections.
    pub fn key_count(&self) -> usize {
        self.sections.iter().map(|s| s.entries.len()).sum()
    }

    /// Converts all raw GVariant entry values into typed JSON values grouped by section path.
    pub fn to_json_values(&self) -> Result<Value, GVariantError> {
        let mut root = serde_json::Map::new();
        for section in &self.sections {
            let mut map = serde_json::Map::new();
            for (key, raw) in &section.entries {
                let value = parse_gvariant_text(raw)?;
                map.insert(key.clone(), value);
            }
            root.insert(section.path.clone(), Value::Object(map));
        }
        Ok(Value::Object(root))
    }
}

/// Parses `dconf dump` INI stanza text into a validated [`DconfDump`].
///
/// Validates section paths, key names, duplicate sections/keys, and each value as
/// GVariant text.
pub fn parse_dconf_dump(text: &str) -> Result<DconfDump, GVariantError> {
    let mut sections: Vec<DconfSection> = Vec::new();
    let mut seen_sections: BTreeSet<String> = BTreeSet::new();
    let mut current: Option<DconfSection> = None;
    let mut line_offset = 0usize;

    for raw_line in text.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            line_offset += raw_line.len() + 1;
            continue;
        }
        if trimmed.starts_with('[') {
            if !trimmed.ends_with(']') {
                return Err(invalid_at(line_offset, "unterminated dconf section header"));
            }
            let path = &trimmed[1..trimmed.len() - 1];
            validate_dconf_section_path(path, line_offset + 1)?;
            if !seen_sections.insert(path.to_string()) {
                return Err(invalid_at(
                    line_offset,
                    format!("duplicate dconf section '[{path}]'"),
                ));
            }
            if let Some(prev) = current.take() {
                sections.push(prev);
            }
            current = Some(DconfSection {
                path: path.to_string(),
                entries: BTreeMap::new(),
            });
        } else {
            let Some(section) = current.as_mut() else {
                return Err(invalid_at(
                    line_offset,
                    "dconf entry appears before any section header",
                ));
            };
            let Some((key, raw_value)) = trimmed.split_once('=') else {
                return Err(invalid_at(
                    line_offset,
                    format!("expected 'key=value' in dconf section '[{}]'", section.path),
                ));
            };
            let key = key.trim();
            let raw_value = raw_value.trim();
            validate_key_name(key)
                .map_err(|err| invalid_at(line_offset + err.offset, err.message))?;
            if section.entries.contains_key(key) {
                return Err(invalid_at(
                    line_offset,
                    format!(
                        "duplicate key '{key}' in dconf section '[{}]'",
                        section.path
                    ),
                ));
            }
            parse_gvariant_text(raw_value).map_err(|err| GVariantError {
                offset: line_offset + err.offset,
                message: err.message,
            })?;
            section
                .entries
                .insert(key.to_string(), raw_value.to_string());
        }
        line_offset += raw_line.len() + 1;
    }

    if let Some(last) = current {
        sections.push(last);
    }
    Ok(DconfDump { sections })
}

/// Serializes a [`DconfDump`] back to canonical `dconf load` INI stanza text.
pub fn serialize_dconf_dump(dump: &DconfDump) -> Result<String, GVariantError> {
    let mut seen_sections: BTreeSet<&str> = BTreeSet::new();
    let mut out = String::new();
    for (idx, section) in dump.sections.iter().enumerate() {
        validate_dconf_section_path(&section.path, 0)?;
        if !seen_sections.insert(section.path.as_str()) {
            return Err(invalid_at(
                0,
                format!("duplicate dconf section '[{}]'", section.path),
            ));
        }
        if idx > 0 {
            out.push('\n');
        }
        out.push('[');
        out.push_str(&section.path);
        out.push_str("]\n");
        for (key, raw_value) in &section.entries {
            validate_key_name(key)?;
            parse_gvariant_text(raw_value)?;
            out.push_str(key);
            out.push('=');
            out.push_str(raw_value);
            out.push('\n');
        }
    }
    Ok(out)
}

/// One display mode advertised by `org.gnome.Mutter.DisplayConfig.GetCurrentState`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DisplayMode {
    pub id: String,
    pub width: u32,
    pub height: u32,
    pub refresh_rate: f64,
    pub preferred_scale: f64,
    pub supported_scales: Vec<f64>,
    pub is_current: bool,
    pub is_preferred: bool,
}

/// One physical monitor connector reported by Mutter `DisplayConfig`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MonitorConnector {
    pub connector: String,
    pub vendor: String,
    pub product: String,
    pub serial: String,
    pub modes: Vec<DisplayMode>,
    pub is_builtin: bool,
    pub display_name: Option<String>,
}

/// One logical monitor region in Mutter `DisplayConfig`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LogicalMonitor {
    pub x: i32,
    pub y: i32,
    pub scale: f64,
    pub transform: u32,
    pub primary: bool,
    pub monitors: Vec<String>,
}

/// Typed snapshot of `org.gnome.Mutter.DisplayConfig.GetCurrentState`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DisplayState {
    pub serial: u32,
    pub monitors: Vec<MonitorConnector>,
    pub logical_monitors: Vec<LogicalMonitor>,
    pub layout_mode: Option<u32>,
    pub supports_changing_layout_mode: Option<bool>,
}

/// Planned `org.gnome.Mutter.DisplayConfig.ApplyMonitorsConfig` update for one monitor scale.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MonitorScalePlan {
    pub serial: u32,
    pub apply_method: u32,
    pub logical_monitors: Vec<LogicalMonitor>,
    pub changed: bool,
    pub target_connector: String,
    pub previous_scale: f64,
    pub target_scale: f64,
    pub mode_id: String,
}

impl MonitorScalePlan {
    /// Renders the plan as a typed D-Bus method payload for `ApplyMonitorsConfig`.
    pub fn to_apply_config_json(&self) -> Value {
        serde_json::json!({
            "interface": "org.gnome.Mutter.DisplayConfig",
            "method": "ApplyMonitorsConfig",
            "serial": self.serial,
            "apply_method": self.apply_method,
            "logical_monitors": self.logical_monitors,
            "properties": {},
        })
    }
}

fn json_u32(
    obj: &serde_json::Map<String, Value>,
    field: &str,
    ctx: &str,
) -> Result<u32, GVariantError> {
    let raw = obj
        .get(field)
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_at(0, format!("{ctx}.{field} must be a non-negative integer")))?;
    u32::try_from(raw).map_err(|_| invalid_at(0, format!("{ctx}.{field} exceeds u32::MAX")))
}

fn json_i32(
    obj: &serde_json::Map<String, Value>,
    field: &str,
    ctx: &str,
) -> Result<i32, GVariantError> {
    let raw = obj
        .get(field)
        .and_then(Value::as_i64)
        .ok_or_else(|| invalid_at(0, format!("{ctx}.{field} must be an integer")))?;
    i32::try_from(raw).map_err(|_| invalid_at(0, format!("{ctx}.{field} is out of i32 range")))
}

fn json_pos_f64(
    obj: &serde_json::Map<String, Value>,
    field: &str,
    ctx: &str,
) -> Result<f64, GVariantError> {
    let f = obj
        .get(field)
        .and_then(Value::as_f64)
        .ok_or_else(|| invalid_at(0, format!("{ctx}.{field} must be a number")))?;
    if !f.is_finite() || f <= 0.0 {
        return Err(invalid_at(
            0,
            format!("{ctx}.{field} must be a positive finite number"),
        ));
    }
    Ok(f)
}

fn json_str<'a>(
    obj: &'a serde_json::Map<String, Value>,
    field: &str,
    ctx: &str,
) -> Result<&'a str, GVariantError> {
    obj.get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_at(0, format!("{ctx}.{field} must be a string")))
}

/// Parses a JSON-encoded `org.gnome.Mutter.DisplayConfig.GetCurrentState` snapshot.
pub fn parse_mutter_display_state(json: &Value) -> Result<DisplayState, GVariantError> {
    let obj = json
        .as_object()
        .ok_or_else(|| invalid_at(0, "DisplayConfig state must be a JSON object"))?;
    let serial = json_u32(obj, "serial", "state")?;

    let raw_monitors = obj
        .get("monitors")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid_at(0, "state.monitors must be an array"))?;
    let mut seen_connectors = BTreeSet::new();
    let mut monitors = Vec::with_capacity(raw_monitors.len());
    for (idx, item) in raw_monitors.iter().enumerate() {
        let ctx = format!("state.monitors[{idx}]");
        let mon = item
            .as_object()
            .ok_or_else(|| invalid_at(0, format!("{ctx} must be an object")))?;
        let connector = json_str(mon, "connector", &ctx)?;
        if connector.is_empty() || connector.chars().any(char::is_control) {
            return Err(invalid_at(
                0,
                format!("{ctx}.connector must be a non-empty printable string"),
            ));
        }
        if !seen_connectors.insert(connector.to_string()) {
            return Err(invalid_at(
                0,
                format!("duplicate monitor connector '{connector}'"),
            ));
        }
        let vendor = mon
            .get("vendor")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let product = mon
            .get("product")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let serial_str = mon
            .get("serial")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let is_builtin = mon
            .get("is_builtin")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let display_name = match mon.get("display_name") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => {
                return Err(invalid_at(
                    0,
                    format!("{ctx}.display_name must be a string or null"),
                ))
            }
        };

        let raw_modes = mon
            .get("modes")
            .and_then(Value::as_array)
            .ok_or_else(|| invalid_at(0, format!("{ctx}.modes must be an array")))?;
        let mut modes = Vec::with_capacity(raw_modes.len());
        for (midx, mval) in raw_modes.iter().enumerate() {
            let mctx = format!("{ctx}.modes[{midx}]");
            let mobj = mval
                .as_object()
                .ok_or_else(|| invalid_at(0, format!("{mctx} must be an object")))?;
            let id = json_str(mobj, "id", &mctx)?;
            if id.is_empty() {
                return Err(invalid_at(0, format!("{mctx}.id must not be empty")));
            }
            let width = json_u32(mobj, "width", &mctx)?;
            let height = json_u32(mobj, "height", &mctx)?;
            if width == 0 || height == 0 {
                return Err(invalid_at(0, format!("{mctx} dimensions must be positive")));
            }
            let refresh_rate = json_pos_f64(mobj, "refresh_rate", &mctx)?;
            let preferred_scale = json_pos_f64(mobj, "preferred_scale", &mctx)?;
            let raw_scales = mobj
                .get("supported_scales")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    invalid_at(0, format!("{mctx}.supported_scales must be an array"))
                })?;
            let mut supported_scales = Vec::with_capacity(raw_scales.len());
            for (sidx, sval) in raw_scales.iter().enumerate() {
                let s = sval.as_f64().ok_or_else(|| {
                    invalid_at(
                        0,
                        format!("{mctx}.supported_scales[{sidx}] must be a number"),
                    )
                })?;
                if !s.is_finite() || s <= 0.0 {
                    return Err(invalid_at(
                        0,
                        format!("{mctx}.supported_scales[{sidx}] must be a positive finite number"),
                    ));
                }
                supported_scales.push(s);
            }
            let is_current = mobj
                .get("is_current")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let is_preferred = mobj
                .get("is_preferred")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            modes.push(DisplayMode {
                id: id.to_string(),
                width,
                height,
                refresh_rate,
                preferred_scale,
                supported_scales,
                is_current,
                is_preferred,
            });
        }

        monitors.push(MonitorConnector {
            connector: connector.to_string(),
            vendor,
            product,
            serial: serial_str,
            modes,
            is_builtin,
            display_name,
        });
    }

    let raw_logical = obj
        .get("logical_monitors")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid_at(0, "state.logical_monitors must be an array"))?;
    let mut logical_monitors = Vec::with_capacity(raw_logical.len());
    for (idx, item) in raw_logical.iter().enumerate() {
        let ctx = format!("state.logical_monitors[{idx}]");
        let lobj = item
            .as_object()
            .ok_or_else(|| invalid_at(0, format!("{ctx} must be an object")))?;
        let x = json_i32(lobj, "x", &ctx)?;
        let y = json_i32(lobj, "y", &ctx)?;
        let scale = json_pos_f64(lobj, "scale", &ctx)?;
        let transform = json_u32(lobj, "transform", &ctx)?;
        if transform > 7 {
            return Err(invalid_at(
                0,
                format!("{ctx}.transform must be between 0 and 7"),
            ));
        }
        let primary = lobj
            .get("primary")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let raw_mons = lobj
            .get("monitors")
            .and_then(Value::as_array)
            .ok_or_else(|| invalid_at(0, format!("{ctx}.monitors must be an array")))?;
        if raw_mons.is_empty() {
            return Err(invalid_at(
                0,
                format!("{ctx}.monitors must contain at least one connector"),
            ));
        }
        let mut mon_names = Vec::with_capacity(raw_mons.len());
        for (midx, mval) in raw_mons.iter().enumerate() {
            let name = mval
                .as_str()
                .ok_or_else(|| invalid_at(0, format!("{ctx}.monitors[{midx}] must be a string")))?;
            if name.is_empty() {
                return Err(invalid_at(
                    0,
                    format!("{ctx}.monitors[{midx}] must not be empty"),
                ));
            }
            mon_names.push(name.to_string());
        }
        logical_monitors.push(LogicalMonitor {
            x,
            y,
            scale,
            transform,
            primary,
            monitors: mon_names,
        });
    }

    let layout_mode = match obj.get("layout_mode") {
        None | Some(Value::Null) => None,
        Some(_) => Some(json_u32(obj, "layout_mode", "state")?),
    };
    let supports_changing_layout_mode = match obj.get("supports_changing_layout_mode") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => {
            return Err(invalid_at(
                0,
                "state.supports_changing_layout_mode must be a boolean or null",
            ))
        }
    };

    Ok(DisplayState {
        serial,
        monitors,
        logical_monitors,
        layout_mode,
        supports_changing_layout_mode,
    })
}

/// Plans a Mutter `ApplyMonitorsConfig` update that changes `connector` to `scale`.
///
/// Validates that `connector` exists, that `scale` is finite and supported by its
/// active (or preferred) mode, and leaves all other logical monitors unchanged.
/// Uses [`MUTTER_METHOD_TEMPORARY`] when `persistent` is `false` (verify-or-revert)
/// and [`MUTTER_METHOD_PERSISTENT`] when `persistent` is `true`.
pub fn plan_mutter_monitor_scale(
    state: &DisplayState,
    connector: &str,
    scale: f64,
    persistent: bool,
) -> Result<MonitorScalePlan, GVariantError> {
    if !scale.is_finite() || scale <= 0.0 {
        return Err(invalid_at(
            0,
            "target scale must be a positive finite number",
        ));
    }
    let monitor = state
        .monitors
        .iter()
        .find(|m| m.connector == connector)
        .ok_or_else(|| invalid_at(0, format!("unknown monitor connector '{connector}'")))?;
    let mode = monitor
        .modes
        .iter()
        .find(|m| m.is_current)
        .or_else(|| monitor.modes.iter().find(|m| m.is_preferred))
        .or_else(|| monitor.modes.first())
        .ok_or_else(|| invalid_at(0, format!("monitor '{connector}' advertises no modes")))?;
    if !mode
        .supported_scales
        .iter()
        .any(|s| (s - scale).abs() <= SCALE_EPSILON)
    {
        return Err(invalid_at(
            0,
            format!(
                "scale {scale} is not supported by monitor '{connector}' mode '{}'",
                mode.id
            ),
        ));
    }

    let mut logical_monitors = state.logical_monitors.clone();
    let target = logical_monitors
        .iter_mut()
        .find(|lm| lm.monitors.iter().any(|name| name == connector))
        .ok_or_else(|| {
            invalid_at(
                0,
                format!("monitor '{connector}' is not attached to any logical monitor"),
            )
        })?;
    let previous_scale = target.scale;
    let changed = (previous_scale - scale).abs() > SCALE_EPSILON;
    target.scale = scale;

    Ok(MonitorScalePlan {
        serial: state.serial,
        apply_method: if persistent {
            MUTTER_METHOD_PERSISTENT
        } else {
            MUTTER_METHOD_TEMPORARY
        },
        logical_monitors,
        changed,
        target_connector: connector.to_string(),
        previous_scale,
        target_scale: scale,
        mode_id: mode.id.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn string_escapes_decode() {
        assert_eq!(
            parse_gvariant_text(r"'it\'s\né'").unwrap(),
            Value::String("it's\n\u{e9}".to_string())
        );
    }

    #[test]
    fn errors_report_the_byte_offset() {
        let err = parse_gvariant_text("['a' 'b']").unwrap_err();
        assert_eq!(err.offset, 5);
    }
}
