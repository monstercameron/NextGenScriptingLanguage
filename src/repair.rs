//! Structured repair of a checkpointed program: `execute repair CHECKPOINT --op ...`.
//!
//! A repair is one operation from a closed set, applied as a text edit to the program
//! file the checkpoint was started from. The edit may only touch the failed or
//! unexecuted suffix, which starts at the first top-level step no completed node
//! covers. Lines before that point are byte-identical after the edit, so the completed
//! nodes keep their fingerprints and `execute resume` accepts the repaired program. The
//! result must pass the same static checks as `execute check`. Each applied repair is
//! appended to `repairs.jsonl` beside the journal, which is never written.

use crate::manifest::Registry;
use crate::parser;
use crate::record::StoredRecord;
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

pub const PROTOCOL: &str = "execute.repair/1";
pub const REPAIRS_FILE: &str = "repairs.jsonl";
pub const REPAIR_COPIES_DIR: &str = "repairs";

/// Where a repair applies: a 1-based physical line, or a step id or label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Line(usize),
    /// A step id (for example `Invoke:3a1c...#1`) or a `fetch:` label. It is resolved
    /// through the parser's step ids, so it keeps naming the same step when earlier
    /// edits move its line. A token that is all digits is always a line.
    Step(String),
}

impl Serialize for Target {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Self::Line(line) => serializer.serialize_u64(*line as u64),
            Self::Step(step) => serializer.serialize_str(step),
        }
    }
}

impl<'de> Deserialize<'de> for Target {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(deserializer)?;
        match value {
            serde_json::Value::Number(num) => {
                let line = num
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .filter(|n| *n >= 1)
                    .ok_or_else(|| {
                        serde::de::Error::custom("target line number must be an integer >= 1")
                    })?;
                Ok(Self::Line(line))
            }
            serde_json::Value::String(text) => {
                parse_target_token(&text, "target").map_err(serde::de::Error::custom)
            }
            _ => Err(serde::de::Error::custom(
                "target must be a positive line number or a step id or label string",
            )),
        }
    }
}

/// Default catch binding name used by `wrap-try` when none is specified.
const DEFAULT_CATCH_BINDING: &str = "failure";
/// Default catch body used by `wrap-try` when none is specified.
const DEFAULT_CATCH_BODY: &str = "fail with message \"step failed\"";

/// The closed set of repairs. Each names its target: a physical line or a step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case")]
pub enum Operation {
    /// Replace the value of an existing parameter on one statement.
    SetParameter {
        target: Target,
        name: String,
        value: String,
    },
    /// Replace the statement on one line, keeping its indentation.
    ReplaceCommand { target: Target, statement: String },
    /// Insert a statement before a line, at that line's indentation.
    InsertBefore { target: Target, statement: String },
    /// Remove one single-line statement.
    Remove { target: Target },
    /// Add a retry policy to a compatible invocation.
    AddRetry { target: Target, count: u32 },
    /// Remove a statement together with its indented body (and attached
    /// `otherwise` or `catch`/`finally` clauses).
    RemoveBlock { target: Target },
    /// Wrap a statement or block in `try ... catch ...`.
    WrapTry {
        target: Target,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        catch_binding: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        catch_body: Option<String>,
    },
    /// Attach an `otherwise` branch to an `if` block.
    AddOtherwise { target: Target, body: String },
    /// Add `and keep status as NAME` to a compatible invocation.
    KeepStatus { target: Target, name: String },
    /// Insert a multi-line block before a line, normalized to that line's indentation.
    InsertBlockBefore { target: Target, text: String },
}

const VALID_OPERATIONS_LIST: &str = "set-parameter, replace-command, insert-before, remove, add-retry, remove-block, wrap-try, add-otherwise, keep-status or insert-block-before";

/// Parse a JSON array of typed repair operations (the format of `--ops FILE`).
pub fn parse_operations_json(text: &str) -> Result<Vec<Operation>> {
    let operations: Vec<Operation> =
        serde_json::from_str(text).context("parsing repair operations JSON array")?;
    if operations.is_empty() {
        bail!("repair operations array must contain at least one operation");
    }
    for (index, operation) in operations.iter().enumerate() {
        operation
            .validate()
            .with_context(|| format!("repair operation at index {index}"))?;
    }
    Ok(operations)
}

impl Operation {
    /// Parse the operation text, for example `set-parameter 3 message "x"` or
    /// `set-parameter fetch message "x"`.
    pub fn parse(text: &str) -> Result<Self> {
        let text = text.trim();
        let (verb, rest) = text
            .split_once(char::is_whitespace)
            .map(|(verb, rest)| (verb, rest.trim()))
            .unwrap_or((text, ""));
        match verb {
            "set-parameter" => {
                let (target, rest) = split_target(rest, verb)?;
                let (name, value) = rest
                    .split_once(char::is_whitespace)
                    .map(|(name, value)| (name, value.trim()))
                    .ok_or_else(|| anyhow!("set-parameter expects LINE NAME VALUE"))?;
                if name.is_empty() || value.is_empty() {
                    bail!("set-parameter expects LINE NAME VALUE");
                }
                Ok(Self::SetParameter {
                    target,
                    name: name.to_owned(),
                    value: value.to_owned(),
                })
            }
            "replace-command" => {
                let (target, statement) = split_target(rest, verb)?;
                if statement.is_empty() {
                    bail!("replace-command expects LINE STATEMENT");
                }
                Ok(Self::ReplaceCommand {
                    target,
                    statement: statement.to_owned(),
                })
            }
            "insert-before" => {
                let (target, statement) = split_target(rest, verb)?;
                if statement.is_empty() {
                    bail!("insert-before expects LINE STATEMENT");
                }
                Ok(Self::InsertBefore {
                    target,
                    statement: statement.to_owned(),
                })
            }
            "remove" => {
                let (target, extra) = split_target(rest, verb)?;
                if !extra.is_empty() {
                    bail!("remove expects only LINE");
                }
                Ok(Self::Remove { target })
            }
            "add-retry" => {
                let (target, count) = split_target(rest, verb)?;
                let count = count
                    .parse::<u32>()
                    .ok()
                    .filter(|count| *count >= 1)
                    .ok_or_else(|| anyhow!("add-retry expects LINE N with N at least 1"))?;
                Ok(Self::AddRetry { target, count })
            }
            "remove-block" => {
                let (target, extra) = split_target(rest, verb)?;
                if !extra.is_empty() {
                    bail!("remove-block expects only LINE");
                }
                Ok(Self::RemoveBlock { target })
            }
            "wrap-try" => {
                let (target, tail) = split_target_raw(rest, verb)?;
                if tail.trim().is_empty() {
                    return Ok(Self::WrapTry {
                        target,
                        catch_binding: None,
                        catch_body: None,
                    });
                }
                let (clause, after_catch) = split_first_token_raw(tail);
                if clause != "catch" {
                    bail!("wrap-try expects LINE or LINE catch [BINDING] STATEMENTS");
                }
                if after_catch.trim().is_empty() {
                    bail!("wrap-try catch expects a catch body");
                }
                let (first, rest_after_first) = split_first_token_raw(after_catch);
                let is_binding = !first.ends_with(':')
                    && parser::is_identifier(first)
                    && !matches!(first, "true" | "false" | "null")
                    && !parser::STATEMENT_KEYWORDS.contains(&first);
                if is_binding {
                    if rest_after_first.trim().is_empty() {
                        bail!("wrap-try catch expects a catch body");
                    }
                    Ok(Self::WrapTry {
                        target,
                        catch_binding: Some(first.to_owned()),
                        catch_body: Some(rest_after_first.to_owned()),
                    })
                } else {
                    Ok(Self::WrapTry {
                        target,
                        catch_binding: None,
                        catch_body: Some(after_catch.to_owned()),
                    })
                }
            }
            "add-otherwise" => {
                let (target, body) = split_target_raw(rest, verb)?;
                if body.trim().is_empty() {
                    bail!("add-otherwise expects LINE STATEMENTS");
                }
                Ok(Self::AddOtherwise {
                    target,
                    body: body.to_owned(),
                })
            }
            "keep-status" => {
                let (target, name) = split_target(rest, verb)?;
                if name.is_empty() || name.contains(char::is_whitespace) {
                    bail!("keep-status expects LINE NAME");
                }
                validate_binding_name(name, "status binding name")?;
                Ok(Self::KeepStatus {
                    target,
                    name: name.to_owned(),
                })
            }
            "insert-block-before" => {
                let (target, block) = split_target_raw(rest, verb)?;
                if block.trim().is_empty() {
                    bail!("insert-block-before expects LINE TEXT");
                }
                Ok(Self::InsertBlockBefore {
                    target,
                    text: block.to_owned(),
                })
            }
            "" => bail!("a repair operation is required: {VALID_OPERATIONS_LIST}"),
            other => bail!("unknown repair operation {other:?}; expected {VALID_OPERATIONS_LIST}"),
        }
    }

    /// Validate invariants on an operation loaded from structured input (such as JSON).
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::SetParameter { name, value, .. } => {
                if name.trim().is_empty() || value.trim().is_empty() {
                    bail!("set-parameter expects non-empty name and value");
                }
            }
            Self::ReplaceCommand { statement, .. } => {
                if statement.trim().is_empty() {
                    bail!("replace-command expects a non-empty statement");
                }
            }
            Self::InsertBefore { statement, .. } => {
                if statement.trim().is_empty() {
                    bail!("insert-before expects a non-empty statement");
                }
            }
            Self::Remove { .. } | Self::RemoveBlock { .. } => {}
            Self::AddRetry { count, .. } => {
                if *count < 1 {
                    bail!("add-retry expects count at least 1");
                }
            }
            Self::WrapTry {
                catch_binding,
                catch_body,
                ..
            } => {
                if let Some(binding) = catch_binding {
                    validate_binding_name(binding, "catch binding")?;
                }
                if let Some(body) = catch_body {
                    if body.trim().is_empty() {
                        bail!("wrap-try catch_body must not be empty");
                    }
                }
            }
            Self::AddOtherwise { body, .. } => {
                if body.trim().is_empty() {
                    bail!("add-otherwise expects a non-empty body");
                }
            }
            Self::KeepStatus { name, .. } => {
                validate_binding_name(name, "status binding name")?;
            }
            Self::InsertBlockBefore { text, .. } => {
                if text.trim().is_empty() {
                    bail!("insert-block-before expects non-empty text");
                }
            }
        }
        Ok(())
    }

    /// Human-readable representation recorded in `repairs.jsonl`.
    pub fn format_text(&self) -> String {
        let target = match self.target() {
            Target::Line(line) => line.to_string(),
            Target::Step(step) => step.clone(),
        };
        match self {
            Self::SetParameter { name, value, .. } => {
                format!("set-parameter {target} {name} {value}")
            }
            Self::ReplaceCommand { statement, .. } => {
                format!("replace-command {target} {statement}")
            }
            Self::InsertBefore { statement, .. } => {
                format!("insert-before {target} {statement}")
            }
            Self::Remove { .. } => format!("remove {target}"),
            Self::AddRetry { count, .. } => format!("add-retry {target} {count}"),
            Self::RemoveBlock { .. } => format!("remove-block {target}"),
            Self::WrapTry {
                catch_binding,
                catch_body,
                ..
            } => match (catch_binding.as_deref(), catch_body.as_deref()) {
                (None, None) => format!("wrap-try {target}"),
                (Some(binding), Some(body)) => format!("wrap-try {target} catch {binding} {body}"),
                (None, Some(body)) => format!("wrap-try {target} catch {body}"),
                (Some(binding), None) => format!("wrap-try {target} catch {binding}"),
            },
            Self::AddOtherwise { body, .. } => format!("add-otherwise {target} {body}"),
            Self::KeepStatus { name, .. } => format!("keep-status {target} {name}"),
            Self::InsertBlockBefore { text, .. } => format!("insert-block-before {target} {text}"),
        }
    }

    fn target(&self) -> &Target {
        match self {
            Self::SetParameter { target, .. }
            | Self::ReplaceCommand { target, .. }
            | Self::InsertBefore { target, .. }
            | Self::Remove { target }
            | Self::AddRetry { target, .. }
            | Self::RemoveBlock { target }
            | Self::WrapTry { target, .. }
            | Self::AddOtherwise { target, .. }
            | Self::KeepStatus { target, .. }
            | Self::InsertBlockBefore { target, .. } => target,
        }
    }

    fn kind(&self) -> &'static str {
        match self {
            Self::SetParameter { .. } => "set-parameter",
            Self::ReplaceCommand { .. } => "replace-command",
            Self::InsertBefore { .. } => "insert-before",
            Self::Remove { .. } => "remove",
            Self::AddRetry { .. } => "add-retry",
            Self::RemoveBlock { .. } => "remove-block",
            Self::WrapTry { .. } => "wrap-try",
            Self::AddOtherwise { .. } => "add-otherwise",
            Self::KeepStatus { .. } => "keep-status",
            Self::InsertBlockBefore { .. } => "insert-block-before",
        }
    }
}

fn validate_binding_name(name: &str, description: &str) -> Result<()> {
    if !parser::is_identifier(name) {
        bail!("invalid {description} {name:?}");
    }
    if matches!(name, "true" | "false" | "null") {
        bail!("reserved literal {name:?} cannot be used as a {description}");
    }
    Ok(())
}

fn parse_target_token(token: &str, verb: &str) -> Result<Target> {
    let token = token.trim();
    if token.is_empty() {
        bail!("{verb} expects a line number from 1 or a step id or label");
    }
    if token.bytes().all(|byte| byte.is_ascii_digit()) {
        let line = token
            .parse::<usize>()
            .ok()
            .filter(|line| *line >= 1)
            .ok_or_else(|| anyhow!("{verb} expects a line number from 1"))?;
        return Ok(Target::Line(line));
    }
    Ok(Target::Step(token.to_owned()))
}

fn split_first_token_raw<'a>(text: &'a str) -> (&'a str, &'a str) {
    let Some(split) = text.find(char::is_whitespace) else {
        return (text, "");
    };
    let token = &text[..split];
    let rest = &text[split..];
    // Preserve leading spaces on the first line of a multi-line block following a newline.
    let rest = if let Some(after_crlf) = rest.strip_prefix("\r\n") {
        after_crlf
    } else if let Some(after_lf) = rest.strip_prefix('\n') {
        after_lf
    } else {
        let stripped = rest.trim_start_matches([' ', '\t']);
        if let Some(after_crlf) = stripped.strip_prefix("\r\n") {
            after_crlf
        } else if let Some(after_lf) = stripped.strip_prefix('\n') {
            after_lf
        } else {
            stripped
        }
    };
    (token, rest)
}

fn split_target_raw<'a>(rest: &'a str, verb: &str) -> Result<(Target, &'a str)> {
    let (token, tail) = split_first_token_raw(rest);
    Ok((parse_target_token(token, verb)?, tail))
}

fn split_target<'a>(rest: &'a str, verb: &str) -> Result<(Target, &'a str)> {
    let (token, tail) = rest
        .split_once(char::is_whitespace)
        .map(|(token, tail)| (token, tail.trim()))
        .unwrap_or((rest, ""));
    Ok((parse_target_token(token, verb)?, tail))
}

/// The 1-based physical line a target names. A step id or label is looked up among
/// the program's parsed steps, so it resolves to the step's current line.
fn resolve_target(
    source: &str,
    path: Option<&Path>,
    target: &Target,
    registry: &Registry,
) -> Result<usize> {
    let id = match target {
        Target::Line(line) => return Ok(*line),
        Target::Step(id) => id,
    };
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let access = crate::program_files::Access {
        registry,
        cwd: &cwd,
    };
    let program = crate::program_files::parse_at(source, path, Some(access))
        .map_err(|error| anyhow!("{error:#}"))?;
    let position = crate::ast::step_ids(&program.steps)
        .iter()
        .position(|candidate| candidate == id)
        .ok_or_else(|| anyhow!("no step has the id or label {id:?}"))?;
    Ok(program.steps[position].line)
}

/// A repair that has been applied to text and checked, but not yet written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// The operations applied, in order.
    pub operations: Vec<Operation>,
    /// The physical line the last operation applied to, after resolving a step target.
    pub line: usize,
    pub before: String,
    pub after: String,
    /// The first unexecuted top-level statement's line. Earlier lines are untouched.
    pub boundary_line: usize,
    pub diff: String,
}

/// Structured machine report emitted by `execute repair --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RepairReport {
    pub protocol: &'static str,
    pub file: String,
    pub applied_ops: Vec<Operation>,
    pub changed: bool,
    pub diff: String,
    pub before_fingerprint: String,
    pub after_fingerprint: String,
    pub dry_run: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sequence: Option<usize>,
}

/// Content fingerprint (lowercase SHA-256 hex) used in repair reports and audit records.
pub fn content_fingerprint(bytes: &[u8]) -> String {
    sha256_hex(bytes)
}

impl Plan {
    /// The kind recorded in the audit: the operation's own kind, or `batch` for several.
    fn kind(&self) -> &'static str {
        match self.operations.as_slice() {
            [only] => only.kind(),
            _ => "batch",
        }
    }

    /// Build the structured machine report for `execute repair --json`.
    pub fn report(&self, file: &Path, dry_run: bool, sequence: Option<usize>) -> RepairReport {
        RepairReport {
            protocol: PROTOCOL,
            file: file.display().to_string(),
            applied_ops: self.operations.clone(),
            changed: self.before != self.after,
            diff: self.diff.clone(),
            before_fingerprint: sha256_hex(self.before.as_bytes()),
            after_fingerprint: sha256_hex(self.after.as_bytes()),
            dry_run,
            sequence,
        }
    }
}

/// Apply one operation to program text, restricted to lines from `boundary_line`.
pub fn apply(
    source: &str,
    operation: &Operation,
    boundary_line: usize,
    registry: &Registry,
) -> Result<Plan> {
    apply_at(source, None, operation, boundary_line, registry)
}

/// Path-aware variant used for programs containing `run program file` calls.
pub fn apply_at(
    source: &str,
    path: Option<&Path>,
    operation: &Operation,
    boundary_line: usize,
    registry: &Registry,
) -> Result<Plan> {
    apply_all_at(
        source,
        path,
        std::slice::from_ref(operation),
        boundary_line,
        registry,
    )
}

/// Apply `operations` in order to an in-memory copy of the program, then check the
/// final text once. Each operation resolves its target against the text the earlier
/// operations produced, so a step label keeps naming its step and a line number
/// refers to the file as edited so far. Intermediate texts are not checked, so a
/// batch may pass through text that does not check. Nothing is written here: an
/// error in any operation, or a final text that does not check, returns no plan.
pub fn apply_all_at(
    source: &str,
    path: Option<&Path>,
    operations: &[Operation],
    boundary_line: usize,
    registry: &Registry,
) -> Result<Plan> {
    if operations.is_empty() {
        bail!("a repair needs at least one operation");
    }
    let mut after = source.to_owned();
    let mut line = 0;
    for operation in operations {
        (line, after) = edit_text(&after, path, operation, boundary_line, registry)?;
    }
    check(&after, path, registry)?;
    let diff = line_diff(source, &after);
    Ok(Plan {
        operations: operations.to_vec(),
        line,
        before: source.to_owned(),
        after,
        boundary_line,
        diff,
    })
}

/// One operation's text edit, without the final check. Returns the physical line
/// the operation applied to and the edited text.
fn edit_text(
    source: &str,
    path: Option<&Path>,
    operation: &Operation,
    boundary_line: usize,
    registry: &Registry,
) -> Result<(usize, String)> {
    let line = resolve_target(source, path, operation.target(), registry)?;
    if line < boundary_line {
        bail!(
            "line {line} is in completed steps; a repair may change only line {boundary_line} onward"
        );
    }
    let mut lines: Vec<String> = source.split_inclusive('\n').map(str::to_owned).collect();
    if !source.is_empty() && !source.ends_with('\n') {
        // `split_inclusive` already includes the unterminated final line.
    }
    let index = line - 1;
    match operation {
        Operation::AddRetry { count, .. } => {
            let statement = repair_statement(source, line)?;
            let layout = parser::repair_invocation_layout(&statement.text)
                .with_context(|| format!("line {line}"))?;
            if layout.has_retry {
                bail!("line {line} already has a retry policy");
            }
            let mut edited = source.to_owned();
            if let Some(raw) = statement
                .raw_token_spans
                .iter()
                .find(|span| span.end == layout.retry_insert)
            {
                // A raw closing delimiter must occupy its own line, so express the
                // identical value as a quoted literal before inserting the suffix.
                let start = statement.original_start(raw.start)?;
                let end = statement.original_end(raw.end)?;
                edited.replace_range(
                    start..end,
                    &format!(
                        "{} and retry up to {count} times",
                        &statement.text[raw.clone()]
                    ),
                );
            } else {
                let offset = statement.original_end(layout.retry_insert)?;
                edited.insert_str(offset, &format!(" and retry up to {count} times"));
            }
            lines = edited.split_inclusive('\n').map(str::to_owned).collect();
        }
        Operation::SetParameter { name, value, .. } => {
            let statement = repair_statement(source, line)?;
            let layout = parser::repair_invocation_layout(&statement.text)
                .with_context(|| format!("line {line}"))?;
            let span = layout
                .parameters
                .get(name)
                .ok_or_else(|| anyhow!("line {line}: no parameter {name:?} on this statement"))?;
            let start = statement.original_start(span.start)?;
            let end = statement.original_end(span.end)?;
            let mut edited = source.to_owned();
            edited.replace_range(start..end, value);
            lines = edited.split_inclusive('\n').map(str::to_owned).collect();
        }
        Operation::ReplaceCommand { statement, .. } => {
            let current = lines
                .get(index)
                .ok_or_else(|| anyhow!("line {line} is past the end of the program"))?
                .clone();
            let (body, ending) = line_body_and_ending(&current);
            lines[index] = format!("{}{statement}{ending}", indentation(body));
        }
        Operation::InsertBefore { statement, .. } => {
            let current = lines
                .get(index)
                .ok_or_else(|| anyhow!("line {line} is past the end of the program"))?
                .clone();
            let (body, ending) = line_body_and_ending(&current);
            // An unterminated final line has no ending to borrow; inserting
            // without one would join the two statements. Borrow the file's
            // line-ending style instead (see `insert_line_ending`). The
            // original line itself is untouched, so it stays unterminated.
            let ending = if ending.is_empty() {
                insert_line_ending(source)
            } else {
                ending
            };
            lines.insert(index, format!("{}{statement}{ending}", indentation(body)));
        }
        Operation::Remove { .. } => {
            let current = lines
                .get(index)
                .ok_or_else(|| anyhow!("line {line} is past the end of the program"))?
                .clone();
            if let Some(next) = lines.get(index + 1) {
                let (next, _) = line_body_and_ending(next);
                if !next.trim().is_empty() && indentation(next) > indentation(&current) {
                    bail!("line {line} opens an indented body; remove the body's lines as their own repairs");
                }
            }
            lines.remove(index);
        }
        Operation::RemoveBlock { .. } => {
            let (start_idx, end_idx) = block_line_range(&lines, source, line)?;
            lines.drain(start_idx..end_idx);
        }
        Operation::WrapTry {
            catch_binding,
            catch_body,
            ..
        } => {
            let binding = catch_binding.as_deref().unwrap_or(DEFAULT_CATCH_BINDING);
            validate_binding_name(binding, "catch binding")?;
            let body_text = catch_body.as_deref().unwrap_or(DEFAULT_CATCH_BODY);
            let (start_idx, end_idx) = block_line_range(&lines, source, line)?;
            let (header_body, header_ending) = line_body_and_ending(&lines[start_idx]);
            let base_indent = indentation(header_body).to_owned();
            let ending = if header_ending.is_empty() {
                insert_line_ending(source)
            } else {
                header_ending
            }
            .to_owned();
            let mut replacement = Vec::new();
            replacement.push(format!("{base_indent}try{ending}"));
            let mut in_raw = false;
            for block_line in &lines[start_idx..end_idx] {
                let (body, line_ending) = line_body_and_ending(block_line);
                let line_ending = if line_ending.is_empty() {
                    ending.as_str()
                } else {
                    line_ending
                };
                if in_raw {
                    replacement.push(format!("{body}{line_ending}"));
                    if body.trim() == "\"\"\"" {
                        in_raw = false;
                    }
                } else if body.trim().is_empty() {
                    replacement.push(line_ending.to_owned());
                } else {
                    replacement.push(format!("  {body}{line_ending}"));
                    if parser::strip_comment(body).trim_end().ends_with(" \"\"\"") {
                        in_raw = true;
                    }
                }
            }
            replacement.push(format!("{base_indent}catch {binding}{ending}"));
            let catch_indent = format!("{base_indent}  ");
            let normalized = normalize_block_lines(body_text, &catch_indent, &ending)?;
            replacement.extend(normalized);
            lines.splice(start_idx..end_idx, replacement);
        }
        Operation::AddOtherwise { body, .. } => {
            let (start_idx, end_idx, has_plain_otherwise) = if_block_extent(&lines, source, line)?;
            if has_plain_otherwise {
                bail!("line {line} already has an otherwise branch");
            }
            let (header_body, header_ending) = line_body_and_ending(&lines[start_idx]);
            let base_indent = indentation(header_body).to_owned();
            let ending = if header_ending.is_empty() {
                insert_line_ending(source)
            } else {
                header_ending
            }
            .to_owned();
            if end_idx > 0 {
                let (_, prev_ending) = line_body_and_ending(&lines[end_idx - 1]);
                if prev_ending.is_empty() {
                    lines[end_idx - 1].push_str(&ending);
                }
            }
            let mut inserted = Vec::new();
            inserted.push(format!("{base_indent}otherwise{ending}"));
            let body_indent = format!("{base_indent}  ");
            inserted.extend(normalize_block_lines(body, &body_indent, &ending)?);
            lines.splice(end_idx..end_idx, inserted);
        }
        Operation::KeepStatus { name, .. } => {
            validate_binding_name(name, "status binding name")?;
            let statement = repair_statement(source, line)?;
            let layout = parser::repair_invocation_layout(&statement.text)
                .with_context(|| format!("line {line}"))?;
            if layout.has_retry {
                bail!("line {line}: `and keep status` cannot be combined with `and retry`");
            }
            let (tokens, ranges) = parser::tokenize_with_ranges(&statement.text)?;
            let start_tok =
                usize::from(parser::statement_label(&tokens, 1).ok().flatten().is_some());
            let mut insert_before_tok = None;
            for tok in start_tok..tokens.len() {
                if token_is_word(tokens.get(tok), "and")
                    && token_is_word(tokens.get(tok + 1), "keep")
                    && token_is_word(tokens.get(tok + 2), "status")
                {
                    bail!("line {line} already keeps its exit status");
                }
                if insert_before_tok.is_none()
                    && ((token_is_word(tokens.get(tok), "and")
                        && token_is_word(tokens.get(tok + 1), "keep")
                        && matches!(
                            tokens.get(tok + 2),
                            Some(parser::Token::Word("result" | "secret"))
                        ))
                        || (token_is_word(tokens.get(tok), "and")
                            && token_is_word(tokens.get(tok + 1), "cache")))
                {
                    insert_before_tok = Some(tok);
                }
            }
            let insert_pos = match insert_before_tok {
                Some(tok) if tok > start_tok => ranges[tok - 1].end,
                _ => layout.retry_insert,
            };
            let mut edited = source.to_owned();
            if let Some(raw) = statement
                .raw_token_spans
                .iter()
                .find(|span| span.end == insert_pos)
            {
                let start = statement.original_start(raw.start)?;
                let end = statement.original_end(raw.end)?;
                edited.replace_range(
                    start..end,
                    &format!("{} and keep status as {name}", &statement.text[raw.clone()]),
                );
            } else {
                let offset = statement.original_end(insert_pos)?;
                edited.insert_str(offset, &format!(" and keep status as {name}"));
            }
            lines = edited.split_inclusive('\n').map(str::to_owned).collect();
        }
        Operation::InsertBlockBefore { text, .. } => {
            let current = lines
                .get(index)
                .ok_or_else(|| anyhow!("line {line} is past the end of the program"))?
                .clone();
            let (body, ending) = line_body_and_ending(&current);
            let ending = if ending.is_empty() {
                insert_line_ending(source)
            } else {
                ending
            };
            let inserted = normalize_block_lines(text, indentation(body), ending)?;
            lines.splice(index..index, inserted);
        }
    }
    Ok((line, lines.concat()))
}

fn token_is_word(token: Option<&parser::Token<'_>>, expected: &str) -> bool {
    matches!(token, Some(parser::Token::Word(word)) if *word == expected)
}

fn first_statement_word(text: &str) -> Option<String> {
    let tokens = parser::tokenize(text).ok()?;
    let start = usize::from(parser::statement_label(&tokens, 1).ok().flatten().is_some());
    match tokens.get(start) {
        Some(parser::Token::Word(word)) => Some((*word).to_owned()),
        _ => None,
    }
}

fn is_otherwise_if_statement(text: &str) -> bool {
    let Ok(tokens) = parser::tokenize(text) else {
        return false;
    };
    token_is_word(tokens.first(), "otherwise") && token_is_word(tokens.get(1), "if")
}

/// Physical 0-based exclusive end line of the logical statement starting at `stmt_line`
/// (1-based), stopping before `limit` (0-based exclusive). Trailing blank and comment-only
/// lines outside raw blocks are excluded so inter-statement whitespace stays intact.
fn logical_statement_end_index(physical: &[String], stmt_line: usize, limit: usize) -> usize {
    let mut in_raw = false;
    let mut last_code = stmt_line;
    let mut index = stmt_line - 1;
    while index < limit {
        let (body, _) = line_body_and_ending(&physical[index]);
        let trimmed = body.trim();
        if in_raw {
            last_code = index + 1;
            if trimmed == "\"\"\"" {
                in_raw = false;
            }
        } else if !trimmed.is_empty() && !trimmed.starts_with('#') {
            last_code = index + 1;
            if parser::strip_comment(body).trim_end().ends_with(" \"\"\"") {
                in_raw = true;
            }
        }
        index += 1;
    }
    last_code
}

/// Compute the 0-based physical line range `start..end` belonging to the statement or
/// block starting at 1-based `line`, including its indented body and attached
/// `otherwise` / `catch` / `finally` clauses.
fn block_line_range(physical: &[String], source: &str, line: usize) -> Result<(usize, usize)> {
    let (start_idx, end_idx, _, _) = statement_block_info(physical, source, line)?;
    Ok((start_idx, end_idx))
}

/// Compute the 0-based physical line range `start..end` for an `if` block and report
/// whether it already ends with a plain `otherwise` clause.
fn if_block_extent(physical: &[String], source: &str, line: usize) -> Result<(usize, usize, bool)> {
    let (start_idx, end_idx, first_word, has_plain_otherwise) =
        statement_block_info(physical, source, line)?;
    if first_word.as_deref() != Some("if") {
        bail!("line {line} is not an `if` statement");
    }
    Ok((start_idx, end_idx, has_plain_otherwise))
}

fn statement_block_info(
    physical: &[String],
    source: &str,
    line: usize,
) -> Result<(usize, usize, Option<String>, bool)> {
    if line == 0 || line - 1 >= physical.len() {
        bail!("line {line} is past the end of the program");
    }
    let statements = parser::logical_lines(source)?;
    let start_stmt = statements
        .iter()
        .position(|statement| statement.number == line)
        .ok_or_else(|| anyhow!("line {line} is not the start of a statement"))?;
    let base_indent = statements[start_stmt].indent;
    let first_word = first_statement_word(&statements[start_stmt].text);
    let mut allow_otherwise = first_word.as_deref() == Some("if");
    let allow_try_clause = first_word.as_deref() == Some("try");
    let mut has_plain_otherwise = false;
    let mut seen_finally = false;

    let mut end_stmt = start_stmt + 1;
    while end_stmt < statements.len() {
        let next = &statements[end_stmt];
        if next.indent > base_indent {
            end_stmt += 1;
            continue;
        }
        if next.indent == base_indent {
            let next_word = first_statement_word(&next.text);
            if allow_otherwise && next_word.as_deref() == Some("otherwise") {
                if !is_otherwise_if_statement(&next.text) {
                    allow_otherwise = false;
                    has_plain_otherwise = true;
                }
                end_stmt += 1;
                continue;
            }
            if allow_try_clause && !seen_finally && next_word.as_deref() == Some("catch") {
                end_stmt += 1;
                continue;
            }
            if allow_try_clause && !seen_finally && next_word.as_deref() == Some("finally") {
                seen_finally = true;
                end_stmt += 1;
                continue;
            }
        }
        break;
    }
    let limit = statements
        .get(end_stmt)
        .map_or(physical.len(), |statement| statement.number - 1);
    let last_stmt_line = statements[end_stmt - 1].number;
    let end_idx = logical_statement_end_index(physical, last_stmt_line, limit);
    Ok((line - 1, end_idx, first_word, has_plain_otherwise))
}

/// Dedent a multi-line block to its common minimum indentation and re-indent every
/// non-empty line at `target_indent` with line ending `ending`.
fn normalize_block_lines(text: &str, target_indent: &str, ending: &str) -> Result<Vec<String>> {
    let raw_lines: Vec<&str> = text.lines().collect();
    let Some(first) = raw_lines.iter().position(|line| !line.trim().is_empty()) else {
        bail!("repair block text must contain at least one statement");
    };
    let last = raw_lines
        .iter()
        .rposition(|line| !line.trim().is_empty())
        .expect("non-empty line exists");
    let slice = &raw_lines[first..=last];
    let mut in_raw = false;
    let mut min_indent = usize::MAX;
    for line in slice {
        if in_raw {
            if line.trim() == "\"\"\"" {
                in_raw = false;
            }
            continue;
        }
        if !line.trim().is_empty() {
            min_indent = min_indent.min(indentation(line).len());
            if parser::strip_comment(line).trim_end().ends_with(" \"\"\"") {
                in_raw = true;
            }
        }
    }
    let min_indent = if min_indent == usize::MAX {
        0
    } else {
        min_indent
    };
    let mut out = Vec::with_capacity(slice.len());
    let mut in_raw = false;
    for line in slice {
        if in_raw {
            out.push(format!("{line}{ending}"));
            if line.trim() == "\"\"\"" {
                in_raw = false;
            }
        } else if line.trim().is_empty() {
            out.push(ending.to_owned());
        } else {
            let dedented = &line[min_indent..];
            out.push(format!("{target_indent}{dedented}{ending}"));
            if parser::strip_comment(line).trim_end().ends_with(" \"\"\"") {
                in_raw = true;
            }
        }
    }
    Ok(out)
}

/// The repaired program must parse and pass the static checks `execute check` runs.
fn check(source: &str, path: Option<&Path>, registry: &Registry) -> Result<()> {
    let errors = crate::diagnostics::analyze_source_at(source, path, registry)
        .into_iter()
        .filter(|diagnostic| diagnostic.severity == crate::diagnostics::DiagnosticSeverity::Error)
        .map(|diagnostic| format!("line {}: {}", diagnostic.span.line, diagnostic.message))
        .collect::<Vec<_>>();
    if !errors.is_empty() {
        bail!("the repaired program does not check: {}", errors.join("; "));
    }
    Ok(())
}

fn indentation(line: &str) -> &str {
    &line[..line.len() - line.trim_start_matches(' ').len()]
}

/// The separator for a line inserted before an unterminated final line: the
/// file's first line ending when one exists, otherwise LF (a single
/// unterminated line gives no style to borrow).
fn insert_line_ending(source: &str) -> &'static str {
    match source.find('\n') {
        Some(index) if index > 0 && source.as_bytes()[index - 1] == b'\r' => "\r\n",
        _ => "\n",
    }
}

fn line_body_and_ending(line: &str) -> (&str, &str) {
    if let Some(body) = line.strip_suffix("\r\n") {
        (body, "\r\n")
    } else if let Some(body) = line.strip_suffix('\n') {
        (body, "\n")
    } else {
        (line, "")
    }
}

/// The parser joins continued lines; retain a byte map back to the original source
/// so grammar-derived value spans can be edited without guessing at word positions.
struct RepairStatement {
    text: String,
    offsets: Vec<usize>,
    raw_token_spans: Vec<std::ops::Range<usize>>,
}

impl RepairStatement {
    fn original_start(&self, offset: usize) -> Result<usize> {
        self.offsets
            .get(offset)
            .copied()
            .context("invalid statement start span")
    }
    fn original_end(&self, offset: usize) -> Result<usize> {
        self.offsets
            .get(offset.checked_sub(1).context("empty statement span")?)
            .map(|offset| offset + 1)
            .context("invalid statement end span")
    }
}

fn repair_statement(source: &str, line: usize) -> Result<RepairStatement> {
    let statements = parser::logical_lines(source)?;
    let index = statements
        .iter()
        .position(|statement| statement.number == line)
        .ok_or_else(|| anyhow!("line {line} is not the start of a statement"))?;
    let statement = &statements[index];
    let end_line = statements
        .get(index + 1)
        .map_or(usize::MAX, |next| next.number);
    let mut text = String::new();
    let mut offsets = Vec::new();
    let mut raw_token_spans = Vec::new();
    let mut physical = Vec::new();
    let mut base = 0;
    for raw in source.split_inclusive('\n') {
        let (body, _) = line_body_and_ending(raw);
        physical.push((body, base));
        base += raw.len();
    }
    let mut index = line - 1;
    while index < physical.len() && index + 1 < end_line {
        let number = index + 1;
        let (body, base) = physical[index];
        index += 1;
        let code = parser::strip_comment(body);
        let code = if number == 1 {
            code.strip_prefix('\u{feff}').unwrap_or(code)
        } else {
            code
        };
        let piece = if number == line {
            code.trim_start_matches(' ')
        } else {
            code.trim()
        };
        if piece.is_empty() {
            continue;
        }
        let piece_start = piece.as_ptr() as usize - body.as_ptr() as usize;
        if number != line {
            text.push(' ');
            offsets.push(base + piece_start);
        }
        let trimmed = piece.trim_end();
        if trimmed.ends_with(" \"\"\"") {
            let prefix = &trimmed[..trimmed.len() - 3];
            text.push_str(prefix);
            offsets.extend((0..prefix.len()).map(|offset| base + piece_start + offset));
            let opener = base + piece_start + prefix.len();
            let mut raw_lines = Vec::new();
            let closer = loop {
                let (raw, raw_base) = *physical
                    .get(index)
                    .context("raw block has no closing delimiter")?;
                index += 1;
                if raw.trim() == "\"\"\"" {
                    let closing_start = raw.trim().as_ptr() as usize - raw.as_ptr() as usize;
                    break raw_base + closing_start + 2;
                }
                raw_lines.push(raw);
            };
            let quoted = serde_json::to_string(&raw_lines.join("\n"))?;
            let raw_start = text.len();
            text.push_str(&quoted);
            for byte in 0..quoted.len() {
                offsets.push(if byte + 1 == quoted.len() {
                    closer
                } else {
                    opener
                });
            }
            raw_token_spans.push(raw_start..text.len());
        } else {
            text.push_str(piece);
            offsets.extend((0..piece.len()).map(|offset| base + piece_start + offset));
        }
    }
    if text != statement.text {
        bail!("line {line}: structured edits cannot map this statement to source spans");
    }
    Ok(RepairStatement {
        text,
        offsets,
        raw_token_spans,
    })
}

/// Largest longest-common-subsequence table `line_diff` will allocate, in
/// `u32` cells (about 4 MiB). Larger middles use a linear-memory algorithm.
const MAX_DIFF_TABLE_CELLS: u64 = 1_048_576;

/// Largest middle, in `(old + 1) * (new + 1)` cells, for which `line_diff`
/// still searches for a longest common subsequence. Beyond this the middle
/// is reported as removed and re-added wholesale, bounding work as well as
/// memory for pathological inputs. Repair operations edit one localized
/// line, so their middles stay far below either bound.
const MAX_DIFF_SEARCH_CELLS: u64 = 100_000_000;

/// A line diff: removed lines with `-`, added lines with `+`, each with its line
/// number in the side it belongs to. Computed from the longest common subsequence.
///
/// Memory stays linear in the program size: common prefix and suffix lines
/// are trimmed first (a repair changes one localized line, so the remaining
/// middle is normally tiny), the exact quadratic table is used only for a
/// bounded middle, and larger middles use Hirschberg's linear-memory
/// longest-common-subsequence search.
pub fn line_diff(before: &str, after: &str) -> String {
    let old: Vec<&str> = before.lines().collect();
    let new: Vec<&str> = after.lines().collect();
    let (old_mid, new_mid, old_offset, new_offset) = trim_common(&old, &new);
    let mut out = String::new();
    diff_middle(old_mid, new_mid, old_offset, new_offset, &mut out);
    out
}

/// Strip the common prefix and suffix, returning the differing middles and
/// each middle's starting index in its own side.
fn trim_common<'a>(
    old: &'a [&'a str],
    new: &'a [&'a str],
) -> (&'a [&'a str], &'a [&'a str], usize, usize) {
    let mut prefix = 0;
    while prefix < old.len() && prefix < new.len() && old[prefix] == new[prefix] {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < old.len() - prefix
        && suffix < new.len() - prefix
        && old[old.len() - 1 - suffix] == new[new.len() - 1 - suffix]
    {
        suffix += 1;
    }
    (
        &old[prefix..old.len() - suffix],
        &new[prefix..new.len() - suffix],
        prefix,
        prefix,
    )
}

fn diff_middle(old: &[&str], new: &[&str], old_offset: usize, new_offset: usize, out: &mut String) {
    if old.is_empty() {
        push_added(new, new_offset, out);
        return;
    }
    if new.is_empty() {
        push_removed(old, old_offset, out);
        return;
    }
    let cells = (old.len() as u64 + 1) * (new.len() as u64 + 1);
    if cells <= MAX_DIFF_TABLE_CELLS {
        diff_table(old, new, old_offset, new_offset, out);
    } else if cells > MAX_DIFF_SEARCH_CELLS || !share_a_line(old, new) {
        // Reporting the middle as added then removed matches the table
        // walk's order when the sides share no line.
        push_added(new, new_offset, out);
        push_removed(old, old_offset, out);
    } else {
        diff_hirschberg(old, new, old_offset, new_offset, out);
    }
}

fn push_added(new: &[&str], new_offset: usize, out: &mut String) {
    for (index, line) in new.iter().enumerate() {
        out.push_str(&format!("+{:>5} | {}\n", new_offset + index + 1, line));
    }
}

fn push_removed(old: &[&str], old_offset: usize, out: &mut String) {
    for (index, line) in old.iter().enumerate() {
        out.push_str(&format!("-{:>5} | {}\n", old_offset + index + 1, line));
    }
}

fn share_a_line(old: &[&str], new: &[&str]) -> bool {
    let new_lines: std::collections::HashSet<&str> = new.iter().copied().collect();
    old.iter().any(|line| new_lines.contains(line))
}

/// The exact suffix table and walk, for middles within `MAX_DIFF_TABLE_CELLS`.
fn diff_table(old: &[&str], new: &[&str], old_offset: usize, new_offset: usize, out: &mut String) {
    let (rows, cols) = (old.len() + 1, new.len() + 1);
    let mut table = vec![0u32; rows * cols];
    let cell = |i: usize, j: usize| i * cols + j;
    for i in (0..old.len()).rev() {
        for j in (0..new.len()).rev() {
            table[cell(i, j)] = if old[i] == new[j] {
                table[cell(i + 1, j + 1)] + 1
            } else {
                table[cell(i + 1, j)].max(table[cell(i, j + 1)])
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    while i < old.len() || j < new.len() {
        if i < old.len() && j < new.len() && old[i] == new[j] {
            i += 1;
            j += 1;
        } else if j < new.len()
            && (i == old.len() || table[cell(i, j + 1)] >= table[cell(i + 1, j)])
        {
            out.push_str(&format!("+{:>5} | {}\n", new_offset + j + 1, new[j]));
            j += 1;
        } else {
            out.push_str(&format!("-{:>5} | {}\n", old_offset + i + 1, old[i]));
            i += 1;
        }
    }
}

/// Hirschberg's algorithm: a longest common subsequence diff using memory
/// linear in `new.len()` per level instead of the quadratic table. The
/// emitted diff is minimal, like the table walk's, though equally minimal
/// choices among repeated lines may differ from it.
fn diff_hirschberg(
    old: &[&str],
    new: &[&str],
    old_offset: usize,
    new_offset: usize,
    out: &mut String,
) {
    let (old, new, trimmed_old, trimmed_new) = trim_common(old, new);
    let (old_offset, new_offset) = (old_offset + trimmed_old, new_offset + trimmed_new);
    if old.is_empty() {
        push_added(new, new_offset, out);
        return;
    }
    if new.is_empty() {
        push_removed(old, old_offset, out);
        return;
    }
    if (old.len() as u64 + 1) * (new.len() as u64 + 1) <= MAX_DIFF_TABLE_CELLS {
        diff_table(old, new, old_offset, new_offset, out);
        return;
    }
    if old.len() == 1 {
        match new.iter().position(|line| *line == old[0]) {
            Some(position) => {
                push_added(&new[..position], new_offset, out);
                push_added(&new[position + 1..], new_offset + position + 1, out);
            }
            None => {
                push_added(new, new_offset, out);
                push_removed(old, old_offset, out);
            }
        }
        return;
    }
    let mid = old.len() / 2;
    let forward = lcs_row(&old[..mid], new);
    let backward = lcs_suffix_row(&old[mid..], new);
    // The split of `new` that keeps the two halves' common subsequences
    // longest overall. Later splits win ties, mirroring the table walk's
    // preference for emitting an addition before a removal.
    let mut split = 0;
    for candidate in 0..=new.len() {
        if forward[candidate] + backward[candidate] >= forward[split] + backward[split] {
            split = candidate;
        }
    }
    diff_hirschberg(&old[..mid], &new[..split], old_offset, new_offset, out);
    diff_hirschberg(
        &old[mid..],
        &new[split..],
        old_offset + mid,
        new_offset + split,
        out,
    );
}

/// `row[j]` is the longest-common-subsequence length of `old` and `new[..j]`.
fn lcs_row(old: &[&str], new: &[&str]) -> Vec<u32> {
    let mut row = vec![0u32; new.len() + 1];
    for old_line in old {
        let mut diagonal = 0u32;
        for (j, new_line) in new.iter().enumerate() {
            let above = row[j + 1];
            row[j + 1] = if old_line == new_line {
                diagonal + 1
            } else {
                above.max(row[j])
            };
            diagonal = above;
        }
    }
    row
}

/// `row[j]` is the longest-common-subsequence length of `old` and `new[j..]`.
fn lcs_suffix_row(old: &[&str], new: &[&str]) -> Vec<u32> {
    let old_reversed: Vec<&str> = old.iter().rev().copied().collect();
    let new_reversed: Vec<&str> = new.iter().rev().copied().collect();
    let mut row = lcs_row(&old_reversed, &new_reversed);
    row.reverse();
    row
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[derive(Serialize)]
struct RepairRecord<'a> {
    protocol: &'static str,
    sequence: usize,
    at_unix_ms: u128,
    operation: &'a str,
    kind: &'static str,
    line: usize,
    boundary_line: usize,
    program_path: String,
    before_sha256: String,
    after_sha256: String,
    before_copy: String,
    diff: &'a str,
}

/// The checkpoint's exclusive lock, held for one whole repair. This is the
/// same `lock` file resume holds through its journal and resolve holds
/// through its read-check-append, so holding it from before
/// [`repairable_program`] until after [`commit`] serializes the repair's
/// read, check and commit against live checkpoint use and other repairs.
/// Dropping the guard releases the lock.
pub struct RepairLock {
    _lock: crate::runtime::checkpoint::ResolveLock,
}

/// Acquire the checkpoint's exclusive lock for one repair. Fails with the
/// busy `locked` error when a resume, a resolve or another repair already
/// holds it, instead of letting this repair read, plan or commit
/// concurrently.
pub fn acquire_repair_lock(checkpoint: &Path) -> Result<RepairLock> {
    Ok(RepairLock {
        _lock: crate::runtime::checkpoint::acquire_resolve_lock(checkpoint)?,
    })
}

/// Refuse a plan whose program has changed since it was planned: the program
/// on disk must still hold `plan.before`, the text the plan and its audit
/// record's before hash were computed from. Callers check this under the
/// [`RepairLock`], right before [`commit`], so a stale plan is never applied.
pub fn ensure_program_unchanged(program_path: &Path, plan: &Plan) -> Result<()> {
    let current =
        fs::read(program_path).with_context(|| format!("reading {}", program_path.display()))?;
    if current != plan.before.as_bytes() {
        bail!(
            "the program {} changed while this repair was planned; nothing was written, run repair again",
            program_path.display()
        );
    }
    Ok(())
}

/// Write an applied plan: keep a copy of the program as it was, append the record
/// to `repairs.jsonl` and sync it, and only then replace the program file
/// atomically. The audit record is durable before the program changes, so a
/// crash or a failed replace can leave a record for a repair that was not
/// applied, but never an applied repair with no record. Returns the record's
/// sequence number. The caller must hold the [`RepairLock`] from
/// [`acquire_repair_lock`] across reading the checkpoint and program,
/// planning, and this commit, so no other repair or live checkpoint use can
/// interleave with the sequence choice, audit append and program replace.
pub fn commit(
    checkpoint: &Path,
    program_path: &Path,
    plan: &Plan,
    operation_text: &str,
) -> Result<usize> {
    let before_sha = sha256_hex(plan.before.as_bytes());
    let copies = checkpoint.join(REPAIR_COPIES_DIR);
    fs::create_dir_all(&copies).with_context(|| format!("creating {}", copies.display()))?;
    let copy = copies.join(format!("{before_sha}.program"));
    if !copy.exists() {
        write_private(&copy, plan.before.as_bytes())?;
    }

    let log = checkpoint.join(REPAIRS_FILE);
    let sequence = match fs::read_to_string(&log) {
        Ok(text) => text.lines().count() + 1,
        Err(_) => 1,
    };
    let record = RepairRecord {
        protocol: PROTOCOL,
        sequence,
        at_unix_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_millis())
            .unwrap_or(0),
        operation: operation_text,
        kind: plan.kind(),
        line: plan.line,
        boundary_line: plan.boundary_line,
        program_path: program_path.display().to_string(),
        before_sha256: before_sha,
        after_sha256: sha256_hex(plan.after.as_bytes()),
        before_copy: format!(
            "{REPAIR_COPIES_DIR}/{}.program",
            sha256_hex(plan.before.as_bytes())
        ),
        diff: &plan.diff,
    };
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log)
        .with_context(|| format!("opening {}", log.display()))?;
    writeln!(file, "{}", serde_json::to_string(&record)?)?;
    file.sync_all()?;
    drop(file);

    replace_with_unique_temporary(program_path, plan.after.as_bytes()).with_context(|| {
        format!(
            "repair record {sequence} is already durable in {}; replacing {} failed",
            log.display(),
            program_path.display()
        )
    })?;
    Ok(sequence)
}

static REPAIR_TEMP_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
const MAX_TEMP_ATTEMPTS: usize = 16;

/// Build a sibling temporary file path unique to this process and attempt,
/// combining the program stem (when short), process ID, an atomic counter, and
/// random entropy so concurrent or adversarial callers cannot predict or
/// collide on the path.
fn unique_temporary_path(program_path: &Path) -> Result<PathBuf> {
    let mut random = [0u8; 8];
    getrandom::fill(&mut random)
        .map_err(|error| anyhow!("generating repair temporary suffix: {error}"))?;
    let suffix = random
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let counter = REPAIR_TEMP_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let pid = std::process::id();
    let parent = program_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let stem = program_path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty() && stem.len() <= 128)
        .unwrap_or("program");
    Ok(parent.join(format!(".{stem}.{pid}.{counter}.{suffix}.repair-tmp")))
}

/// Publish repaired bytes over `program_path` through a freshly generated
/// unique sibling temporary file, retrying on `AlreadyExists` collisions.
fn replace_with_unique_temporary(program_path: &Path, bytes: &[u8]) -> Result<()> {
    for _ in 0..MAX_TEMP_ATTEMPTS {
        let temporary = unique_temporary_path(program_path)?;
        match replace_with_temporary(program_path, &temporary, bytes) {
            Ok(()) => return Ok(()),
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == std::io::ErrorKind::AlreadyExists) =>
            {
                continue;
            }
            Err(error) => return Err(error),
        }
    }
    bail!(
        "could not allocate a unique repair temporary file for {}",
        program_path.display()
    )
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .with_context(|| format!("creating {}", path.display()))?;
    file.write_all(bytes)?;
    Ok(())
}

fn is_link_or_reparse(metadata: &fs::Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        crate::platform::windows::is_reparse(metadata)
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Remove a temporary this process created. A planted link is left in place:
/// only a regular, non-link file at the path can be the one just written.
fn remove_temporary_if_regular(path: &Path) {
    if let Ok(metadata) = fs::symlink_metadata(path) {
        if metadata.is_file() && !is_link_or_reparse(&metadata) {
            let _ = fs::remove_file(path);
        }
    }
}

/// Publish repaired bytes over `program_path` through its sibling temporary.
/// Callers pass a unique sibling path from [`unique_temporary_path`]; this
/// function still enforces exclusive creation with no-follow semantics as
/// defense in depth, so any pre-existing entry at `temporary`, planted as a
/// symbolic link/reparse point or otherwise, is refused rather than written
/// through, and its target is never modified.
fn replace_with_temporary(program_path: &Path, temporary: &Path, bytes: &[u8]) -> Result<()> {
    let permissions = match fs::symlink_metadata(program_path) {
        Ok(metadata) if is_link_or_reparse(&metadata) => {
            bail!(
                "refusing to replace a symbolic link or reparse point: {}",
                program_path.display()
            );
        }
        Ok(metadata) if !metadata.is_file() => {
            bail!(
                "refusing to replace a non-regular file: {}",
                program_path.display()
            );
        }
        Ok(metadata) => Some(metadata.permissions()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(error).with_context(|| format!("checking {}", program_path.display()));
        }
    };
    if let Ok(metadata) = fs::symlink_metadata(temporary) {
        if is_link_or_reparse(&metadata) {
            bail!(
                "refusing to write the repair temporary file through a symbolic link or reparse point: {}",
                temporary.display()
            );
        }
    }
    let mut options = crate::platform::private_options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let mut file = options
        .open(temporary)
        .with_context(|| format!("creating {}", temporary.display()))?;
    let written = (|| -> Result<()> {
        file.write_all(bytes)?;
        if let Some(permissions) = &permissions {
            file.set_permissions(permissions.clone())?;
        }
        file.sync_all()?;
        Ok(())
    })();
    // Close before publishing or unlinking so both also work on Windows.
    drop(file);
    if let Err(error) = written {
        remove_temporary_if_regular(temporary);
        return Err(error).with_context(|| format!("writing {}", temporary.display()));
    }
    // Validate the file being published and its destination once more, so a
    // link swapped in after the create is refused instead of renamed over
    // the program or followed onto an external target.
    let published = (|| -> Result<()> {
        let metadata = fs::symlink_metadata(temporary)
            .with_context(|| format!("checking {}", temporary.display()))?;
        if is_link_or_reparse(&metadata) || !metadata.is_file() {
            bail!(
                "refusing to publish a repair temporary file that is a symbolic link or reparse point: {}",
                temporary.display()
            );
        }
        if let Ok(metadata) = fs::symlink_metadata(program_path) {
            if is_link_or_reparse(&metadata) {
                bail!(
                    "refusing to replace a symbolic link or reparse point: {}",
                    program_path.display()
                );
            }
        }
        crate::platform::replace_file(temporary, program_path)
            .with_context(|| format!("replacing {}", program_path.display()))
    })();
    if published.is_err() {
        remove_temporary_if_regular(temporary);
    }
    published
}

/// The program path a checkpoint was started from, or an error if it cannot be
/// repaired: only failed or interrupted checkpoints have a suffix to change.
pub fn repairable_program(checkpoint: &Path) -> Result<(PathBuf, usize)> {
    let state = crate::runtime::read_repair_state(checkpoint)?;
    match state.status {
        "failed" | "interrupted" => Ok((state.program_path, state.completed_steps)),
        "completed" => {
            bail!("the checkpoint completed; there is no failed or unexecuted suffix to repair")
        }
        other => bail!(
            "the checkpoint is {other}; repairs apply only to a failed or interrupted checkpoint"
        ),
    }
}

/// The first line of the first top-level step after the completed prefix. Repairs
/// may change this line and everything after it.
pub fn boundary_line(source: &str, completed_steps: usize) -> Result<usize> {
    boundary_line_at(source, None, completed_steps)
}

/// Path-aware boundary lookup for programs with file-based reusable calls.
pub fn boundary_line_at(
    source: &str,
    path: Option<&Path>,
    completed_steps: usize,
) -> Result<usize> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let registry = Registry::default();
    let access = crate::program_files::Access {
        registry: &registry,
        cwd: &cwd,
    };
    let program = crate::program_files::parse_at(source, path, Some(access))
        .map_err(|error| anyhow!("{error:#}"))?;
    Ok(program
        .steps
        .get(completed_steps)
        .map(|step| step.line)
        .unwrap_or_else(|| source.lines().count() + 1))
}

/// The bytes of `source` before the 1-based `boundary` line: the completed
/// prefix a repair must leave untouched. A boundary past the last newline
/// covers the whole file.
pub fn prefix_before_line(source: &str, boundary: usize) -> &str {
    if boundary <= 1 {
        return "";
    }
    let mut line = 1;
    for (offset, byte) in source.bytes().enumerate() {
        if byte == b'\n' {
            line += 1;
            if line == boundary {
                return &source[..offset + 1];
            }
        }
    }
    source
}

/// Check that the resume program keeps the record's completed prefix byte for
/// byte. Line numbers in a repair refer to the recorded program, so a resume
/// program whose earlier lines differ would silently shift the boundary over
/// completed steps and re-run their effects. Repairs after the boundary stay
/// free: only the prefix is compared, never the suffix.
pub fn check_resume_prefix(recorded: &str, current: &str, boundary: usize) -> Result<()> {
    let before_recorded = prefix_before_line(recorded, boundary);
    let before_current = prefix_before_line(current, boundary);
    if before_recorded != before_current {
        bail!(
            "the resume program differs from the recorded program before line {boundary}; the completed prefix must still match, so repair the recorded program instead of rewriting its earlier lines"
        );
    }
    Ok(())
}

/// The repair boundary for a failed recorded run: the first line of the
/// top-level statement that holds the record's first failed step, with the
/// failed step's own line alongside it. Repairs may change that line and
/// everything after it; earlier lines are the completed prefix that
/// `resume --from-record` replays instead of re-running. Completed nodes are
/// atomic, exactly as with checkpoint resume: when the failure is inside a
/// block, the whole block re-runs, so the whole block is repairable.
///
/// A record with no failed step (an interrupted run, or an error outside any
/// applet group) treats every recorded group as completed: the boundary is the
/// first top-level statement after the last recorded line, or one past the end
/// of the program when nothing follows.
pub fn from_record_boundary(
    source: &str,
    path: Option<&Path>,
    record: &StoredRecord,
) -> Result<(usize, Option<usize>)> {
    let failed_line = record
        .steps
        .iter()
        .find(|step| crate::record::step_failed(step))
        .map(|step| step.line);
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let registry = Registry::default();
    let access = crate::program_files::Access {
        registry: &registry,
        cwd: &cwd,
    };
    let program = crate::program_files::parse_at(source, path, Some(access))
        .map_err(|error| anyhow!("{error:#}"))?;
    let mut starts = Vec::new();
    let mut at = 0;
    while at < program.steps.len() {
        starts.push(at);
        at = crate::runtime::node_end(&program, at).max(at + 1);
    }
    let line_of = |index: usize| program.steps[index].line;
    let boundary = match failed_line {
        Some(failed) => {
            let mut boundary = failed;
            for (position, start) in starts.iter().enumerate() {
                let start_line = line_of(*start);
                let next_line = starts.get(position + 1).map(|next| line_of(*next));
                if start_line <= failed && next_line.is_none_or(|next| failed < next) {
                    boundary = start_line;
                    break;
                }
            }
            boundary
        }
        None => {
            let last = record.steps.iter().map(|step| step.line).max().unwrap_or(0);
            starts
                .iter()
                .map(|start| line_of(*start))
                .find(|line| *line > last)
                .unwrap_or_else(|| source.lines().count() + 1)
        }
    };
    Ok((boundary, failed_line))
}

/// The closed set of strategies `repair --suggest` may choose among. Choosing one
/// is left to a classifier; this type only names the set and validates a label.
/// There is no variant for `remove`, `replace-command` or `insert-before`, so a
/// suggestion can never name them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Strategy {
    /// Run the failed step again, as `add-retry`.
    RetryTransient,
    /// Change one parameter to a value from a bounded candidate list, as `set-parameter`.
    AdjustParameter,
    /// Report the input problem only; no operation is built.
    FixInput,
    /// Stop and hand the failure to a person or an agent.
    Escalate,
}

/// Every strategy, in the order a suggestion lists them.
pub const STRATEGIES: [Strategy; 4] = [
    Strategy::RetryTransient,
    Strategy::AdjustParameter,
    Strategy::FixInput,
    Strategy::Escalate,
];

/// The most retries a suggestion may ask for.
pub const SUGGESTED_RETRY_LIMIT: u32 = 3;

impl Strategy {
    pub fn label(self) -> &'static str {
        match self {
            Self::RetryTransient => "retry-transient",
            Self::AdjustParameter => "adjust-parameter",
            Self::FixInput => "fix-input",
            Self::Escalate => "escalate",
        }
    }

    /// Read a label returned by a classifier. A label outside the closed set is
    /// invalid output: it is rejected here, never turned into an operation.
    pub fn from_label(label: &str) -> Result<Self> {
        STRATEGIES
            .iter()
            .copied()
            .find(|strategy| strategy.label() == label)
            .ok_or_else(|| {
                anyhow!(
                    "invalid repair strategy label; expected one of retry-transient, adjust-parameter, fix-input, escalate"
                )
            })
    }
}

/// Deterministic facts about a failed step that decide which strategies apply.
/// The caller derives them from the checkpoint, the record and the manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FailureFacts {
    /// The failure code is one the program declares as possibly transient.
    pub retryable_code: bool,
    /// The step's effects are declared idempotent, so running it again repeats nothing.
    pub idempotent: bool,
    /// The failure names a bad input, such as a missing or unwritable path.
    pub input_problem: bool,
    /// A parameter of the step has a manifest schema with a bounded candidate set.
    pub bounded_parameter: bool,
}

/// The strategies a failure is eligible for, in closed-set order. `Escalate` is
/// always eligible, so the result is never empty. A non-idempotent step is never
/// eligible for `RetryTransient`, whatever its code.
pub fn eligible_strategies(facts: FailureFacts) -> Vec<Strategy> {
    let mut eligible = Vec::new();
    if facts.retryable_code && facts.idempotent {
        eligible.push(Strategy::RetryTransient);
    }
    if facts.bounded_parameter {
        eligible.push(Strategy::AdjustParameter);
    }
    if facts.input_problem {
        eligible.push(Strategy::FixInput);
    }
    eligible.push(Strategy::Escalate);
    eligible
}

/// Build the `add-retry` operation for a `RetryTransient` suggestion. The count is
/// clamped to 1 through `SUGGESTED_RETRY_LIMIT`, and the text goes through the same
/// parser as an operation typed by a person. Refused unless the facts allow a retry.
pub fn retry_operation(facts: FailureFacts, line: usize, count: u32) -> Result<Operation> {
    if !(facts.retryable_code && facts.idempotent) {
        bail!(
            "a step is retried only when its failure is retryable and its effects are idempotent"
        );
    }
    let count = count.clamp(1, SUGGESTED_RETRY_LIMIT);
    Operation::parse(&format!("add-retry {line} {count}"))
}

/// The exit status a suggestion treats as transient: sysexits `EX_TEMPFAIL`, a
/// temporary failure that a later run may not hit.
pub const TEMPORARY_FAILURE_EXIT: i32 = 75;

/// What `repair --suggest` says about a failed checkpoint. Nothing is written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestion {
    pub strategy: Strategy,
    /// Why the strategy was chosen, in one sentence.
    pub reason: String,
    /// The operation text to apply, for a `RetryTransient` suggestion only.
    pub operation_text: Option<String>,
}

/// Choose a repair strategy for a failed or interrupted checkpoint from its journal
/// alone. The choice is deterministic and no model is called. The checkpoint is only
/// read, so no file changes.
pub fn suggest_for_checkpoint(checkpoint: &Path) -> Result<Suggestion> {
    let state = crate::runtime::read_repair_state(checkpoint)?;
    match state.status {
        "failed" | "interrupted" => {}
        other => bail!(
            "the checkpoint is {other}; --suggest applies only to a failed or interrupted checkpoint"
        ),
    }
    let Some(step) = state.failed_step else {
        return Ok(Suggestion {
            strategy: Strategy::Escalate,
            reason: "no step was running when the checkpoint stopped".into(),
            operation_text: None,
        });
    };
    let facts = FailureFacts {
        retryable_code: step.exit_code == Some(TEMPORARY_FAILURE_EXIT),
        idempotent: step.retry_safe,
        input_problem: false,
        bounded_parameter: false,
    };
    let strategy = eligible_strategies(facts)
        .into_iter()
        .next()
        .unwrap_or(Strategy::Escalate);
    if strategy == Strategy::RetryTransient {
        // Build the operation through the same guard and parser a person's `--op` uses.
        retry_operation(facts, step.line, 1)?;
        return Ok(Suggestion {
            strategy,
            reason: format!(
                "the step at line {} exited with status {TEMPORARY_FAILURE_EXIT} and is retry-safe",
                step.line
            ),
            operation_text: Some(format!("add-retry {} 1", step.line)),
        });
    }
    let reason = if !step.retry_safe {
        format!(
            "the step at line {} is not retry-safe, so running it again could repeat an effect",
            step.line
        )
    } else {
        format!(
            "the step at line {} did not fail with a temporary exit status ({TEMPORARY_FAILURE_EXIT})",
            step.line
        )
    };
    Ok(Suggestion {
        strategy: Strategy::Escalate,
        reason,
        operation_text: None,
    })
}

/// Protocol identifier emitted by `execute repair --suggest --format json`.
pub const SUGGEST_PROTOCOL: &str = "execute.repair.suggest/1";
/// Maximum stderr/failure tail length surfaced in redacted suggestion evidence (2 KiB).
pub const SUGGEST_STDERR_TAIL_BYTES: usize = 2048;
/// Minimum advisory confidence (0..=100) accepted without falling back.
pub const SUGGEST_MIN_CONFIDENCE: u8 = 80;
/// Maximum journal file size read by `--suggest`.
const MAX_SUGGEST_JOURNAL_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum offline advisory fixture file size read by `--suggest`.
const MAX_ADVISORY_BYTES: u64 = 64 * 1024;
/// Maximum rationale length surfaced from an advisory fixture.
const MAX_RATIONALE_BYTES: usize = 2048;
/// Maximum rejected strategy label length echoed in warnings.
const MAX_REJECTED_LABEL_BYTES: usize = 64;

/// The closed set of checkpoint-level repair strategies emitted by
/// `execute repair --suggest` (`execute.repair.suggest/1`).
///
/// Suggestions never invent arbitrary commands: each variant maps mechanically
/// to at most one fixed CLI template, or `None` when no single command applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepairStrategy {
    /// Resume with `--retry-uncertain` (never emitted automatically for an
    /// uncertain non-retry-safe effect; advisory fixtures must supply an
    /// explicit safety rationale).
    RetryUncertain,
    /// Resolve an uncertain in-flight node as already committed.
    ResolveCommitted,
    /// Retry a retry-safe transient failure (via `add-retry`) or resolve an
    /// uncertain in-flight node for retry.
    ResolveRetry,
    /// Discard this checkpoint attempt and start a fresh run.
    RestartFresh,
    /// Stop and inspect checkpoint state before taking mutating action.
    ManualInspection,
}

/// Every checkpoint repair strategy in closed-set order.
pub const REPAIR_STRATEGIES: [RepairStrategy; 5] = [
    RepairStrategy::RetryUncertain,
    RepairStrategy::ResolveCommitted,
    RepairStrategy::ResolveRetry,
    RepairStrategy::RestartFresh,
    RepairStrategy::ManualInspection,
];

impl RepairStrategy {
    /// Canonical `snake_case` strategy name emitted in JSON and text output.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RetryUncertain => "retry_uncertain",
            Self::ResolveCommitted => "resolve_committed",
            Self::ResolveRetry => "resolve_retry",
            Self::RestartFresh => "restart_fresh",
            Self::ManualInspection => "manual_inspection",
        }
    }

    /// Parse a strategy label strictly against the closed set.
    /// Any value outside [`REPAIR_STRATEGIES`] is rejected as invalid output.
    pub fn parse_closed(raw: &str) -> Result<Self> {
        REPAIR_STRATEGIES
            .iter()
            .copied()
            .find(|strategy| strategy.as_str() == raw)
            .ok_or_else(|| {
                anyhow!(
                    "invalid repair strategy; expected one of retry_uncertain, resolve_committed, resolve_retry, restart_fresh, manual_inspection"
                )
            })
    }
}

/// Provenance of a [`SuggestReport`] decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SuggestSource {
    /// Chosen purely by deterministic rules over redacted checkpoint evidence.
    Deterministic,
    /// Chosen by a validated offline advisory fixture.
    AdvisoryFixture,
    /// An advisory fixture was rejected (out-of-set, low confidence, or unsafe);
    /// fell back to a safe strategy.
    DeterministicFallback,
}

impl SuggestSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Deterministic => "deterministic",
            Self::AdvisoryFixture => "advisory_fixture",
            Self::DeterministicFallback => "deterministic_fallback",
        }
    }
}

/// Redacted view of a prior `checkpoint resolve` record from `resolutions.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PriorResolutionEvidence {
    pub node: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub element: Option<usize>,
    pub decision: String,
    pub reason: String,
    pub actor: String,
    pub at: u64,
}

/// Deterministic, redacted checkpoint evidence surfaced by `--suggest` and
/// passed to optional offline advisory fixtures.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedactedEvidence {
    pub status: String,
    pub checkpoint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program_path: Option<String>,
    pub completed_steps: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_flight_step_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_flight_line: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_safe: Option<bool>,
    pub uncertain: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_message: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prior_resolutions: Vec<PriorResolutionEvidence>,
    pub redaction_count: usize,
}

/// Untrusted offline advisory fixture input. The tool validates `strategy`
/// against [`RepairStrategy::parse_closed`], enforces [`SUGGEST_MIN_CONFIDENCE`],
/// requires explicit safety rationale for `retry_uncertain` on uncertain effects,
/// and never executes or echoes arbitrary commands from fixture data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdvisorySuggestion {
    pub strategy: String,
    pub confidence: u8,
    #[serde(default)]
    pub rationale: String,
    /// Must be `true` alongside a non-empty `rationale` before an advisory may
    /// propose `retry_uncertain` when an uncertain non-retry-safe effect exists.
    #[serde(default)]
    pub explicit_safety_rationale: bool,
}

/// Structured machine and human report emitted by `execute repair --suggest`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuggestReport {
    pub protocol: String,
    pub strategy: RepairStrategy,
    pub confidence: u8,
    pub source: SuggestSource,
    pub rationale: String,
    pub next_command: Option<String>,
    pub redacted_evidence: RedactedEvidence,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Load an offline advisory suggestion JSON fixture read-only, refusing symlinks
/// and oversized files.
pub fn load_advisory_fixture(path: &Path) -> Result<AdvisorySuggestion> {
    let value = read_bounded_regular_json(path, "repair advisory fixture", MAX_ADVISORY_BYTES)?;
    serde_json::from_value(value)
        .with_context(|| format!("invalid repair advisory fixture at {}", path.display()))
}

/// Read checkpoint state strictly read-only (never takes a write lock and never
/// creates or modifies any file), verify the journal checksum, load any prior
/// resolutions, and redact sensitive text via [`crate::redact::redact_text`].
pub fn extract_redacted_evidence(checkpoint: &Path) -> Result<RedactedEvidence> {
    let state = crate::runtime::read_repair_state(checkpoint)?;
    let journal = read_bounded_regular_json(
        &checkpoint.join("journal.json"),
        "checkpoint journal",
        MAX_SUGGEST_JOURNAL_BYTES,
    )?;
    let data = journal
        .get("data")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| anyhow!("checkpoint journal has no data object"))?;

    let in_flight = data.get("in_flight").filter(|value| !value.is_null());
    let raw_step_id = in_flight
        .and_then(|node| node.get("step_id"))
        .and_then(serde_json::Value::as_str);
    let in_flight_line = state.failed_step.map(|step| step.line).or_else(|| {
        in_flight
            .and_then(|node| node.get("line"))
            .and_then(serde_json::Value::as_u64)
            .and_then(|line| usize::try_from(line).ok())
    });
    let retry_safe = state.failed_step.map(|step| step.retry_safe).or_else(|| {
        in_flight
            .and_then(|node| node.get("retry_safe"))
            .and_then(serde_json::Value::as_bool)
    });
    let exit_code = state
        .failed_step
        .and_then(|step| step.exit_code)
        .or_else(|| {
            data.get("failure_exit_code")
                .and_then(serde_json::Value::as_i64)
                .and_then(|code| i32::try_from(code).ok())
        });

    let mut redaction_count = 0usize;
    let in_flight_step_id = raw_step_id.map(|raw| {
        let (redacted, count) = redact_string(raw);
        redaction_count = redaction_count.saturating_add(count);
        redacted
    });
    let failure_message = data
        .get("error")
        .and_then(serde_json::Value::as_str)
        .map(|raw| {
            let (redacted, count) = redact_tail(raw, SUGGEST_STDERR_TAIL_BYTES);
            redaction_count = redaction_count.saturating_add(count);
            redacted
        });

    let max_output_bytes = crate::runtime::RunOptions::new(PathBuf::new()).max_output_bytes;
    let raw_resolutions =
        crate::runtime::checkpoint::resolutions::read_resolutions(checkpoint, max_output_bytes)?;
    let prior_resolutions = raw_resolutions
        .into_iter()
        .map(|record| {
            let (node, node_count) = redact_string(&record.node);
            let (reason, reason_count) = redact_tail(&record.reason, MAX_RATIONALE_BYTES);
            let (actor, actor_count) = redact_string(&record.actor);
            redaction_count = redaction_count
                .saturating_add(node_count)
                .saturating_add(reason_count)
                .saturating_add(actor_count);
            PriorResolutionEvidence {
                node,
                element: record.element,
                decision: record.decision.as_str().to_owned(),
                reason,
                actor,
                at: record.at,
            }
        })
        .collect();

    let program_path = {
        let raw = state.program_path.display().to_string();
        if raw.is_empty() {
            None
        } else {
            Some(raw)
        }
    };
    let uncertain = in_flight_line.is_some() && retry_safe == Some(false);

    Ok(RedactedEvidence {
        status: state.status.to_owned(),
        checkpoint: checkpoint.display().to_string(),
        program_path,
        completed_steps: state.completed_steps,
        in_flight_step_id,
        in_flight_line,
        retry_safe,
        uncertain,
        exit_code,
        failure_message,
        prior_resolutions,
        redaction_count,
    })
}

/// Choose a repair strategy from already-extracted [`RedactedEvidence`] and an
/// optional offline [`AdvisorySuggestion`]. Enforces the closed strategy set,
/// confidence threshold, and uncertain-effect safety invariant.
pub fn suggest_report_from_evidence(
    evidence: RedactedEvidence,
    advisory: Option<&AdvisorySuggestion>,
) -> SuggestReport {
    let (det_strategy, det_confidence, det_rationale) = select_deterministic_strategy(&evidence);
    let mut warnings = Vec::new();

    let Some(advisory) = advisory else {
        let next_command = next_command_for(det_strategy, &evidence);
        return SuggestReport {
            protocol: SUGGEST_PROTOCOL.to_owned(),
            strategy: det_strategy,
            confidence: det_confidence,
            source: SuggestSource::Deterministic,
            rationale: det_rationale,
            next_command,
            redacted_evidence: evidence,
            warnings,
        };
    };

    let (sanitized_rationale, _) = redact_tail(&advisory.rationale, MAX_RATIONALE_BYTES);
    let parsed = match RepairStrategy::parse_closed(&advisory.strategy) {
        Ok(strategy) => strategy,
        Err(_) => {
            let (safe_label, _) =
                redact_string(utf8_truncate(&advisory.strategy, MAX_REJECTED_LABEL_BYTES));
            let safe_label = crate::terminal_text::escape_controls(&safe_label);
            warnings.push(format!(
                "rejected out-of-set advisory strategy {safe_label:?}; fell back to manual_inspection"
            ));
            let next_command = next_command_for(RepairStrategy::ManualInspection, &evidence);
            return SuggestReport {
                protocol: SUGGEST_PROTOCOL.to_owned(),
                strategy: RepairStrategy::ManualInspection,
                confidence: 0,
                source: SuggestSource::DeterministicFallback,
                rationale: "advisory suggestion named a strategy outside the closed set; falling back to manual_inspection".to_owned(),
                next_command,
                redacted_evidence: evidence,
                warnings,
            };
        }
    };

    if advisory.confidence < SUGGEST_MIN_CONFIDENCE {
        warnings.push(format!(
            "rejected low-confidence advisory strategy {} ({} < {SUGGEST_MIN_CONFIDENCE}); fell back to manual_inspection",
            parsed.as_str(),
            advisory.confidence
        ));
        let next_command = next_command_for(RepairStrategy::ManualInspection, &evidence);
        return SuggestReport {
            protocol: SUGGEST_PROTOCOL.to_owned(),
            strategy: RepairStrategy::ManualInspection,
            confidence: advisory.confidence,
            source: SuggestSource::DeterministicFallback,
            rationale: format!(
                "advisory confidence ({}) is below the minimum threshold ({SUGGEST_MIN_CONFIDENCE}); falling back to manual_inspection",
                advisory.confidence
            ),
            next_command,
            redacted_evidence: evidence,
            warnings,
        };
    }

    if parsed == RepairStrategy::RetryUncertain
        && evidence.uncertain
        && (!advisory.explicit_safety_rationale || sanitized_rationale.trim().is_empty())
    {
        warnings.push(
            "blocked unsafe advisory retry_uncertain for uncertain non-retry-safe effect without explicit safety rationale; fell back to manual_inspection".to_owned(),
        );
        let next_command = next_command_for(RepairStrategy::ManualInspection, &evidence);
        return SuggestReport {
            protocol: SUGGEST_PROTOCOL.to_owned(),
            strategy: RepairStrategy::ManualInspection,
            confidence: advisory.confidence,
            source: SuggestSource::DeterministicFallback,
            rationale: "refused retry_uncertain because an uncertain non-retry-safe effect exists and no explicit safety rationale was provided; inspect before retrying".to_owned(),
            next_command,
            redacted_evidence: evidence,
            warnings,
        };
    }

    if parsed == RepairStrategy::ResolveCommitted
        && (!evidence.uncertain || evidence.in_flight_step_id.is_none())
    {
        warnings.push(
            "rejected advisory resolve_committed because no uncertain in-flight node with a step id is available; fell back to manual_inspection".to_owned(),
        );
        let next_command = next_command_for(RepairStrategy::ManualInspection, &evidence);
        return SuggestReport {
            protocol: SUGGEST_PROTOCOL.to_owned(),
            strategy: RepairStrategy::ManualInspection,
            confidence: advisory.confidence,
            source: SuggestSource::DeterministicFallback,
            rationale: "resolve_committed applies only to an uncertain in-flight node with a step id; falling back to manual_inspection".to_owned(),
            next_command,
            redacted_evidence: evidence,
            warnings,
        };
    }

    if parsed == RepairStrategy::ResolveRetry
        && evidence.in_flight_step_id.is_none()
        && !(evidence.in_flight_line.is_some()
            && evidence.retry_safe == Some(true)
            && evidence.exit_code == Some(TEMPORARY_FAILURE_EXIT))
    {
        warnings.push(
            "rejected advisory resolve_retry because no resolvable in-flight step or retry-safe transient failure exists; fell back to manual_inspection".to_owned(),
        );
        let next_command = next_command_for(RepairStrategy::ManualInspection, &evidence);
        return SuggestReport {
            protocol: SUGGEST_PROTOCOL.to_owned(),
            strategy: RepairStrategy::ManualInspection,
            confidence: advisory.confidence,
            source: SuggestSource::DeterministicFallback,
            rationale: "resolve_retry requires either an uncertain in-flight step id or a retry-safe temporary failure; falling back to manual_inspection".to_owned(),
            next_command,
            redacted_evidence: evidence,
            warnings,
        };
    }

    let rationale = if sanitized_rationale.trim().is_empty() {
        det_rationale
    } else {
        sanitized_rationale
    };
    let next_command = next_command_for(parsed, &evidence);
    SuggestReport {
        protocol: SUGGEST_PROTOCOL.to_owned(),
        strategy: parsed,
        confidence: advisory.confidence,
        source: SuggestSource::AdvisoryFixture,
        rationale,
        next_command,
        redacted_evidence: evidence,
        warnings,
    }
}

/// Produce a strictly read-only [`SuggestReport`] for a checkpoint directory,
/// optionally refined by an offline [`AdvisorySuggestion`] fixture.
pub fn suggest_report_for_checkpoint(
    checkpoint: &Path,
    advisory: Option<&AdvisorySuggestion>,
) -> Result<SuggestReport> {
    let evidence = extract_redacted_evidence(checkpoint)?;
    Ok(suggest_report_from_evidence(evidence, advisory))
}

/// Render a [`SuggestReport`] as pretty-printed JSON (`execute.repair.suggest/1`).
pub fn render_suggest_json(report: &SuggestReport) -> Result<String> {
    serde_json::to_string_pretty(report).context("serializing repair suggestion report")
}

/// Render a [`SuggestReport`] as concise human-readable text.
pub fn render_suggest_text(report: &SuggestReport) -> String {
    let mut out = String::new();
    let esc = crate::terminal_text::escape_controls;
    out.push_str(&format!("strategy: {}\n", report.strategy.as_str()));
    out.push_str(&format!("confidence: {}\n", report.confidence));
    out.push_str(&format!("source: {}\n", report.source.as_str()));
    out.push_str(&format!("rationale: {}\n", esc(&report.rationale)));
    if let Some(command) = &report.next_command {
        out.push_str(&format!("next_command: {}\n", esc(command)));
    }
    let ev = &report.redacted_evidence;
    out.push_str(&format!(
        "evidence: status={} completed_steps={} uncertain={}",
        esc(&ev.status),
        ev.completed_steps,
        ev.uncertain
    ));
    if let Some(line) = ev.in_flight_line {
        out.push_str(&format!(" line={line}"));
    }
    if let Some(step_id) = &ev.in_flight_step_id {
        out.push_str(&format!(" step_id={}", esc(step_id)));
    }
    if let Some(retry_safe) = ev.retry_safe {
        out.push_str(&format!(" retry_safe={retry_safe}"));
    }
    if let Some(code) = ev.exit_code {
        out.push_str(&format!(" exit_code={code}"));
    }
    if !ev.prior_resolutions.is_empty() {
        out.push_str(&format!(
            " prior_resolutions={}",
            ev.prior_resolutions.len()
        ));
    }
    if ev.redaction_count > 0 {
        out.push_str(&format!(" redactions={}", ev.redaction_count));
    }
    out.push('\n');
    if let Some(failure) = &ev.failure_message {
        out.push_str(&format!("failure: {}\n", esc(failure)));
    }
    for warning in &report.warnings {
        out.push_str(&format!("warning: {}\n", esc(warning)));
    }
    out.push_str("nothing was written\n");
    out
}

fn select_deterministic_strategy(evidence: &RedactedEvidence) -> (RepairStrategy, u8, String) {
    match evidence.status.as_str() {
        "running" => (
            RepairStrategy::ManualInspection,
            90,
            "checkpoint is currently running; inspect active processes before taking recovery action".to_owned(),
        ),
        "completed" => (
            RepairStrategy::ManualInspection,
            95,
            "checkpoint already completed; inspect its outputs or start a new run rather than repairing it".to_owned(),
        ),
        "idle" => (
            RepairStrategy::RestartFresh,
            85,
            "checkpoint is idle with no recorded failure or in-flight step; start a fresh run".to_owned(),
        ),
        _ => {
            if evidence.uncertain {
                let matching_resolution =
                    evidence.in_flight_step_id.as_deref().and_then(|step_id| {
                        evidence
                            .prior_resolutions
                            .iter()
                            .rev()
                            .find(|res| res.node == step_id && res.element.is_none())
                    });
                if let Some(resolution) = matching_resolution {
                    return (
                        RepairStrategy::ManualInspection,
                        85,
                        format!(
                            "a prior {} resolution already covers the uncertain in-flight step; inspect checkpoint status before resuming",
                            resolution.decision
                        ),
                    );
                }
                let location = evidence
                    .in_flight_line
                    .map(|line| format!(" at line {line}"))
                    .unwrap_or_default();
                return (
                    RepairStrategy::ManualInspection,
                    90,
                    format!(
                        "in-flight step{location} is not retry-safe and its outcome is uncertain; verify whether the side effect committed before choosing resolve_committed, resolve_retry, or retry_uncertain"
                    ),
                );
            }
            if let Some(line) = evidence.in_flight_line {
                if evidence.retry_safe == Some(true)
                    && evidence.exit_code == Some(TEMPORARY_FAILURE_EXIT)
                {
                    return (
                        RepairStrategy::ResolveRetry,
                        90,
                        format!(
                            "the step at line {line} exited with status {TEMPORARY_FAILURE_EXIT} and is retry-safe; add a bounded retry"
                        ),
                    );
                }
                if evidence.retry_safe == Some(true) && evidence.status == "interrupted" {
                    return (
                        RepairStrategy::ResolveRetry,
                        85,
                        format!(
                            "the step at line {line} was interrupted and is retry-safe; retry safely after inspecting status"
                        ),
                    );
                }
                if evidence.retry_safe == Some(true) {
                    return (
                        RepairStrategy::ManualInspection,
                        80,
                        format!(
                            "the step at line {line} is retry-safe but did not fail with a temporary exit status ({TEMPORARY_FAILURE_EXIT}); inspect the failure before retrying"
                        ),
                    );
                }
                return (
                    RepairStrategy::ManualInspection,
                    85,
                    format!(
                        "the step at line {line} has unknown retry safety; inspect before retrying"
                    ),
                );
            }
            if evidence.completed_steps == 0 {
                (
                    RepairStrategy::RestartFresh,
                    80,
                    "no steps completed and no step was in flight when the checkpoint stopped; start a fresh run".to_owned(),
                )
            } else {
                (
                    RepairStrategy::ManualInspection,
                    80,
                    format!(
                        "no step was in flight after {} completed step(s); inspect the redacted failure message before resuming or restarting",
                        evidence.completed_steps
                    ),
                )
            }
        }
    }
}

fn next_command_for(strategy: RepairStrategy, evidence: &RedactedEvidence) -> Option<String> {
    match strategy {
        RepairStrategy::RetryUncertain => evidence.program_path.as_deref().map(|program| {
            format!(
                "execute resume {} --checkpoint {} --retry-uncertain",
                shell_quote(program),
                shell_quote(&evidence.checkpoint)
            )
        }),
        RepairStrategy::ResolveCommitted => {
            if evidence.uncertain {
                evidence.in_flight_step_id.as_deref().map(|step_id| {
                    format!(
                        "execute checkpoint resolve {} --node {} --as committed --reason 'verified committed'",
                        shell_quote(&evidence.checkpoint),
                        shell_quote(step_id)
                    )
                })
            } else {
                None
            }
        }
        RepairStrategy::ResolveRetry => {
            if evidence.uncertain {
                evidence.in_flight_step_id.as_deref().map(|step_id| {
                    format!(
                        "execute checkpoint resolve {} --node {} --as retry --reason 'verified safe to retry'",
                        shell_quote(&evidence.checkpoint),
                        shell_quote(step_id)
                    )
                })
            } else if evidence.retry_safe == Some(true)
                && evidence.exit_code == Some(TEMPORARY_FAILURE_EXIT)
            {
                evidence.in_flight_line.map(|line| {
                    format!(
                        "execute repair {} --op 'add-retry {line} 1'",
                        shell_quote(&evidence.checkpoint)
                    )
                })
            } else if evidence.retry_safe == Some(true) && evidence.status == "interrupted" {
                evidence.program_path.as_deref().map(|program| {
                    format!(
                        "execute resume {} --checkpoint {}",
                        shell_quote(program),
                        shell_quote(&evidence.checkpoint)
                    )
                })
            } else {
                None
            }
        }
        RepairStrategy::RestartFresh => evidence
            .program_path
            .as_deref()
            .map(|program| format!("execute run {}", shell_quote(program))),
        RepairStrategy::ManualInspection => Some(format!(
            "execute checkpoint status {} --json",
            shell_quote(&evidence.checkpoint)
        )),
    }
}

fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

fn redact_string(text: &str) -> (String, usize) {
    match crate::redact::redact_text(text, &[]) {
        Ok(redacted) => (redacted.text, redacted.counts.total()),
        Err(_) => ("<redacted-unavailable>".to_owned(), 1),
    }
}

fn redact_tail(text: &str, max_bytes: usize) -> (String, usize) {
    let (redacted, count) = redact_string(text);
    (utf8_tail(&redacted, max_bytes).to_owned(), count)
}

fn utf8_truncate(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn utf8_tail(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut start = text.len() - max_bytes;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    if let Some(open) = text[..start].rfind('<') {
        if !text[open..start].contains('>') {
            if let Some(rel_close) = text[start..].find('>') {
                if rel_close < 32 {
                    let after = start + rel_close + 1;
                    if after <= text.len() {
                        start = after;
                    }
                }
            }
        }
    }
    &text[start..]
}

fn read_bounded_regular_json(
    path: &Path,
    label: &str,
    max_bytes: u64,
) -> Result<serde_json::Value> {
    let metadata =
        fs::symlink_metadata(path).with_context(|| format!("no {label} at {}", path.display()))?;
    if is_link_or_reparse(&metadata) {
        bail!(
            "refusing to read a {label} through a symbolic link or reparse point: {}",
            path.display()
        );
    }
    if !metadata.is_file() {
        bail!("{label} is not a regular file: {}", path.display());
    }
    if metadata.len() > max_bytes {
        bail!("{label} is too large");
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options
        .open(path)
        .with_context(|| format!("reading {label} {}", path.display()))?;
    let metadata = file
        .metadata()
        .with_context(|| format!("reading {label} {}", path.display()))?;
    if is_link_or_reparse(&metadata) {
        bail!(
            "refusing to read a {label} through a symbolic link or reparse point: {}",
            path.display()
        );
    }
    if !metadata.is_file() {
        bail!("{label} is not a regular file: {}", path.display());
    }
    if metadata.len() > max_bytes {
        bail!("{label} is too large");
    }
    let mut bytes = Vec::new();
    file.take(max_bytes + 1).read_to_end(&mut bytes)?;
    if (bytes.len() as u64) > max_bytes {
        bail!("{label} is too large");
    }
    serde_json::from_slice(&bytes).with_context(|| format!("{label} is malformed or corrupt"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry() -> Registry {
        Registry::from_sources(&[serde_json::json!({
            "name": "fixture.count",
            "binary": "fixture-count",
            "accepts_stdin": false,
            "cacheable": false,
            "parameters": {
                "count": { "type": "integer", "required": true },
                "message": { "type": "string" }
            },
            "arguments": [{ "parameter": "count" }]
        })
        .to_string()])
        .unwrap()
    }

    #[test]
    fn operations_parse_from_the_closed_set() {
        assert_eq!(
            Operation::parse("set-parameter 3 count 4").unwrap(),
            Operation::SetParameter {
                target: Target::Line(3),
                name: "count".into(),
                value: "4".into()
            }
        );
        assert_eq!(
            Operation::parse("replace-command 2 run \"true\"").unwrap(),
            Operation::ReplaceCommand {
                target: Target::Line(2),
                statement: "run \"true\"".into()
            }
        );
        assert_eq!(
            Operation::parse("remove 5").unwrap(),
            Operation::Remove {
                target: Target::Line(5)
            }
        );
        assert_eq!(
            Operation::parse("remove fetch").unwrap(),
            Operation::Remove {
                target: Target::Step("fetch".into())
            }
        );
        assert_eq!(
            Operation::parse("remove Invoke:3a1c9f0e2b4d#1").unwrap(),
            Operation::Remove {
                target: Target::Step("Invoke:3a1c9f0e2b4d#1".into())
            }
        );
        assert!(Operation::parse("delete 5").is_err());
        assert!(Operation::parse("remove 0").is_err());
        assert!(Operation::parse("add-retry 2 0").is_err());
        assert!(Operation::parse("").is_err());
    }

    #[test]
    fn a_step_label_addresses_its_step_wherever_it_moves() {
        let source = "run \"true\"\nfetch: run \"false\"\nrun \"true\"\n";
        let plan = apply(
            source,
            &Operation::parse("remove fetch").unwrap(),
            1,
            &Registry::default(),
        )
        .unwrap();
        assert_eq!(plan.line, 2);
        assert_eq!(plan.after, "run \"true\"\nrun \"true\"\n");

        // An earlier insert moves the labelled step to line 3; the label still names it.
        let inserted = apply(
            source,
            &Operation::parse("insert-before 1 run \"true\"").unwrap(),
            1,
            &Registry::default(),
        )
        .unwrap()
        .after;
        let plan = apply(
            &inserted,
            &Operation::parse("remove fetch").unwrap(),
            1,
            &Registry::default(),
        )
        .unwrap();
        assert_eq!(plan.line, 3);
        assert_eq!(plan.after, "run \"true\"\nrun \"true\"\nrun \"true\"\n");
    }

    #[test]
    fn a_derived_step_id_addresses_its_statement() {
        let source = "run \"true\"\nrun \"false\"\n";
        let program = parser::parse(source).unwrap();
        let ids = crate::ast::step_ids(&program.steps);
        let plan = apply(
            source,
            &Operation::parse(&format!("remove {}", ids[1])).unwrap(),
            1,
            &Registry::default(),
        )
        .unwrap();
        assert_eq!(plan.line, 2);
        assert_eq!(plan.after, "run \"true\"\n");
    }

    #[test]
    fn a_step_target_in_completed_steps_or_unknown_is_refused() {
        let source = "fetch: run \"true\"\nrun \"false\"\n";
        let error = apply(
            source,
            &Operation::parse("remove fetch").unwrap(),
            2,
            &Registry::default(),
        )
        .expect_err("a labelled step in the completed prefix must be refused");
        assert!(
            format!("{error:#}").contains("completed steps"),
            "{error:#}"
        );

        let error = apply(
            source,
            &Operation::parse("remove nowhere").unwrap(),
            1,
            &Registry::default(),
        )
        .expect_err("an unknown label must be refused");
        assert!(
            format!("{error:#}").contains("no step has the id or label"),
            "{error:#}"
        );
        assert!(Operation::parse("remove 0").is_err());
    }

    #[test]
    fn a_batch_checks_only_its_final_text() {
        let source = "run \"true\"\nrun \"false\"\n";
        let operations = [
            Operation::parse("replace-command 1 run fixture.count").unwrap(),
            Operation::parse("replace-command 1 run \"true\"").unwrap(),
        ];
        // The first operation alone leaves a statement missing its required count.
        assert!(apply(source, &operations[0], 1, &registry()).is_err());
        let plan = apply_all_at(source, None, &operations, 1, &registry()).unwrap();
        assert_eq!(plan.after, "run \"true\"\nrun \"false\"\n");
        assert_eq!(plan.line, 1);
        assert_eq!(plan.kind(), "batch");

        // A failing second operation refuses the whole batch and writes nothing.
        let error = apply_all_at(
            source,
            None,
            &[
                Operation::parse("remove 1").unwrap(),
                Operation::parse("remove 9").unwrap(),
            ],
            1,
            &Registry::default(),
        )
        .expect_err("a failing operation must refuse the batch");
        assert!(format!("{error:#}").contains("past the end"), "{error:#}");
    }

    #[test]
    fn set_parameter_replaces_only_the_value_token() {
        let source = "run fixture.count with count 1 and message \"a b\"\n";
        let plan = apply(
            source,
            &Operation::parse("set-parameter 1 message \"new\"").unwrap(),
            1,
            &registry(),
        )
        .unwrap();
        assert_eq!(
            plan.after,
            "run fixture.count with count 1 and message \"new\"\n"
        );
        assert!(plan.diff.contains("+    1 |"));
    }

    #[test]
    fn set_parameter_handles_bracketed_and_quoted_values_and_comments() {
        let source = "run fixture.count with count 1 # note count 9\n";
        let plan = apply(
            source,
            &Operation::parse("set-parameter 1 count 2").unwrap(),
            1,
            &registry(),
        )
        .unwrap();
        assert_eq!(
            plan.after,
            "run fixture.count with count 2 # note count 9\n"
        );
    }

    #[test]
    fn set_parameter_targets_the_parameter_not_an_earlier_value() {
        let registry =
            Registry::from_sources(&[
                include_str!("../manifests/core.text_replace.json").to_owned()
            ])
            .unwrap();
        let source = "accept old as text with default \"a\"\naccept text as text with default \"b\"\nrun \"printf\" with arguments [\"start\\n\"]\nrun \"false\"\nrun text.replace with text old and old text and new \"z\" as r\n";
        let plan = apply(
            source,
            &Operation::parse("set-parameter 5 old \"q\"").unwrap(),
            5,
            &registry,
        )
        .unwrap();
        assert!(plan
            .after
            .contains("with text old and old \"q\" and new \"z\" as r"));
        assert!(plan
            .after
            .starts_with(&source[..source.find("run text.replace").unwrap()]));
    }

    #[test]
    fn duplicate_parameter_is_rejected_as_ambiguous() {
        let source = "run fixture.count with count 1 and count 2\n";
        let error = apply(
            source,
            &Operation::parse("set-parameter 1 count 3").unwrap(),
            1,
            &registry(),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("repair.ambiguous"));
    }

    #[test]
    fn set_parameter_handles_names_in_strings_and_multiline_values() {
        let source = "run \"printf\" with arguments [\n  \"arguments\", # retained until replaced\n  \"old\"\n] # trailing comment\n";
        let plan = apply(
            source,
            &Operation::parse("set-parameter 1 arguments [\"new\"]").unwrap(),
            1,
            &Registry::default(),
        )
        .unwrap();
        assert_eq!(
            plan.after,
            "run \"printf\" with arguments [\"new\"] # trailing comment\n"
        );
        let labelled = "tag: run fixture.count with count 1 and message \"count is text\" # note\n";
        let plan = apply(
            labelled,
            &Operation::parse("set-parameter 1 count 2").unwrap(),
            1,
            &registry(),
        )
        .unwrap();
        assert_eq!(
            plan.after,
            "tag: run fixture.count with count 2 and message \"count is text\" # note\n"
        );
    }

    #[test]
    fn edits_around_raw_blocks_preserve_or_replace_the_whole_value() {
        let source = "run fixture.count with count 1 and message \"\"\"\nraw # text\n\"\"\"\n";
        let count = apply(
            source,
            &Operation::parse("set-parameter 1 count 2").unwrap(),
            1,
            &registry(),
        )
        .unwrap();
        assert_eq!(
            count.after,
            "run fixture.count with count 2 and message \"\"\"\nraw # text\n\"\"\"\n"
        );
        let message = apply(
            source,
            &Operation::parse("set-parameter 1 message \"new\"").unwrap(),
            1,
            &registry(),
        )
        .unwrap();
        assert_eq!(
            message.after,
            "run fixture.count with count 1 and message \"new\"\n"
        );
        let retry = apply(
            source,
            &Operation::parse("add-retry 1 2").unwrap(),
            1,
            &registry(),
        )
        .unwrap();
        assert_eq!(
            retry.after,
            "run fixture.count with count 1 and message \"raw # text\" and retry up to 2 times\n"
        );
    }

    #[test]
    fn retry_rewrites_multiline_raw_block_without_changing_its_value() {
        let value = "first \"quoted\"\n雪 and \\slashes";
        let source =
            format!("run fixture.count with count 1 and message \"\"\"\n{value}\n\"\"\"\n");
        let plan = apply(
            &source,
            &Operation::parse("add-retry 1 2").unwrap(),
            1,
            &registry(),
        )
        .unwrap();
        let quoted = serde_json::to_string(value).unwrap();
        assert_eq!(
            plan.after,
            format!(
                "run fixture.count with count 1 and message {quoted} and retry up to 2 times\n"
            )
        );
    }

    #[test]
    fn add_retry_uses_invocation_suffix_location() {
        for (source, expected) in [
            ("run \"printf\" with arguments [\"x\"] as result # comment\n", "run \"printf\" with arguments [\"x\"] as result and retry up to 2 times # comment\n"),
            ("run \"printf\" with arguments [\"x\"] and discard stderr\n", "run \"printf\" with arguments [\"x\"] and discard stderr and retry up to 2 times\n"),
            ("run \"printf\" with arguments [\"x\"] and environment {\"A\": \"b\"}\n", "run \"printf\" with arguments [\"x\"] and retry up to 2 times and environment {\"A\": \"b\"}\n"),
            ("run \"printf\" with arguments [\"x\"] and stderr to \"err\"\n", "run \"printf\" with arguments [\"x\"] and retry up to 2 times and stderr to \"err\"\n"),
        ] {
            let plan = apply(source, &Operation::parse("add-retry 1 2").unwrap(), 1, &Registry::default()).unwrap();
            assert_eq!(plan.after, expected);
        }
        for invalid in [
            "run \"printf\" and cache\n",
            "run \"printf\" and keep status as s\n",
            "run \"printf\" and retry up to 1 times\n",
        ] {
            assert!(
                apply(
                    invalid,
                    &Operation::parse("add-retry 1 2").unwrap(),
                    1,
                    &Registry::default()
                )
                .is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn parser_spans_cover_program_interactive_and_handoff_calls() {
        for source in [
            "run program file \"lib.program\" with value \"old\"",
            "run \"printf\" with arguments [\"old\"] interactively",
            "hand over to \"printf\" with arguments [\"old\"]",
            "launch detached \"printf\" with arguments [\"old\"] and output to \"out\"",
        ] {
            let layout = parser::repair_invocation_layout(source)
                .unwrap_or_else(|error| panic!("{source}: {error:#}"));
            let name = if source.starts_with("run program") {
                "value"
            } else {
                "arguments"
            };
            let value = &source[layout.parameters[name].clone()];
            assert!(value.contains("old"), "{source}: {value}");
        }
    }

    #[test]
    fn repairs_preserve_initial_bom() {
        let source = "\u{feff}run fixture.count with count 1\n";
        let plan = apply(
            source,
            &Operation::parse("set-parameter 1 count 2").unwrap(),
            1,
            &registry(),
        )
        .unwrap();
        assert_eq!(plan.after, "\u{feff}run fixture.count with count 2\n");
    }

    #[test]
    fn add_retry_preserves_each_compatible_external_suffix() {
        for suffix in [
            "and stdin from \"in\"",
            "and stderr to \"err\"",
            "and stderr appended to \"err\"",
            "and stderr merged",
            "and stdout to stderr",
            "and environment {\"A\": \"v\"}",
            "and without environment [\"A\"]",
            "and environment {\"A\": \"v\"} and without environment [\"B\"] and stderr to \"err\"",
        ] {
            let source = format!("run \"printf\" with arguments [\"x\"] {suffix}\n");
            let plan = apply(
                &source,
                &Operation::parse("add-retry 1 2").unwrap(),
                1,
                &Registry::default(),
            )
            .unwrap_or_else(|error| panic!("{source}: {error:#}"));
            assert_eq!(
                plan.after,
                format!("run \"printf\" with arguments [\"x\"] and retry up to 2 times {suffix}\n")
            );
        }
        for suffix in [
            "and cache",
            "and keep status as status",
            "and keep result as result",
            "interactively",
        ] {
            let source = format!("run \"printf\" with arguments [\"x\"] {suffix}\n");
            assert!(
                apply(
                    &source,
                    &Operation::parse("add-retry 1 2").unwrap(),
                    1,
                    &Registry::default()
                )
                .is_err(),
                "{source}"
            );
        }
    }

    #[test]
    fn retry_insertion_checks_compatible_suffix_combinations() {
        let mut checked = 0;
        for binding in ["", " as value"] {
            for discard in ["", " and discard stderr"] {
                for environment in [
                    "",
                    " and environment {\"A\": \"v\"}",
                    " and without environment [\"B\"]",
                    " and environment {\"A\": \"v\"} and without environment [\"B\"]",
                    " and without environment [\"B\"] and environment {\"A\": \"v\"}",
                ] {
                    for input in ["", " and stdin from \"in\""] {
                        for output in [
                            "",
                            " and stderr to \"err\"",
                            " and stderr appended to \"err\"",
                            " and stderr merged",
                            " and stdout to stderr",
                        ] {
                            for order in [
                                [0, 1, 2],
                                [0, 2, 1],
                                [1, 0, 2],
                                [1, 2, 0],
                                [2, 0, 1],
                                [2, 1, 0],
                            ] {
                                for external_position in 0..3 {
                                    let parts = [environment, input, output];
                                    let external =
                                        order.iter().map(|index| parts[*index]).collect::<String>();
                                    let mut source =
                                        String::from("run \"printf\" with arguments [\"x\"]");
                                    for (index, part) in [binding, discard].iter().enumerate() {
                                        if index == external_position {
                                            source.push_str(&external);
                                        }
                                        source.push_str(part);
                                    }
                                    if external_position == 2 {
                                        source.push_str(&external);
                                    }
                                    if parser::validate_statement(
                                        &parser::tokenize(&source).unwrap(),
                                    )
                                    .is_err()
                                    {
                                        continue;
                                    }
                                    let layout = parser::repair_invocation_layout(&source).unwrap();
                                    let mut edited = source.clone();
                                    edited.insert_str(
                                        layout.retry_insert,
                                        " and retry up to 2 times",
                                    );
                                    parser::validate_statement(&parser::tokenize(&edited).unwrap())
                                        .unwrap_or_else(|error| {
                                            panic!("{source} -> {edited}: {error:#}")
                                        });
                                    let original = parser::parse(&source).unwrap();
                                    let mut repaired = parser::parse(&edited).unwrap();
                                    let mut found = false;
                                    for step in &mut repaired.steps {
                                        if let crate::ast::StepKind::Invoke { call, .. } =
                                            &mut step.kind
                                        {
                                            assert_eq!(call.retry.take().unwrap().retries, 2);
                                            found = true;
                                        }
                                    }
                                    assert!(found, "{edited}");
                                    assert_eq!(
                                        original.steps, repaired.steps,
                                        "{source} -> {edited}"
                                    );
                                    checked += 1;
                                }
                            }
                        }
                    }
                }
            }
        }
        eprintln!("retry suffix combinations checked: {checked}");
        assert!(checked >= 200, "only {checked} combinations were exercised");
    }

    #[test]
    fn retry_rejects_existing_retry_options() {
        for suffix in [
            "and retry up to 1 times",
            "and retry up to 2 times even if uncertain",
            "and retry up to 2 times with backoff 1 second",
            "and retry up to 2 times even if uncertain with backoff 1 second doubling",
        ] {
            let source = format!("run \"printf\" with arguments [] {suffix}\n");
            let error = apply(
                &source,
                &Operation::parse("add-retry 1 2").unwrap(),
                1,
                &Registry::default(),
            )
            .unwrap_err();
            assert!(
                format!("{error:#}").contains("already has a retry policy"),
                "{source}: {error:#}"
            );
        }
    }

    #[test]
    fn retry_insertion_handles_interleaved_suffixes_and_named_applets() {
        let source = "run \"printf\" with arguments [\"x\"] and environment {\"A\": \"v\"} as value and stdin from \"in\" and without environment [\"B\"] and stderr to \"err\"\n";
        let plan = apply(
            source,
            &Operation::parse("add-retry 1 2").unwrap(),
            1,
            &Registry::default(),
        )
        .unwrap();
        assert_eq!(
            plan.after,
            source.replace(
                "as value and stdin",
                "as value and retry up to 2 times and stdin"
            )
        );
        let named = "run fixture.count with count 1 as value and environment {\"A\": \"v\"}\n";
        let plan = apply(
            named,
            &Operation::parse("add-retry 1 2").unwrap(),
            1,
            &registry(),
        )
        .unwrap();
        assert_eq!(
            plan.after,
            named.replace(
                "as value and environment",
                "as value and retry up to 2 times and environment"
            )
        );
    }

    #[test]
    fn retry_words_in_literals_or_comments_are_not_a_retry_policy() {
        let source = "run \"printf\" with arguments [\"and retry up to 3 times\"] # and retry up to 4 times\n";
        let plan = apply(
            source,
            &Operation::parse("add-retry 1 2").unwrap(),
            1,
            &Registry::default(),
        )
        .unwrap();
        assert_eq!(plan.after, "run \"printf\" with arguments [\"and retry up to 3 times\"] and retry up to 2 times # and retry up to 4 times\n");
    }

    #[test]
    fn retry_insertion_preserves_multiline_comments_and_suffixes() {
        let source = "label: run \"printf\" with arguments [\r\n  \"x\", # comment inside list\r\n  \"y\"\r\n] and environment {\"A\": \"v\"} # final comment\r\n";
        let plan = apply(
            source,
            &Operation::parse("add-retry 1 2").unwrap(),
            1,
            &Registry::default(),
        )
        .unwrap();
        assert_eq!(
            plan.after,
            source.replace(
                "] and environment",
                "] and retry up to 2 times and environment"
            )
        );
    }

    #[test]
    fn retry_rejects_incompatible_suffixes_and_timeout_is_a_statement_suffix() {
        let mut exercised = [0; 4];
        for binding in ["", " as value"] {
            for discard in ["", " and discard stderr"] {
                for (suffix_index, suffix) in [
                    "and cache",
                    "and keep status as code",
                    "and keep result as result",
                    "and keep status as code and keep result as result",
                ]
                .iter()
                .enumerate()
                {
                    let source =
                        format!("run \"printf\" with arguments []{binding}{discard} {suffix}");
                    if parser::validate_statement(&parser::tokenize(&source).unwrap()).is_err() {
                        continue;
                    }
                    exercised[suffix_index] += 1;
                    let layout = parser::repair_invocation_layout(&source).unwrap();
                    let mut edited = source.clone();
                    edited.insert_str(layout.retry_insert, " and retry up to 2 times");
                    assert!(
                        parser::validate_statement(&parser::tokenize(&edited).unwrap()).is_err(),
                        "incompatible suffix accepted: {edited}"
                    );
                }
            }
        }
        assert!(exercised.iter().all(|count| *count > 0), "{exercised:?}");
        for source in [
            "then \"printf\" with arguments []",
            "pipe to \"printf\" with arguments []",
            "run \"printf\" with arguments [] interactively",
            "hand over to \"printf\" with arguments []",
            "launch detached \"printf\" with arguments [] and output to \"out\"",
            "run program file \"lib.program\" with name \"x\"",
        ] {
            parser::validate_statement(&parser::tokenize(source).unwrap()).unwrap();
            let layout = parser::repair_invocation_layout(source).unwrap();
            let mut edited = source.to_owned();
            edited.insert_str(layout.retry_insert, " and retry up to 2 times");
            assert!(
                parser::validate_statement(&parser::tokenize(&edited).unwrap()).is_err(),
                "{edited}"
            );
        }
        // `and timeout N UNIT` is a statement suffix since the per-command timeout (#310).
        parser::validate_statement(
            &parser::tokenize("run \"printf\" and timeout 1 second").unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn insert_and_remove_keep_indentation_and_respect_the_boundary() {
        let source = "run fixture.count with count 1\nrun fixture.count with count 2\n";
        let inserted = apply(
            source,
            &Operation::parse("insert-before 2 run fixture.count with count 3").unwrap(),
            2,
            &registry(),
        )
        .unwrap();
        assert_eq!(
            inserted.after,
            "run fixture.count with count 1\nrun fixture.count with count 3\nrun fixture.count with count 2\n"
        );
        let removed = apply(
            source,
            &Operation::parse("remove 2").unwrap(),
            2,
            &registry(),
        )
        .unwrap();
        assert_eq!(removed.after, "run fixture.count with count 1\n");
        let refused = apply(
            source,
            &Operation::parse("remove 1").unwrap(),
            2,
            &registry(),
        );
        assert!(refused.unwrap_err().to_string().contains("completed steps"));
    }

    #[test]
    fn repairs_that_do_not_check_are_refused_and_add_retry_is_applied() {
        let source = "run fixture.count with count 1\n";
        let invalid = apply(
            source,
            &Operation::parse("replace-command 1 run fixture.count with bogus 1").unwrap(),
            1,
            &registry(),
        );
        assert!(invalid.unwrap_err().to_string().contains("does not check"));
        let retry = apply(
            source,
            &Operation::parse("add-retry 1 2").unwrap(),
            1,
            &registry(),
        )
        .unwrap();
        assert_eq!(
            retry.after,
            "run fixture.count with count 1 and retry up to 2 times\n"
        );
    }

    #[test]
    fn repair_preserves_crlf_and_missing_final_newline() {
        let source = "run fixture.count with count 1\r\nrun fixture.count with count 2\r\n";
        let plan = apply(
            source,
            &Operation::parse("replace-command 2 run fixture.count with count 3").unwrap(),
            2,
            &registry(),
        )
        .unwrap();
        assert_eq!(
            plan.after,
            "run fixture.count with count 1\r\nrun fixture.count with count 3\r\n"
        );
        let unterminated = "run fixture.count with count 1\r\nrun fixture.count with count 2";
        let plan = apply(
            unterminated,
            &Operation::parse("replace-command 2 run fixture.count with count 3").unwrap(),
            2,
            &registry(),
        )
        .unwrap();
        assert_eq!(
            plan.after,
            "run fixture.count with count 1\r\nrun fixture.count with count 3"
        );
    }

    #[test]
    fn insert_before_unterminated_final_line_keeps_statements_separate() {
        // LF and CRLF: the inserted line borrows the file's line-ending style,
        // and the original final line keeps its lack of a trailing newline.
        for (source, expected) in [
            (
                "run fixture.count with count 1\nrun fixture.count with count 2",
                "run fixture.count with count 1\nrun fixture.count with count 3\nrun fixture.count with count 2",
            ),
            (
                "run fixture.count with count 1\r\nrun fixture.count with count 2",
                "run fixture.count with count 1\r\nrun fixture.count with count 3\r\nrun fixture.count with count 2",
            ),
        ] {
            let plan = apply(
                source,
                &Operation::parse("insert-before 2 run fixture.count with count 3").unwrap(),
                2,
                &registry(),
            )
            .unwrap();
            assert_eq!(plan.after, expected);
            assert!(!plan.after.ends_with('\n'), "{source:?}");
            assert_eq!(parser::parse(&plan.after).unwrap().steps.len(), 3);
        }
        // A single unterminated line has no ending to borrow; fall back to LF.
        let plan = apply(
            "run \"false\"",
            &Operation::parse("insert-before 1 run \"true\"").unwrap(),
            1,
            &Registry::default(),
        )
        .unwrap();
        assert_eq!(plan.after, "run \"true\"\nrun \"false\"");
        assert_eq!(parser::parse(&plan.after).unwrap().steps.len(), 2);
    }

    #[test]
    fn repair_accepts_logical_continuations_and_path_aware_file_calls() {
        let directory = tempfile::tempdir().unwrap();
        let library = directory.path().join("lib.program");
        std::fs::write(&library, "run \"printf\" with arguments [\"lib\"]\n").unwrap();
        let path = directory.path().join("main.program");
        let source = "run program file \"lib.program\"\nrun \"false\"\n";
        std::fs::write(&path, source).unwrap();
        let boundary = boundary_line_at(source, Some(&path), 1).unwrap();
        assert_eq!(boundary, 1);
        let plan = apply_at(
            source,
            Some(&path),
            &Operation::parse("replace-command 2 run \"true\"").unwrap(),
            boundary,
            &Registry::default(),
        )
        .unwrap();
        assert_eq!(
            plan.after,
            "run program file \"lib.program\"\nrun \"true\"\n"
        );

        let multiline = "run \"printf\" with arguments [\n  \"a\",\n  \"b\"\n]\nrun \"false\"\n";
        let boundary = boundary_line(multiline, 1).unwrap();
        assert_eq!(boundary, 5);
        let plan = apply(
            multiline,
            &Operation::parse("replace-command 5 run \"true\"").unwrap(),
            boundary,
            &Registry::default(),
        )
        .unwrap();
        assert!(plan.after.ends_with("run \"true\"\n"));
    }

    #[test]
    fn the_diff_marks_removed_and_added_lines() {
        let diff = line_diff("a\nb\nc\n", "a\nx\nc\n");
        assert!(diff.contains("-    2 | b"), "{diff}");
        assert!(diff.contains("+    2 | x"), "{diff}");
        assert!(!diff.contains("| a"), "{diff}");
    }

    #[test]
    fn the_diff_output_for_small_programs_is_unchanged() {
        assert_eq!(
            line_diff("a\nb\nc\n", "a\nx\nc\n"),
            "+    2 | x\n-    2 | b\n"
        );
        assert_eq!(line_diff("a\nc\n", "a\nb\nc\n"), "+    2 | b\n");
        assert_eq!(line_diff("a\nb\nc\n", "a\nc\n"), "-    2 | b\n");
        assert_eq!(line_diff("a\nb\n", "a\nb\n"), "");
        assert_eq!(line_diff("", ""), "");
        assert_eq!(line_diff("", "héllo\n"), "+    1 | héllo\n");
        assert_eq!(line_diff("héllo\n", ""), "-    1 | héllo\n");
    }

    #[test]
    fn the_diff_for_a_large_program_with_a_one_line_edit_stays_bounded() {
        // Regression for #755: the suffix table for this pair would hold
        // about 100M cells. Trimming the common lines leaves a one-line
        // middle, so the diff is exactly the edited line.
        let lines: Vec<String> = (0..10_000)
            .map(|index| format!("step {index:05}"))
            .collect();
        let before = format!("{}\n", lines.join("\n"));
        let mut edited = lines.clone();
        edited[5_000] = "step replaced".to_owned();
        let after = format!("{}\n", edited.join("\n"));

        let diff = line_diff(&before, &after);

        assert_eq!(diff, "+ 5001 | step replaced\n- 5001 | step 05000\n");
    }

    #[test]
    fn the_diff_for_a_large_program_with_scattered_edits_stays_minimal() {
        // The middle after trimming exceeds the bounded table, so this
        // exercises the linear-memory search. Unchanged lines, including
        // the Unicode one, must not appear in the diff.
        let lines: Vec<String> = (0..1_500).map(|index| format!("step {index:04}")).collect();
        let before = format!("{}\n", lines.join("\n"));
        let mut edited = lines.clone();
        edited[750] = "step héllo".to_owned();
        for index in (100..1_500).step_by(100) {
            edited[index] = format!("step edited {index:04}");
        }
        let after = format!("{}\n", edited.join("\n"));

        let diff = line_diff(&before, &after);

        assert!(diff.contains("-  101 | step 0100\n"), "{diff}");
        assert!(diff.contains("+  101 | step edited 0100\n"), "{diff}");
        assert!(diff.contains("-  751 | step 0750\n"), "{diff}");
        assert!(diff.contains("+  751 | step héllo\n"), "{diff}");
        assert!(!diff.contains("| step 0000\n"), "{diff}");
        assert!(!diff.contains("| step 0751\n"), "{diff}");
        assert!(!diff.contains("| step 1499\n"), "{diff}");
        assert_eq!(diff.lines().count(), 30, "{diff}");
    }

    #[test]
    fn the_large_diff_with_repeated_lines_matches_the_table_diff_size() {
        // Repeated lines make the common subsequence ambiguous. The
        // linear-memory search must still emit a minimal diff that
        // transforms the old program into the new one.
        let mut state = 0x2545F4914F6CDD1Du64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let alphabet = [
            "alpha", "beta", "gamma", "delta", "", "end", "run x", "alpha",
        ];
        let old_lines: Vec<&str> = (0..1200)
            .map(|_| alphabet[(next() % alphabet.len() as u64) as usize])
            .collect();
        let mut new_lines: Vec<&str> = old_lines.clone();
        for _ in 0..60 {
            let at = (next() % new_lines.len() as u64) as usize;
            match next() % 3 {
                0 => new_lines[at] = alphabet[(next() % alphabet.len() as u64) as usize],
                1 => {
                    new_lines.remove(at);
                }
                _ => new_lines.insert(at, alphabet[(next() % alphabet.len() as u64) as usize]),
            }
        }
        let before = format!("{}\n", old_lines.join("\n"));
        let after = format!("{}\n", new_lines.join("\n"));

        let diff = line_diff(&before, &after);
        let mut table_diff = String::new();
        diff_table(&old_lines, &new_lines, 0, 0, &mut table_diff);
        assert_eq!(diff.lines().count(), table_diff.lines().count(), "{diff}");

        let mut removed: Vec<usize> = Vec::new();
        let mut added: Vec<usize> = Vec::new();
        for entry in diff.lines() {
            let number: usize = entry[1..6].trim().parse().unwrap();
            let content = &entry[9..];
            if entry.starts_with('-') {
                assert_eq!(old_lines[number - 1], content, "{diff}");
                removed.push(number - 1);
            } else {
                assert_eq!(new_lines[number - 1], content, "{diff}");
                added.push(number - 1);
            }
        }
        let kept_old: Vec<&str> = old_lines
            .iter()
            .enumerate()
            .filter(|(index, _)| !removed.contains(index))
            .map(|(_, line)| *line)
            .collect();
        let kept_new: Vec<&str> = new_lines
            .iter()
            .enumerate()
            .filter(|(index, _)| !added.contains(index))
            .map(|(_, line)| *line)
            .collect();
        assert_eq!(kept_old, kept_new, "{diff}");
    }

    fn commit_fixture() -> (tempfile::TempDir, PathBuf, PathBuf, Plan) {
        let directory = tempfile::tempdir().unwrap();
        let checkpoint = directory.path().join("checkpoint");
        std::fs::create_dir(&checkpoint).unwrap();
        let program = directory.path().join("main.program");
        let source = "run fixture.count with count 1\n";
        std::fs::write(&program, source).unwrap();
        let plan = apply(
            source,
            &Operation::parse("set-parameter 1 count 2").unwrap(),
            1,
            &registry(),
        )
        .unwrap();
        (directory, checkpoint, program, plan)
    }

    fn repair_temps(dir: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.ends_with(".repair-tmp"))
            })
            .collect()
    }

    #[test]
    fn unique_temporary_paths_differ_and_are_not_predictable() {
        let (_directory, _checkpoint, program, _plan) = commit_fixture();
        let first = unique_temporary_path(&program).unwrap();
        let second = unique_temporary_path(&program).unwrap();
        assert_ne!(first, second);
        assert_ne!(first, program.with_extension("repair-tmp"));
        assert_ne!(second, program.with_extension("repair-tmp"));
        assert_eq!(first.parent(), program.parent());
        assert_eq!(second.parent(), program.parent());
        let pid = std::process::id().to_string();
        for path in [&first, &second] {
            let name = path.file_name().unwrap().to_str().unwrap();
            assert!(name.contains(&pid), "{name}");
            assert!(name.ends_with(".repair-tmp"), "{name}");
        }
    }

    #[test]
    fn commit_replaces_the_program_and_removes_the_temporary() {
        let (_directory, checkpoint, program, plan) = commit_fixture();
        commit(&checkpoint, &program, &plan, "set-parameter 1 count 2").unwrap();
        assert_eq!(std::fs::read_to_string(&program).unwrap(), plan.after);
        assert!(repair_temps(program.parent().unwrap()).is_empty());
        assert!(checkpoint.join(REPAIRS_FILE).is_file());
    }

    #[test]
    fn commit_records_the_repair_before_replacing_the_program() {
        let (directory, checkpoint, program, plan) = commit_fixture();
        let before = std::fs::read_to_string(&program).unwrap();
        // Force the replace step to fail by making the target non-regular or a
        // symlink, so the unique temporary cannot replace it.
        #[cfg(unix)]
        let real_program = {
            let target = directory.path().join("real.program");
            std::fs::rename(&program, &target).unwrap();
            std::os::unix::fs::symlink(&target, &program).unwrap();
            target
        };
        #[cfg(not(unix))]
        {
            std::fs::remove_file(&program).unwrap();
            std::fs::create_dir(&program).unwrap();
            let _ = &directory;
        }

        assert!(commit(&checkpoint, &program, &plan, "set-parameter 1 count 2").is_err());

        // The program is untouched, no temporary file was left behind, and its
        // audit record is already durable: written and synced before replace.
        #[cfg(unix)]
        assert_eq!(std::fs::read_to_string(&real_program).unwrap(), before);
        #[cfg(not(unix))]
        {
            assert!(program.is_dir());
            let _ = &before;
        }
        assert!(repair_temps(program.parent().unwrap()).is_empty());
        let log = std::fs::read_to_string(checkpoint.join(REPAIRS_FILE)).unwrap();
        assert_eq!(log.lines().count(), 1, "{log}");
        assert!(log.contains("\"sequence\":1"), "{log}");
        assert!(log.contains(&sha256_hex(plan.after.as_bytes())), "{log}");
    }

    #[test]
    fn commit_refuses_a_pre_existing_repair_temporary_file() {
        let (_directory, _checkpoint, program, plan) = commit_fixture();
        let temporary = unique_temporary_path(&program).unwrap();
        std::fs::write(&temporary, "planted").unwrap();
        let before = std::fs::read_to_string(&program).unwrap();

        assert!(replace_with_temporary(&program, &temporary, plan.after.as_bytes()).is_err());

        assert_eq!(std::fs::read_to_string(&program).unwrap(), before);
        assert_eq!(std::fs::read_to_string(&temporary).unwrap(), "planted");
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn commit_refuses_a_planted_symlink_at_the_repair_temporary_path() {
        let (directory, _checkpoint, program, plan) = commit_fixture();
        let external = directory.path().join("external.txt");
        std::fs::write(&external, "old").unwrap();
        let temporary = unique_temporary_path(&program).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&external, &temporary).unwrap();
        #[cfg(windows)]
        if std::os::windows::fs::symlink_file(&external, &temporary).is_err() {
            // Creating a file symlink needs a privilege this host may not grant.
            return;
        }
        let before = std::fs::read_to_string(&program).unwrap();

        let error =
            replace_with_temporary(&program, &temporary, plan.after.as_bytes()).unwrap_err();

        assert!(format!("{error:#}").contains("symbolic link"), "{error:#}");
        assert_eq!(std::fs::read_to_string(&external).unwrap(), "old");
        assert_eq!(std::fs::read_to_string(&program).unwrap(), before);
        assert!(std::fs::symlink_metadata(&temporary)
            .unwrap()
            .file_type()
            .is_symlink());
    }

    /// While one repair holds the checkpoint lock, a second repair on the
    /// same checkpoint is refused with the busy error instead of racing the
    /// first repair's read-plan-commit. The same lock also excludes resolve,
    /// which shares the checkpoint `lock` file with resume. Same-process
    /// separate handles conflict on both `flock` (Unix) and `LockFileEx`
    /// (Windows), so this is deterministic in-process.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn repair_lock_refuses_a_second_repair_while_held() {
        let (_directory, checkpoint, _program, _plan) = commit_fixture();
        let held = acquire_repair_lock(&checkpoint).unwrap();

        let error = acquire_repair_lock(&checkpoint)
            .err()
            .expect("a second repair must be rejected while the first holds the lock");
        assert!(
            error.to_string().contains("locked"),
            "unexpected concurrent error: {error:#}"
        );
        let error = crate::runtime::checkpoint::acquire_resolve_lock(&checkpoint)
            .err()
            .expect("resolve must be rejected while a repair holds the lock");
        assert!(
            error.to_string().contains("locked"),
            "unexpected concurrent error: {error:#}"
        );

        drop(held);
        let _reacquired = acquire_repair_lock(&checkpoint).unwrap();
    }

    #[test]
    fn stale_plan_is_refused_when_the_program_changed_after_planning() {
        let (_directory, checkpoint, program, plan) = commit_fixture();
        let concurrent = "run fixture.count with count 9\n";
        std::fs::write(&program, concurrent).unwrap();

        let error = ensure_program_unchanged(&program, &plan)
            .expect_err("a stale plan must be refused before commit");
        assert!(error.to_string().contains("changed"), "{error:#}");
        assert_eq!(std::fs::read_to_string(&program).unwrap(), concurrent);
        assert!(std::fs::symlink_metadata(checkpoint.join(REPAIRS_FILE)).is_err());
        ensure_program_unchanged(&program, &plan).expect_err("still stale");

        std::fs::write(&program, &plan.before).unwrap();
        ensure_program_unchanged(&program, &plan).unwrap();
    }

    fn facts(retryable_code: bool, idempotent: bool, input_problem: bool) -> FailureFacts {
        FailureFacts {
            retryable_code,
            idempotent,
            input_problem,
            bounded_parameter: false,
        }
    }

    /// A checkpoint whose journal records one failed step at line 1, with the given
    /// retry safety and exit status. Returns the checkpoint directory and its temp root.
    fn failed_checkpoint(retry_safe: bool, exit_code: Option<i32>) -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let directory = crate::runtime::checkpoint::failed_checkpoint_fixture(
            temp.path(),
            retry_safe,
            exit_code,
        );
        (temp, directory)
    }

    #[test]
    fn suggest_retries_a_retry_safe_step_that_exits_temporarily() {
        let (_temp, directory) = failed_checkpoint(true, Some(TEMPORARY_FAILURE_EXIT));
        let suggestion = suggest_for_checkpoint(&directory).unwrap();
        assert_eq!(suggestion.strategy, Strategy::RetryTransient);
        let text = suggestion.operation_text.expect("a retry operation");
        assert_eq!(text, "add-retry 1 1");
        assert!(Operation::parse(&text).is_ok());
    }

    #[test]
    fn suggest_never_retries_a_step_that_is_not_retry_safe() {
        let (_temp, directory) = failed_checkpoint(false, Some(TEMPORARY_FAILURE_EXIT));
        let suggestion = suggest_for_checkpoint(&directory).unwrap();
        assert_eq!(suggestion.strategy, Strategy::Escalate);
        assert_eq!(suggestion.operation_text, None);
        assert!(suggestion.reason.contains("not retry-safe"));
    }

    #[test]
    fn suggest_escalates_a_failure_without_a_temporary_exit_status() {
        for code in [Some(1), None] {
            let (_temp, directory) = failed_checkpoint(true, code);
            let suggestion = suggest_for_checkpoint(&directory).unwrap();
            assert_eq!(suggestion.strategy, Strategy::Escalate);
            assert_eq!(suggestion.operation_text, None);
        }
    }

    #[test]
    fn suggest_leaves_the_checkpoint_and_program_unchanged() {
        let (temp, directory) = failed_checkpoint(true, Some(TEMPORARY_FAILURE_EXIT));
        let program = temp.path().join("main.program");
        let before = (
            fs::read(directory.join("journal.json")).unwrap(),
            fs::read(&program).unwrap(),
        );
        suggest_for_checkpoint(&directory).unwrap();
        let after = (
            fs::read(directory.join("journal.json")).unwrap(),
            fs::read(&program).unwrap(),
        );
        assert_eq!(before, after);
    }

    #[test]
    fn suggested_retry_parses_and_dry_runs_against_the_checkpoint_program() {
        let (_temp, directory) = failed_checkpoint(true, Some(TEMPORARY_FAILURE_EXIT));
        let text = suggest_for_checkpoint(&directory)
            .unwrap()
            .operation_text
            .expect("a retry operation");
        let (program, completed) = repairable_program(&directory).unwrap();
        let source = fs::read_to_string(&program).unwrap();
        let boundary = boundary_line_at(&source, Some(&program), completed).unwrap();
        let plan = apply_all_at(
            &source,
            Some(&program),
            &[Operation::parse(&text).unwrap()],
            boundary,
            &Registry::default(),
        )
        .expect("the suggested operation dry-runs cleanly");
        assert_ne!(plan.after, source, "the retry must change the program");
    }

    #[test]
    fn suggestion_strategies_come_only_from_the_closed_set() {
        let labels: Vec<&str> = STRATEGIES.iter().map(|s| s.label()).collect();
        assert_eq!(
            labels,
            [
                "retry-transient",
                "adjust-parameter",
                "fix-input",
                "escalate"
            ]
        );
        for label in labels {
            assert_eq!(Strategy::from_label(label).unwrap().label(), label);
        }
        for invalid in [
            "remove",
            "replace-command",
            "insert-before",
            "",
            "RETRY-TRANSIENT",
            " escalate",
        ] {
            assert!(
                Strategy::from_label(invalid).is_err(),
                "{invalid:?} must be refused"
            );
        }
    }

    #[test]
    fn transient_exit_on_an_idempotent_step_is_eligible_for_retry() {
        let eligible = eligible_strategies(facts(true, true, false));
        assert_eq!(eligible, [Strategy::RetryTransient, Strategy::Escalate]);
    }

    #[test]
    fn non_idempotent_steps_never_get_a_retry_suggestion() {
        for input_problem in [false, true] {
            let eligible = eligible_strategies(facts(true, false, input_problem));
            assert!(
                !eligible.contains(&Strategy::RetryTransient),
                "{eligible:?}"
            );
            assert!(retry_operation(facts(true, false, input_problem), 4, 2).is_err());
        }
    }

    #[test]
    fn unwritable_parameter_path_is_an_input_problem_not_a_retry() {
        let eligible = eligible_strategies(facts(false, true, true));
        assert_eq!(eligible, [Strategy::FixInput, Strategy::Escalate]);
    }

    #[test]
    fn deterministic_failure_only_escalates() {
        let eligible = eligible_strategies(facts(false, true, false));
        assert_eq!(eligible, [Strategy::Escalate]);
    }

    #[test]
    fn bounded_parameter_makes_adjust_parameter_eligible() {
        let mut bounded = facts(false, true, true);
        bounded.bounded_parameter = true;
        assert_eq!(
            eligible_strategies(bounded),
            [
                Strategy::AdjustParameter,
                Strategy::FixInput,
                Strategy::Escalate
            ]
        );
    }

    #[test]
    fn retry_operation_is_built_by_the_existing_parser_with_a_clamped_count() {
        let retry = facts(true, true, false);
        assert_eq!(
            retry_operation(retry, 4, 2).unwrap(),
            Operation::AddRetry {
                target: Target::Line(4),
                count: 2
            }
        );
        assert_eq!(
            retry_operation(retry, 4, 0).unwrap(),
            Operation::AddRetry {
                target: Target::Line(4),
                count: 1
            }
        );
        assert_eq!(
            retry_operation(retry, 4, 99).unwrap(),
            Operation::AddRetry {
                target: Target::Line(4),
                count: SUGGESTED_RETRY_LIMIT
            }
        );
        assert!(retry_operation(facts(false, true, false), 4, 2).is_err());
    }
}
