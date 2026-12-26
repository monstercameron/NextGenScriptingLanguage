//! The canonical program layout behind `execute fmt` (#345).
//!
//! Formatting is line-level. Statements are re-indented from the parser's own block rule
//! (a body is the run of following statements indented deeper than its opener), trailing
//! whitespace is removed, blank runs collapse to one line, and line endings become LF.
//! The text inside a statement is never rewritten, so string literals, raw block strings
//! and comments keep their bytes. Every result is checked before it is returned: the input
//! and the output must both parse, and they must describe the same program with source
//! line numbers ignored. A layout bug therefore yields an error, never a changed program.

use crate::ast::{InputDeclaration, Program, Step, StepKind, Trigger};
use crate::parser::{logical_lines, parse, strip_comment};
use std::collections::HashMap;
use std::fmt;
#[cfg(not(target_arch = "wasm32"))]
use std::fs;
#[cfg(not(target_arch = "wasm32"))]
use std::io::Write;
#[cfg(not(target_arch = "wasm32"))]
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Why a program was not formatted. Text is returned only when the output keeps the
/// program's meaning, so every error means no text at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FormatError {
    /// The input does not parse. An invalid program is never reshaped.
    Input(String),
    /// The formatted text does not parse. A layout bug.
    Output(String),
    /// The formatted text parses to a different program. A layout bug.
    MeaningChanged,
}

impl fmt::Display for FormatError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Input(message) => write!(formatter, "program does not parse: {message}"),
            Self::Output(message) => {
                write!(formatter, "formatted program does not parse: {message}")
            }
            Self::MeaningChanged => {
                formatter.write_str("formatted program would change the program's meaning")
            }
        }
    }
}

impl std::error::Error for FormatError {}

/// Formats a program into the canonical layout, after proving the result has the same
/// meaning as the input.
pub fn format_program(source: &str) -> Result<String, FormatError> {
    format_with(source, canonical_layout)
}

/// Number of unchanged context lines around each hunk in [`format_diff`].
const DIFF_CONTEXT: usize = 3;

/// Maximum DP cell count for the exact LCS diff before falling back to a single
/// replace hunk over the differing middle slice.
const MAX_LCS_CELLS: usize = 250_000;

/// Returns a unified diff between `original` and `formatted`, or an empty string when
/// both texts are identical.
pub fn format_diff(original: &str, formatted: &str) -> String {
    format_diff_labeled("original", "formatted", original, formatted)
}

/// Returns a unified diff between `original` and `formatted` with caller-supplied
/// header labels (for example, file paths for `execute fmt --diff`), or an empty string
/// when both texts are identical. Line endings and missing final newlines are preserved
/// in the comparison so CRLF-to-LF and trailing-newline fixes remain visible.
pub fn format_diff_labeled(
    original_label: &str,
    formatted_label: &str,
    original: &str,
    formatted: &str,
) -> String {
    if original == formatted {
        return String::new();
    }
    let old: Vec<&str> = original.split_inclusive('\n').collect();
    let new: Vec<&str> = formatted.split_inclusive('\n').collect();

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

    let mut ops = Vec::with_capacity(old.len().max(new.len()));
    for index in 0..prefix {
        ops.push(DiffOp::Equal {
            old_line: index,
            new_line: index,
        });
    }
    let old_mid = &old[prefix..old.len() - suffix];
    let new_mid = &new[prefix..new.len() - suffix];
    diff_middle(old_mid, new_mid, prefix, prefix, &mut ops);
    let old_tail = old.len() - suffix;
    let new_tail = new.len() - suffix;
    for offset in 0..suffix {
        ops.push(DiffOp::Equal {
            old_line: old_tail + offset,
            new_line: new_tail + offset,
        });
    }

    render_unified_diff(original_label, formatted_label, &old, &new, &ops)
}

#[derive(Debug, Clone, Copy)]
enum DiffOp {
    Equal { old_line: usize, new_line: usize },
    Delete { old_line: usize, new_line: usize },
    Insert { old_line: usize, new_line: usize },
}

impl DiffOp {
    fn is_change(self) -> bool {
        !matches!(self, Self::Equal { .. })
    }

    fn positions(self) -> (usize, usize) {
        match self {
            Self::Equal { old_line, new_line }
            | Self::Delete { old_line, new_line }
            | Self::Insert { old_line, new_line } => (old_line, new_line),
        }
    }
}

fn diff_middle(
    old_mid: &[&str],
    new_mid: &[&str],
    old_base: usize,
    new_base: usize,
    ops: &mut Vec<DiffOp>,
) {
    let m = old_mid.len();
    let n = new_mid.len();
    if m == 0 {
        for j in 0..n {
            ops.push(DiffOp::Insert {
                old_line: old_base,
                new_line: new_base + j,
            });
        }
        return;
    }
    if n == 0 {
        for i in 0..m {
            ops.push(DiffOp::Delete {
                old_line: old_base + i,
                new_line: new_base,
            });
        }
        return;
    }
    let use_lcs = m.checked_mul(n).is_some_and(|cells| cells <= MAX_LCS_CELLS);
    if !use_lcs {
        for i in 0..m {
            ops.push(DiffOp::Delete {
                old_line: old_base + i,
                new_line: new_base,
            });
        }
        for j in 0..n {
            ops.push(DiffOp::Insert {
                old_line: old_base + m,
                new_line: new_base + j,
            });
        }
        return;
    }

    let width = n + 1;
    let mut table = vec![0u32; (m + 1) * width];
    for i in (0..m).rev() {
        for j in (0..n).rev() {
            table[i * width + j] = if old_mid[i] == new_mid[j] {
                table[(i + 1) * width + (j + 1)] + 1
            } else {
                table[(i + 1) * width + j].max(table[i * width + (j + 1)])
            };
        }
    }

    let (mut i, mut j) = (0, 0);
    while i < m && j < n {
        if old_mid[i] == new_mid[j] {
            ops.push(DiffOp::Equal {
                old_line: old_base + i,
                new_line: new_base + j,
            });
            i += 1;
            j += 1;
        } else if table[(i + 1) * width + j] >= table[i * width + (j + 1)] {
            ops.push(DiffOp::Delete {
                old_line: old_base + i,
                new_line: new_base + j,
            });
            i += 1;
        } else {
            ops.push(DiffOp::Insert {
                old_line: old_base + i,
                new_line: new_base + j,
            });
            j += 1;
        }
    }
    while i < m {
        ops.push(DiffOp::Delete {
            old_line: old_base + i,
            new_line: new_base + j,
        });
        i += 1;
    }
    while j < n {
        ops.push(DiffOp::Insert {
            old_line: old_base + i,
            new_line: new_base + j,
        });
        j += 1;
    }
}

fn render_unified_diff(
    original_label: &str,
    formatted_label: &str,
    old: &[&str],
    new: &[&str],
    ops: &[DiffOp],
) -> String {
    let mut hunks: Vec<(usize, usize)> = Vec::new();
    let mut index = 0;
    while index < ops.len() {
        if !ops[index].is_change() {
            index += 1;
            continue;
        }
        let start = index.saturating_sub(DIFF_CONTEXT);
        let mut last_change = index;
        index += 1;
        while index < ops.len() {
            if ops[index].is_change() {
                last_change = index;
            } else if index - last_change > DIFF_CONTEXT * 2 {
                break;
            }
            index += 1;
        }
        let end = (last_change + DIFF_CONTEXT + 1).min(ops.len());
        hunks.push((start, end));
    }

    let mut out = String::new();
    out.push_str(&format!("--- {original_label}\n+++ {formatted_label}\n"));
    for (start, end) in hunks {
        let slice = &ops[start..end];
        let old_count = slice
            .iter()
            .filter(|op| matches!(op, DiffOp::Equal { .. } | DiffOp::Delete { .. }))
            .count();
        let new_count = slice
            .iter()
            .filter(|op| matches!(op, DiffOp::Equal { .. } | DiffOp::Insert { .. }))
            .count();
        let (first_old, first_new) = slice[0].positions();
        let old_start = if old_count == 0 {
            first_old
        } else {
            first_old + 1
        };
        let new_start = if new_count == 0 {
            first_new
        } else {
            first_new + 1
        };
        out.push_str(&format!(
            "@@ -{old_start},{old_count} +{new_start},{new_count} @@\n"
        ));
        for op in slice {
            match *op {
                DiffOp::Equal { old_line, .. } => push_diff_line(&mut out, ' ', old[old_line]),
                DiffOp::Delete { old_line, .. } => push_diff_line(&mut out, '-', old[old_line]),
                DiffOp::Insert { new_line, .. } => push_diff_line(&mut out, '+', new[new_line]),
            }
        }
    }
    out
}

fn push_diff_line(out: &mut String, marker: char, line: &str) {
    out.push(marker);
    out.push_str(line);
    if !line.ends_with('\n') {
        out.push_str("\n\\ No newline at end of file\n");
    }
}

/// Builds a single LSP `TextEdit` replacing `source` with its canonical layout.
///
/// Returns `Ok(None)` when `source` is already canonical, `Ok(Some(edit))` with a
/// UTF-16 `TextEdit` object (`{ "range": { "start", "end" }, "newText" }`) when formatting
/// changes the document, and `Err(FormatError)` when the input does not parse or
/// formatting would change meaning.
pub fn full_document_text_edit(source: &str) -> Result<Option<serde_json::Value>, FormatError> {
    let formatted = format_program(source)?;
    if formatted == source {
        return Ok(None);
    }
    let (end_line, end_character) = end_position_utf16(source);
    Ok(Some(serde_json::json!({
        "range": {
            "start": { "line": 0, "character": 0 },
            "end": { "line": end_line, "character": end_character }
        },
        "newText": formatted
    })))
}

fn end_position_utf16(source: &str) -> (usize, usize) {
    let line = source.bytes().filter(|byte| *byte == b'\n').count();
    let tail = source.rsplit_once('\n').map_or(source, |(_, rest)| rest);
    (line, tail.encode_utf16().count())
}

/// Per-file outcome returned by [`format_check_paths`].
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathFormatStatus {
    /// The file was already in the canonical layout.
    Unchanged,
    /// The file differs from the canonical layout and was left untouched.
    NeedsFormat { diff: String },
    /// The file differed from the canonical layout and was rewritten in place.
    Formatted { diff: String },
    /// The file could not be read, parsed, safely formatted, or written.
    Error(String),
}

/// Result for one path processed by [`format_check_paths`].
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathFormatResult {
    pub path: PathBuf,
    pub status: PathFormatStatus,
}

/// Aggregate result for a batch of files checked or formatted by [`format_check_paths`].
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FormatCheckReport {
    pub results: Vec<PathFormatResult>,
}

#[cfg(not(target_arch = "wasm32"))]
impl FormatCheckReport {
    /// Paths whose contents differed from the canonical layout (whether written or not).
    pub fn changed_paths(&self) -> Vec<&Path> {
        self.results
            .iter()
            .filter(|entry| {
                matches!(
                    entry.status,
                    PathFormatStatus::NeedsFormat { .. } | PathFormatStatus::Formatted { .. }
                )
            })
            .map(|entry| entry.path.as_path())
            .collect()
    }

    /// Paths that still require formatting because `write_in_place` was `false`.
    pub fn unformatted_paths(&self) -> Vec<&Path> {
        self.results
            .iter()
            .filter(|entry| matches!(entry.status, PathFormatStatus::NeedsFormat { .. }))
            .map(|entry| entry.path.as_path())
            .collect()
    }

    /// Paths that failed to read, parse, format, or write.
    pub fn errors(&self) -> Vec<(&Path, &str)> {
        self.results
            .iter()
            .filter_map(|entry| match &entry.status {
                PathFormatStatus::Error(message) => Some((entry.path.as_path(), message.as_str())),
                _ => None,
            })
            .collect()
    }

    /// Whether every file parsed cleanly and is now in canonical layout.
    pub fn all_clean(&self) -> bool {
        self.results.iter().all(|entry| {
            matches!(
                entry.status,
                PathFormatStatus::Unchanged | PathFormatStatus::Formatted { .. }
            )
        })
    }

    /// Exit code matching `execute fmt`: `0` when all files are clean, `1` otherwise.
    pub fn exit_code(&self) -> i32 {
        if self.all_clean() {
            0
        } else {
            1
        }
    }
}

/// Checks (and optionally rewrites in place) each program file in `paths`.
///
/// Suitable for `execute fmt --check`, `execute fmt --diff`, and `execute fmt -w`.
/// Unparseable files and files whose meaning would change are never modified and are
/// reported as [`PathFormatStatus::Error`].
#[cfg(not(target_arch = "wasm32"))]
pub fn format_check_paths<P: AsRef<Path>>(paths: &[P], write_in_place: bool) -> FormatCheckReport {
    let mut results = Vec::with_capacity(paths.len());
    for raw_path in paths {
        let path = raw_path.as_ref();
        let path_buf = path.to_path_buf();
        let source = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) => {
                results.push(PathFormatResult {
                    path: path_buf,
                    status: PathFormatStatus::Error(format!(
                        "could not read workflow {}: {error}",
                        path.display()
                    )),
                });
                continue;
            }
        };
        let formatted = match format_program(&source) {
            Ok(text) => text,
            Err(error) => {
                results.push(PathFormatResult {
                    path: path_buf,
                    status: PathFormatStatus::Error(format!("{}: {error}", path.display())),
                });
                continue;
            }
        };
        if formatted == source {
            results.push(PathFormatResult {
                path: path_buf,
                status: PathFormatStatus::Unchanged,
            });
            continue;
        }
        let label = path.display().to_string();
        let diff = format_diff_labeled(&label, &label, &source, &formatted);
        if write_in_place {
            if let Err(error) = write_file_atomically(path, formatted.as_bytes()) {
                results.push(PathFormatResult {
                    path: path_buf,
                    status: PathFormatStatus::Error(error),
                });
                continue;
            }
            results.push(PathFormatResult {
                path: path_buf,
                status: PathFormatStatus::Formatted { diff },
            });
        } else {
            results.push(PathFormatResult {
                path: path_buf,
                status: PathFormatStatus::NeedsFormat { diff },
            });
        }
    }
    FormatCheckReport { results }
}

#[cfg(not(target_arch = "wasm32"))]
fn write_file_atomically(path: &Path, contents: &[u8]) -> Result<(), String> {
    if path.file_name().is_none() {
        return Err(format!("output path {} must name a file", path.display()));
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let existing_permissions = fs::metadata(path).ok().map(|meta| meta.permissions());
    let mut temporary_path = None;
    let mut temporary_file = None;
    for attempt in 0..100u32 {
        let candidate = parent.join(format!(
            ".execute-fmt-{}.{}.tmp",
            std::process::id(),
            attempt
        ));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => {
                temporary_path = Some(candidate);
                temporary_file = Some(file);
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(format!(
                    "creating temporary output beside {}: {error}",
                    path.display()
                ));
            }
        }
    }
    let Some(temporary_path) = temporary_path else {
        return Err(format!(
            "could not allocate a unique temporary output file beside {}",
            path.display()
        ));
    };
    let result = (|| -> Result<(), String> {
        let mut file =
            temporary_file.ok_or_else(|| "temporary output file was not created".to_owned())?;
        file.write_all(contents)
            .map_err(|error| format!("writing temporary output for {}: {error}", path.display()))?;
        file.sync_all()
            .map_err(|error| format!("syncing temporary output for {}: {error}", path.display()))?;
        drop(file);
        if let Some(permissions) = existing_permissions {
            fs::set_permissions(&temporary_path, permissions).map_err(|error| {
                format!("preserving permissions for {}: {error}", path.display())
            })?;
        }
        fs::rename(&temporary_path, path)
            .map_err(|error| format!("replacing {}: {error}", path.display()))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary_path);
    }
    result
}

/// Runs a layout function and returns its text only if it passes the meaning check.
fn format_with(
    source: &str,
    layout: impl Fn(&str) -> Result<String, FormatError>,
) -> Result<String, FormatError> {
    let original = parse(source).map_err(|error| FormatError::Input(format!("{error:#}")))?;
    let output = layout(source)?;
    let reparsed = parse(&output).map_err(|error| FormatError::Output(format!("{error:#}")))?;
    if without_spans(original) != without_spans(reparsed) {
        return Err(FormatError::MeaningChanged);
    }
    Ok(output)
}

/// Spaces per block level.
const INDENT_WIDTH: usize = 2;

/// One physical line after classification.
enum Row<'source> {
    Blank,
    /// A comment-only line, trimmed. Its indent follows the next code line.
    Comment(&'source str),
    /// A statement's first line, with its indent already chosen.
    Code {
        indent: usize,
        text: &'source str,
    },
    /// Raw block string lines: the body and its closing `"""` line, kept byte for byte.
    Verbatim(&'source str),
}

/// Lays out the text without checking its meaning. The caller checks the result.
fn canonical_layout(source: &str) -> Result<String, FormatError> {
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);
    let statements =
        logical_lines(source).map_err(|error| FormatError::Input(format!("{error:#}")))?;
    let depths = block_depths(&statements);

    let physical: Vec<&str> = source.lines().collect();
    let mut rows = Vec::with_capacity(physical.len());
    let mut owner_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut index = 0;
    while index < physical.len() {
        let line = physical[index];
        let number = index + 1;
        index += 1;
        if line.trim().is_empty() {
            rows.push(Row::Blank);
            continue;
        }
        let code = strip_comment(line);
        if code.trim().is_empty() {
            // A comment line keeps its bytes; only the leading layout whitespace changes.
            rows.push(Row::Comment(line.trim_start()));
            continue;
        }
        let opens_raw_block = code.trim_end().ends_with(" \"\"\"");
        let bracket_code = if opens_raw_block {
            let trimmed = code.trim_end();
            &trimmed[..trimmed.len() - 3]
        } else {
            code
        };
        let (leading_closers, delta) = count_brackets(bracket_code);
        // A line the statement splitter started is a statement at its block depth. Any
        // other code line continues the bracketed statement above it, aligning nested
        // elements by bracket depth and closing brackets with their opener.
        let indent = match depths.get(&number) {
            Some(&depth) => {
                owner_depth = depth;
                bracket_depth = 0;
                depth * INDENT_WIDTH
            }
            None if bracket_depth > 0 => {
                (owner_depth + bracket_depth.saturating_sub(leading_closers)) * INDENT_WIDTH
            }
            None => (owner_depth + 1) * INDENT_WIDTH,
        };
        bracket_depth = (bracket_depth as i64 + delta).max(0) as usize;
        // A line with a trailing comment keeps its bytes after the indent, so the comment's
        // own whitespace survives. Only a line without a comment loses trailing whitespace.
        let body = line.trim_start_matches(' ');
        let text = if code.len() < line.len() {
            body
        } else {
            body.trim_end()
        };
        rows.push(Row::Code { indent, text });
        // A line ending in ` """` opens a raw block that runs to a line holding only `"""`.
        // The parser reads that block verbatim, so its lines must not change at all.
        if opens_raw_block {
            while index < physical.len() {
                let body = physical[index];
                index += 1;
                rows.push(Row::Verbatim(body));
                if body.trim() == "\"\"\"" {
                    break;
                }
            }
        }
    }

    // A comment takes the indent of the next code line, so resolve those from the end.
    let mut comment_indents = vec![0; rows.len()];
    let mut next_indent = 0;
    for (position, row) in rows.iter().enumerate().rev() {
        match row {
            Row::Code { indent, .. } => next_indent = *indent,
            Row::Comment(_) => comment_indents[position] = next_indent,
            Row::Blank | Row::Verbatim(_) => {}
        }
    }

    let mut output = String::new();
    let mut started = false;
    let mut pending_blank = false;
    for (position, row) in rows.iter().enumerate() {
        let (indent, text) = match row {
            Row::Blank => {
                pending_blank = started;
                continue;
            }
            Row::Comment(text) => (comment_indents[position], *text),
            Row::Code { indent, text } => (*indent, *text),
            Row::Verbatim(text) => {
                if pending_blank {
                    output.push('\n');
                    pending_blank = false;
                }
                started = true;
                output.push_str(text);
                output.push('\n');
                continue;
            }
        };
        if pending_blank {
            output.push('\n');
            pending_blank = false;
        }
        started = true;
        output.push_str(&" ".repeat(indent));
        output.push_str(text);
        output.push('\n');
    }
    Ok(output)
}

/// The block depth of each statement, keyed by its first physical line number. The
/// parser opens a body for each following statement indented deeper than its opener, so
/// a stack of the indents still open gives the depth.
fn block_depths(statements: &[crate::parser::LogicalLine]) -> HashMap<usize, usize> {
    let mut depths = HashMap::with_capacity(statements.len());
    let mut open: Vec<usize> = Vec::new();
    for statement in statements {
        while open
            .last()
            .is_some_and(|&indent| indent >= statement.indent)
        {
            open.pop();
        }
        depths.insert(statement.number, open.len());
        open.push(statement.indent);
    }
    depths
}

/// Counts leading closing brackets (`]`/`}`) before the first non-whitespace token and
/// the net bracket/brace delta outside double-quoted strings. Input must already have
/// comments (and any trailing raw-block `"""` opener) stripped.
fn count_brackets(code: &str) -> (usize, i64) {
    let mut leading_closers = 0usize;
    let mut still_leading = true;
    let mut delta = 0i64;
    let mut quoted = false;
    let mut escaped = false;
    for byte in code.bytes() {
        if quoted {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                quoted = false;
            }
            continue;
        }
        match byte {
            b'"' => {
                still_leading = false;
                quoted = true;
            }
            b' ' | b'\t' => {}
            b']' | b'}' => {
                if still_leading {
                    leading_closers += 1;
                }
                delta -= 1;
            }
            b'[' | b'{' => {
                still_leading = false;
                delta += 1;
            }
            _ => {
                still_leading = false;
            }
        }
    }
    (leading_closers, delta)
}

/// Diagnostic for the corpus test: the first line where the span-free renderings of the
/// input and of its unchecked layout differ, or `None` when they agree or either side
/// does not parse.
#[doc(hidden)]
pub fn first_meaning_difference(source: &str) -> Option<String> {
    let original = parse(source).ok()?;
    let layout = canonical_layout(source).ok()?;
    let formatted = parse(&layout).ok()?;
    let before = format!("{:#?}", without_spans(original));
    let after = format!("{:#?}", without_spans(formatted));
    if before == after {
        return None;
    }
    let mut left = before.lines();
    let mut right = after.lines();
    let mut number = 1;
    loop {
        match (left.next(), right.next()) {
            (Some(a), Some(b)) if a == b => number += 1,
            (a, b) => {
                return Some(format!(
                    "first difference at span-free line {number}: input {:?}, formatted {:?}",
                    a.unwrap_or("<end>"),
                    b.unwrap_or("<end>")
                ))
            }
        }
    }
}

/// The program with every source line number cleared. Two programs that differ only in
/// where their statements sit compare equal.
fn without_spans(mut program: Program) -> Program {
    clear_inputs(&mut program.inputs);
    if let Some(output) = program.output.as_mut() {
        output.line = 0;
    }
    clear_steps(&mut program.steps);
    if let Some(trigger) = program.trigger.as_mut() {
        match trigger {
            Trigger::Every { line, .. }
            | Trigger::Cron { line, .. }
            | Trigger::Listen { line, .. } => *line = 0,
        }
    }
    if !program.definitions.is_empty() {
        let mut definitions = (*program.definitions).clone();
        for definition in definitions.values_mut() {
            definition.line = 0;
            clear_inputs(&mut definition.inputs);
            clear_steps(&mut definition.steps);
        }
        program.definitions = Arc::new(definitions);
    }
    program
}

fn clear_inputs(inputs: &mut [InputDeclaration]) {
    for input in inputs {
        input.line = 0;
    }
}

/// The parser names an unlabelled same-file program call `CallProgram@<line>` (see
/// `parser/reusable.rs`) and prefixes its expanded body's labels with that name. The line
/// is a position that formatting may move, so it is dropped here. User labels cannot
/// contain `@` (the parser accepts only letters, digits, `_` and `-`), so this touches
/// generated names only.
fn without_generated_lines(label: &str) -> String {
    const MARK: &str = "CallProgram@";
    let mut normalised = String::with_capacity(label.len());
    let mut rest = label;
    while let Some(position) = rest.find(MARK) {
        let (before, after) = rest.split_at(position + MARK.len());
        normalised.push_str(before);
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        rest = &after[digits..];
    }
    normalised.push_str(rest);
    normalised
}

fn clear_steps(steps: &mut [Step]) {
    for step in steps {
        step.line = 0;
        if let Some(label) = step.label.as_mut() {
            let normalised = without_generated_lines(label);
            *label = normalised;
        }
        match &mut step.kind {
            StepKind::CallProgram { inputs, .. } => clear_inputs(inputs),
            StepKind::SpawnJob { stages, .. } => {
                for stage in stages {
                    stage.line = 0;
                }
            }
            _ => {}
        }
    }
}

/// Canonical calling convention for an operation or native tool (#498).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallingConvention {
    /// A built-in `.program` language statement such as `read` or `use folder`.
    LanguageForm,
    /// A bundled in-process applet such as `text.upper` or `text.concat`.
    InProcessApplet,
    /// A shipped command manifest such as `sort`, `jq`, or `count.lines`.
    NamedManifest,
    /// A direct quoted executable call for a tool with no shipped manifest.
    DirectQuoted,
}

/// Whether a [`CanonicalAppletRule`] applies unconditionally or only as the
/// default when the caller does not need the alternative's extra capability.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EquivalenceKind {
    /// The canonical form always supersedes the alternative name.
    Unconditional,
    /// Prefer the canonical form by default; keep the alternative when its
    /// extra flags, metadata, or result envelope are needed.
    DefaultForm,
}

/// One canonical naming or calling-convention rule aligned with
/// `docs/applet-contracts.md` (`## Canonical forms`, #498).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CanonicalAppletRule {
    pub operation: &'static str,
    pub alias: &'static str,
    pub canonical: &'static str,
    pub convention: CallingConvention,
    pub equivalence: EquivalenceKind,
    pub rationale: &'static str,
}

/// Canonical applet-name and calling-convention rules documented in
/// `docs/applet-contracts.md`.
pub const CANONICAL_APPLET_RULES: &[CanonicalAppletRule] = &[
    CanonicalAppletRule {
        operation: "uppercase text",
        alias: "upper",
        canonical: "text.upper",
        convention: CallingConvention::InProcessApplet,
        equivalence: EquivalenceKind::Unconditional,
        rationale: "text.upper runs in process with Unicode uppercase mappings instead of launching tr.",
    },
    CanonicalAppletRule {
        operation: "join text parts",
        alias: "text.join",
        canonical: "text.concat",
        convention: CallingConvention::InProcessApplet,
        equivalence: EquivalenceKind::Unconditional,
        rationale: "text.concat is the established in-process form with the same parts and separator parameters.",
    },
    CanonicalAppletRule {
        operation: "count lines of stdin",
        alias: "wc",
        canonical: "count.lines",
        convention: CallingConvention::NamedManifest,
        equivalence: EquivalenceKind::DefaultForm,
        rationale: "count.lines wraps wc -l with no free flags; keep wc when non-line flags are needed.",
    },
    CanonicalAppletRule {
        operation: "read a file",
        alias: "fs.read",
        canonical: "read",
        convention: CallingConvention::LanguageForm,
        equivalence: EquivalenceKind::DefaultForm,
        rationale: "read avoids spawning a helper; keep fs.read when hash, snapshot, symlink, or mode metadata is needed.",
    },
    CanonicalAppletRule {
        operation: "change working directory",
        alias: "cd",
        canonical: "use folder",
        convention: CallingConvention::LanguageForm,
        equivalence: EquivalenceKind::DefaultForm,
        rationale: "use folder scopes working-directory changes to following statements instead of calling the legacy cd manifest.",
    },
    CanonicalAppletRule {
        operation: "remove a suffix from a path",
        alias: "text.strip_suffix",
        canonical: "path.remove_suffix",
        convention: CallingConvention::InProcessApplet,
        equivalence: EquivalenceKind::DefaultForm,
        rationale: "path.remove_suffix names path strings explicitly and requires a nonempty suffix; keep text.strip_suffix for general text or stdin.",
    },
    CanonicalAppletRule {
        operation: "parse a color",
        alias: "color.parse_rgb.result",
        canonical: "color.parse_rgb",
        convention: CallingConvention::InProcessApplet,
        equivalence: EquivalenceKind::DefaultForm,
        rationale: "color.parse_rgb returns the fallback directly; use .result only when branching on a failure envelope.",
    },
    CanonicalAppletRule {
        operation: "parse an integer",
        alias: "number.parse_integer.result",
        canonical: "number.parse_integer",
        convention: CallingConvention::InProcessApplet,
        equivalence: EquivalenceKind::DefaultForm,
        rationale: "number.parse_integer returns the value directly; use .result only when branching on a failure envelope.",
    },
];

/// Looks up the canonical-form rule for an alternative applet name.
pub fn canonical_applet_rule(name: &str) -> Option<&'static CanonicalAppletRule> {
    CANONICAL_APPLET_RULES
        .iter()
        .find(|rule| rule.alias == name)
}

/// Returns the canonical applet name for an unconditional alias, or `name`
/// unchanged when it is already canonical or only has a contextual default.
pub fn canonical_applet_name(name: &str) -> &str {
    match canonical_applet_rule(name) {
        Some(rule) if rule.equivalence == EquivalenceKind::Unconditional => rule.canonical,
        _ => name,
    }
}

/// Selects the canonical calling convention for invoking a tool or operation.
pub fn preferred_calling_convention(has_manifest: bool, is_in_process: bool) -> CallingConvention {
    if is_in_process {
        CallingConvention::InProcessApplet
    } else if has_manifest {
        CallingConvention::NamedManifest
    } else {
        CallingConvention::DirectQuoted
    }
}

/// Formats a canonical `run` invocation for flag-list manifest wrappers
/// (`run name with flags [...]`) or direct quoted calls (`run "tool" with arguments [...]`).
///
/// Unconditional aliases are normalized with [`canonical_applet_name`] when
/// `has_manifest` is `true`. Typed manifests with custom parameter names should
/// be formatted using their own schema rather than this flag-list helper.
pub fn format_canonical_invocation(callee: &str, arguments: &[&str], has_manifest: bool) -> String {
    let mut out = String::from("run ");
    if has_manifest {
        out.push_str(canonical_applet_name(callee));
        if !arguments.is_empty() {
            out.push_str(" with flags ");
            push_quoted_list(&mut out, arguments);
        }
    } else {
        push_quoted_literal(&mut out, callee);
        if !arguments.is_empty() {
            out.push_str(" with arguments ");
            push_quoted_list(&mut out, arguments);
        }
    }
    out
}

/// Formats a one-line calling-convention hint for an alternative applet name,
/// or `None` when `name` has no registered canonical replacement rule.
pub fn format_calling_convention_hint(name: &str) -> Option<String> {
    let rule = canonical_applet_rule(name)?;
    let qualifier = match rule.equivalence {
        EquivalenceKind::Unconditional => "",
        EquivalenceKind::DefaultForm => " by default",
    };
    Some(format!(
        "prefer `{}`{qualifier} instead of `{}`: {}",
        rule.canonical, rule.alias, rule.rationale
    ))
}

fn push_quoted_list(out: &mut String, items: &[&str]) {
    out.push('[');
    for (index, item) in items.iter().enumerate() {
        if index > 0 {
            out.push_str(", ");
        }
        push_quoted_literal(out, item);
    }
    out.push(']');
}

fn push_quoted_literal(out: &mut String, value: &str) {
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                let _ = fmt::Write::write_fmt(out, format_args!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;

    fn formatted(source: &str) -> String {
        match format_program(source) {
            Ok(text) => text,
            Err(error) => panic!("expected formatting to succeed: {error}"),
        }
    }

    #[test]
    fn indents_block_bodies_from_the_parsed_structure() {
        let source = "accept live as boolean with default false\n\
                      if live is true\n\
                      \x20\x20\x20\x20run printf with message \"yes\"\n\
                      otherwise\n\
                      \x20\x20run printf with message \"no\"\n";
        assert_eq!(
            formatted(source),
            "accept live as boolean with default false\n\
             if live is true\n\
             \x20\x20run printf with message \"yes\"\n\
             otherwise\n\
             \x20\x20run printf with message \"no\"\n"
        );
    }

    #[test]
    fn strips_trailing_whitespace_collapses_blank_runs_and_normalises_line_endings() {
        let source = "run printf with message \"a\"   \r\n\r\n\r\n\r\nrun printf with message \"b\"\t \r\n\r\n\r\n";
        assert_eq!(
            formatted(source),
            "run printf with message \"a\"\n\nrun printf with message \"b\"\n"
        );
    }

    #[test]
    fn drops_leading_blank_lines_and_adds_one_final_newline() {
        assert_eq!(
            formatted("\n\n  \nrun printf with message \"a\""),
            "run printf with message \"a\"\n"
        );
    }

    #[test]
    fn preserves_comments_and_string_contents() {
        let source = "    # keep   this comment  \n\
                      run printf with message \"x # not a comment   \"   # trailing note  \n";
        assert_eq!(
            formatted(source),
            "# keep   this comment  \n\
             run printf with message \"x # not a comment   \"   # trailing note  \n"
        );
    }

    #[test]
    fn same_file_call_labels_do_not_count_as_meaning() {
        // The unlabelled call is named `CallProgram@<line>` by the parser. Collapsing the
        // blank lines moves the call, which must not be reported as a meaning change.
        let source = "define a program named lines\n\
                      \x20\x20accept path as text\n\
                      \x20\x20run printf with message \"hi\"\n\
                      \n\
                      \n\
                      accept first as text\n\
                      \n\
                      \n\
                      run program lines with path first as first_count\n";
        assert_eq!(
            formatted(source),
            "define a program named lines\n\
             \x20\x20accept path as text\n\
             \x20\x20run printf with message \"hi\"\n\
             \n\
             accept first as text\n\
             \n\
             run program lines with path first as first_count\n"
        );
    }

    #[test]
    fn generated_call_labels_drop_only_their_line() {
        assert_eq!(without_generated_lines("CallProgram@12"), "CallProgram@");
        assert_eq!(
            without_generated_lines("CallProgram@7::CallProgram@19::fetch"),
            "CallProgram@::CallProgram@::fetch"
        );
        assert_eq!(without_generated_lines("fetch-data"), "fetch-data");
    }

    #[test]
    fn raw_block_lines_are_kept_byte_for_byte() {
        let source = "accept live as boolean with default false\n\
                      if live is true\n\
                      \x20\x20\x20\x20run printf with message \"\"\"\n\
                      \x20\x20\x20keep   \n\
                      \n\
                      \x20\x20trailing   \n\
                      \"\"\"\n";
        assert_eq!(
            formatted(source),
            "accept live as boolean with default false\n\
             if live is true\n\
             \x20\x20run printf with message \"\"\"\n\
             \x20\x20\x20keep   \n\
             \n\
             \x20\x20trailing   \n\
             \"\"\"\n"
        );
    }

    #[test]
    fn formatting_is_idempotent() {
        let source = "# head\n\n\nif live is true\n        run printf with message \"a\"   \n      \n\notherwise\n\n\n  run printf with message \"b\"";
        let once = formatted(source);
        assert_eq!(formatted(&once), once);
    }

    #[test]
    fn line_numbers_do_not_count_as_meaning() {
        let spaced = parse("run printf with message \"a\"\n\n\nrun printf with message \"b\"\n");
        let tight = parse("run printf with message \"a\"\nrun printf with message \"b\"\n");
        let (Ok(spaced), Ok(tight)) = (spaced, tight) else {
            panic!("both programs should parse");
        };
        assert_ne!(spaced.steps[1].line, tight.steps[1].line);
        assert_eq!(without_spans(spaced), without_spans(tight));
    }

    #[test]
    fn a_layout_that_changes_meaning_returns_no_text() {
        let result = format_with("run printf with message \"a\"\n", |source| {
            Ok(source.replace("printf", "cat"))
        });
        assert_eq!(result, Err(FormatError::MeaningChanged));
    }

    #[test]
    fn a_layout_that_breaks_parsing_returns_no_text() {
        let result = format_with("run printf with message \"a\"\n", |_| {
            Ok("run printf with message \"unterminated\n".to_owned())
        });
        assert!(matches!(result, Err(FormatError::Output(_))), "{result:?}");
    }

    #[test]
    fn an_invalid_input_is_refused_not_reshaped() {
        let result = format_program("run printf with values [\"a\"\n");
        assert!(matches!(result, Err(FormatError::Input(_))), "{result:?}");
    }

    #[test]
    fn aligns_nested_multiline_brackets_and_closing_delimiters() {
        let source = "accept live as boolean with default false\n\
                      if live is true\n\
                      \x20\x20\x20\x20use value [\n\
                      \"a\",\n\
                      {\n\
                      \"k\": \"v\"\n\
                      }\n\
                      \x20\x20\x20\x20\x20\x20]\n";
        let expected = "accept live as boolean with default false\n\
                        if live is true\n\
                        \x20\x20use value [\n\
                        \x20\x20\x20\x20\"a\",\n\
                        \x20\x20\x20\x20{\n\
                        \x20\x20\x20\x20\x20\x20\"k\": \"v\"\n\
                        \x20\x20\x20\x20}\n\
                        \x20\x20]\n";
        let once = formatted(source);
        assert_eq!(once, expected);
        assert_eq!(formatted(&once), once);
    }

    #[test]
    fn format_diff_reports_empty_when_equal_and_unified_hunks_when_changed() {
        assert_eq!(format_diff("run \"true\"\n", "run \"true\"\n"), "");
        let diff = format_diff("a\n\nb\n", "a\nb\n");
        assert!(diff.contains("--- original\n+++ formatted\n"), "{diff}");
        assert!(diff.contains("@@ -1,3 +1,2 @@\n"), "{diff}");
        assert!(diff.contains("-\n"), "{diff}");
        let eof_diff = format_diff("run \"true\"", "run \"true\"\n");
        assert!(eof_diff.contains("No newline at end of file"), "{eof_diff}");
        let crlf_diff = format_diff("run \"true\"\r\n", "run \"true\"\n");
        assert!(crlf_diff.contains("-run \"true\"\r\n"), "{crlf_diff}");
        assert!(crlf_diff.contains("+run \"true\"\n"), "{crlf_diff}");
    }

    #[test]
    fn full_document_text_edit_uses_utf16_end_position_and_skips_clean_input() {
        assert_eq!(full_document_text_edit("run \"true\"\n"), Ok(None));
        let source = "use value \"😀\"   ";
        let edit = full_document_text_edit(source)
            .expect("edit should succeed")
            .expect("unformatted input should yield an edit");
        assert_eq!(edit["range"]["start"]["line"], 0);
        assert_eq!(edit["range"]["start"]["character"], 0);
        assert_eq!(edit["range"]["end"]["line"], 0);
        assert_eq!(
            edit["range"]["end"]["character"],
            source.encode_utf16().count()
        );
        assert_eq!(edit["newText"], "use value \"😀\"\n");
        assert!(matches!(
            full_document_text_edit("run \"printf\" with values [\"a\"\n"),
            Err(FormatError::Input(_))
        ));
    }

    #[test]
    fn canonical_applet_name_rewrites_only_unconditional_aliases() {
        assert_eq!(canonical_applet_name("upper"), "text.upper");
        assert_eq!(canonical_applet_name("text.join"), "text.concat");
        // Contextual defaults keep their name because callers may require extra
        // flags, metadata, or result envelopes.
        assert_eq!(canonical_applet_name("wc"), "wc");
        assert_eq!(canonical_applet_name("fs.read"), "fs.read");
        assert_eq!(canonical_applet_name("cd"), "cd");
        assert_eq!(
            canonical_applet_name("text.strip_suffix"),
            "text.strip_suffix"
        );
        assert_eq!(
            canonical_applet_name("color.parse_rgb.result"),
            "color.parse_rgb.result"
        );
        assert_eq!(
            canonical_applet_name("number.parse_integer.result"),
            "number.parse_integer.result"
        );
        assert_eq!(canonical_applet_name("jq.ps"), "jq.ps");
        assert_eq!(canonical_applet_name("list.count"), "list.count");
        assert_eq!(
            canonical_applet_name("text.count_lines_by"),
            "text.count_lines_by"
        );
    }

    #[test]
    fn preferred_calling_convention_selects_manifest_over_direct_quote() {
        assert_eq!(
            preferred_calling_convention(true, true),
            CallingConvention::InProcessApplet
        );
        assert_eq!(
            preferred_calling_convention(true, false),
            CallingConvention::NamedManifest
        );
        assert_eq!(
            preferred_calling_convention(false, false),
            CallingConvention::DirectQuoted
        );
        assert_eq!(
            preferred_calling_convention(false, true),
            CallingConvention::InProcessApplet
        );
    }

    #[test]
    fn format_canonical_invocation_handles_manifests_aliases_and_direct_calls() {
        assert_eq!(
            format_canonical_invocation("sort", &["-u"], true),
            "run sort with flags [\"-u\"]"
        );
        assert_eq!(
            format_canonical_invocation("upper", &[], true),
            "run text.upper"
        );
        assert_eq!(
            format_canonical_invocation("count.lines", &[], true),
            "run count.lines"
        );
        assert_eq!(
            format_canonical_invocation("curl", &["-fsSL", "https://example.com"], false),
            "run \"curl\" with arguments [\"-fsSL\", \"https://example.com\"]"
        );
        assert_eq!(
            format_canonical_invocation("echo", &["a\"b\\c\n"], false),
            "run \"echo\" with arguments [\"a\\\"b\\\\c\\n\"]"
        );
        assert_eq!(
            format_canonical_invocation("true", &[], false),
            "run \"true\""
        );
    }

    #[test]
    fn format_calling_convention_hint_distinguishes_aliases_and_defaults() {
        let upper_hint = format_calling_convention_hint("upper").expect("upper hint");
        assert!(upper_hint.contains("prefer `text.upper`"), "{upper_hint}");
        let result_hint = format_calling_convention_hint("number.parse_integer.result")
            .expect("number.parse_integer.result hint");
        assert!(
            result_hint.contains("prefer `number.parse_integer` by default"),
            "{result_hint}"
        );
        assert!(format_calling_convention_hint("sort").is_none());
        assert!(format_calling_convention_hint("jq.ps").is_none());
    }
}
