//! Shell-quoted environment export lines (issue #404).
//!
//! External programs never mutate a parent shell's environment or working
//! directory. Callers that want a program's computed environment evaluate the
//! safely quoted statements produced here (or write them to a file for
//! `systemd` `EnvironmentFile=` or `dotenv` loaders).

use std::fmt;
use std::str::FromStr;

use serde_json::{Map, Value};

/// Output format for environment export statements (issue #404).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportFormat {
    /// POSIX `sh`: `export NAME='value'` / `unset NAME`.
    Sh,
    /// Bash: `export NAME='value'` / `unset NAME`.
    Bash,
    /// Zsh: `export NAME='value'` / `unset NAME`.
    Zsh,
    /// Fish: `set -gx NAME 'value'` / `set -e NAME`.
    Fish,
    /// systemd unit directive: `Environment="NAME=value"` / `UnsetEnvironment=NAME`.
    /// Escapes `%` as `%%` because unit directives expand specifiers.
    Systemd,
    /// systemd `EnvironmentFile=` line: `NAME="value"`.
    /// Does not escape `%` because `EnvironmentFile=` does not expand specifiers.
    /// Cannot express `unset`.
    SystemdEnvFile,
    /// dotenv file line: `NAME=value` or double-quoted `NAME="value"`.
    /// Cannot express `unset`.
    Dotenv,
    /// JSON object mapping variable names to string values (`null` for unset).
    Json,
}

impl ExportFormat {
    /// Parse a canonical lowercase format name.
    pub fn parse(name: &str) -> Result<Self, ExportError> {
        match name {
            "sh" => Ok(Self::Sh),
            "bash" => Ok(Self::Bash),
            "zsh" => Ok(Self::Zsh),
            "fish" => Ok(Self::Fish),
            "systemd" => Ok(Self::Systemd),
            "systemd-env-file" => Ok(Self::SystemdEnvFile),
            "dotenv" => Ok(Self::Dotenv),
            "json" => Ok(Self::Json),
            other => Err(ExportError::UnknownFormat(other.to_string())),
        }
    }

    /// The canonical lowercase name of this format.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sh => "sh",
            Self::Bash => "bash",
            Self::Zsh => "zsh",
            Self::Fish => "fish",
            Self::Systemd => "systemd",
            Self::SystemdEnvFile => "systemd-env-file",
            Self::Dotenv => "dotenv",
            Self::Json => "json",
        }
    }
}

impl fmt::Display for ExportFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ExportFormat {
    type Err = ExportError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// A single environment mutation emitted by an environment-producing program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnvChange<'a> {
    /// Export `name` with `value`.
    Set { name: &'a str, value: &'a str },
    /// Remove `name` from the caller's environment.
    Unset { name: &'a str },
}

/// Why a variable cannot be written as an environment export statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExportError {
    /// The name is empty or is not a POSIX shell identifier.
    InvalidName(String),
    /// The value cannot be safely represented in the requested format.
    InvalidValue { name: String, reason: String },
    /// The requested output format cannot express unsetting a variable.
    UnsupportedUnset { format: ExportFormat, name: String },
    /// The requested output format name is not recognized.
    UnknownFormat(String),
}

impl fmt::Display for ExportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ExportError::InvalidName(name) => write!(f, "invalid shell variable name: {name:?}"),
            ExportError::InvalidValue { name, reason } => {
                write!(f, "invalid value for {name:?}: {reason}")
            }
            ExportError::UnsupportedUnset { format, name } => {
                write!(f, "format {format} cannot express unsetting {name:?}")
            }
            ExportError::UnknownFormat(name) => write!(f, "unknown export format: {name:?}"),
        }
    }
}

impl std::error::Error for ExportError {}

/// True when `name` is a POSIX shell identifier: an ASCII letter or underscore,
/// then ASCII letters, digits or underscores.
pub fn is_shell_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn validate_name(name: &str) -> Result<(), ExportError> {
    if !is_shell_name(name) {
        return Err(ExportError::InvalidName(name.to_string()));
    }
    Ok(())
}

fn validate_value(name: &str, value: &str) -> Result<(), ExportError> {
    if value.contains('\0') {
        return Err(ExportError::InvalidValue {
            name: name.to_string(),
            reason: "value contains a NUL byte".to_string(),
        });
    }
    Ok(())
}

fn push_hex_escape(out: &mut String, byte: u8) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    out.push_str("\\x");
    out.push(HEX[(byte >> 4) as usize] as char);
    out.push(HEX[(byte & 0x0f) as usize] as char);
}

/// Quote `value` as one POSIX sh single-quoted word. Inside single quotes no
/// character is special, so `$`, backticks, backslashes, double quotes and
/// newlines pass through literally. An embedded single quote is written as
/// `'\''` (close, escaped quote, reopen). Valid identically in `sh`, `bash`
/// and `zsh`.
pub fn sh_single_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Quote `value` as one fish single-quoted word. Unlike POSIX `sh`, fish
/// treats backslash escapes for `\\` and `\'` inside single quotes, so both
/// must be escaped. Every other character passes through literally.
pub fn fish_single_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            _ => out.push(ch),
        }
    }
    out.push('\'');
    out
}

fn push_systemd_escaped(out: &mut String, value: &str, escape_percent: bool) {
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '%' if escape_percent => out.push_str("%%"),
            c if c.is_ascii_control() => push_hex_escape(out, c as u8),
            c => out.push(c),
        }
    }
}

/// Escape `value` for the inside of a double-quoted systemd unit-file
/// `Environment="NAME=VALUE"` directive. Escapes `\`, `"`, `\n`, `\r`, `\t`,
/// doubles `%` as `%%` to disable unit specifier expansion, and encodes other
/// ASCII control characters as `\xHH`.
pub fn systemd_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    push_systemd_escaped(&mut out, value, true);
    out
}

/// Escape `value` for the inside of a double-quoted systemd `EnvironmentFile=`
/// line `NAME="VALUE"`. Escapes `\`, `"`, `\n`, `\r`, `\t` and other ASCII
/// control characters as `\xHH`, leaving `%` literal because
/// `EnvironmentFile=` does not perform specifier expansion.
pub fn systemd_env_file_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    push_systemd_escaped(&mut out, value, false);
    out
}

fn is_safe_dotenv_unquoted(value: &str) -> bool {
    !value.is_empty()
        && value.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | ':' | '@' | '+' | ',')
        })
}

/// Format `value` for a `dotenv` `NAME=VALUE` line. Simple ASCII tokens are
/// emitted unquoted; empty values and values containing whitespace, quotes,
/// `#`, `$`, backticks, backslashes, control characters or other punctuation
/// are double-quoted with `\`, `"`, `\n`, `\r`, `\t`, `$` and `` ` `` escaped
/// (and remaining ASCII control characters encoded as `\xHH`).
pub fn dotenv_format_value(value: &str) -> String {
    if is_safe_dotenv_unquoted(value) {
        return value.to_string();
    }
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '$' => out.push_str("\\$"),
            '`' => out.push_str("\\`"),
            c if c.is_ascii_control() => push_hex_escape(&mut out, c as u8),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// One `export NAME='value'` line for sh, bash and zsh, without a trailing newline.
pub fn bash_export_line(name: &str, value: &str) -> Result<String, ExportError> {
    format_export_line(ExportFormat::Bash, name, value)
}

/// One export line per `(name, value)` pair, each terminated by a newline.
pub fn bash_export_lines<'a, I>(pairs: I) -> Result<String, ExportError>
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    export_lines(ExportFormat::Bash, pairs)
}

/// One `unset NAME` line for sh, bash and zsh, without a trailing newline.
pub fn posix_unset_line(name: &str) -> Result<String, ExportError> {
    validate_name(name)?;
    Ok(format!("unset {name}"))
}

/// One `set -gx NAME 'value'` line for fish, without a trailing newline.
pub fn fish_export_line(name: &str, value: &str) -> Result<String, ExportError> {
    validate_name(name)?;
    validate_value(name, value)?;
    Ok(format!("set -gx {name} {}", fish_single_quote(value)))
}

/// One `set -e NAME` line for fish, without a trailing newline.
pub fn fish_unset_line(name: &str) -> Result<String, ExportError> {
    validate_name(name)?;
    Ok(format!("set -e {name}"))
}

/// One systemd unit-file `Environment="NAME=value"` line, without a trailing newline.
pub fn systemd_export_line(name: &str, value: &str) -> Result<String, ExportError> {
    validate_name(name)?;
    validate_value(name, value)?;
    Ok(format!("Environment=\"{name}={}\"", systemd_escape(value)))
}

/// One systemd unit-file `UnsetEnvironment=NAME` line, without a trailing newline.
pub fn systemd_unset_line(name: &str) -> Result<String, ExportError> {
    validate_name(name)?;
    Ok(format!("UnsetEnvironment={name}"))
}

/// One systemd `EnvironmentFile=` line `NAME="value"`, without a trailing newline.
pub fn systemd_env_file_line(name: &str, value: &str) -> Result<String, ExportError> {
    validate_name(name)?;
    validate_value(name, value)?;
    Ok(format!("{name}=\"{}\"", systemd_env_file_escape(value)))
}

/// One `dotenv` line `NAME=value` or `NAME="value"`, without a trailing newline.
pub fn dotenv_export_line(name: &str, value: &str) -> Result<String, ExportError> {
    validate_name(name)?;
    validate_value(name, value)?;
    Ok(format!("{name}={}", dotenv_format_value(value)))
}

/// Format a single `Set` assignment for `format`, without a trailing newline.
pub fn format_export_line(
    format: ExportFormat,
    name: &str,
    value: &str,
) -> Result<String, ExportError> {
    validate_name(name)?;
    validate_value(name, value)?;
    match format {
        ExportFormat::Sh | ExportFormat::Bash | ExportFormat::Zsh => {
            Ok(format!("export {name}={}", sh_single_quote(value)))
        }
        ExportFormat::Fish => fish_export_line(name, value),
        ExportFormat::Systemd => systemd_export_line(name, value),
        ExportFormat::SystemdEnvFile => systemd_env_file_line(name, value),
        ExportFormat::Dotenv => dotenv_export_line(name, value),
        ExportFormat::Json => {
            let mut map = Map::with_capacity(1);
            map.insert(name.to_string(), Value::String(value.to_string()));
            serde_json::to_string(&map).map_err(|error| ExportError::InvalidValue {
                name: name.to_string(),
                reason: error.to_string(),
            })
        }
    }
}

/// Format a single `Unset` statement for `format`, without a trailing newline.
pub fn format_unset_line(format: ExportFormat, name: &str) -> Result<String, ExportError> {
    validate_name(name)?;
    match format {
        ExportFormat::Sh | ExportFormat::Bash | ExportFormat::Zsh => posix_unset_line(name),
        ExportFormat::Fish => fish_unset_line(name),
        ExportFormat::Systemd => systemd_unset_line(name),
        ExportFormat::SystemdEnvFile | ExportFormat::Dotenv => Err(ExportError::UnsupportedUnset {
            format,
            name: name.to_string(),
        }),
        ExportFormat::Json => {
            let mut map = Map::with_capacity(1);
            map.insert(name.to_string(), Value::Null);
            serde_json::to_string(&map).map_err(|error| ExportError::InvalidValue {
                name: name.to_string(),
                reason: error.to_string(),
            })
        }
    }
}

/// Format a sequence of `(name, value)` pairs for `format`, terminated by a newline.
pub fn export_lines<'a, I>(format: ExportFormat, pairs: I) -> Result<String, ExportError>
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    export_changes(
        format,
        pairs
            .into_iter()
            .map(|(name, value)| EnvChange::Set { name, value }),
    )
}

/// Format a sequence of `Set` and `Unset` mutations for `format`, terminated by a newline.
pub fn export_changes<'a, I>(format: ExportFormat, changes: I) -> Result<String, ExportError>
where
    I: IntoIterator<Item = EnvChange<'a>>,
{
    if format == ExportFormat::Json {
        let mut map = Map::new();
        for change in changes {
            match change {
                EnvChange::Set { name, value } => {
                    validate_name(name)?;
                    validate_value(name, value)?;
                    map.insert(name.to_string(), Value::String(value.to_string()));
                }
                EnvChange::Unset { name } => {
                    validate_name(name)?;
                    map.insert(name.to_string(), Value::Null);
                }
            }
        }
        let mut out = serde_json::to_string(&map).map_err(|error| ExportError::InvalidValue {
            name: String::new(),
            reason: error.to_string(),
        })?;
        out.push('\n');
        return Ok(out);
    }

    let mut out = String::new();
    for change in changes {
        let line = match change {
            EnvChange::Set { name, value } => format_export_line(format, name, value)?,
            EnvChange::Unset { name } => format_unset_line(format, name)?,
        };
        out.push_str(&line);
        out.push('\n');
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_spaces_and_metacharacters() {
        assert_eq!(sh_single_quote("a b"), "'a b'");
        assert_eq!(sh_single_quote("say \"hi\""), "'say \"hi\"'");
        assert_eq!(sh_single_quote("$(id) `x` \\"), "'$(id) `x` \\'");
        assert_eq!(sh_single_quote(""), "''");
    }

    #[test]
    fn escapes_single_quotes_and_keeps_newlines() {
        assert_eq!(sh_single_quote("it's"), "'it'\\''s'");
        assert_eq!(sh_single_quote("l1\nl2"), "'l1\nl2'");
    }

    #[test]
    fn fish_escapes_backslash_and_single_quote() {
        assert_eq!(fish_single_quote(""), "''");
        assert_eq!(fish_single_quote("it's"), "'it\\'s'");
        assert_eq!(fish_single_quote("trail\\"), "'trail\\\\'");
        assert_eq!(fish_single_quote("\\'"), "'\\\\\\''");
        assert_eq!(fish_single_quote("$(id) $HOME"), "'$(id) $HOME'");
        assert_eq!(fish_single_quote("l1\nl2"), "'l1\nl2'");
    }

    #[test]
    fn systemd_escapes_specifiers_and_controls() {
        assert_eq!(
            systemd_escape("%h\\a\"b\nc\rd\t\x07"),
            "%%h\\\\a\\\"b\\nc\\rd\\t\\x07"
        );
        assert_eq!(
            systemd_env_file_escape("%h\\a\"b\nc\rd\t\x07"),
            "%h\\\\a\\\"b\\nc\\rd\\t\\x07"
        );
    }

    #[test]
    fn dotenv_quotes_only_when_needed() {
        assert_eq!(dotenv_format_value("C.UTF-8"), "C.UTF-8");
        assert_eq!(
            dotenv_format_value("/usr/local/bin:/usr/bin"),
            "/usr/local/bin:/usr/bin"
        );
        assert_eq!(dotenv_format_value(""), "\"\"");
        assert_eq!(
            dotenv_format_value("a b #c $X `id` \"q\" \\\n\r\t"),
            "\"a b #c \\$X \\`id\\` \\\"q\\\" \\\\\\n\\r\\t\""
        );
    }

    #[test]
    fn validates_names() {
        assert!(is_shell_name("LANG"));
        assert!(is_shell_name("_x1"));
        assert!(!is_shell_name(""));
        assert!(!is_shell_name("1X"));
        assert!(!is_shell_name("A B"));
        assert!(!is_shell_name("A=B"));
    }

    #[test]
    fn rejects_nul_in_values() {
        for fmt in [
            ExportFormat::Sh,
            ExportFormat::Bash,
            ExportFormat::Zsh,
            ExportFormat::Fish,
            ExportFormat::Systemd,
            ExportFormat::SystemdEnvFile,
            ExportFormat::Dotenv,
            ExportFormat::Json,
        ] {
            assert!(matches!(
                format_export_line(fmt, "KEY", "a\0b"),
                Err(ExportError::InvalidValue { .. })
            ));
        }
    }
}
