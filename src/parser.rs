use crate::ast::{
    Condition, ConditionOperator, Connection, InputDeclaration, InputSource, InputType, Invocation,
    ListenSource, LoopKind, OutputDeclaration, OutputType, Program, RedirectTarget, RetryPolicy,
    Step, StepKind, TimeoutSignal, Trigger, Value,
};
use anyhow::{anyhow, bail, Context, Result};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::ops::Range;

#[derive(Debug)]
pub(crate) struct LocatedParseError {
    message: String,
    token_index: Option<usize>,
    source_range: Option<Range<usize>>,
}

impl LocatedParseError {
    fn token(message: String, token_index: usize) -> Self {
        Self {
            message,
            token_index: Some(token_index),
            source_range: None,
        }
    }

    fn at_source_range(message: String, source_range: Range<usize>) -> Self {
        Self {
            message,
            token_index: None,
            source_range: Some(source_range),
        }
    }

    pub(crate) fn token_index(&self) -> Option<usize> {
        self.token_index
    }

    pub(crate) fn source_range(&self) -> Option<&Range<usize>> {
        self.source_range.as_ref()
    }
}

impl fmt::Display for LocatedParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for LocatedParseError {}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Token<'source> {
    Word(&'source str),
    String(Cow<'source, str>),
    LeftBracket,
    RightBracket,
    Comma,
    LeftBrace,
    RightBrace,
    Colon,
}

struct SourceLine {
    number: usize,
    indent: usize,
    token_range: Range<usize>,
    label: Option<String>,
}

impl SourceLine {
    fn tokens<'arena, 'source>(
        &self,
        token_arena: &'arena [Token<'source>],
    ) -> &'arena [Token<'source>] {
        &token_arena[self.token_range.clone()]
    }
}

/// Shared block parser input, also used for native command blocks in TUI handlers.
pub(crate) struct BlockLine<'arena, 'source> {
    pub number: usize,
    pub indent: usize,
    pub tokens: &'arena [Token<'source>],
    /// The `fetch:` label written before this statement, removed from `tokens`.
    pub label: Option<&'arena str>,
}

const MAX_CONTROL_DEPTH: usize = 64;
#[derive(Debug, Clone, Copy, Default)]
struct StatementScope {
    loop_depth: usize,
    reusable_program: bool,
}

mod control_flow;
mod jobs;
mod reusable;
mod tasks;
mod temp_scope;

/// Lower one indented statement into relative control instructions. Offsets remain
/// valid when a complete block is copied into a managed execution node.
pub(crate) fn parse_statement<'arena, 'source: 'arena>(
    line_at: &impl Fn(usize) -> Option<BlockLine<'arena, 'source>>,
    cursor: &mut usize,
    indent: usize,
    steps: &mut Vec<Step>,
    depth: usize,
) -> Result<()> {
    parse_labelled_statement(
        line_at,
        cursor,
        indent,
        steps,
        depth,
        StatementScope::default(),
    )
}

/// Parses one statement, then gives its first step the statement's `fetch:` label.
fn parse_labelled_statement<'arena, 'source: 'arena>(
    line_at: &impl Fn(usize) -> Option<BlockLine<'arena, 'source>>,
    cursor: &mut usize,
    indent: usize,
    steps: &mut Vec<Step>,
    depth: usize,
    scope: StatementScope,
) -> Result<()> {
    parse_labelled_statement_with(line_at, cursor, indent, steps, depth, scope, None)
}

fn parse_labelled_statement_with<'arena, 'source: 'arena>(
    line_at: &impl Fn(usize) -> Option<BlockLine<'arena, 'source>>,
    cursor: &mut usize,
    indent: usize,
    steps: &mut Vec<Step>,
    depth: usize,
    scope: StatementScope,
    mut recovery: Option<&mut Recovery>,
) -> Result<()> {
    let stmt_start = *cursor;
    let line = line_at(stmt_start).expect("statement cursor");
    let label = line.label;
    let start = steps.len();
    let result = parse_statement_in_scope_with(
        line_at,
        cursor,
        indent,
        steps,
        depth,
        scope,
        recovery.as_deref_mut(),
    );
    match result {
        Ok(()) => {
            if let (Some(label), Some(step)) = (label, steps.get_mut(start)) {
                step.label = Some(label.to_owned());
            }
            Ok(())
        }
        Err(error) => match recovery.as_deref_mut() {
            None => Err(error),
            Some(recovery) => {
                recovery.record(&error, line.number);
                steps.truncate(start);
                // Always advance past the failed statement (and lines strictly more indented
                // than it) so enclosing block loops make progress without cascading into siblings.
                let min_next = next_sibling_or_outer(line_at, stmt_start, line.indent);
                if *cursor < min_next {
                    *cursor = min_next;
                }
                Ok(())
            }
        },
    }
}

pub(super) fn parse_reusable_statement<'arena, 'source: 'arena>(
    line_at: &impl Fn(usize) -> Option<BlockLine<'arena, 'source>>,
    cursor: &mut usize,
    indent: usize,
    steps: &mut Vec<Step>,
    depth: usize,
) -> Result<()> {
    parse_labelled_statement(
        line_at,
        cursor,
        indent,
        steps,
        depth,
        StatementScope {
            loop_depth: 0,
            reusable_program: true,
        },
    )
}

/// Statement heads that cannot name a step: a label with one of these names would read
/// like the statement it labels. This is also the source of truth for LSP
/// statement-start completion (see `statement_completion_forms`).
pub(crate) const STATEMENT_KEYWORDS: &[&str] = &[
    "accept",
    "break",
    "cancel",
    "catch",
    "cd",
    "continue",
    "define",
    "every",
    "exit",
    "fail",
    "finally",
    "for",
    "hand",
    "if",
    "inspect",
    "interactively",
    "listen",
    "otherwise",
    "pipe",
    "produce",
    "read",
    "redirect",
    "repeat",
    "return",
    "run",
    "spawn",
    "take",
    "then",
    "try",
    "until",
    "use",
    "whenever",
    "while",
    "await",
    "parallel",
    "race",
    "with",
    "on",
    "launch",
    "execute",
];

/// One LSP statement-start form, generated from the grammar the parser
/// accepts. `label` is shown and inserted; `snippet` is an LSP snippet
/// (`insertTextFormat: 2`) expanding the form with tab stops.
#[cfg(feature = "lsp")]
#[derive(Debug, Clone, Copy)]
pub(crate) struct StatementCompletionForm {
    pub label: &'static str,
    pub detail: &'static str,
    pub snippet: Option<&'static str>,
}

/// Statement-start completion forms, derived from the parser's accepted
/// syntax (see `parse_statement_in_scope`, `parse_line`, `parse_transfer`,
/// the trigger headers and `parse_process_handoff`). Keep this beside the
/// parser so the tables cannot drift from the grammar: when a new statement
/// head is accepted, `statement_completion_covers_every_keyword` fails until
/// a form is added here too.
#[cfg(feature = "lsp")]
pub(crate) fn statement_completion_forms() -> &'static [StatementCompletionForm] {
    const FORMS: &[StatementCompletionForm] = &[
        StatementCompletionForm {
            label: "accept",
            detail: "Declare a typed program input",
            snippet: Some("accept ${1:name} as ${2:text}"),
        },
        StatementCompletionForm {
            label: "break",
            detail: "Exit the innermost active loop",
            snippet: None,
        },
        StatementCompletionForm {
            label: "cancel",
            detail: "Cancel a named background job",
            snippet: Some("cancel ${1:job}"),
        },
        StatementCompletionForm {
            label: "catch",
            detail: "Catch a failure inside a try block",
            snippet: Some("catch ${1:error}\n  ${2}"),
        },
        StatementCompletionForm {
            label: "continue",
            detail: "Continue the innermost active loop",
            snippet: None,
        },
        StatementCompletionForm {
            label: "define a program named",
            detail: "Define a reusable program",
            snippet: Some("define a program named ${1:name}\n  ${2}"),
        },
        StatementCompletionForm {
            label: "every",
            detail: "Run on a time interval trigger",
            snippet: Some("every ${1:5} ${2:minutes}\n  ${3}"),
        },
        StatementCompletionForm {
            label: "execute 1",
            detail: "Language version marker, first line only",
            snippet: None,
        },
        StatementCompletionForm {
            label: "exit with status",
            detail: "Exit with an integer status",
            snippet: Some("exit with status ${1:0}"),
        },
        StatementCompletionForm {
            label: "fail with message",
            detail: "Fail with a text message",
            snippet: Some("fail with message ${1:\"reason\"}"),
        },
        StatementCompletionForm {
            label: "finally",
            detail: "Cleanup body of a try block",
            snippet: Some("finally\n  ${1}"),
        },
        StatementCompletionForm {
            label: "for each",
            detail: "Loop over a list value",
            snippet: Some("for each ${1:item} in ${2:items}\n  ${3}"),
        },
        StatementCompletionForm {
            label: "hand over to",
            detail: "Replace this script with a native command",
            snippet: Some("hand over to ${1:\"program\"}"),
        },
        StatementCompletionForm {
            label: "if",
            detail: "Branch on a value or command condition",
            snippet: Some("if ${1:value} is ${2:other}\n  ${3}"),
        },
        StatementCompletionForm {
            label: "inspect",
            detail: "Read a snapshot of a named job",
            snippet: Some("inspect ${1:job} as ${2:state}"),
        },
        StatementCompletionForm {
            label: "launch detached",
            detail: "Start an unowned native command",
            snippet: Some("launch detached ${1:\"program\"}"),
        },
        StatementCompletionForm {
            label: "listen to",
            detail: "Listen trigger for lines or applet events",
            snippet: Some("listen to ${1:stdin}\nwhenever a line arrives as ${2:message}\n  ${3}"),
        },
        StatementCompletionForm {
            label: "on exit",
            detail: "Cleanup block running on every exit path",
            snippet: Some("on exit\n  ${1}"),
        },
        StatementCompletionForm {
            label: "on interrupt",
            detail: "Cleanup block running on first interrupt",
            snippet: Some("on interrupt\n  ${1}"),
        },
        StatementCompletionForm {
            label: "on schedule",
            detail: "Run on a cron schedule trigger",
            snippet: Some("on schedule ${1:\"*/5 * * * *\"}\n  ${2}"),
        },
        StatementCompletionForm {
            label: "otherwise",
            detail: "Default branch of an if block",
            snippet: Some("otherwise\n  ${1}"),
        },
        StatementCompletionForm {
            label: "otherwise if",
            detail: "Else-if branch of an if block",
            snippet: Some("otherwise if ${1:value} is ${2:other}\n  ${3}"),
        },
        StatementCompletionForm {
            label: "parallel",
            detail: "Run independent tasks and join them",
            snippet: Some("parallel at most ${1:4} as ${2:results}\n  ${3}"),
        },
        StatementCompletionForm {
            label: "parallel for each",
            detail: "Run one task per list element",
            snippet: Some(
                "parallel for each ${1:item} in ${2:items} at most ${3:4} as ${4:results}\n  ${5}",
            ),
        },
        StatementCompletionForm {
            label: "pipe to",
            detail: "Pipe stdout into the next command",
            snippet: Some("pipe to ${1:tool}"),
        },
        StatementCompletionForm {
            label: "produce",
            detail: "Declare the program's result type",
            snippet: Some("produce ${1:text}"),
        },
        StatementCompletionForm {
            label: "race",
            detail: "Return the first successful task",
            snippet: Some("race at most ${1:4} as ${2:result}\n  ${3}"),
        },
        StatementCompletionForm {
            label: "read",
            detail: "Read a file into a binding",
            snippet: Some("read ${1:\"file\"} as ${2:content}"),
        },
        StatementCompletionForm {
            label: "read from stdin",
            detail: "Read stdin into a binding",
            snippet: Some("read from stdin as ${1:input}"),
        },
        StatementCompletionForm {
            label: "repeat",
            detail: "Repeat a body N times",
            snippet: Some("repeat ${1:3} times\n  ${2}"),
        },
        StatementCompletionForm {
            label: "return",
            detail: "Return from a reusable program",
            snippet: None,
        },
        StatementCompletionForm {
            label: "run",
            detail: "Run an applet or native command",
            snippet: Some("run ${1:tool} with ${2:parameter} ${3:value}"),
        },
        StatementCompletionForm {
            label: "run program",
            detail: "Call a reusable program",
            snippet: Some("run program ${1:name}"),
        },
        StatementCompletionForm {
            label: "run program file",
            detail: "Call another .program file",
            snippet: Some("run program file ${1:\"path.program\"}"),
        },
        StatementCompletionForm {
            label: "spawn as",
            detail: "Spawn a named background pipeline",
            snippet: Some("spawn as ${1:job}\n  run ${2:tool}"),
        },
        StatementCompletionForm {
            label: "await",
            detail: "Wait for a background job",
            snippet: Some("await ${1:job}"),
        },
        StatementCompletionForm {
            label: "take",
            detail: "Read a typed value out of JSON",
            snippet: Some("take ${1:text} at ${2:\"/pointer\"} from ${3:source} as ${4:name}"),
        },
        StatementCompletionForm {
            label: "then",
            detail: "Run after the previous statement",
            snippet: Some("then ${1:tool}"),
        },
        StatementCompletionForm {
            label: "then append to",
            detail: "Append pipeline output to a file",
            snippet: Some("then append to ${1:\"out.txt\"}"),
        },
        StatementCompletionForm {
            label: "then capture bytes as",
            detail: "Bind raw pipeline bytes",
            snippet: Some("then capture bytes as ${1:bytes}"),
        },
        StatementCompletionForm {
            label: "then encode",
            detail: "Encode a value as JSON",
            snippet: Some("then encode ${1:value} as json"),
        },
        StatementCompletionForm {
            label: "then parse json as",
            detail: "Parse pipeline output as JSON",
            snippet: Some("then parse json as ${1:data}"),
        },
        StatementCompletionForm {
            label: "then save to",
            detail: "Replace a file with pipeline output",
            snippet: Some("then save to ${1:\"out.txt\"}"),
        },
        StatementCompletionForm {
            label: "try",
            detail: "Guard a body with catch/finally",
            snippet: Some("try\n  ${1}\ncatch ${2:error}\n  ${3}\nfinally\n  ${4}"),
        },
        StatementCompletionForm {
            label: "use bytes",
            detail: "Set pipeline input from a byte binding",
            snippet: Some("use bytes ${1:payload}"),
        },
        StatementCompletionForm {
            label: "use environment",
            detail: "Set workflow environment variables",
            snippet: Some("use environment {${1:\"NAME\": \"value\"}}"),
        },
        StatementCompletionForm {
            label: "use folder",
            detail: "Set the working directory",
            snippet: Some("use folder ${1:\"work\"}"),
        },
        StatementCompletionForm {
            label: "use value",
            detail: "Set pipeline input to a value",
            snippet: Some("use value ${1:\"text\"}"),
        },
        StatementCompletionForm {
            label: "use without environment",
            detail: "Remove workflow environment variables",
            snippet: Some("use without environment [${1:\"NAME\"}]"),
        },
        StatementCompletionForm {
            label: "whenever a line arrives as",
            detail: "Listener event header binding",
            snippet: Some("whenever a line arrives as ${1:message}\n  ${2}"),
        },
        StatementCompletionForm {
            label: "while",
            detail: "Loop while a condition holds",
            snippet: Some("while ${1:ready} is ${2:value}\n  ${3}"),
        },
        StatementCompletionForm {
            label: "with temporary directory as",
            detail: "Scoped fresh private directory",
            snippet: Some("with temporary directory as ${1:scratch}\n  ${2}"),
        },
        StatementCompletionForm {
            label: "with temporary file as",
            detail: "Scoped fresh private file",
            snippet: Some("with temporary file as ${1:scratch}\n  ${2}"),
        },
    ];
    FORMS
}

/// One LSP suffix form accepted after an invocation: `label` is shown and
/// inserted, `snippet` expands the suffix with tab stops.
#[cfg(feature = "lsp")]
#[derive(Debug, Clone, Copy)]
pub(crate) struct SuffixCompletionForm {
    pub label: &'static str,
    pub detail: &'static str,
    pub snippet: Option<&'static str>,
}

/// Invocation suffixes from `parse_invocation`, `redirect_suffix`,
/// `environment_suffix`, `parse_process_handoff` and the job `await` suffixes.
///
/// The core families are listed in the canonical `suffixes` order from the
/// grammar (`as`, `and discard stderr`, `and timeout ...`,
/// `and keep status as`, `and keep result as`, `and keep secret`, `and cache`,
/// then `and retry ...`; see `suffix_kind_rank`): completion only suggests a
/// family in canonical position, and never suggests the combinations the
/// parser rejects (`and retry` with `and cache`/`and keep status`/`and keep
/// result`, `and timeout` with `and cache`, `and keep secret` without `as`,
/// `and discard stderr` for non-direct commands). Redirection and environment
/// suffixes accept any relative order and follow the core families.
#[cfg(feature = "lsp")]
pub(crate) fn invocation_suffix_forms() -> &'static [SuffixCompletionForm] {
    const FORMS: &[SuffixCompletionForm] = &[
        SuffixCompletionForm {
            label: "as",
            detail: "Bind the output to a name",
            snippet: Some("as ${1:binding}"),
        },
        SuffixCompletionForm {
            label: "and discard stderr",
            detail: "Discard stderr of a direct command",
            snippet: None,
        },
        SuffixCompletionForm {
            label: "and timeout",
            detail: "Bound this native pipeline group",
            snippet: Some("and timeout ${1:2} seconds"),
        },
        SuffixCompletionForm {
            label: "and keep status as",
            detail: "Bind the exit status",
            snippet: Some("and keep status as ${1:status}"),
        },
        SuffixCompletionForm {
            label: "and keep result as",
            detail: "Bind the execution result",
            snippet: Some("and keep result as ${1:result}"),
        },
        SuffixCompletionForm {
            label: "and keep secret",
            detail: "Mark the bound output sensitive",
            snippet: None,
        },
        SuffixCompletionForm {
            label: "and cache",
            detail: "Cache a deterministic applet call",
            snippet: None,
        },
        SuffixCompletionForm {
            label: "and retry up to",
            detail: "Retry a run command",
            snippet: Some("and retry up to ${1:3} times"),
        },
        SuffixCompletionForm {
            label: "and stdin from",
            detail: "Feed a file as stdin",
            snippet: Some("and stdin from ${1:\"input.txt\"}"),
        },
        SuffixCompletionForm {
            label: "and stderr to",
            detail: "Redirect stderr to a file",
            snippet: Some("and stderr to ${1:\"errors.txt\"}"),
        },
        SuffixCompletionForm {
            label: "and stderr appended to",
            detail: "Append stderr to a file",
            snippet: Some("and stderr appended to ${1:\"errors.txt\"}"),
        },
        SuffixCompletionForm {
            label: "and stderr merged",
            detail: "Merge stderr into stdout",
            snippet: None,
        },
        SuffixCompletionForm {
            label: "and stdout to stderr",
            detail: "Redirect stdout to stderr",
            snippet: None,
        },
        SuffixCompletionForm {
            label: "and environment",
            detail: "Set per-command environment",
            snippet: Some("and environment {${1:\"NAME\": \"value\"}}"),
        },
        SuffixCompletionForm {
            label: "and without environment",
            detail: "Remove per-command environment",
            snippet: Some("and without environment [${1:\"NAME\"}]"),
        },
        SuffixCompletionForm {
            label: "and output to",
            detail: "Detached launch output file",
            snippet: Some("and output to ${1:\"out.txt\"}"),
        },
        SuffixCompletionForm {
            label: "interactively",
            detail: "Run a top-level native command interactively",
            snippet: None,
        },
    ];
    FORMS
}

/// Value-comparison operators from `parse_condition`, for `if`/`otherwise if`/`while`.
#[cfg(feature = "lsp")]
pub(crate) fn condition_operator_forms() -> &'static [&'static str] {
    &[
        "is",
        "is not",
        "contains",
        "does not contain",
        "succeeds",
        "fails",
    ]
}

/// Value types accepted by `take` (see `parse_take_json`).
#[cfg(feature = "lsp")]
pub(crate) fn take_type_forms() -> &'static [&'static str] {
    &[
        "text",
        "integer",
        "unsigned integer",
        "usize",
        "boolean",
        "json",
        "list of text",
        "list of integer",
        "list of unsigned integer",
        "list of usize",
        "list of json",
    ]
}

/// A statement may start with `fetch:`, a label for its first step. Returns the label
/// name, or `None` for an ordinary statement.
pub(crate) fn statement_label(tokens: &[Token<'_>], number: usize) -> Result<Option<String>> {
    let Some(Token::Word(word)) = tokens.first() else {
        return Ok(None);
    };
    let Some(name) = word.strip_suffix(':') else {
        return Ok(None);
    };
    let valid = name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if !valid {
        bail!(
            "line {number}: step label {name:?} must start with a letter and use only letters, digits, _ or -"
        );
    }
    if STATEMENT_KEYWORDS.contains(&name) {
        bail!("line {number}: step label {name:?} is a keyword and cannot label a step");
    }
    if tokens.len() == 1 {
        bail!("line {number}: step label {name:?} must precede a statement");
    }
    if matches!(tokens.get(1), Some(Token::Word(next)) if next.ends_with(':')) {
        bail!("line {number}: a statement takes one step label");
    }
    Ok(Some(name.to_owned()))
}

fn parse_statement_in_scope_with<'arena, 'source: 'arena>(
    line_at: &impl Fn(usize) -> Option<BlockLine<'arena, 'source>>,
    cursor: &mut usize,
    indent: usize,
    steps: &mut Vec<Step>,
    depth: usize,
    scope: StatementScope,
    mut recovery: Option<&mut Recovery>,
) -> Result<()> {
    let line = line_at(*cursor).expect("statement cursor");
    if line.indent != indent {
        let error = anyhow!("line {}: inconsistent block indentation", line.number);
        if let Some(recovery) = recovery.as_deref_mut() {
            recovery.record(&error, line.number);
            *cursor = next_sibling_or_outer(line_at, *cursor, line.indent);
            return Ok(());
        }
        return Err(error);
    }
    if is_trigger_header(line.tokens) || is_listener_event_header(line.tokens) {
        bail!(
            "line {}: nested trigger blocks are unsupported",
            line.number
        );
    }
    if word_is(line.tokens.first(), "execute") {
        bail!(
            "line {}: the `execute N` version marker must be the first statement",
            line.number
        );
    }
    if word_is(line.tokens.first(), "define") {
        bail!(
            "line {}: reusable program definitions must be top-level",
            line.number
        );
    }
    if word_is(line.tokens.first(), "otherwise") {
        let error = anyhow!(
            "line {}: otherwise must follow a matching if body",
            line.number
        );
        if let Some(recovery) = recovery.as_deref_mut() {
            recovery.record(&error, line.number);
            *cursor += 1;
            if let Some(body_indent) = line_at(*cursor)
                .filter(|child| child.indent > indent)
                .map(|child| child.indent)
            {
                while line_at(*cursor).is_some_and(|child| child.indent > indent) {
                    parse_labelled_statement_with(
                        line_at,
                        cursor,
                        body_indent,
                        steps,
                        depth + 1,
                        scope,
                        Some(&mut *recovery),
                    )?;
                }
            }
            return Ok(());
        }
        return Err(error);
    }
    if let Some(kind) = control_flow::parse_transfer(line.tokens, scope, line.number)? {
        steps.push(Step {
            line: line.number,
            label: None,
            kind,
        });
        *cursor += 1;
        return Ok(());
    }
    if word_is(line.tokens.first(), "try") {
        return match recovery {
            None => control_flow::parse_try(line_at, cursor, indent, steps, depth, scope),
            Some(recovery) => {
                parse_try_recovering(line_at, cursor, indent, steps, depth, scope, recovery)
            }
        };
    }
    if matches!(line.tokens.first(), Some(Token::Word("catch" | "finally"))) {
        let error = anyhow!(
            "line {}: catch and finally must belong to a try block",
            line.number
        );
        if let Some(recovery) = recovery.as_deref_mut() {
            recovery.record(&error, line.number);
            *cursor += 1;
            if let Some(body_indent) = line_at(*cursor)
                .filter(|child| child.indent > indent)
                .map(|child| child.indent)
            {
                while line_at(*cursor).is_some_and(|child| child.indent > indent) {
                    parse_labelled_statement_with(
                        line_at,
                        cursor,
                        body_indent,
                        steps,
                        depth + 1,
                        scope,
                        Some(&mut *recovery),
                    )?;
                }
            }
            return Ok(());
        }
        return Err(error);
    }
    if word_is(line.tokens.first(), "with") && word_is(line.tokens.get(1), "temporary") {
        return match recovery {
            None => temp_scope::parse_temp_scope(line_at, cursor, indent, steps, depth, scope),
            Some(recovery) => {
                parse_temp_scope_recovering(line_at, cursor, indent, steps, depth, scope, recovery)
            }
        };
    }
    if matches!(
        line.tokens.first(),
        Some(Token::Word("repeat" | "for" | "while"))
    ) {
        return parse_loop_with(line_at, cursor, indent, steps, depth, scope, recovery);
    }
    if word_is(line.tokens.first(), "spawn") {
        let start = *cursor;
        let steps_before = steps.len();
        let result = jobs::parse_spawn(line_at, cursor, indent, steps);
        return match (result, recovery) {
            (Ok(()), _) => Ok(()),
            (Err(error), None) => Err(error),
            (Err(error), Some(recovery)) => {
                recovery.record(&error, line.number);
                steps.truncate(steps_before);
                let next_after_error = next_sibling_or_outer(
                    line_at,
                    *cursor,
                    line_at(*cursor).map_or(indent, |child| child.indent),
                );
                *cursor = if *cursor == start {
                    start + 1
                } else {
                    next_after_error
                };
                recover_child_invocations(line_at, cursor, indent, recovery);
                Ok(())
            }
        };
    }
    if matches!(
        line.tokens.first(),
        Some(Token::Word("inspect" | "await" | "cancel"))
    ) {
        let kind = jobs::parse_action(line.tokens)
            .map_err(|error| anyhow!("line {}: {error:#}", line.number))?;
        steps.push(Step {
            line: line.number,
            label: None,
            kind,
        });
        *cursor += 1;
        return Ok(());
    }
    if matches!(line.tokens.first(), Some(Token::Word("parallel" | "race"))) {
        if depth >= MAX_CONTROL_DEPTH {
            let error = anyhow!(
                "line {}: control nesting exceeds {MAX_CONTROL_DEPTH} levels",
                line.number
            );
            if let Some(recovery) = recovery.as_deref_mut() {
                recovery.record(&error, line.number);
                *cursor = next_sibling_or_outer(line_at, *cursor, indent);
                return Ok(());
            }
            return Err(error);
        }
        let start = *cursor;
        let steps_before = steps.len();
        let result = tasks::parse_group(line_at, cursor, indent, steps);
        return match (result, recovery) {
            (Ok(()), _) => Ok(()),
            (Err(error), None) => Err(error),
            (Err(error), Some(recovery)) => {
                recovery.record(&error, line.number);
                steps.truncate(steps_before);
                let next_after_error = next_sibling_or_outer(
                    line_at,
                    *cursor,
                    line_at(*cursor).map_or(indent, |child| child.indent),
                );
                *cursor = if *cursor == start {
                    start + 1
                } else {
                    next_after_error
                };
                recover_child_invocations(line_at, cursor, indent, recovery);
                Ok(())
            }
        };
    }
    if !word_is(line.tokens.first(), "if") {
        for kind in parse_simple_statement(line.tokens)
            .map_err(|error| anyhow!("line {}: {error:#}", line.number))?
        {
            steps.push(Step {
                line: line.number,
                label: None,
                kind,
            });
        }
        *cursor += 1;
        return Ok(());
    }
    parse_if_block_with(
        line_at, cursor, indent, steps, depth, scope, &line, recovery,
    )
}

/// After a `spawn` or task-group error in recovery mode, keep syntax-checking
/// remaining indented lines in that block so independent errors are not hidden.
fn recover_child_invocations<'arena, 'source: 'arena>(
    line_at: &impl Fn(usize) -> Option<BlockLine<'arena, 'source>>,
    cursor: &mut usize,
    parent_indent: usize,
    recovery: &mut Recovery,
) {
    while let Some(child) = line_at(*cursor).filter(|child| child.indent > parent_indent) {
        if let Err(error) =
            parse_line(child.tokens).map_err(|error| anyhow!("line {}: {error:#}", child.number))
        {
            recovery.record(&error, child.number);
        }
        *cursor = next_sibling_or_outer(line_at, *cursor, child.indent);
    }
}

/// Recovery-mode `try` / `catch` / `finally` parser that reports independent errors
/// inside every clause instead of abandoning the entire block at the first bad line.
fn parse_try_recovering<'arena, 'source: 'arena>(
    line_at: &impl Fn(usize) -> Option<BlockLine<'arena, 'source>>,
    cursor: &mut usize,
    indent: usize,
    steps: &mut Vec<Step>,
    depth: usize,
    scope: StatementScope,
    recovery: &mut Recovery,
) -> Result<()> {
    let header = line_at(*cursor).expect("try header cursor");
    if let Err(error) =
        ensure_end(header.tokens, 1).map_err(|error| anyhow!("line {}: {error}", header.number))
    {
        recovery.record(&error, header.number);
    }
    if depth >= MAX_CONTROL_DEPTH {
        recovery.record(
            &anyhow!(
                "line {}: control nesting exceeds {MAX_CONTROL_DEPTH} levels",
                header.number
            ),
            header.number,
        );
        *cursor = next_sibling_or_outer(line_at, *cursor, indent);
        return Ok(());
    }
    *cursor += 1;
    recover_clause_body(
        line_at,
        cursor,
        steps,
        indent,
        depth,
        scope,
        header.number,
        "try",
        recovery,
    )?;

    let mut has_clause = false;
    if let Some(clause) = line_at(*cursor).filter(|line| {
        line.indent == indent && matches!(line.tokens.first(), Some(Token::Word("catch")))
    }) {
        has_clause = true;
        if let Err(error) = parse_binding_identifier(clause.tokens.get(1), "catch binding")
            .and_then(|_| ensure_end(clause.tokens, 2))
            .map_err(|error| anyhow!("line {}: {error}", clause.number))
        {
            recovery.record(&error, clause.number);
        }
        *cursor += 1;
        recover_clause_body(
            line_at,
            cursor,
            steps,
            indent,
            depth,
            scope,
            clause.number,
            "catch",
            recovery,
        )?;
    }
    if let Some(clause) = line_at(*cursor).filter(|line| {
        line.indent == indent && matches!(line.tokens.first(), Some(Token::Word("finally")))
    }) {
        has_clause = true;
        if let Err(error) =
            ensure_end(clause.tokens, 1).map_err(|error| anyhow!("line {}: {error}", clause.number))
        {
            recovery.record(&error, clause.number);
        }
        *cursor += 1;
        recover_clause_body(
            line_at,
            cursor,
            steps,
            indent,
            depth,
            scope,
            clause.number,
            "finally",
            recovery,
        )?;
    }
    if !has_clause {
        recovery.record(
            &anyhow!(
                "line {}: try requires a catch or finally clause",
                header.number
            ),
            header.number,
        );
    }
    while let Some(extra) = line_at(*cursor).filter(|line| {
        line.indent == indent
            && matches!(line.tokens.first(), Some(Token::Word("catch" | "finally")))
    }) {
        recovery.record(
            &anyhow!(
                "line {}: duplicate or out-of-order try clause",
                extra.number
            ),
            extra.number,
        );
        let name = match extra.tokens.first() {
            Some(Token::Word("catch")) => "catch",
            _ => "finally",
        };
        *cursor += 1;
        recover_clause_body(
            line_at,
            cursor,
            steps,
            indent,
            depth,
            scope,
            extra.number,
            name,
            recovery,
        )?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn recover_clause_body<'arena, 'source: 'arena>(
    line_at: &impl Fn(usize) -> Option<BlockLine<'arena, 'source>>,
    cursor: &mut usize,
    steps: &mut Vec<Step>,
    indent: usize,
    depth: usize,
    scope: StatementScope,
    header_line: usize,
    name: &str,
    recovery: &mut Recovery,
) -> Result<()> {
    let body_indent = line_at(*cursor)
        .filter(|child| child.indent > indent)
        .map(|child| child.indent);
    match body_indent {
        Some(body_indent) => {
            while line_at(*cursor).is_some_and(|child| child.indent > indent) {
                parse_labelled_statement_with(
                    line_at,
                    cursor,
                    body_indent,
                    steps,
                    depth + 1,
                    scope,
                    Some(&mut *recovery),
                )?;
            }
        }
        None => {
            let next_line = line_at(*cursor).map(|child| child.number);
            if !recovery.has_dropped_child(header_line, indent, next_line) {
                recovery.record(
                    &anyhow!("line {header_line}: {name} body must contain an indented statement"),
                    header_line,
                );
            }
        }
    }
    Ok(())
}

/// Recovery-mode `with temporary file|directory as <name>` parser that keeps checking
/// sibling statements inside the scoped body after a bad line.
fn parse_temp_scope_recovering<'arena, 'source: 'arena>(
    line_at: &impl Fn(usize) -> Option<BlockLine<'arena, 'source>>,
    cursor: &mut usize,
    indent: usize,
    steps: &mut Vec<Step>,
    depth: usize,
    scope: StatementScope,
    recovery: &mut Recovery,
) -> Result<()> {
    let line = line_at(*cursor).expect("temporary scope cursor");
    if depth >= MAX_CONTROL_DEPTH {
        recovery.record(
            &anyhow!(
                "line {}: control nesting exceeds {MAX_CONTROL_DEPTH} levels",
                line.number
            ),
            line.number,
        );
        *cursor = next_sibling_or_outer(line_at, *cursor, indent);
        return Ok(());
    }
    let header_result = (|| -> Result<()> {
        if !word_is(line.tokens.get(1), "temporary") || !word_is(line.tokens.get(3), "as") {
            bail!(
                "expected `with temporary file as <name>` or `with temporary directory as <name>`"
            );
        }
        if !word_is(line.tokens.get(2), "file") && !word_is(line.tokens.get(2), "directory") {
            bail!("expected `file` or `directory` after `with temporary`");
        }
        parse_binding_identifier(line.tokens.get(4), "temporary binding")?;
        ensure_end(line.tokens, 5)?;
        Ok(())
    })()
    .map_err(|error| anyhow!("line {}: {error:#}", line.number));
    let valid_header = header_result.is_ok();
    if let Err(error) = header_result {
        recovery.record(&error, line.number);
    }
    *cursor += 1;
    let body_indent = line_at(*cursor)
        .filter(|child| child.indent > indent)
        .map(|child| child.indent);
    match body_indent {
        Some(body_indent) => {
            while line_at(*cursor).is_some_and(|child| child.indent > indent) {
                parse_labelled_statement_with(
                    line_at,
                    cursor,
                    body_indent,
                    steps,
                    depth + 1,
                    scope,
                    Some(&mut *recovery),
                )?;
            }
        }
        None => {
            let next_line = line_at(*cursor).map(|child| child.number);
            if valid_header && !recovery.has_dropped_child(line.number, indent, next_line) {
                recovery.record(
                    &anyhow!(
                        "line {}: temporary scope body must contain an indented statement",
                        line.number
                    ),
                    line.number,
                );
            }
        }
    }
    Ok(())
}

/// Recovery-mode `define a program named <name>` parser that checks every `accept`
/// and body statement independently, returning `Some` only when no error occurred
/// inside the definition.
fn parse_definition_recovering<'arena, 'source: 'arena>(
    line_at: &impl Fn(usize) -> Option<BlockLine<'arena, 'source>>,
    cursor: &mut usize,
    recovery: &mut Recovery,
) -> Result<Option<(String, crate::ast::ReusableProgram)>> {
    let errors_before = recovery.errors.len();
    let truncated_before = recovery.truncated;
    let header = line_at(*cursor).expect("definition header");
    let header_result = (|| -> Result<String> {
        for (index, expected) in ["define", "a", "program", "named"].iter().enumerate() {
            if !word_is(header.tokens.get(index), expected) {
                bail!(
                    "line {}: expected `define a program named <name>`",
                    header.number
                );
            }
        }
        let name = parse_binding_identifier(header.tokens.get(4), "program name")?;
        ensure_end(header.tokens, 5).with_context(|| format!("line {}", header.number))?;
        Ok(name)
    })();
    let name = match header_result {
        Ok(name) => Some(name),
        Err(error) => {
            recovery.record(&error, header.number);
            None
        }
    };
    *cursor += 1;
    let mut inputs = Vec::new();
    let mut steps = Vec::new();
    let scope = StatementScope {
        loop_depth: 0,
        reusable_program: true,
    };
    while let Some(line) = line_at(*cursor).filter(|line| line.indent > 0) {
        if line.indent != 2 {
            recovery.record(
                &anyhow!(
                    "line {}: reusable program body needs two spaces",
                    line.number
                ),
                line.number,
            );
            *cursor = next_sibling_or_outer(line_at, *cursor, line.indent);
            continue;
        }
        if word_is(line.tokens.first(), "accept") {
            if !steps.is_empty() {
                recovery.record(
                    &anyhow!(
                        "line {}: program inputs must precede its executable statements",
                        line.number
                    ),
                    line.number,
                );
            } else {
                match parse_input(line.tokens, line.number)
                    .with_context(|| format!("line {}", line.number))
                {
                    Ok(input) => inputs.push(input),
                    Err(error) => recovery.record(&error, line.number),
                }
            }
            *cursor += 1;
        } else {
            parse_labelled_statement_with(
                line_at,
                cursor,
                2,
                &mut steps,
                0,
                scope,
                Some(&mut *recovery),
            )?;
        }
    }
    let had_errors =
        recovery.errors.len() > errors_before || (recovery.truncated && !truncated_before);
    let next_line = line_at(*cursor).map(|line| line.number);
    if steps.is_empty() && !had_errors && !recovery.has_dropped_child(header.number, 0, next_line) {
        recovery.record(
            &anyhow!(
                "line {}: reusable program body cannot be empty",
                header.number
            ),
            header.number,
        );
        return Ok(None);
    }
    if let Some(step) = steps
        .iter()
        .skip(1)
        .find(|step| matches!(step.kind, StepKind::ReadStdin { .. }))
    {
        recovery.record(
            &anyhow!(
                "line {}: reusable stdin must be read at the start of its body",
                step.line
            ),
            step.line,
        );
    }
    if let Err(error) = crate::inputs::validate(&inputs) {
        recovery.record(&error, header.number);
    }
    if let Some(input) = inputs.iter().find(|input| input.source.is_some()) {
        recovery.record(
            &anyhow!(
                "line {}: reusable inputs must be passed explicitly; read environment or arguments in the caller",
                input.line
            ),
            input.line,
        );
    }
    let still_clean =
        recovery.errors.len() == errors_before && !(recovery.truncated && !truncated_before);
    match (name, still_clean) {
        (Some(name), true) => Ok(Some((
            name,
            crate::ast::ReusableProgram {
                inputs,
                steps,
                line: header.number,
            },
        ))),
        _ => Ok(None),
    }
}

/// Parse one `if` block whose header is `line`, starting at `*cursor`. An
/// `otherwise if` clause calls this again for the rest of its chain.
#[allow(clippy::too_many_arguments)]
fn parse_if_block_with<'arena, 'source: 'arena>(
    line_at: &impl Fn(usize) -> Option<BlockLine<'arena, 'source>>,
    cursor: &mut usize,
    indent: usize,
    steps: &mut Vec<Step>,
    depth: usize,
    scope: StatementScope,
    line: &BlockLine<'arena, 'source>,
    mut recovery: Option<&mut Recovery>,
) -> Result<()> {
    if depth >= MAX_CONTROL_DEPTH {
        let error = anyhow!(
            "line {}: conditional nesting exceeds {MAX_CONTROL_DEPTH} levels",
            line.number
        );
        if let Some(recovery) = recovery.as_deref_mut() {
            recovery.record(&error, line.number);
            *cursor = next_sibling_or_outer(line_at, *cursor, indent);
            return Ok(());
        }
        return Err(error);
    }
    let head = match parse_condition_head(line.tokens, "if")
        .map_err(|error| anyhow!("line {}: {error:#}", line.number))
    {
        Ok(head) => Some(head),
        Err(error) => match recovery.as_deref_mut() {
            None => return Err(error),
            Some(recovery) => {
                recovery.record(&error, line.number);
                None
            }
        },
    };
    let start = steps.len();
    let valid_header = head.is_some();
    if let Some(head) = head {
        let kind = match head {
            ConditionHead::Value(condition) => StepKind::If {
                condition,
                otherwise: 0,
                end: 0,
            },
            ConditionHead::Command {
                call,
                expect_success,
            } => StepKind::IfCommand {
                call,
                expect_success,
                otherwise: 0,
                end: 0,
            },
        };
        steps.push(Step {
            line: line.number,
            label: None,
            kind,
        });
    }
    *cursor += 1;
    let body_indent = line_at(*cursor)
        .filter(|child| child.indent > indent)
        .map(|child| child.indent);
    match body_indent {
        Some(body_indent) => {
            while line_at(*cursor).is_some_and(|child| child.indent > indent) {
                parse_labelled_statement_with(
                    line_at,
                    cursor,
                    body_indent,
                    steps,
                    depth + 1,
                    scope,
                    recovery.as_deref_mut(),
                )?;
            }
        }
        None => {
            let next_line = line_at(*cursor).map(|child| child.number);
            let suppressed = recovery
                .as_deref()
                .is_some_and(|recovery| recovery.has_dropped_child(line.number, indent, next_line));
            if valid_header && !suppressed {
                let error = anyhow!(
                    "line {}: if body must contain an indented statement",
                    line.number
                );
                match recovery.as_deref_mut() {
                    None => return Err(error),
                    Some(recovery) => recovery.record(&error, line.number),
                }
            }
        }
    }
    let mut alternative = None;
    if let Some(otherwise) = line_at(*cursor)
        .filter(|child| child.indent == indent && word_is(child.tokens.first(), "otherwise"))
    {
        if word_is(otherwise.tokens.get(1), "if") {
            if valid_header {
                alternative = Some(steps.len());
                // `otherwise if` puts the rest of the chain in the else branch. The
                // nested block consumes this line and its own EndIf.
                steps.push(Step {
                    line: otherwise.number,
                    label: None,
                    kind: StepKind::Otherwise { end: 0 },
                });
            }
            let nested = BlockLine {
                number: otherwise.number,
                indent: otherwise.indent,
                tokens: &otherwise.tokens[1..],
                label: None,
            };
            parse_if_block_with(
                line_at,
                cursor,
                indent,
                steps,
                depth + 1,
                scope,
                &nested,
                recovery.as_deref_mut(),
            )?;
        } else {
            if let Err(error) = ensure_end(otherwise.tokens, 1)
                .map_err(|error| anyhow!("line {}: {error}", otherwise.number))
            {
                match recovery.as_deref_mut() {
                    None => return Err(error),
                    Some(recovery) => recovery.record(&error, otherwise.number),
                }
            }
            if valid_header {
                alternative = Some(steps.len());
                steps.push(Step {
                    line: otherwise.number,
                    label: None,
                    kind: StepKind::Otherwise { end: 0 },
                });
            }
            *cursor += 1;
            match line_at(*cursor)
                .filter(|child| child.indent > indent)
                .map(|child| child.indent)
            {
                Some(otherwise_body_indent) => {
                    while line_at(*cursor).is_some_and(|child| child.indent > indent) {
                        parse_labelled_statement_with(
                            line_at,
                            cursor,
                            otherwise_body_indent,
                            steps,
                            depth + 1,
                            scope,
                            recovery.as_deref_mut(),
                        )?;
                    }
                }
                None => {
                    let next_line = line_at(*cursor).map(|child| child.number);
                    let suppressed = recovery.as_deref().is_some_and(|recovery| {
                        recovery.has_dropped_child(otherwise.number, indent, next_line)
                    });
                    if !suppressed {
                        let error = anyhow!(
                            "line {}: otherwise body must contain an indented statement",
                            otherwise.number
                        );
                        match recovery.as_deref_mut() {
                            None => return Err(error),
                            Some(recovery) => recovery.record(&error, otherwise.number),
                        }
                    }
                }
            }
        }
    }
    if valid_header {
        steps.push(Step {
            line: line.number,
            label: None,
            kind: StepKind::EndIf,
        });
        let finish = steps.len();
        match &mut steps[start].kind {
            StepKind::If { otherwise, end, .. } | StepKind::IfCommand { otherwise, end, .. } => {
                *otherwise = alternative.map_or(finish, |index| index + 1) - start;
                *end = finish - start;
            }
            _ => {}
        }
        if let Some(index) = alternative {
            steps[index].kind = StepKind::Otherwise {
                end: finish - index,
            };
        }
    }
    Ok(())
}

fn parse_condition(tokens: &[Token<'_>], keyword: &str) -> Result<Condition> {
    let mut token = 1;
    let left = parse_value(tokens, &mut token).with_context(|| format!("{keyword} left value"))?;
    let (operator, negated) = if word_is(tokens.get(token), "is") {
        token += 1;
        let negated = word_is(tokens.get(token), "not");
        token += usize::from(negated);
        (ConditionOperator::Equals, negated)
    } else if word_is(tokens.get(token), "contains") {
        token += 1;
        (ConditionOperator::Contains, false)
    } else if word_is(tokens.get(token), "does")
        && word_is(tokens.get(token + 1), "not")
        && word_is(tokens.get(token + 2), "contain")
    {
        token += 3;
        (ConditionOperator::Contains, true)
    } else {
        bail!(
            "expected `{keyword} <value> is [not] <value>` or `{keyword} <value> contains <value>`"
        );
    };
    let right =
        parse_value(tokens, &mut token).with_context(|| format!("{keyword} right value"))?;
    ensure_end(tokens, token)?;
    Ok(Condition {
        left,
        right,
        negated,
        operator,
    })
}

/// A conditional head is either a typed value comparison or one command whose
/// outcome decides the branch. The `run` keyword selects the command form.
enum ConditionHead {
    Value(Condition),
    Command {
        call: Invocation,
        expect_success: bool,
    },
}

fn parse_condition_head(tokens: &[Token<'_>], keyword: &str) -> Result<ConditionHead> {
    if !word_is(tokens.get(1), "run") {
        return Ok(ConditionHead::Value(parse_condition(tokens, keyword)?));
    }
    let expect_success = match tokens.last() {
        Some(Token::Word("succeeds")) if tokens.len() > 3 => true,
        Some(Token::Word("fails")) if tokens.len() > 3 => false,
        _ => {
            bail!("expected `{keyword} run <command> succeeds` or `{keyword} run <command> fails`")
        }
    };
    let StepKind::Invoke { call, connection } = parse_invocation(&tokens[1..tokens.len() - 1])?
    else {
        bail!("expected a command after `{keyword} run`");
    };
    forbid_retry(&call, "a command condition")?;
    forbid_timeout(&call, "a command condition")?;
    if connection != Connection::Start
        || call.binding.is_some()
        || call.status_binding.is_some()
        || call.result_binding.is_some()
        || call.cache
        || call.discard_stderr
    {
        bail!(
            "a command condition takes only an applet or quoted executable with arguments; it cannot bind, keep status or result, cache, or discard stderr"
        );
    }
    Ok(ConditionHead::Command {
        call,
        expect_success,
    })
}

fn parse_loop_with<'arena, 'source: 'arena>(
    line_at: &impl Fn(usize) -> Option<BlockLine<'arena, 'source>>,
    cursor: &mut usize,
    indent: usize,
    steps: &mut Vec<Step>,
    depth: usize,
    scope: StatementScope,
    mut recovery: Option<&mut Recovery>,
) -> Result<()> {
    let line = line_at(*cursor).expect("loop cursor");
    if depth >= MAX_CONTROL_DEPTH {
        let error = anyhow!(
            "line {}: control nesting exceeds {MAX_CONTROL_DEPTH} levels",
            line.number
        );
        if let Some(recovery) = recovery.as_deref_mut() {
            recovery.record(&error, line.number);
            *cursor = next_sibling_or_outer(line_at, *cursor, indent);
            return Ok(());
        }
        return Err(error);
    }
    let kind_result = (|| -> Result<LoopKind> {
        if word_is(line.tokens.first(), "repeat") {
            let mut token = 1;
            let count = parse_value(line.tokens, &mut token)?;
            if !word_is(line.tokens.get(token), "times") {
                bail!("expected `repeat <integer value> times`");
            }
            ensure_end(line.tokens, token + 1)?;
            Ok(LoopKind::Repeat { count })
        } else if word_is(line.tokens.first(), "for") {
            if !word_is(line.tokens.get(1), "each") || !word_is(line.tokens.get(3), "in") {
                bail!("expected `for each <name> in <text-list value>`");
            }
            let binding = parse_binding_identifier(line.tokens.get(2), "iteration binding")?;
            let mut token = 4;
            let values = parse_value(line.tokens, &mut token)?;
            ensure_end(line.tokens, token)?;
            Ok(LoopKind::ForEach { binding, values })
        } else {
            match parse_condition_head(line.tokens, "while")? {
                ConditionHead::Value(condition) => Ok(LoopKind::While { condition }),
                ConditionHead::Command {
                    call,
                    expect_success,
                } => Ok(LoopKind::WhileCommand {
                    call,
                    expect_success,
                }),
            }
        }
    })()
    .map_err(|error| anyhow!("line {}: {error:#}", line.number));
    let kind = match kind_result {
        Ok(kind) => Some(kind),
        Err(error) => match recovery.as_deref_mut() {
            None => return Err(error),
            Some(recovery) => {
                recovery.record(&error, line.number);
                None
            }
        },
    };
    let valid_header = kind.is_some();
    let start = steps.len();
    if let Some(kind) = kind {
        steps.push(Step {
            line: line.number,
            label: None,
            kind: StepKind::Loop { kind, end: 0 },
        });
    }
    *cursor += 1;
    let body_indent = line_at(*cursor)
        .filter(|child| child.indent > indent)
        .map(|child| child.indent);
    match body_indent {
        Some(body_indent) => {
            while line_at(*cursor).is_some_and(|child| child.indent > indent) {
                parse_labelled_statement_with(
                    line_at,
                    cursor,
                    body_indent,
                    steps,
                    depth + 1,
                    StatementScope {
                        loop_depth: scope.loop_depth + 1,
                        ..scope
                    },
                    recovery.as_deref_mut(),
                )?;
            }
        }
        None => {
            let next_line = line_at(*cursor).map(|child| child.number);
            let suppressed = recovery
                .as_deref()
                .is_some_and(|recovery| recovery.has_dropped_child(line.number, indent, next_line));
            if valid_header && !suppressed {
                let error = anyhow!(
                    "line {}: loop body must contain an indented statement",
                    line.number
                );
                match recovery.as_deref_mut() {
                    None => return Err(error),
                    Some(recovery) => recovery.record(&error, line.number),
                }
            }
        }
    }
    if valid_header {
        let back = steps.len() - start;
        steps.push(Step {
            line: line.number,
            label: None,
            kind: StepKind::EndLoop { back },
        });
        if let StepKind::Loop { end, .. } = &mut steps[start].kind {
            *end = back + 1;
        }
    }
    Ok(())
}

/// One statement after joining its continuation lines and raw block strings.
pub(crate) struct LogicalLine {
    pub(crate) number: usize,
    pub(crate) indent: usize,
    pub(crate) text: String,
}

/// Physical lines form statements. An open `[` or `{` continues the statement onto
/// following lines until the brackets balance. A piece ending in ` """` takes a raw
/// block up to a line holding only `"""`; the block becomes one quoted string with
/// no escape processing, so embedded programs need no backslash escaping.
pub(crate) fn logical_lines(source: &str) -> Result<Vec<LogicalLine>> {
    logical_lines_with(source, None)
}

/// `logical_lines`. With a `recovery` sink, a statement whose indentation has tabs or
/// whose text does not tokenize is recorded there and skipped (along with any lines
/// strictly more indented than it), so siblings and later statements keep being checked.
fn logical_lines_with(
    source: &str,
    mut recovery: Option<&mut Recovery>,
) -> Result<Vec<LogicalLine>> {
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);
    let physical: Vec<&str> = source.lines().collect();
    let mut statements = Vec::new();
    let mut index = 0;
    while index < physical.len() {
        let number = index + 1;
        let first = strip_comment(physical[index]);
        index += 1;
        if first.trim().is_empty() {
            continue;
        }
        let mut indent = 0;
        let mut saw_tab = false;
        for byte in first.bytes() {
            match byte {
                b' ' => indent += 1,
                b'\t' => {
                    saw_tab = true;
                    break;
                }
                _ => break,
            }
        }
        if saw_tab {
            let error = anyhow!("line {number}: tabs are not allowed for indentation");
            if let Some(recovery) = recovery.as_deref_mut() {
                recovery.record(&error, number);
                recovery.record_dropped(number, indent.max(1));
                continue;
            }
            return Err(error);
        }
        let mut text =
            match take_piece(first.trim_start_matches(' '), number, &physical, &mut index) {
                Ok(text) => text,
                Err(error) => {
                    if let Some(recovery) = recovery.as_deref_mut() {
                        recovery.record(&error, number);
                        if indent > 0 {
                            recovery.record_dropped(number, indent);
                        }
                        break;
                    }
                    return Err(error);
                }
            };
        let failure = if recovery.is_some() {
            first_piece_error(&text, number)
        } else {
            None
        };
        if let (Some(recovery), Some(error)) = (recovery.as_deref_mut(), failure) {
            recovery.record(&error, number);
            if indent > 0 {
                recovery.record_dropped(number, indent);
            }
            skip_indented_block(&physical, &mut index, indent);
            continue;
        }
        let mut object_depth = 0usize;
        let mut depth = if text.contains(['[', ']', '{', '}']) {
            bracket_delta_with_depth(&text, number, &mut object_depth)?
        } else {
            0
        };
        let mut continuation_failed = false;
        while depth > 0 {
            // At end of file the statement goes to its own parser unchanged, which
            // names the unclosed bracket with the cause for that statement.
            let Some(next) = physical.get(index) else {
                break;
            };
            index += 1;
            let next = strip_comment(next);
            if next.trim().is_empty() {
                continue;
            }
            let piece_number = index;
            let piece = match take_piece(next.trim(), piece_number, &physical, &mut index) {
                Ok(piece) => piece,
                Err(error) => {
                    if let Some(recovery) = recovery.as_deref_mut() {
                        recovery.record(&error, piece_number);
                        if indent > 0 {
                            recovery.record_dropped(number, indent);
                        }
                        continuation_failed = true;
                        break;
                    }
                    return Err(error);
                }
            };
            match bracket_delta_with_depth(&piece, piece_number, &mut object_depth) {
                Ok(delta) => depth += delta,
                Err(error) => {
                    if let Some(recovery) = recovery.as_deref_mut() {
                        recovery.record(&error, piece_number);
                        if indent > 0 {
                            recovery.record_dropped(number, indent);
                        }
                        skip_indented_block(&physical, &mut index, indent);
                        continuation_failed = true;
                        break;
                    }
                    return Err(error);
                }
            }
            text.push(' ');
            text.push_str(&piece);
        }
        if continuation_failed {
            continue;
        }
        statements.push(LogicalLine {
            number,
            indent,
            text,
        });
    }
    Ok(statements)
}

/// The error `logical_lines` and `parse_raw_with` would give for a statement's first piece
/// when it does not tokenize, with the same text as they produce.
fn first_piece_error(text: &str, number: usize) -> Option<anyhow::Error> {
    if text.contains(['[', ']', '{', '}']) {
        bracket_delta(text, number).err()
    } else {
        let mut tokens = Vec::new();
        tokenize_into(text, &mut tokens)
            .with_context(|| format!("line {number}"))
            .err()
    }
}

/// Moves `index` past the non-blank physical lines strictly more indented than `indent`.
fn skip_indented_block(physical: &[&str], index: &mut usize, indent: usize) {
    while let Some(next) = physical.get(*index) {
        let next = strip_comment(next);
        if !next.trim().is_empty() {
            let next_indent = next.bytes().take_while(|byte| *byte == b' ').count();
            if next_indent <= indent {
                break;
            }
        }
        *index += 1;
    }
}

/// Returns one piece of a statement, with a raw block replaced by its quoted text.
fn take_piece(piece: &str, number: usize, physical: &[&str], index: &mut usize) -> Result<String> {
    let trimmed = piece.trim_end();
    if !trimmed.ends_with(" \"\"\"") {
        return Ok(piece.to_owned());
    }
    let mut body = Vec::new();
    loop {
        let Some(raw) = physical.get(*index) else {
            bail!("line {number}: raw block string has no closing \"\"\" line");
        };
        *index += 1;
        if raw.trim() == "\"\"\"" {
            break;
        }
        body.push(*raw);
    }
    let quoted = serde_json::to_string(&body.join("\n")).context("encoding raw block string")?;
    Ok(format!("{}{quoted}", &trimmed[..trimmed.len() - 3]))
}

/// Net count of open brackets and braces in a statement's tokens.
fn bracket_delta(text: &str, number: usize) -> Result<i64> {
    let mut object_depth = 0usize;
    bracket_delta_with_depth(text, number, &mut object_depth)
}

/// Net count of open brackets and braces while preserving `object_depth` across
/// continuation lines of a multi-line record literal.
fn bracket_delta_with_depth(text: &str, number: usize, object_depth: &mut usize) -> Result<i64> {
    let mut tokens = Vec::new();
    tokenize_with_ranges_and_depth(text, &mut tokens, None, object_depth)
        .map_err(|error| anyhow!("line {number}: {error:#}"))?;
    Ok(tokens.iter().fold(0, |depth, token| match token {
        Token::LeftBracket | Token::LeftBrace => depth + 1,
        Token::RightBracket | Token::RightBrace => depth - 1,
        _ => depth,
    }))
}

/// The language version this build implements. Unmarked programs are this version.
pub const LANGUAGE_VERSION: u32 = 1;

/// A first statement `execute N` declares the language version it was written for.
/// Only the implemented version is accepted; other versions fail with an upgrade message.
pub(crate) fn take_language_version(statements: &mut Vec<LogicalLine>) -> Result<()> {
    let Some(first) = statements.first() else {
        return Ok(());
    };
    let words: Vec<&str> = first.text.split_ascii_whitespace().collect();
    if words.first() != Some(&"execute") {
        return Ok(());
    }
    if first.indent != 0
        || words.len() != 2
        || !words[1].bytes().all(|byte| byte.is_ascii_digit())
        || (words[1].len() > 1 && words[1].starts_with('0'))
    {
        bail!(
            "line {}: malformed language version marker; expected `execute <ASCII digits>` as the first statement",
            first.number
        );
    }
    let declared = words[1].parse::<u32>().map_err(|_| {
        anyhow!(
            "line {}: language version {:?} is outside the supported numeric range",
            first.number,
            words[1]
        )
    })?;
    if declared != LANGUAGE_VERSION {
        bail!(
            "line {}: program declares language version {declared}, but this execute implements version {LANGUAGE_VERSION}; upgrade execute or remove the marker to use version {LANGUAGE_VERSION}",
            first.number
        );
    }
    statements.remove(0);
    Ok(())
}

/// Program-level cleanup blocks. `on exit` runs on every exit path; `on interrupt` runs
/// when a first interrupt starts a drain. Both wrap the statements in try/finally.
#[derive(Clone, Copy, PartialEq, Eq)]
enum HandlerKind {
    Exit,
    Interrupt,
}

#[derive(Clone, Copy)]
struct HandlerBlock {
    kind: HandlerKind,
    /// Cursor index of the `on exit` / `on interrupt` header line.
    header: usize,
    number: usize,
    /// Cursor index just after the indented body.
    body_end: usize,
}

/// Step indices of the opening `try` for each handler, pushed before the statements.
struct HandlerOpeners {
    exit: Option<usize>,
    interrupt: Option<usize>,
    count: usize,
}

impl HandlerOpeners {
    fn push(steps: &mut Vec<Step>, blocks: &[HandlerBlock]) -> Self {
        let mut openers = Self {
            exit: None,
            interrupt: None,
            count: 0,
        };
        // The exit cleanup encloses the interrupt cleanup, so it opens first.
        for kind in [HandlerKind::Exit, HandlerKind::Interrupt] {
            let Some(block) = blocks.iter().find(|block| block.kind == kind) else {
                continue;
            };
            let index = steps.len();
            steps.push(Step {
                line: block.number,
                label: None,
                kind: StepKind::Try {
                    catch: None,
                    finally: None,
                    end: 0,
                },
            });
            match kind {
                HandlerKind::Exit => openers.exit = Some(index),
                HandlerKind::Interrupt => openers.interrupt = Some(index),
            }
            openers.count += 1;
        }
        openers
    }
}

fn program_handlers_with(
    lines: &[SourceLine],
    arena: &[Token<'_>],
    mut recovery: Option<&mut Recovery>,
) -> Result<Vec<HandlerBlock>> {
    let mut blocks: Vec<HandlerBlock> = Vec::new();
    let mut cursor = 0;
    while cursor < lines.len() {
        let line = &lines[cursor];
        let kind = if line.indent == 0 {
            match line.tokens(arena) {
                [Token::Word("on"), Token::Word("exit")] => Some(HandlerKind::Exit),
                [Token::Word("on"), Token::Word("interrupt")] => Some(HandlerKind::Interrupt),
                _ => None,
            }
        } else {
            None
        };
        let Some(kind) = kind else {
            cursor += 1;
            continue;
        };
        let label = match kind {
            HandlerKind::Exit => "on exit",
            HandlerKind::Interrupt => "on interrupt",
        };
        let mut body_end = cursor + 1;
        while body_end < lines.len() && lines[body_end].indent != 0 {
            body_end += 1;
        }
        if blocks.iter().any(|block| block.kind == kind) {
            let error = anyhow!("line {}: duplicate {label} block", line.number);
            if let Some(recovery) = recovery.as_deref_mut() {
                recovery.record(&error, line.number);
                cursor = body_end;
                continue;
            }
            return Err(error);
        }
        if body_end == cursor + 1 {
            let next_line = lines.get(cursor + 1).map(|next| next.number);
            let suppressed = recovery
                .as_deref()
                .is_some_and(|recovery| recovery.has_dropped_child(line.number, 0, next_line));
            if !suppressed {
                let error = anyhow!(
                    "line {}: {label} body must contain an indented statement",
                    line.number
                );
                if let Some(recovery) = recovery.as_deref_mut() {
                    recovery.record(&error, line.number);
                    cursor = body_end;
                    continue;
                }
                return Err(error);
            }
            cursor = body_end;
            continue;
        }
        blocks.push(HandlerBlock {
            kind,
            header: cursor,
            number: line.number,
            body_end,
        });
        cursor = body_end;
    }
    Ok(blocks)
}

/// Appends each handler after the statements: interrupt cleanup first (it sits inside the
/// exit cleanup), then the exit cleanup. Indices are relative to each opening `try`.
fn emit_handler_blocks_with<'arena, 'source: 'arena>(
    line_at: &impl Fn(usize) -> Option<BlockLine<'arena, 'source>>,
    blocks: &[HandlerBlock],
    openers: &HandlerOpeners,
    steps: &mut Vec<Step>,
    mut recovery: Option<&mut Recovery>,
) -> Result<()> {
    for kind in [HandlerKind::Interrupt, HandlerKind::Exit] {
        let Some(block) = blocks.iter().find(|block| block.kind == kind) else {
            continue;
        };
        let opener = match kind {
            HandlerKind::Exit => openers.exit,
            HandlerKind::Interrupt => openers.interrupt,
        };
        let Some(opener) = opener else {
            continue;
        };
        let finally = steps.len();
        steps.push(Step {
            line: block.number,
            label: None,
            kind: StepKind::Finally,
        });
        let guard = (kind == HandlerKind::Interrupt).then_some(steps.len());
        if guard.is_some() {
            steps.push(Step {
                line: block.number,
                label: None,
                kind: StepKind::OnInterrupt { end: 0 },
            });
        }
        let mut cursor = block.header + 1;
        let indent = line_at(cursor).map_or(0, |line| line.indent);
        while cursor < block.body_end {
            parse_labelled_statement_with(
                line_at,
                &mut cursor,
                indent,
                steps,
                0,
                StatementScope::default(),
                recovery.as_deref_mut(),
            )?;
        }
        if let Some(guard) = guard {
            let target = steps.len();
            if let StepKind::OnInterrupt { end } = &mut steps[guard].kind {
                *end = target - guard;
            }
        }
        steps.push(Step {
            line: block.number,
            label: None,
            kind: StepKind::EndTry,
        });
        let end = steps.len();
        if let StepKind::Try {
            finally: finally_slot,
            end: end_slot,
            ..
        } = &mut steps[opener].kind
        {
            *finally_slot = Some(finally - opener);
            *end_slot = end - opener;
        }
    }
    Ok(())
}

/// A parsed program before lowering. Its file-call operands are still unresolved.
pub(crate) struct RawProgram {
    pub(crate) inputs: Vec<InputDeclaration>,
    pub(crate) output: Option<OutputDeclaration>,
    pub(crate) steps: Vec<Step>,
    pub(crate) trigger: Option<Trigger>,
    pub(crate) definitions: BTreeMap<String, crate::ast::ReusableProgram>,
}

/// Definition key prefix for `run program file "PATH"`. Program names are
/// identifiers, so a file key cannot collide with a same-file definition.
pub(crate) const PROGRAM_FILE_PREFIX: &str = "file:";

/// Parse the line-oriented workflow language into its AST.
pub fn parse(source: &str) -> Result<Program> {
    lower(parse_raw(source)?)
}

/// Expand same-file program calls and produce the executable program.
pub(crate) fn lower(raw: RawProgram) -> Result<Program> {
    let output = raw.output;
    let mut program = reusable::finish(raw.inputs, raw.steps, raw.trigger, raw.definitions)?;
    program.output = output;
    Ok(program)
}

/// Syntax errors found by `parse_collecting_errors`, in the order the parser meets them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    /// The line the error names (its `line N:` prefix), or the top-level statement's line.
    pub line: Option<usize>,
    /// The error text, exactly as `parse` returns it (`{:#}` form).
    pub message: String,
}

impl ParseError {
    fn from_error(error: &anyhow::Error, fallback_line: Option<usize>) -> Self {
        let message = format!("{error:#}");
        let line = message_line(&message).or(fallback_line);
        Self { line, message }
    }
}

/// The number after the first `line N:` in an error message.
fn message_line(message: &str) -> Option<usize> {
    message.match_indices("line ").find_map(|(index, _)| {
        let rest = &message[index + "line ".len()..];
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        (digits > 0 && rest[digits..].starts_with(':'))
            .then(|| rest[..digits].parse().ok())
            .flatten()
    })
}

/// Upper bound on the errors `parse_collecting_errors` keeps. Errors beyond it are
/// dropped and the report says so.
pub const MAX_COLLECTED_ERRORS: usize = 20_000;

/// Syntax errors gathered while parsing with recovery enabled.
#[derive(Default)]
struct Recovery {
    errors: Vec<ParseError>,
    truncated: bool,
    /// `(line_number, indent)` for lines dropped during lexing/label checks.
    /// Prevents an enclosing block header from emitting a cascade "body must
    /// contain an indented statement" error when its only child was dropped.
    dropped_indented: Vec<(usize, usize)>,
}

impl Recovery {
    fn record(&mut self, error: &anyhow::Error, fallback_line: usize) {
        if self.errors.len() >= MAX_COLLECTED_ERRORS {
            self.truncated = true;
        } else {
            self.errors
                .push(ParseError::from_error(error, Some(fallback_line)));
        }
    }

    fn record_dropped(&mut self, line: usize, indent: usize) {
        self.dropped_indented.push((line, indent));
    }

    fn has_dropped_child(
        &self,
        header_line: usize,
        header_indent: usize,
        next_line: Option<usize>,
    ) -> bool {
        let start = self
            .dropped_indented
            .partition_point(|&(line, _)| line <= header_line);
        for &(line, indent) in &self.dropped_indented[start..] {
            if next_line.is_some_and(|end| line >= end) {
                break;
            }
            if indent > header_indent {
                return true;
            }
        }
        false
    }
}

/// Whether no recovered error has been recorded (always true without recovery).
fn no_recovered_errors(recovery: &Option<&mut Recovery>) -> bool {
    recovery
        .as_deref()
        .is_none_or(|recovery| recovery.errors.is_empty() && !recovery.truncated)
}

/// The first top-level line after `start`: where the failed statement's block ends.
fn next_top_level(lines: &[SourceLine], start: usize) -> usize {
    lines
        .iter()
        .enumerate()
        .skip(start + 1)
        .find(|(_, line)| line.indent == 0)
        .map_or(lines.len(), |(index, _)| index)
}

/// The first line strictly after `start` whose indentation is at most `indent`.
fn next_sibling_or_outer<'arena, 'source: 'arena>(
    line_at: &impl Fn(usize) -> Option<BlockLine<'arena, 'source>>,
    start: usize,
    indent: usize,
) -> usize {
    let mut index = start + 1;
    while let Some(line) = line_at(index) {
        if line.indent <= indent {
            break;
        }
        index += 1;
    }
    index
}

fn push_collected(errors: &mut Vec<ParseError>, truncated: &mut bool, error: ParseError) {
    if errors.len() >= MAX_COLLECTED_ERRORS {
        *truncated = true;
    } else {
        errors.push(error);
    }
}

/// Collect independent duplicate step labels and undefined program calls before
/// `lower(raw)` consumes `raw`, so a failing `lower` still reports them all.
fn collect_static_lower_errors(raw: &RawProgram) -> Vec<ParseError> {
    let mut found = Vec::new();
    let mut check_labels = |steps: &[Step]| {
        let mut seen = std::collections::BTreeSet::new();
        for step in steps {
            if let Some(label) = &step.label {
                if !seen.insert(label.as_str()) {
                    found.push(ParseError {
                        line: Some(step.line),
                        message: format!("line {}: duplicate step label {label:?}", step.line),
                    });
                }
            }
        }
    };
    check_labels(&raw.steps);
    for definition in raw.definitions.values() {
        check_labels(&definition.steps);
    }

    let mut check_calls = |steps: &[Step]| {
        for step in steps {
            if let StepKind::CallProgram { call, .. } = &step.kind {
                if !raw.definitions.contains_key(&call.operation) {
                    let message =
                        match crate::program_files::file_key_display_path(&call.operation) {
                            Some(path) => format!(
                                "line {}: `run program file {path:?}` needs the program loaded from its file",
                                step.line
                            ),
                            None => format!(
                                "line {}: undefined program {:?}",
                                step.line, call.operation
                            ),
                        };
                    found.push(ParseError {
                        line: Some(step.line),
                        message,
                    });
                }
            }
        }
    };
    check_calls(&raw.steps);
    for definition in raw.definitions.values() {
        check_calls(&definition.steps);
    }
    found
}

/// Result of `parse_collecting_errors`.
pub struct ParseReport {
    /// The program. Present only when `errors` is empty.
    pub program: Option<Program>,
    /// Every syntax error found, in source order. When a source has no unterminated quote,
    /// the first one is the error `parse` returns for it.
    pub errors: Vec<ParseError>,
    /// True when more errors were found than `MAX_COLLECTED_ERRORS`, and the rest were dropped.
    pub truncated: bool,
}

/// Parse and keep going after bad statements at top level and inside blocks
/// (`if`/`otherwise`, loops, `try`/`catch`/`finally`, `with temporary`, `define`,
/// handlers, triggers, `spawn`, and task groups), so that several independent
/// syntax errors are reported in one pass. When lowering fails after a clean parse,
/// independent duplicate step labels and undefined program calls are also reported.
pub fn parse_collecting_errors(source: &str) -> ParseReport {
    let mut recovery = Recovery::default();
    let parsed = parse_raw_with(source, Some(&mut recovery));
    let Recovery {
        mut errors,
        mut truncated,
        dropped_indented: _,
    } = recovery;
    let program = match parsed {
        Ok(raw) if errors.is_empty() && !truncated => {
            let static_lower_errors = collect_static_lower_errors(&raw);
            match lower(raw) {
                Ok(program) => Some(program),
                Err(error) => {
                    let first = ParseError::from_error(&error, None);
                    let first_message = first.message.clone();
                    push_collected(&mut errors, &mut truncated, first);
                    for extra in static_lower_errors {
                        if extra.message != first_message {
                            push_collected(&mut errors, &mut truncated, extra);
                        }
                    }
                    return ParseReport {
                        program: None,
                        errors,
                        truncated,
                    };
                }
            }
        }
        Ok(_) => None,
        Err(error) => {
            push_collected(
                &mut errors,
                &mut truncated,
                ParseError::from_error(&error, None),
            );
            None
        }
    };
    // Line-splitting errors are recorded before statement errors; report them in source order.
    errors.sort_by_key(|error| error.line.unwrap_or(usize::MAX));
    ParseReport {
        program,
        errors,
        truncated,
    }
}

/// Parse one source text without lowering it.
pub(crate) fn parse_raw(source: &str) -> Result<RawProgram> {
    parse_raw_with(source, None)
}

/// Parse one source text without lowering it. With a `recovery` sink, failing
/// statements (top-level and inside blocks) are recorded there and skipped. The
/// caller must then discard the returned program whenever the sink holds errors.
fn parse_raw_with(source: &str, mut recovery: Option<&mut Recovery>) -> Result<RawProgram> {
    let mut statements = logical_lines_with(source, recovery.as_deref_mut())?;
    if let Err(error) = take_language_version(&mut statements) {
        match recovery.as_deref_mut() {
            None => return Err(error),
            Some(recovery) => {
                let line = statements.first().map_or(1, |first| first.number);
                recovery.record(&error, line);
                if !statements.is_empty() {
                    statements.remove(0);
                }
            }
        }
    }
    let mut definitions = BTreeMap::new();
    let mut inputs = Vec::new();
    let mut output: Option<OutputDeclaration> = None;
    let mut steps: Vec<Step> = Vec::new();
    let mut token_arena = Vec::new();
    let mut lines = Vec::new();
    for statement in &statements {
        let token_start = token_arena.len();
        if let Err(error) = tokenize_into(&statement.text, &mut token_arena)
            .with_context(|| format!("line {}", statement.number))
        {
            match recovery.as_deref_mut() {
                None => return Err(error),
                Some(recovery) => {
                    recovery.record(&error, statement.number);
                    if statement.indent > 0 {
                        recovery.record_dropped(statement.number, statement.indent);
                    }
                    token_arena.truncate(token_start);
                    continue;
                }
            }
        }
        let mut token_range = token_start..token_arena.len();
        if token_range.is_empty() {
            continue;
        }
        let label = match statement_label(&token_arena[token_range.clone()], statement.number) {
            Ok(label) => label,
            Err(error) => match recovery.as_deref_mut() {
                None => return Err(error),
                Some(recovery) => {
                    recovery.record(&error, statement.number);
                    if statement.indent > 0 {
                        recovery.record_dropped(statement.number, statement.indent);
                    }
                    continue;
                }
            },
        };
        if label.is_some() {
            token_range.start += 1;
            // Declarations, triggers and clauses are not steps, so they cannot be labelled.
            if [
                "accept",
                "produce",
                "define",
                "every",
                "on",
                "listen",
                "whenever",
                "otherwise",
                "catch",
                "finally",
            ]
            .iter()
            .any(|word| word_is(token_arena.get(token_range.start), word))
            {
                let error = anyhow!(
                    "line {}: a step label cannot precede a declaration, trigger, or clause",
                    statement.number
                );
                match recovery.as_deref_mut() {
                    None => return Err(error),
                    Some(recovery) => {
                        recovery.record(&error, statement.number);
                        if statement.indent > 0 {
                            recovery.record_dropped(statement.number, statement.indent);
                        }
                        continue;
                    }
                }
            }
        }
        lines.push(SourceLine {
            number: statement.number,
            indent: statement.indent,
            token_range,
            label,
        });
    }
    if let Some(recovery) = recovery.as_deref_mut() {
        recovery.dropped_indented.sort_unstable();
    }

    let block_line = |index| {
        lines.get(index).map(|line: &SourceLine| BlockLine {
            number: line.number,
            indent: line.indent,
            tokens: line.tokens(&token_arena),
            label: line.label.as_deref(),
        })
    };
    let handlers = program_handlers_with(&lines, &token_arena, recovery.as_deref_mut())?;
    if let Some(line) = lines.iter().find(|line| {
        line.indent == 0 && !handlers.is_empty() && is_trigger_header(line.tokens(&token_arena))
    }) {
        let error = anyhow!(
            "line {}: on exit and on interrupt apply to one-shot programs, not triggers",
            line.number
        );
        match recovery.as_deref_mut() {
            None => return Err(error),
            Some(recovery) => recovery.record(&error, line.number),
        }
    }
    let openers = HandlerOpeners::push(&mut steps, &handlers);
    let mut cursor = 0;
    // A failing top-level statement either ends the pass (no recovery sink) or is
    // recorded, its partial steps dropped, and the pass resumes after its block.
    macro_rules! skip_item {
        ($start:expr, $steps_before:expr, $error:expr) => {{
            let error: anyhow::Error = $error;
            match recovery.as_deref_mut() {
                None => return Err(error),
                Some(recovery) => {
                    recovery.record(&error, lines[$start].number);
                    steps.truncate($steps_before);
                    cursor = next_top_level(&lines, $start);
                    continue;
                }
            }
        }};
    }
    macro_rules! recover_item {
        ($start:expr, $steps_before:expr, $result:expr) => {
            match $result {
                Ok(value) => value,
                Err(error) => skip_item!($start, $steps_before, error),
            }
        };
    }
    while cursor < lines.len() {
        if let Some(block) = handlers.iter().find(|block| block.header == cursor) {
            cursor = block.body_end;
            continue;
        }
        let start = cursor;
        let steps_before = steps.len();
        let line = &lines[cursor];
        let line_tokens = line.tokens(&token_arena);
        if line.indent != 0 {
            skip_item!(
                start,
                steps_before,
                anyhow!(
                    "line {}: unexpected indentation outside a trigger body",
                    line.number
                )
            );
        }
        if word_is(line_tokens.first(), "define") {
            if steps.len() > openers.count {
                let error = anyhow!(
                    "line {}: program definitions must precede executable statements",
                    line.number
                );
                match recovery.as_deref_mut() {
                    None => return Err(error),
                    Some(recovery) => {
                        recovery.record(&error, line.number);
                        let _ = parse_definition_recovering(&block_line, &mut cursor, recovery);
                        continue;
                    }
                }
            }
            let parsed = match recovery.as_deref_mut() {
                None => reusable::parse_definition(&block_line, &mut cursor).map(Some),
                Some(recovery) => parse_definition_recovering(&block_line, &mut cursor, recovery),
            };
            let Some((name, definition)) = (match parsed {
                Ok(value) => value,
                Err(error) => skip_item!(start, steps_before, error),
            }) else {
                continue;
            };
            if definitions.insert(name.clone(), definition).is_some() {
                skip_item!(
                    start,
                    steps_before,
                    anyhow!("line {}: duplicate program {name:?}", line.number)
                );
            }
            continue;
        }
        if word_is(line_tokens.first(), "accept") {
            if steps.len() > openers.count {
                skip_item!(
                    start,
                    steps_before,
                    anyhow!(
                        "line {}: input declarations must precede executable statements",
                        line.number
                    )
                );
            }
            let input = recover_item!(
                start,
                steps_before,
                parse_input(line_tokens, line.number)
                    .map_err(|error| anyhow!("line {}: {error:#}", line.number))
            );
            inputs.push(input);
            cursor += 1;
            continue;
        }
        if word_is(line_tokens.first(), "produce") {
            if steps.len() > openers.count {
                skip_item!(
                    start,
                    steps_before,
                    anyhow!(
                        "line {}: the output declaration must precede executable statements",
                        line.number
                    )
                );
            }
            if let Some(first) = &output {
                skip_item!(
                    start,
                    steps_before,
                    anyhow!(
                        "line {}: a program declares one output, and line {} already declares it",
                        line.number,
                        first.line
                    )
                );
            }
            output = Some(recover_item!(
                start,
                steps_before,
                parse_output(line_tokens, line.number)
                    .map_err(|error| anyhow!("line {}: {error:#}", line.number))
            ));
            cursor += 1;
            continue;
        }
        if is_trigger_header(line_tokens) {
            if steps.iter().any(|step| !is_trigger_setup(&step.kind)) {
                skip_item!(
                    start,
                    steps_before,
                    anyhow!(
                        "line {}: a trigger must follow only initial folder setup",
                        line.number
                    )
                );
            }
            let (trigger, body_start) = recover_item!(
                start,
                steps_before,
                parse_trigger_header(&lines, &token_arena, cursor)
            );
            let first_body = match lines.get(body_start) {
                Some(body) => body,
                None => {
                    let suppressed = recovery
                        .as_deref()
                        .is_some_and(|recovery| recovery.has_dropped_child(line.number, 0, None));
                    if suppressed {
                        cursor = body_start;
                        continue;
                    }
                    skip_item!(
                        start,
                        steps_before,
                        anyhow!(
                            "line {}: trigger body must contain at least one indented statement",
                            line.number
                        )
                    );
                }
            };
            if first_body.indent == 0 {
                let suppressed = recovery.as_deref().is_some_and(|recovery| {
                    recovery.has_dropped_child(line.number, 0, Some(first_body.number))
                });
                if suppressed {
                    cursor = body_start;
                    continue;
                }
                skip_item!(
                    start,
                    steps_before,
                    anyhow!("line {}: trigger body must be indented", first_body.number)
                );
            }
            let body_indent = first_body.indent;
            cursor = body_start;
            let errors_before_body = recovery.as_deref().map_or(0, |r| r.errors.len());
            let truncated_before_body = recovery.as_deref().is_some_and(|r| r.truncated);
            let mut body_steps = Vec::new();
            while let Some(body_line) = lines.get(cursor) {
                if body_line.indent == 0 {
                    break;
                }
                let body_tokens = body_line.tokens(&token_arena);
                if is_trigger_header(body_tokens) || is_listener_event_header(body_tokens) {
                    let error = anyhow!(
                        "line {}: nested trigger blocks are unsupported",
                        body_line.number
                    );
                    match recovery.as_deref_mut() {
                        None => return Err(error),
                        Some(recovery) => {
                            recovery.record(&error, body_line.number);
                            cursor = next_sibling_or_outer(&block_line, cursor, body_line.indent);
                            continue;
                        }
                    }
                }
                let result = parse_labelled_statement_with(
                    &block_line,
                    &mut cursor,
                    body_indent,
                    &mut body_steps,
                    0,
                    StatementScope::default(),
                    recovery.as_deref_mut(),
                );
                if let Err(error) = result {
                    skip_item!(start, steps_before, error);
                }
            }
            let body_had_errors = recovery.as_deref().is_some_and(|r| {
                r.errors.len() > errors_before_body || (r.truncated && !truncated_before_body)
            });
            if body_steps.is_empty() && !body_had_errors {
                skip_item!(
                    start,
                    steps_before,
                    anyhow!(
                        "line {}: trigger body must contain at least one indented statement",
                        first_body.number
                    )
                );
            }
            steps.extend(body_steps);
            if let Some(extra) = lines.get(cursor) {
                let error = anyhow!(
                    "line {}: statements after the trigger body are unsupported",
                    extra.number
                );
                match recovery.as_deref_mut() {
                    None => return Err(error),
                    Some(recovery) => {
                        recovery.record(&error, extra.number);
                        continue;
                    }
                }
            }
            if !no_recovered_errors(&recovery) {
                break;
            }
            crate::inputs::validate(&inputs)?;
            return Ok(RawProgram {
                inputs,
                output,
                steps,
                trigger: Some(trigger),
                definitions,
            });
        }
        if is_listener_event_header(line_tokens) {
            skip_item!(
                start,
                steps_before,
                anyhow!(
                    "line {}: listener event header must follow `listen to ...`",
                    line.number
                )
            );
        }
        recover_item!(
            start,
            steps_before,
            parse_labelled_statement_with(
                &block_line,
                &mut cursor,
                0,
                &mut steps,
                0,
                StatementScope::default(),
                recovery.as_deref_mut(),
            )
        );
    }
    if let Some(first) = handlers.first() {
        if steps.len() == openers.count && no_recovered_errors(&recovery) {
            let error = anyhow!(
                "line {}: on exit and on interrupt need at least one statement to wrap",
                first.number
            );
            match recovery.as_deref_mut() {
                None => return Err(error),
                Some(recovery) => recovery.record(&error, first.number),
            }
        }
        emit_handler_blocks_with(
            &block_line,
            &handlers,
            &openers,
            &mut steps,
            recovery.as_deref_mut(),
        )?;
    }
    if !no_recovered_errors(&recovery) {
        return Ok(RawProgram {
            inputs,
            output,
            steps,
            trigger: None,
            definitions,
        });
    }

    crate::inputs::validate(&inputs)?;
    Ok(RawProgram {
        inputs,
        output,
        steps,
        trigger: None,
        definitions,
    })
}

/// The quoted long name of a flag or option, then an optional `alias "-x"`. The
/// spelling rules are checked where inputs are validated.
fn parse_flag_spelling(
    tokens: &[Token<'_>],
    cursor: &mut usize,
) -> Result<(String, Option<String>)> {
    let Some(Token::String(name)) = tokens.get(*cursor) else {
        bail!("a flag or option must be followed by a quoted name, for example \"--verbose\"");
    };
    *cursor += 1;
    let alias = if word_is(tokens.get(*cursor), "alias") {
        *cursor += 1;
        let Some(Token::String(alias)) = tokens.get(*cursor) else {
            bail!("`alias` must be followed by a quoted short name, for example \"-v\"");
        };
        *cursor += 1;
        Some(alias.clone().into_owned())
    } else {
        None
    };
    Ok((name.clone().into_owned(), alias))
}

/// An optional `or [public] environment "NAME"` fallback after a flag or option.
fn parse_optional_env_fallback(
    tokens: &[Token<'_>],
    cursor: &mut usize,
    public: &mut bool,
) -> Result<Option<String>> {
    if !word_is(tokens.get(*cursor), "or") {
        return Ok(None);
    }
    *cursor += 1;
    if word_is(tokens.get(*cursor), "public") && word_is(tokens.get(*cursor + 1), "environment") {
        *public = true;
        *cursor += 2;
    } else if word_is(tokens.get(*cursor), "environment") {
        *cursor += 1;
    } else {
        bail!(
            "`or` after a flag or option must be followed by `environment \"NAME\"` or `public environment \"NAME\"`"
        );
    }
    let value = parse_value(tokens, cursor).context("environment name")?;
    let Value::String(name) = value else {
        bail!("environment name must be a quoted literal");
    };
    Ok(Some(name))
}

fn parse_input(tokens: &[Token<'_>], line: usize) -> Result<InputDeclaration> {
    let name = parse_binding_identifier(tokens.get(1), "input name")?;
    if !word_is(tokens.get(2), "as") {
        bail!(
            "expected `accept <name> as <text|integer|boolean|list of text|list of integer|list of json|json>`"
        );
    }
    let Some((kind, mut cursor)) = parse_type_words(tokens, 3) else {
        bail!(
            "input type must be text, integer, boolean, list of text, list of integer, list of json, or json"
        )
    };
    let schema_path = if word_is(tokens.get(cursor), "matching") {
        if kind != InputType::Json {
            bail!("`matching` applies only to json inputs");
        }
        cursor += 1;
        let Some(Token::String(path)) = tokens.get(cursor) else {
            bail!("`matching` must be followed by a quoted schema path");
        };
        if path.is_empty() || path.contains('\0') {
            bail!("the schema path must be nonempty and contain no NUL bytes");
        }
        cursor += 1;
        Some(path.clone().into_owned())
    } else {
        None
    };
    let choices = if word_is(tokens.get(cursor), "one") && word_is(tokens.get(cursor + 1), "of") {
        if kind != InputType::Text {
            bail!("`one of` applies only to text inputs");
        }
        cursor += 2;
        Some(parse_choices(tokens, &mut cursor)?)
    } else {
        None
    };
    let mut public = false;
    let source = if word_is(tokens.get(cursor), "from") {
        cursor += 1;
        let source = match tokens.get(cursor) {
            Some(Token::Word("public")) if word_is(tokens.get(cursor + 1), "environment") => {
                public = true;
                cursor += 2;
                let value = parse_value(tokens, &mut cursor).context("environment name")?;
                let Value::String(name) = value else {
                    bail!("environment name must be a quoted literal");
                };
                InputSource::Environment(name)
            }
            Some(Token::Word("environment")) => {
                cursor += 1;
                let value = parse_value(tokens, &mut cursor).context("environment name")?;
                let Value::String(name) = value else {
                    bail!("environment name must be a quoted literal");
                };
                InputSource::Environment(name)
            }
            Some(Token::Word("argument")) => {
                cursor += 1;
                let value = parse_value(tokens, &mut cursor).context("argument position")?;
                let Value::Integer(position) = value else {
                    bail!("argument position must be a positive integer");
                };
                let position = usize::try_from(position)
                    .ok()
                    .filter(|position| (1..=1_000_000).contains(position))
                    .context("argument position must be between 1 and 1000000")?;
                InputSource::Argument(position)
            }
            Some(Token::Word("arguments")) => {
                cursor += 1;
                InputSource::Arguments
            }
            Some(Token::Word("program")) if word_is(tokens.get(cursor + 1), "directory") => {
                cursor += 2;
                InputSource::ProgramDirectory
            }
            Some(Token::Word("program")) if word_is(tokens.get(cursor + 1), "path") => {
                cursor += 2;
                InputSource::ProgramPath
            }
            Some(Token::Word("prompt")) => {
                cursor += 1;
                let Some(Token::String(question)) = tokens.get(cursor) else {
                    bail!("`from prompt` must be followed by a quoted question");
                };
                cursor += 1;
                InputSource::Prompt {
                    question: question.clone().into_owned(),
                    secret: false,
                }
            }
            Some(Token::Word("secret")) if word_is(tokens.get(cursor + 1), "prompt") => {
                cursor += 2;
                let Some(Token::String(question)) = tokens.get(cursor) else {
                    bail!("`from secret prompt` must be followed by a quoted question");
                };
                cursor += 1;
                InputSource::Prompt {
                    question: question.clone().into_owned(),
                    secret: true,
                }
            }
            Some(Token::Word("flag")) => {
                cursor += 1;
                let (name, alias) = parse_flag_spelling(tokens, &mut cursor)?;
                let env = parse_optional_env_fallback(tokens, &mut cursor, &mut public)?;
                InputSource::Flag { name, alias, env }
            }
            Some(Token::Word("option")) => {
                cursor += 1;
                let (name, alias) = parse_flag_spelling(tokens, &mut cursor)?;
                let env = parse_optional_env_fallback(tokens, &mut cursor, &mut public)?;
                InputSource::Option { name, alias, env }
            }
            _ => bail!(
                "input source must be environment, argument, arguments, program directory, program path, prompt, flag, or option"
            ),
        };
        if matches!(
            source,
            InputSource::ProgramDirectory | InputSource::ProgramPath
        ) && kind != InputType::Text
        {
            bail!("program location inputs must be text");
        }
        if let InputSource::Prompt { question, secret } = &source {
            if question.is_empty() || question.contains('\0') {
                bail!("the prompt question must be nonempty and contain no NUL bytes");
            }
            // A choice error would quote the answer, so a secret answer has no choices.
            if *secret && (kind != InputType::Text || choices.is_some()) {
                bail!("a secret prompt must be a text input without `one of`");
            }
        }
        Some(source)
    } else {
        None
    };
    // `with default V` and `described as "TEXT"` may appear in either order, once each.
    let mut default = None;
    let mut description = None;
    while cursor < tokens.len() {
        if word_is(tokens.get(cursor), "with") && word_is(tokens.get(cursor + 1), "default") {
            if default.is_some() {
                bail!("input declares its default more than once");
            }
            cursor += 2;
            default = Some(parse_value(tokens, &mut cursor).context("input default")?);
        } else if word_is(tokens.get(cursor), "described") && word_is(tokens.get(cursor + 1), "as")
        {
            if description.is_some() {
                bail!("input declares its description more than once");
            }
            description = Some(parse_description(tokens, &mut cursor)?);
        } else {
            break;
        }
    }
    ensure_end(tokens, cursor)?;
    if matches!(
        source,
        Some(InputSource::ProgramDirectory | InputSource::ProgramPath)
    ) && default.is_some()
    {
        bail!(
            "program location inputs take their value from the program file and cannot declare a default"
        );
    }
    if let (Some(choices), Some(Value::String(value))) = (&choices, &default) {
        if !choices.contains(value) {
            bail!(
                "input {name:?} default {value:?} is not one of the allowed values {}",
                quoted_list(choices)
            );
        }
    }
    Ok(InputDeclaration {
        name,
        kind,
        default,
        source,
        public,
        line,
        description,
        choices,
        schema_path,
    })
}

/// The type words that `accept` and `produce` share, read from `start`: `text`,
/// `path`, `file`, `directory`, `integer`, `boolean`, `json`, `list of text`,
/// `list of integer` and `list of json`. `produce` refuses the path words itself.
/// Returns the type and the cursor after it, or `None` when no such type starts there.
fn parse_type_words(tokens: &[Token<'_>], start: usize) -> Option<(InputType, usize)> {
    match tokens.get(start) {
        Some(Token::Word("text")) => Some((InputType::Text, start + 1)),
        Some(Token::Word("path")) => Some((InputType::Path, start + 1)),
        Some(Token::Word("file")) => Some((InputType::File, start + 1)),
        Some(Token::Word("directory")) => Some((InputType::Directory, start + 1)),
        Some(Token::Word("integer")) => Some((InputType::Integer, start + 1)),
        Some(Token::Word("boolean")) => Some((InputType::Boolean, start + 1)),
        Some(Token::Word("json")) => Some((InputType::Json, start + 1)),
        Some(Token::Word("list")) if word_is(tokens.get(start + 1), "of") => {
            match tokens.get(start + 2) {
                Some(Token::Word("text")) => Some((InputType::TextList, start + 3)),
                Some(Token::Word("integer")) => Some((InputType::IntegerList, start + 3)),
                Some(Token::Word("json")) => Some((InputType::JsonList, start + 3)),
                _ => None,
            }
        }
        _ => None,
    }
}

/// `described as "TEXT"` at `cursor`; the caller has checked that `described as`
/// starts there. Advances `cursor` past the quoted text.
fn parse_description(tokens: &[Token<'_>], cursor: &mut usize) -> Result<String> {
    let Some(Token::String(text)) = tokens.get(*cursor + 2) else {
        bail!("`described as` must be followed by a quoted description");
    };
    *cursor += 3;
    Ok(text.clone().into_owned())
}

/// `produce TYPE [matching "PATH"] [one of [...]] [described as "TEXT"]`. The types
/// are the subset of the shared type words this release accepts for a result, plus
/// `none`. Lists of integers or JSON, bytes, and field-list forms are refused here.
fn parse_output(tokens: &[Token<'_>], line: usize) -> Result<OutputDeclaration> {
    let refused =
        || anyhow!("output type must be text, integer, boolean, list of text, json, or none");
    let (kind, mut cursor) = if word_is(tokens.get(1), "none") {
        (OutputType::None, 2)
    } else {
        let Some((input_kind, cursor)) = parse_type_words(tokens, 1) else {
            return Err(refused());
        };
        let kind = match input_kind {
            InputType::Text => OutputType::Text,
            InputType::Integer => OutputType::Integer,
            InputType::Boolean => OutputType::Boolean,
            InputType::TextList => OutputType::TextList,
            InputType::Json => OutputType::Json,
            _ => return Err(refused()),
        };
        (kind, cursor)
    };
    let mut schema_path = None;
    let mut choices = None;
    let mut description = None;
    while cursor < tokens.len() {
        if word_is(tokens.get(cursor), "matching") {
            if schema_path.is_some() {
                bail!("output declares `matching` more than once");
            }
            if kind != OutputType::Json {
                bail!("`matching` applies only to json outputs");
            }
            cursor += 1;
            let Some(Token::String(path)) = tokens.get(cursor) else {
                bail!("`matching` must be followed by a quoted schema path");
            };
            if path.is_empty() || path.contains('\0') {
                bail!("the schema path must be nonempty and contain no NUL bytes");
            }
            cursor += 1;
            schema_path = Some(path.clone().into_owned());
        } else if word_is(tokens.get(cursor), "one") && word_is(tokens.get(cursor + 1), "of") {
            if choices.is_some() {
                bail!("output declares `one of` more than once");
            }
            if kind != OutputType::Text {
                bail!("`one of` applies only to text outputs");
            }
            cursor += 2;
            choices = Some(parse_choices(tokens, &mut cursor)?);
        } else if word_is(tokens.get(cursor), "described") && word_is(tokens.get(cursor + 1), "as")
        {
            if description.is_some() {
                bail!("output declares its description more than once");
            }
            description = Some(parse_description(tokens, &mut cursor)?);
        } else {
            break;
        }
    }
    ensure_end(tokens, cursor)?;
    Ok(OutputDeclaration {
        kind,
        description,
        choices,
        schema_path,
        line,
    })
}

/// Parse the literal list after `one of`: `["a", "b"]`. Values are non-empty, unique,
/// NUL-free text, and at most 256 of them.
fn parse_choices(tokens: &[Token<'_>], cursor: &mut usize) -> Result<Vec<String>> {
    let Value::List(items) = parse_value(tokens, cursor).context("`one of` choices")? else {
        bail!("`one of` must be followed by a list of quoted text, such as [\"light\", \"dark\"]");
    };
    if items.is_empty() {
        bail!("`one of` needs at least one choice");
    }
    if items.len() > 256 {
        bail!("`one of` allows at most 256 choices");
    }
    let mut choices: Vec<String> = Vec::with_capacity(items.len());
    for item in items {
        let Value::String(text) = item else {
            bail!("`one of` choices must be quoted text");
        };
        if text.is_empty() || text.contains('\0') {
            bail!("`one of` choices must be nonempty and contain no NUL bytes");
        }
        if choices.contains(&text) {
            bail!("`one of` lists the choice {text:?} more than once");
        }
        choices.push(text);
    }
    Ok(choices)
}

/// The allowed values, quoted and comma-separated, for an error message.
pub(crate) fn quoted_list(values: &[String]) -> String {
    values
        .iter()
        .map(|value| format!("{value:?}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn is_trigger_setup(kind: &StepKind) -> bool {
    matches!(kind, StepKind::UseFolder { .. })
        || matches!(kind, StepKind::SpawnJob { .. })
        || matches!(kind, StepKind::Invoke { call, connection: Connection::Start | Connection::Then } if call.operation == "cd")
}

fn is_trigger_header(tokens: &[Token<'_>]) -> bool {
    word_is(tokens.first(), "every")
        || (word_is(tokens.first(), "on") && word_is(tokens.get(1), "schedule"))
        || (word_is(tokens.first(), "listen") && word_is(tokens.get(1), "to"))
}

fn is_listener_event_header(tokens: &[Token<'_>]) -> bool {
    word_is(tokens.first(), "whenever")
}

fn parse_trigger_header<'source>(
    lines: &[SourceLine],
    token_arena: &[Token<'source>],
    index: usize,
) -> Result<(Trigger, usize)> {
    let header = &lines[index];
    let tokens = header.tokens(token_arena);
    if word_is(tokens.first(), "every") {
        if tokens.len() != 3 {
            bail!(
                "line {}: expected `every <positive integer> <milliseconds|seconds|minutes|hours>`",
                header.number
            );
        }
        let amount = match &tokens[1] {
            Token::Word(number) => number.parse::<u64>().map_err(|_| {
                anyhow!(
                    "line {}: interval must be a positive integer in range",
                    header.number
                )
            })?,
            _ => bail!(
                "line {}: interval must be a positive integer",
                header.number
            ),
        };
        if amount == 0 {
            bail!("line {}: interval must be greater than zero", header.number);
        }
        let unit = match &tokens[2] {
            Token::Word(unit) => *unit,
            _ => bail!("line {}: expected an interval unit", header.number),
        };
        let factor = match unit {
            "millisecond" | "milliseconds" => 1,
            "second" | "seconds" => 1_000,
            "minute" | "minutes" => 60_000,
            "hour" | "hours" => 3_600_000,
            _ => bail!("line {}: unsupported interval unit `{unit}`", header.number),
        };
        let interval_ms = amount
            .checked_mul(factor)
            .ok_or_else(|| anyhow!("line {}: interval is too large", header.number))?;
        return Ok((
            Trigger::Every {
                interval_ms,
                line: header.number,
            },
            index + 1,
        ));
    }

    if word_is(tokens.first(), "on") {
        if tokens.len() != 3 || !word_is(tokens.get(1), "schedule") {
            bail!(
                "line {}: expected `on schedule <quoted cron expression>`",
                header.number
            );
        }
        let Token::String(expression) = &tokens[2] else {
            bail!("line {}: cron expression must be quoted", header.number);
        };
        if expression.trim().is_empty() {
            bail!("line {}: cron expression cannot be empty", header.number);
        }
        return Ok((
            Trigger::Cron {
                expression: expression.clone().into_owned(),
                line: header.number,
            },
            index + 1,
        ));
    }

    let source = if tokens.len() == 3 && word_is(tokens.get(2), "stdin") {
        ListenSource::Stdin
    } else {
        if tokens.len() < 3 {
            bail!(
                "line {}: expected `listen to stdin` or `listen to <applet phrase>`",
                header.number
            );
        }
        let source_tokens = &tokens[2..];
        if word_is(source_tokens.first(), "run")
            || word_is(source_tokens.first(), "then")
            || (word_is(source_tokens.first(), "pipe") && word_is(source_tokens.get(1), "to"))
        {
            bail!(
                "line {}: listener source must be an applet phrase without a connection prefix",
                header.number
            );
        }
        let kind = parse_invocation(source_tokens)
            .map_err(|error| anyhow!("line {}: invalid listener source: {error}", header.number))?;
        let StepKind::Invoke {
            call,
            connection: Connection::Start,
        } = kind
        else {
            bail!("line {}: listener source must be an applet", header.number);
        };
        forbid_retry(&call, "a listener source")?;
        forbid_timeout(&call, "a listener source")?;
        if call.binding.is_some()
            || call.status_binding.is_some()
            || call.result_binding.is_some()
            || call.cache
        {
            bail!(
                "line {}: listener source cannot bind output/status/result or use `and cache`",
                header.number
            );
        }
        ListenSource::Applet(call)
    };

    let event_index = index + 1;
    let event = lines.get(event_index).ok_or_else(|| {
        anyhow!(
            "line {}: listener requires `whenever a line arrives as <binding>`",
            header.number
        )
    })?;
    let event_tokens = event.tokens(token_arena);
    if event.indent != 0 || !word_is(event_tokens.first(), "whenever") {
        bail!(
            "line {}: expected unindented listener event header `whenever a line arrives as <binding>`",
            event.number
        );
    }
    if event_tokens.len() != 6
        || !word_is(event_tokens.get(1), "a")
        || !word_is(event_tokens.get(2), "line")
        || !word_is(event_tokens.get(3), "arrives")
        || !word_is(event_tokens.get(4), "as")
    {
        bail!(
            "line {}: expected `whenever a line arrives as <binding>`",
            event.number
        );
    }
    let binding = parse_binding_identifier(event_tokens.get(5), "listener binding")
        .map_err(|error| anyhow!("line {}: {error}", event.number))?;
    Ok((
        Trigger::Listen {
            source,
            binding,
            line: header.number,
        },
        event_index + 1,
    ))
}

pub(crate) fn strip_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut quoted = false;
    let mut escaped = false;
    for (i, byte) in bytes.iter().enumerate() {
        if quoted {
            if escaped {
                escaped = false;
            } else if *byte == b'\\' {
                escaped = true;
            } else if *byte == b'"' {
                quoted = false;
            }
        } else if *byte == b'"' {
            quoted = true;
        } else if *byte == b'#' {
            return &line[..i];
        }
    }
    line
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn tokenize<'source>(line: &'source str) -> Result<Vec<Token<'source>>> {
    let mut tokens = Vec::new();
    tokenize_into(line, &mut tokens)?;
    Ok(tokens)
}

pub(crate) fn tokenize_with_ranges<'source>(
    line: &'source str,
) -> Result<(Vec<Token<'source>>, Vec<Range<usize>>)> {
    let mut tokens = Vec::new();
    let mut ranges = Vec::new();
    tokenize_with_ranges_into(line, &mut tokens, Some(&mut ranges))?;
    Ok((tokens, ranges))
}

fn tokenize_into<'source>(line: &'source str, tokens: &mut Vec<Token<'source>>) -> Result<()> {
    tokenize_with_ranges_into(line, tokens, None)
}

fn tokenize_with_ranges_into<'source>(
    line: &'source str,
    tokens: &mut Vec<Token<'source>>,
    ranges: Option<&mut Vec<Range<usize>>>,
) -> Result<()> {
    let mut object_depth = 0usize;
    tokenize_with_ranges_and_depth(line, tokens, ranges, &mut object_depth)
}

fn tokenize_with_ranges_and_depth<'source>(
    line: &'source str,
    tokens: &mut Vec<Token<'source>>,
    mut ranges: Option<&mut Vec<Range<usize>>>,
    object_depth: &mut usize,
) -> Result<()> {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let token_start = i;
        let token_count = tokens.len();
        match bytes[i] {
            b' ' | b'\t' | b'\r' => i += 1,
            b'[' => {
                tokens.push(Token::LeftBracket);
                i += 1;
            }
            b']' => {
                tokens.push(Token::RightBracket);
                i += 1;
            }
            b',' => {
                tokens.push(Token::Comma);
                i += 1;
            }
            b'{' if *object_depth > 0
                || i == 0
                || matches!(bytes[i - 1], b' ' | b'\t' | b'\r' | b'[' | b',') =>
            {
                *object_depth += 1;
                tokens.push(Token::LeftBrace);
                i += 1;
            }
            b'}' if *object_depth > 0 => {
                *object_depth -= 1;
                tokens.push(Token::RightBrace);
                i += 1;
            }
            b':' if *object_depth > 0 => {
                tokens.push(Token::Colon);
                i += 1;
            }
            b'"' => {
                let start = i;
                i += 1;
                let mut escaped = false;
                let mut closed = false;
                let mut plain = true;
                while i < bytes.len() {
                    let byte = bytes[i];
                    i += 1;
                    if escaped {
                        escaped = false;
                    } else if byte == b'\\' {
                        escaped = true;
                        plain = false;
                    } else if byte == b'"' {
                        closed = true;
                        break;
                    } else if byte < 0x20 {
                        plain = false;
                    }
                }
                if !closed {
                    return Err(LocatedParseError::at_source_range(
                        "unterminated quoted string".into(),
                        start..bytes.len(),
                    )
                    .into());
                }
                if plain {
                    tokens.push(Token::String(Cow::Borrowed(&line[start + 1..i - 1])));
                } else {
                    let literal = &line[start..i];
                    let value = serde_json::from_str::<String>(literal).map_err(|_| {
                        LocatedParseError::at_source_range(
                            format!("malformed quoted string {literal}"),
                            start..i,
                        )
                    })?;
                    tokens.push(Token::String(Cow::Owned(value)));
                }
            }
            _ => {
                let start = i;
                while i < bytes.len()
                    && !matches!(bytes[i], b' ' | b'\t' | b'\r' | b'[' | b']' | b',' | b'"')
                    && !(*object_depth > 0 && matches!(bytes[i], b'{' | b'}' | b':'))
                {
                    // Every delimiter is ASCII. Advancing byte-by-byte is safe
                    // for UTF-8 here because a delimiter cannot occur inside a
                    // multibyte character, and we only slice at the delimiter.
                    i += 1;
                }
                tokens.push(Token::Word(&line[start..i]));
            }
        }
        if tokens.len() != token_count {
            if let Some(ranges) = ranges.as_mut() {
                ranges.push(token_start..i);
            }
        }
    }
    Ok(())
}

pub(crate) fn parse_line(tokens: &[Token<'_>]) -> Result<StepKind> {
    if matches!(tokens.first(), Some(Token::Word("run" | "then")))
        && word_is(tokens.get(1), "program")
    {
        // `run program file "PATH"` drops the path here and keys the call by it.
        let file_path = match (tokens.get(2), tokens.get(3)) {
            (Some(Token::Word("file")), Some(Token::String(path))) => Some(path.clone()),
            _ => None,
        };
        let without_path: Vec<Token<'_>> = match file_path {
            Some(_) => tokens[..3].iter().chain(&tokens[4..]).cloned().collect(),
            None => Vec::new(),
        };
        let invocation_tokens = if file_path.is_some() {
            &without_path[..]
        } else {
            tokens
        };
        let StepKind::Invoke {
            mut call,
            connection,
        } = parse_invocation(invocation_tokens)?
        else {
            unreachable!()
        };
        if let Some(path) = file_path {
            if path.is_empty() || path.contains('\0') {
                bail!("program file path must be nonempty and cannot contain a NUL byte");
            }
            call.operation = format!("{PROGRAM_FILE_PREFIX}{path}");
        } else {
            let name = call
                .operation
                .strip_prefix("program ")
                .context("expected `run program <name>`")?;
            if !is_identifier(name) {
                bail!("program name must be an identifier");
            }
            call.operation = name.to_owned();
        }
        forbid_retry(&call, "a program call")?;
        forbid_timeout(&call, "a program call")?;
        if call.cache || call.result_binding.is_some() {
            bail!("program calls cannot cache or capture execution results");
        }
        return Ok(StepKind::CallProgram {
            call,
            connection,
            inputs: Vec::new(),
            end: 0,
        });
    }
    if word_is(tokens.first(), "take") {
        return parse_take_json(tokens);
    }
    if word_is(tokens.first(), "then") && word_is(tokens.get(1), "parse") {
        if tokens.len() != 5 || !word_is(tokens.get(3), "as") {
            bail!("expected `then parse <json|yaml|toml|csv|ini|jsonl|tsv|env> as <name>`");
        }
        let Some(Token::Word(format)) = tokens.get(2) else {
            bail!("expected `then parse <json|yaml|toml|csv|ini|jsonl|tsv|env> as <name>`");
        };
        let format = *format;
        if format == "json" {
            return Ok(StepKind::ParseJson {
                binding: parse_binding_identifier(tokens.get(4), "JSON binding")?,
            });
        }
        let operation = parse_format_operation(format).ok_or_else(|| {
            anyhow!("expected `then parse <json|yaml|toml|csv|ini|jsonl|tsv|env> as <name>`")
        })?;
        let binding = parse_binding_identifier(tokens.get(4), "binding")?;
        return Ok(StepKind::Invoke {
            call: Invocation {
                operation: operation.to_owned(),
                direct: false,
                discard_stderr: false,
                parameters: BTreeMap::new(),
                binding: Some(binding),
                cache: false,
                sensitive_binding: false,
                status_binding: None,
                result_binding: None,
                retry: None,
                timeout_ms: None,
                kill_after_ms: None,
                timeout_signal: None,
            },
            connection: Connection::Then,
        });
    }
    if word_is(tokens.first(), "then") && word_is(tokens.get(1), "encode") {
        let mut cursor = 2;
        let source = parse_value(tokens, &mut cursor)?;
        if !word_is(tokens.get(cursor), "as") {
            bail!("expected `then encode <value> as <json|yaml|toml|csv|ini|jsonl|tsv|env>`");
        }
        let Some(Token::Word(format)) = tokens.get(cursor + 1) else {
            bail!("expected `then encode <value> as <json|yaml|toml|csv|ini|jsonl|tsv|env>`");
        };
        let format = *format;
        ensure_end(tokens, cursor + 2)?;
        if format == "json" {
            return Ok(StepKind::EncodeJson { source });
        }
        let (operation, param) = encode_format_operation(format).ok_or_else(|| {
            anyhow!("expected `then encode <value> as <json|yaml|toml|csv|ini|jsonl|tsv|env>`")
        })?;
        return Ok(StepKind::Invoke {
            call: Invocation {
                operation: operation.to_owned(),
                direct: false,
                discard_stderr: false,
                parameters: BTreeMap::from([(param.to_owned(), source)]),
                binding: None,
                cache: false,
                sensitive_binding: false,
                status_binding: None,
                result_binding: None,
                retry: None,
                timeout_ms: None,
                kill_after_ms: None,
                timeout_signal: None,
            },
            connection: Connection::Then,
        });
    }
    if word_is(tokens.first(), "accept") {
        bail!("input declarations must be unindented and precede executable statements");
    }
    if word_is(tokens.first(), "produce") {
        bail!("the output declaration must be unindented and precede executable statements");
    }
    if word_is(tokens.first(), "use") {
        return parse_use(tokens);
    }
    if word_is(tokens.first(), "read") {
        return parse_read(tokens);
    }
    if word_is(tokens.first(), "then") && word_is(tokens.get(1), "save") {
        return parse_save(tokens);
    }
    if word_is(tokens.first(), "then") && word_is(tokens.get(1), "append") {
        return parse_append(tokens);
    }
    if word_is(tokens.first(), "then") && word_is(tokens.get(1), "capture") {
        return parse_capture(tokens);
    }
    if tokens.first().is_some_and(|token| {
        matches!(token, Token::Word(word) if matches!(*word, "repeat" | "for" | "while" | "if" | "otherwise" | "else" | "loop"))
    }) {
        bail!("unsupported control block");
    }
    parse_invocation(tokens)
}

fn parse_format_operation(format: &str) -> Option<&'static str> {
    match format {
        "yaml" => Some("yaml.parse"),
        "toml" => Some("toml.parse"),
        "csv" => Some("csv.parse"),
        "ini" => Some("ini.parse"),
        "jsonl" => Some("jsonl.parse"),
        "tsv" => Some("tsv.parse"),
        "env" => Some("env.load"),
        _ => None,
    }
}

fn encode_format_operation(format: &str) -> Option<(&'static str, &'static str)> {
    match format {
        "yaml" => Some(("yaml.stringify", "value")),
        "toml" => Some(("toml.stringify", "value")),
        "csv" => Some(("csv.stringify", "table")),
        "ini" => Some(("ini.stringify", "value")),
        "jsonl" => Some(("jsonl.stringify", "value")),
        "tsv" => Some(("tsv.stringify", "table")),
        "env" => Some(("env.stringify", "value")),
        _ => None,
    }
}

/// Validate one complete, suffix-aware statement without lowering its block.
pub(crate) fn validate_statement(tokens: &[Token<'_>]) -> Result<()> {
    parse_simple_statement(tokens).map(|_| ())
}

/// Parse one typed literal/reference using the same grammar as `.program` values.
/// Graph and other source surfaces reuse this to avoid divergent JSON coercions.
#[cfg(not(target_arch = "wasm32"))]
#[cfg(feature = "graph")]
pub(crate) fn parse_value_source(source: &str) -> Result<Value> {
    let mut tokens = Vec::new();
    tokenize_into(source, &mut tokens)?;
    let mut cursor = 0;
    let value = parse_value(&tokens, &mut cursor)?;
    ensure_end(&tokens, cursor)?;
    Ok(value)
}

fn parse_take_json(tokens: &[Token<'_>]) -> Result<StepKind> {
    let (kind, mut cursor) = match tokens.get(1) {
        Some(Token::Word("text")) => (InputType::Text, 2),
        Some(Token::Word("integer")) => (InputType::Integer, 2),
        Some(Token::Word("unsigned")) => match tokens.get(2) {
            Some(Token::Word("integer")) => (InputType::UnsignedInteger, 3),
            Some(Token::Word(other)) => {
                bail!("expected `integer` after `unsigned` in `take`, got `{other}`")
            }
            _ => {
                bail!("expected `integer` after `unsigned` in `take` (use `take unsigned integer`)")
            }
        },
        Some(Token::Word("usize")) => (InputType::Usize, 2),
        Some(Token::Word("boolean")) => (InputType::Boolean, 2),
        Some(Token::Word("json")) => (InputType::Json, 2),
        Some(Token::Word("list")) => {
            if !word_is(tokens.get(2), "of") {
                bail!(
                    "expected `of` after `list` in `take` (use `list of text`, `list of integer`, `list of unsigned integer`, `list of usize`, or `list of json`)"
                );
            }
            match tokens.get(3) {
                Some(Token::Word("text")) => (InputType::TextList, 4),
                Some(Token::Word("integer")) => (InputType::IntegerList, 4),
                Some(Token::Word("unsigned")) => match tokens.get(4) {
                    Some(Token::Word("integer")) => (InputType::UnsignedIntegerList, 5),
                    Some(Token::Word(other)) => {
                        bail!(
                            "expected `integer` after `list of unsigned` in `take`, got `{other}`"
                        )
                    }
                    _ => bail!(
                        "expected `integer` after `list of unsigned` in `take` (use `take list of unsigned integer`)"
                    ),
                },
                Some(Token::Word("usize")) => (InputType::UsizeList, 4),
                Some(Token::Word("json")) => (InputType::JsonList, 4),
                Some(Token::Word(other)) => bail!(
                    "unsupported list element type `{other}` in `take`; expected `text`, `integer`, `unsigned integer`, `usize`, or `json`"
                ),
                _ => bail!(
                    "expected list element type (`text`, `integer`, `unsigned integer`, `usize`, or `json`) after `list of` in `take`"
                ),
            }
        }
        Some(Token::Word("number" | "float")) => bail!(
            "`take number` is not yet supported for floating-point JSON numbers (issue #394); supported numeric types are `integer`, `unsigned integer`, and `usize` (or `take json` and compare with `number.compare`)"
        ),
        Some(Token::Word(
            fmt @ ("date" | "datetime" | "basename" | "email" | "uuid" | "ipv4" | "url"),
        )) => bail!(
            "`take {fmt}` validated text format is not yet supported (issue #394); use `take text` and validate explicitly"
        ),
        Some(Token::Word(kind @ ("path" | "file" | "directory"))) => bail!(
            "`take {kind}` is not supported because `take` validates JSON values in memory and cannot bind or verify filesystem path inputs; use `take text`"
        ),
        Some(Token::Word("bytes")) => {
            bail!("`take bytes` is not supported because JSON values cannot carry raw bytes")
        }
        _ => bail!(
            "expected `take <text|integer|unsigned integer|usize|boolean|list of text|list of integer|list of unsigned integer|list of usize|list of json|json> at <quoted pointer> from <value> as <name>`"
        ),
    };
    if !word_is(tokens.get(cursor), "at") {
        bail!("expected at before JSON pointer");
    }
    let (pointer, dynamic) = match tokens.get(cursor + 1) {
        Some(Token::String(pointer)) => {
            crate::structured::validate_pointer(pointer)?;
            (Value::String(pointer.clone().into_owned()), false)
        }
        Some(Token::Word(pointer)) if is_identifier(pointer) => {
            (Value::Reference((*pointer).to_owned()), true)
        }
        _ => bail!("JSON pointer must be a quoted literal or a text binding name"),
    };
    cursor += 2;
    if !word_is(tokens.get(cursor), "from") {
        bail!("expected from before JSON source");
    }
    cursor += 1;
    let source = parse_value(tokens, &mut cursor)?;
    if !word_is(tokens.get(cursor), "as") {
        bail!("expected as before JSON binding");
    }
    let binding = parse_binding_identifier(tokens.get(cursor + 1), "JSON binding")?;
    ensure_end(tokens, cursor + 2)?;
    if dynamic {
        Ok(StepKind::TakeJsonDynamic {
            pointer,
            source,
            kind,
            binding,
        })
    } else {
        let Value::String(pointer) = pointer else {
            unreachable!("literal pointer is text")
        };
        Ok(StepKind::TakeJson {
            pointer,
            source,
            kind,
            binding,
        })
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn is_input_header(line: &str) -> bool {
    matches!(
        line.split_ascii_whitespace().next(),
        Some("accept" | "produce")
    )
}

/// `then capture bytes as NAME`: the pipeline bytes are bound unchanged.
fn parse_capture(tokens: &[Token<'_>]) -> Result<StepKind> {
    if !(word_is(tokens.get(2), "bytes") && word_is(tokens.get(3), "as")) {
        bail!("expected `then capture bytes as <name>`");
    }
    let binding = parse_binding_identifier(tokens.get(4), "binding name")?;
    ensure_end(tokens, 5)?;
    Ok(StepKind::CaptureBytes { binding })
}

fn parse_use(tokens: &[Token<'_>]) -> Result<StepKind> {
    if word_is(tokens.get(1), "environment") {
        let Some(Token::LeftBrace) = tokens.get(2) else {
            bail!("expected `use environment {{\"NAME\": \"value\"}}`");
        };
        let close =
            matching_close(tokens, 2).context("environment record is missing its closing brace")?;
        let mut cursor = 0;
        let slice = &tokens[2..=close];
        let Value::Record(fields) = parse_value(slice, &mut cursor)? else {
            bail!("`use environment` takes a record of names and values");
        };
        ensure_end(slice, cursor)?;
        ensure_end(tokens, close + 1)?;
        let mut set = BTreeMap::new();
        for (name, value) in fields {
            if !valid_environment_name(&name) {
                bail!("invalid environment name {name:?}");
            }
            match &value {
                Value::String(text) if !text.contains('\0') => {}
                Value::String(_) => {
                    bail!("environment value for {name:?} cannot contain a NUL byte")
                }
                Value::Reference(_) => {}
                _ => bail!("environment value for {name:?} must be a text literal or text binding"),
            }
            set.insert(name, value);
        }
        return Ok(StepKind::Environment {
            set,
            unset: Vec::new(),
            workflow_scope: true,
        });
    }
    if word_is(tokens.get(1), "without") && word_is(tokens.get(2), "environment") {
        let Some(Token::LeftBracket) = tokens.get(3) else {
            bail!("expected `use without environment [\"NAME\"]`");
        };
        let close = matching_close(tokens, 3)
            .context("environment name list is missing its closing bracket")?;
        let mut cursor = 0;
        let slice = &tokens[3..=close];
        let Value::List(items) = parse_value(slice, &mut cursor)? else {
            bail!("`use without environment` takes a list of names");
        };
        ensure_end(slice, cursor)?;
        ensure_end(tokens, close + 1)?;
        let mut unset = Vec::with_capacity(items.len());
        for item in items {
            let Value::String(name) = item else {
                bail!("`use without environment` names must be quoted literals");
            };
            if !valid_environment_name(&name) {
                bail!("invalid environment name {name:?}");
            }
            unset.push(name);
        }
        return Ok(StepKind::Environment {
            set: BTreeMap::new(),
            unset,
            workflow_scope: true,
        });
    }
    if word_is(tokens.get(1), "bytes") {
        let binding = parse_binding_identifier(tokens.get(2), "binding name")?;
        ensure_end(tokens, 3)?;
        return Ok(StepKind::UseBytes { binding });
    }
    if word_is(tokens.get(1), "value") {
        if tokens.len() == 2 {
            bail!("expected `use value <value>`");
        }
        let mut cursor = 2;
        let source = parse_value(tokens, &mut cursor)?;
        if word_is(tokens.get(cursor), "as") {
            let binding = parse_binding_identifier(tokens.get(cursor + 1), "value binding")?;
            ensure_end(tokens, cursor + 2)?;
            return Ok(StepKind::BindValue { source, binding });
        }
        ensure_end(tokens, cursor)?;
        return Ok(StepKind::UseValue { source });
    }
    if !word_is(tokens.get(1), "folder") {
        bail!("expected `use folder <value>`, `use value <value>`, or `use environment {{...}}`");
    }
    let mut cursor = 2;
    let path = parse_value(tokens, &mut cursor)?;
    ensure_end(tokens, cursor)?;
    Ok(StepKind::UseFolder { path })
}

fn parse_read(tokens: &[Token<'_>]) -> Result<StepKind> {
    let from_stdin = word_is(tokens.get(1), "from") && word_is(tokens.get(2), "stdin");
    let mut cursor = if from_stdin { 3 } else { 1 };
    if !from_stdin && word_is(tokens.get(cursor), "file") {
        cursor += 1;
    }
    let path = if from_stdin {
        None
    } else {
        Some(parse_value(tokens, &mut cursor)?)
    };
    let binding = if word_is(tokens.get(cursor), "as") {
        cursor += 1;
        Some(parse_binding_identifier(
            tokens.get(cursor),
            "binding name",
        )?)
    } else {
        None
    };
    if binding.is_some() {
        cursor += 1;
    }
    ensure_end(tokens, cursor)?;
    Ok(match path {
        Some(path) => StepKind::Read { path, binding },
        None => StepKind::ReadStdin { binding },
    })
}

fn parse_append(tokens: &[Token<'_>]) -> Result<StepKind> {
    let mut cursor = 2;
    if !word_is(tokens.get(cursor), "to") {
        bail!("expected `then append to <value>`");
    }
    cursor += 1;
    let path = parse_value(tokens, &mut cursor)?;
    ensure_end(tokens, cursor)?;
    Ok(StepKind::Append { path })
}

/// One trailing redirection suffix on a native command.
enum RedirectSuffix<'source> {
    Stdin(Token<'source>),
    Output {
        target: RedirectTarget,
        path: Option<Token<'source>>,
    },
}

/// Recognize `and stdin from V`, `and stderr to V`, `and stderr appended to V`,
/// `and stderr merged`, or `and stdout to stderr` at `index`. Returns the suffix
/// and how many tokens it spans.
fn redirect_suffix<'source>(
    tokens: &[Token<'source>],
    index: usize,
) -> Option<(RedirectSuffix<'source>, usize)> {
    if !word_is(tokens.get(index), "and") {
        return None;
    }
    let at = |offset: usize| tokens.get(index + offset);
    if word_is(at(1), "stdin") && word_is(at(2), "from") {
        let path = at(3)?.clone();
        return Some((RedirectSuffix::Stdin(path), 4));
    }
    if word_is(at(1), "stderr") && word_is(at(2), "to") {
        let path = at(3)?.clone();
        return Some((
            RedirectSuffix::Output {
                target: RedirectTarget::StderrFile,
                path: Some(path),
            },
            4,
        ));
    }
    if word_is(at(1), "stderr") && word_is(at(2), "appended") && word_is(at(3), "to") {
        let path = at(4)?.clone();
        return Some((
            RedirectSuffix::Output {
                target: RedirectTarget::StderrAppend,
                path: Some(path),
            },
            5,
        ));
    }
    if word_is(at(1), "stderr") && word_is(at(2), "merged") {
        return Some((
            RedirectSuffix::Output {
                target: RedirectTarget::StderrMerged,
                path: None,
            },
            3,
        ));
    }
    if word_is(at(1), "stdout") && word_is(at(2), "to") && word_is(at(3), "stderr") {
        return Some((
            RedirectSuffix::Output {
                target: RedirectTarget::StdoutToStderr,
                path: None,
            },
            4,
        ));
    }
    None
}

/// A redirection path is exactly one literal or binding token.
fn single_value(token: &Token<'_>) -> Result<Value> {
    let tokens = std::slice::from_ref(token);
    let mut cursor = 0;
    let value = parse_value(tokens, &mut cursor)?;
    ensure_end(tokens, cursor)?;
    Ok(value)
}

/// Parse one ordinary statement into its steps. Redirection suffixes on a native
/// command become, in order, a file read for stdin, a `Redirect` step, and the
/// command. The command then stays the only `Invoke` for its line.
/// A per-command environment suffix: `and environment {...}` or
/// `and without environment [...]`.
enum EnvironmentSuffix {
    Set(BTreeMap<String, Value>),
    Unset(Vec<String>),
}

/// Environment variable names cannot be empty, contain `=`, or include control characters.
fn valid_environment_name(name: &str) -> bool {
    !name.is_empty() && !name.contains('=') && !name.chars().any(char::is_control)
}

/// Index of the token that closes the bracket opened at `open`.
fn matching_close(tokens: &[Token<'_>], open: usize) -> Option<usize> {
    let (opener, closer) = match tokens.get(open)? {
        Token::LeftBrace => (Token::LeftBrace, Token::RightBrace),
        Token::LeftBracket => (Token::LeftBracket, Token::RightBracket),
        _ => return None,
    };
    let mut depth = 0usize;
    for (offset, token) in tokens[open..].iter().enumerate() {
        if *token == opener {
            depth += 1;
        } else if *token == closer {
            depth -= 1;
            if depth == 0 {
                return Some(open + offset);
            }
        }
    }
    None
}

/// Recognize an environment suffix at `index` and how many tokens it spans.
fn environment_suffix(
    tokens: &[Token<'_>],
    index: usize,
) -> Result<Option<(EnvironmentSuffix, usize)>> {
    if !word_is(tokens.get(index), "and") {
        return Ok(None);
    }
    let at = |offset: usize| tokens.get(index + offset);
    if word_is(at(1), "environment") && matches!(at(2), Some(Token::LeftBrace)) {
        let close = matching_close(tokens, index + 2)
            .context("environment record is missing its closing brace")?;
        let mut cursor = 0;
        let slice = &tokens[index + 2..=close];
        let Value::Record(fields) = parse_value(slice, &mut cursor)? else {
            bail!("`and environment` takes a record of names and values");
        };
        ensure_end(slice, cursor)?;
        let mut set = BTreeMap::new();
        for (name, value) in fields {
            if !valid_environment_name(&name) {
                bail!("invalid environment name {name:?}");
            }
            match &value {
                Value::String(text) if !text.contains('\0') => {}
                Value::String(_) => {
                    bail!("environment value for {name:?} cannot contain a NUL byte")
                }
                Value::Reference(_) => {}
                _ => bail!("environment value for {name:?} must be a text literal or text binding"),
            }
            set.insert(name, value);
        }
        return Ok(Some((EnvironmentSuffix::Set(set), close - index + 1)));
    }
    if word_is(at(1), "without")
        && word_is(at(2), "environment")
        && matches!(at(3), Some(Token::LeftBracket))
    {
        let close = matching_close(tokens, index + 3)
            .context("environment name list is missing its closing bracket")?;
        let mut cursor = 0;
        let slice = &tokens[index + 3..=close];
        let Value::List(items) = parse_value(slice, &mut cursor)? else {
            bail!("`and without environment` takes a list of names");
        };
        ensure_end(slice, cursor)?;
        let mut names = Vec::with_capacity(items.len());
        for item in items {
            let Value::String(name) = item else {
                bail!("`and without environment` names must be quoted literals");
            };
            if !valid_environment_name(&name) {
                bail!("invalid environment name {name:?}");
            }
            names.push(name);
        }
        return Ok(Some((EnvironmentSuffix::Unset(names), close - index + 1)));
    }
    Ok(None)
}

/// `run <command> ... interactively`: one fresh native command with a terminal
/// handoff. Redirection, stdin and environment suffixes are rejected here, so the
/// marker always sits directly before its command.
fn parse_interactive_run(tokens: &[Token<'_>]) -> Result<Vec<StepKind>> {
    if !word_is(tokens.first(), "run") || word_is(tokens.get(1), "program") {
        bail!("`interactively` applies to a single native `run` command");
    }
    for index in 0..tokens.len() {
        if redirect_suffix(tokens, index).is_some() || environment_suffix(tokens, index)?.is_some()
        {
            bail!(
                "`interactively` cannot be combined with redirection, stdin from, or environment"
            );
        }
    }
    let StepKind::Invoke { call, connection } = parse_invocation(tokens)? else {
        bail!("`interactively` applies to a single native `run` command");
    };
    forbid_retry(&call, "`interactively`")?;
    forbid_timeout(&call, "`interactively`")?;
    if connection != Connection::Start {
        bail!("`interactively` applies to a fresh command, not `then` or `pipe to`");
    }
    Ok(vec![
        StepKind::Interactive,
        StepKind::Invoke { call, connection },
    ])
}

/// `hand over to "program" ...` and `launch detached "program" ...`: one fresh native
/// command with a process-level handoff. The marker step directly precedes the
/// command's `Invoke`. Redirection, stdin, environment and result bindings are
/// rejected, because the command runs outside the script's pipeline. Detached
/// launch takes an optional trailing `and output to "file"` instead.
fn parse_process_handoff(tokens: &[Token<'_>]) -> Result<Option<Vec<StepKind>>> {
    let detached = if word_is(tokens.first(), "hand")
        && word_is(tokens.get(1), "over")
        && word_is(tokens.get(2), "to")
    {
        false
    } else if word_is(tokens.first(), "launch") && word_is(tokens.get(1), "detached") {
        true
    } else {
        return Ok(None);
    };
    let verb = if detached {
        "launch detached"
    } else {
        "hand over to"
    };
    let mut rest = if detached { &tokens[2..] } else { &tokens[3..] };
    let mut output = None;
    if detached {
        if let [.., Token::Word("and"), Token::Word("output"), Token::Word("to"), Token::String(path)] =
            rest
        {
            if path.is_empty() || path.contains('\0') {
                bail!("launch detached output path must be nonempty and cannot contain a NUL byte");
            }
            output = Some(Value::String(path.clone().into_owned()));
            rest = &rest[..rest.len() - 4];
        }
    }
    if !matches!(rest.first(), Some(Token::String(_))) {
        bail!("`{verb}` takes a quoted native program path, for example `{verb} \"program\"`");
    }
    let mut run = Vec::with_capacity(rest.len() + 1);
    run.push(Token::Word("run"));
    run.extend(rest.iter().cloned());
    let steps = parse_simple_statement(&run)?;
    let [.., StepKind::Invoke { call, connection }] = steps.as_slice() else {
        bail!("`{verb}` applies to one native command with no redirection, stdin, or environment");
    };
    if steps.len() != 1 || *connection != Connection::Start || !call.direct {
        bail!(
            "`{verb}` applies to one fresh native command with no redirection, stdin, or environment"
        );
    }
    forbid_retry(call, "a hand-over or detached command")?;
    forbid_timeout(call, "a hand-over or detached command")?;
    if call.binding.is_some()
        || call.status_binding.is_some()
        || call.result_binding.is_some()
        || call.discard_stderr
        || call.cache
    {
        bail!("`{verb}` does not bind results, keep status, discard stderr, or cache its command");
    }
    let marker = if detached {
        StepKind::LaunchDetached { output }
    } else {
        StepKind::HandOver
    };
    let invoke = steps
        .into_iter()
        .next()
        .expect("one invoke step was checked");
    Ok(Some(vec![marker, invoke]))
}

fn parse_simple_statement(tokens: &[Token<'_>]) -> Result<Vec<StepKind>> {
    if let Some(steps) = parse_process_handoff(tokens)? {
        return Ok(steps);
    }
    // `interactively` is a trailing word on one top-level native `run`.
    if let Some(Token::Word("interactively")) = tokens.last() {
        return parse_interactive_run(&tokens[..tokens.len() - 1]);
    }
    let mut kept = Vec::with_capacity(tokens.len());
    let mut stdin = None;
    let mut output = None;
    let mut env_set: BTreeMap<String, Value> = BTreeMap::new();
    let mut env_unset: Vec<String> = Vec::new();
    let mut has_env = false;
    let mut index = 0;
    while index < tokens.len() {
        if let Some((suffix, span)) = environment_suffix(tokens, index)? {
            has_env = true;
            match suffix {
                EnvironmentSuffix::Set(fields) => {
                    for (name, value) in fields {
                        if env_set.insert(name.clone(), value).is_some() {
                            bail!("environment name {name:?} is set more than once");
                        }
                    }
                }
                EnvironmentSuffix::Unset(names) => env_unset.extend(names),
            }
            index += span;
            continue;
        }
        match redirect_suffix(tokens, index) {
            Some((RedirectSuffix::Stdin(path), span)) => {
                if stdin.replace(path).is_some() {
                    bail!("only one `and stdin from` redirection is allowed");
                }
                index += span;
            }
            Some((RedirectSuffix::Output { target, path }, span)) => {
                if output.replace((target, path)).is_some() {
                    bail!("only one stderr or stdout redirection is allowed per command");
                }
                index += span;
            }
            None => {
                kept.push(tokens[index].clone());
                index += 1;
            }
        }
    }
    if stdin.is_none() && output.is_none() && !has_env {
        return Ok(vec![parse_line(tokens)?]);
    }
    if let Some(name) = env_unset.iter().find(|name| env_set.contains_key(*name)) {
        bail!("environment name {name:?} is both set and removed");
    }
    let StepKind::Invoke { call, connection } = parse_invocation(&kept)? else {
        bail!("redirection and environment apply only to a native command");
    };
    let mut steps = Vec::with_capacity(4);
    let stdin_present = stdin.is_some();
    if let Some(path) = stdin {
        if connection != Connection::Start {
            bail!("`and stdin from` applies only to a command that starts a pipeline statement");
        }
        steps.push(StepKind::Read {
            path: single_value(&path)?,
            binding: None,
        });
    }
    if has_env {
        if connection == Connection::Pipe {
            bail!("`and environment` applies to a single command, not a pipe stage");
        }
        steps.push(StepKind::Environment {
            set: env_set,
            unset: env_unset,
            workflow_scope: false,
        });
    }
    let consumer = if stdin_present {
        Connection::Then
    } else {
        connection
    };
    if let Some((target, path)) = output {
        if connection == Connection::Pipe {
            bail!("stderr and stdout redirection apply to a single command, not a pipe stage");
        }
        let path = path.as_ref().map(single_value).transpose()?;
        steps.push(StepKind::Redirect { target, path });
    }
    steps.push(StepKind::Invoke {
        call,
        connection: consumer,
    });
    Ok(steps)
}

fn parse_save(tokens: &[Token<'_>]) -> Result<StepKind> {
    let mut cursor = 2;
    if !word_is(tokens.get(cursor), "to") {
        bail!("expected `then save to <value>`");
    }
    cursor += 1;
    if word_is(tokens.get(cursor), "file") {
        cursor += 1;
    }
    let path = parse_value(tokens, &mut cursor)?;
    ensure_end(tokens, cursor)?;
    Ok(StepKind::Save {
        path,
        connection: Connection::Then,
    })
}

fn is_status_suffix(tokens: &[Token<'_>], cursor: usize) -> bool {
    word_is(tokens.get(cursor), "and")
        && word_is(tokens.get(cursor + 1), "keep")
        && word_is(tokens.get(cursor + 2), "status")
}

fn is_discard_stderr_suffix(tokens: &[Token<'_>], cursor: usize) -> bool {
    word_is(tokens.get(cursor), "and")
        && word_is(tokens.get(cursor + 1), "discard")
        && word_is(tokens.get(cursor + 2), "stderr")
}

fn is_result_suffix(tokens: &[Token<'_>], cursor: usize) -> bool {
    word_is(tokens.get(cursor), "and")
        && word_is(tokens.get(cursor + 1), "keep")
        && word_is(tokens.get(cursor + 2), "result")
}

fn is_sensitive_suffix(tokens: &[Token<'_>], cursor: usize) -> bool {
    word_is(tokens.get(cursor), "and")
        && word_is(tokens.get(cursor + 1), "keep")
        && word_is(tokens.get(cursor + 2), "secret")
}

/// Canonical invocation suffix order for `run`/`then`/`pipe to` commands.
///
/// Each family may appear at most once: `as NAME`, `and discard stderr`,
/// `and timeout ...`, `and keep status as NAME`, `and keep result as NAME`,
/// `and keep secret`, `and cache`, then `and retry ...`. Redirection and
/// environment suffixes are stripped before invocation parsing, so they accept
/// any relative order and are not part of this ranking.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum InvocationSuffixKind {
    Binding,
    Discard,
    Timeout,
    Status,
    Result,
    Sensitive,
    Cache,
    Retry,
}

fn suffix_kind_rank(kind: InvocationSuffixKind) -> u8 {
    match kind {
        InvocationSuffixKind::Binding => 0,
        InvocationSuffixKind::Discard => 1,
        InvocationSuffixKind::Timeout => 2,
        InvocationSuffixKind::Status => 3,
        InvocationSuffixKind::Result => 4,
        InvocationSuffixKind::Sensitive => 5,
        InvocationSuffixKind::Cache => 6,
        InvocationSuffixKind::Retry => 7,
    }
}

fn valid_suffix_binding(token: Option<&Token<'_>>) -> bool {
    match token {
        Some(Token::Word(name)) => {
            is_identifier(name) && !matches!(*name, "true" | "false" | "null")
        }
        _ => false,
    }
}

/// Length of a syntactically valid `and retry ...` suffix starting at `cursor`
/// (`and` included), or `None` when the words do not form a valid retry suffix.
fn retry_suffix_len(tokens: &[Token<'_>], cursor: usize) -> Option<usize> {
    if !is_retry_suffix(tokens, cursor) {
        return None;
    }
    let mut index = cursor + 2;
    if !(word_is(tokens.get(index), "up") && word_is(tokens.get(index + 1), "to")) {
        return None;
    }
    let count = match tokens.get(index + 2) {
        Some(Token::Word(count)) => count.parse::<u32>().ok()?,
        _ => return None,
    };
    if !(1..=MAX_RETRIES).contains(&count) {
        return None;
    }
    if !(word_is(tokens.get(index + 3), "times") || word_is(tokens.get(index + 3), "time")) {
        return None;
    }
    index += 4;
    if word_is(tokens.get(index), "even")
        && word_is(tokens.get(index + 1), "if")
        && word_is(tokens.get(index + 2), "uncertain")
    {
        index += 3;
    }
    if word_is(tokens.get(index), "with") && word_is(tokens.get(index + 1), "backoff") {
        let amount = match tokens.get(index + 2) {
            Some(Token::Word(amount)) => amount.parse::<u64>().ok()?,
            _ => return None,
        };
        let unit = match tokens.get(index + 3) {
            Some(Token::Word(unit)) => *unit,
            _ => return None,
        };
        let factor = duration_unit_ms(unit)?;
        let delay = amount.checked_mul(factor)?;
        if delay > MAX_RETRY_BACKOFF_MS {
            return None;
        }
        index += 4;
        if word_is(tokens.get(index), "doubling") {
            index += 1;
        }
    }
    Some(index - cursor)
}

/// One invocation suffix segment within `kept` token order.
struct InvocationSuffix {
    kind: InvocationSuffixKind,
    len: usize,
}

/// Recognize one invocation suffix at `cursor`, in any order. Returns its kind
/// and token length, or `None` when the tokens do not form a valid suffix.
fn invocation_suffix_at(tokens: &[Token<'_>], cursor: usize) -> Option<InvocationSuffix> {
    if word_is(tokens.get(cursor), "as") {
        if valid_suffix_binding(tokens.get(cursor + 1)) {
            return Some(InvocationSuffix {
                kind: InvocationSuffixKind::Binding,
                len: 2,
            });
        }
        return None;
    }
    if !word_is(tokens.get(cursor), "and") {
        return None;
    }
    if is_discard_stderr_suffix(tokens, cursor) {
        return Some(InvocationSuffix {
            kind: InvocationSuffixKind::Discard,
            len: 3,
        });
    }
    if let Some(len) = timeout_suffix_len(tokens, cursor) {
        return Some(InvocationSuffix {
            kind: InvocationSuffixKind::Timeout,
            len,
        });
    }
    if is_status_suffix(tokens, cursor) {
        if word_is(tokens.get(cursor + 3), "as") && valid_suffix_binding(tokens.get(cursor + 4)) {
            return Some(InvocationSuffix {
                kind: InvocationSuffixKind::Status,
                len: 5,
            });
        }
        return None;
    }
    if is_result_suffix(tokens, cursor) {
        if word_is(tokens.get(cursor + 3), "as") && valid_suffix_binding(tokens.get(cursor + 4)) {
            return Some(InvocationSuffix {
                kind: InvocationSuffixKind::Result,
                len: 5,
            });
        }
        return None;
    }
    if is_sensitive_suffix(tokens, cursor) {
        return Some(InvocationSuffix {
            kind: InvocationSuffixKind::Sensitive,
            len: 3,
        });
    }
    if word_is(tokens.get(cursor + 1), "cache") {
        return Some(InvocationSuffix {
            kind: InvocationSuffixKind::Cache,
            len: 2,
        });
    }
    if let Some(len) = retry_suffix_len(tokens, cursor) {
        return Some(InvocationSuffix {
            kind: InvocationSuffixKind::Retry,
            len,
        });
    }
    None
}

/// A safe reorder of trailing invocation suffixes into canonical order.
///
/// `suffix_start` is an index into the caller's full token list where the
/// reorderable trailing region begins. `suffix_order` lists the original token
/// indices of that trailing region in canonical order. Splicing the prefix
/// `tokens[..suffix_start]` with those tokens in order parses, while the
/// original order does not.
pub(crate) struct SuffixOrderRepair {
    pub suffix_start: usize,
    pub suffix_order: Vec<usize>,
}

/// When `tokens` fails to parse only because invocation suffixes are out of
/// order, return how to reorder the trailing region into canonical order.
/// Returns `None` for valid statements and for any other parse failure, so
/// callers never receive a misleading fix.
pub(crate) fn suffix_order_fix(tokens: &[Token<'_>]) -> Option<SuffixOrderRepair> {
    if tokens.is_empty() {
        return None;
    }
    if word_is(tokens.first(), "hand")
        || word_is(tokens.first(), "launch")
        || matches!(tokens.last(), Some(Token::Word("interactively")))
    {
        return None;
    }
    if word_is(tokens.first(), "run") && word_is(tokens.get(1), "program") {
        return None;
    }
    if parse_simple_statement(tokens).is_ok() {
        return None;
    }
    // Strip redirection and environment suffixes, which accept any relative
    // order. A malformed record is a different error, not a suffix-order fix.
    let mut kept: Vec<usize> = Vec::with_capacity(tokens.len());
    let mut trailing: Vec<usize> = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        match environment_suffix(tokens, index) {
            Ok(Some((_, span))) => {
                trailing.extend(index..index + span);
                index += span;
            }
            Ok(None) => match redirect_suffix(tokens, index) {
                Some((_, span)) => {
                    trailing.extend(index..index + span);
                    index += span;
                }
                None => {
                    kept.push(index);
                    index += 1;
                }
            },
            Err(_) => return None,
        }
    }
    if kept.is_empty() {
        return None;
    }
    let kept_tokens: Vec<Token<'_>> = kept.iter().map(|pos| tokens[*pos].clone()).collect();
    if parse_invocation(&kept_tokens).is_ok() {
        return None;
    }
    // Try every core/suffix split, longest core first, so the fix keeps the
    // largest valid prefix and only reorders truly trailing suffixes.
    for split in (0..=kept_tokens.len()).rev() {
        let mut kinds = Vec::new();
        let mut lengths = Vec::new();
        let mut cursor = split;
        let mut seen = std::collections::BTreeSet::new();
        let mut valid = true;
        while cursor < kept_tokens.len() {
            match invocation_suffix_at(&kept_tokens, cursor) {
                Some(suffix) => {
                    if !seen.insert(suffix_kind_rank(suffix.kind)) {
                        valid = false;
                        break;
                    }
                    kinds.push(suffix.kind);
                    lengths.push(suffix.len);
                    cursor += suffix.len;
                }
                None => {
                    valid = false;
                    break;
                }
            }
        }
        if !valid || kinds.len() < 2 {
            continue;
        }
        let mut sorted = kinds.clone();
        sorted.sort_by_key(|kind| suffix_kind_rank(*kind));
        if kinds == sorted {
            continue;
        }
        // Reordered suffix names must stay distinct; otherwise the fix would
        // only trade a syntax error for a duplicate-binding error.
        let mut names = std::collections::BTreeSet::new();
        let mut distinct = true;
        let mut scan = split;
        for (kind, len) in kinds.iter().zip(lengths.iter()) {
            match kind {
                InvocationSuffixKind::Binding => {
                    if let Some(Token::Word(name)) = kept_tokens.get(scan + 1) {
                        if !names.insert((*name).to_owned()) {
                            distinct = false;
                        }
                    }
                }
                InvocationSuffixKind::Status | InvocationSuffixKind::Result => {
                    if let Some(Token::Word(name)) = kept_tokens.get(scan + 4) {
                        if !names.insert((*name).to_owned()) {
                            distinct = false;
                        }
                    }
                }
                _ => {}
            }
            scan += len;
        }
        if !distinct {
            continue;
        }
        // Map kept positions back to original token indices, then order the
        // suffix segments canonically.
        let mut segments: Vec<(InvocationSuffixKind, Vec<usize>)> = Vec::new();
        let mut scan = split;
        for (kind, len) in kinds.iter().zip(lengths.iter()) {
            let original = (scan..scan + len).map(|pos| kept[pos]).collect();
            segments.push((*kind, original));
            scan += len;
        }
        segments.sort_by_key(|(kind, _)| suffix_kind_rank(*kind));
        let mut reordered_kept = kept[..split].to_vec();
        for (_, original) in &segments {
            reordered_kept.extend(original.iter().copied());
        }
        let reordered_kept_tokens: Vec<Token<'_>> = reordered_kept
            .iter()
            .map(|pos| tokens[*pos].clone())
            .collect();
        if parse_invocation(&reordered_kept_tokens).is_err() {
            continue;
        }
        // The trailing region must be contiguous at the end of the line so the
        // fix replaces one span without moving the core.
        let mut suffix_indices: Vec<usize> = kept[split..].to_vec();
        suffix_indices.extend(trailing.iter().copied());
        suffix_indices.sort_unstable();
        let Some(&suffix_start) = suffix_indices.first() else {
            continue;
        };
        if suffix_indices != (suffix_start..tokens.len()).collect::<Vec<_>>() {
            continue;
        }
        if kept[..split] != (0..suffix_start).collect::<Vec<_>>() {
            continue;
        }
        let mut canonical: Vec<usize> = Vec::with_capacity(suffix_indices.len());
        for (_, original) in &segments {
            canonical.extend(original.iter().copied());
        }
        canonical.extend(trailing.iter().copied());
        if canonical == suffix_indices {
            continue;
        }
        let reordered_full: Vec<Token<'_>> = kept[..split]
            .iter()
            .chain(canonical.iter())
            .map(|pos| tokens[*pos].clone())
            .collect();
        if validate_statement(&reordered_full).is_err() {
            continue;
        }
        return Some(SuffixOrderRepair {
            suffix_start,
            suffix_order: canonical,
        });
    }
    None
}

#[derive(Default)]
struct InvocationLayout {
    parameters: BTreeMap<String, Range<usize>>,
    retry_insert_token: usize,
    parameter_insert_token: usize,
}

fn parse_invocation(tokens: &[Token<'_>]) -> Result<StepKind> {
    parse_invocation_with_layout(tokens, None)
}

fn parse_invocation_with_layout(
    tokens: &[Token<'_>],
    mut layout: Option<&mut InvocationLayout>,
) -> Result<StepKind> {
    let (mut cursor, connection) = if word_is(tokens.first(), "run") {
        (1, Connection::Start)
    } else if word_is(tokens.first(), "then") {
        (1, Connection::Then)
    } else if word_is(tokens.first(), "pipe") && word_is(tokens.get(1), "to") {
        (2, Connection::Pipe)
    } else {
        (0, Connection::Start)
    };

    let direct = matches!(tokens.get(cursor), Some(Token::String(_)));
    let operation = if let Some(Token::String(executable)) = tokens.get(cursor) {
        cursor += 1;
        if executable.is_empty() || executable.contains('\0') {
            bail!("executable name must be nonempty and cannot contain a NUL byte");
        }
        executable.clone().into_owned()
    } else {
        let operation_start = cursor;
        while cursor < tokens.len() {
            if cursor > operation_start
                && (word_is(tokens.get(cursor), "with") || word_is(tokens.get(cursor), "as"))
            {
                break;
            }
            if cursor > operation_start
                && word_is(tokens.get(cursor), "and")
                && ((word_is(tokens.get(cursor + 1), "cache") && cursor + 2 == tokens.len())
                    || (direct && is_discard_stderr_suffix(tokens, cursor))
                    || is_timeout_suffix(tokens, cursor)
                    || is_status_suffix(tokens, cursor)
                    || is_result_suffix(tokens, cursor)
                    || is_sensitive_suffix(tokens, cursor)
                    || is_retry_suffix(tokens, cursor))
            {
                break;
            }
            match tokens.get(cursor) {
                Some(Token::Word(_)) => cursor += 1,
                Some(Token::String(_)) => {
                    bail!("operation name must contain words, not quoted values")
                }
                _ => bail!("unexpected punctuation in operation name"),
            }
        }
        if cursor == operation_start {
            bail!("missing operation name");
        }
        let operation_tokens = &tokens[operation_start..cursor];
        let operation_capacity = operation_tokens
            .iter()
            .map(|token| match token {
                Token::Word(word) => word.len(),
                _ => unreachable!(),
            })
            .sum::<usize>()
            + operation_tokens.len()
            - 1;
        let mut operation = String::with_capacity(operation_capacity);
        for token in operation_tokens {
            if !operation.is_empty() {
                operation.push(' ');
            }
            let Token::Word(word) = token else {
                unreachable!();
            };
            operation.push_str(word);
        }
        operation
    };

    let mut parameters = BTreeMap::new();
    if word_is(tokens.get(cursor), "with") {
        cursor += 1;
        loop {
            let name = parse_identifier(tokens.get(cursor), "parameter name")?;
            cursor += 1;
            let value_start = cursor;
            let value = parse_value(tokens, &mut cursor)
                .with_context(|| format!("missing or invalid value for parameter `{name}`"))?;
            if let Some(layout) = layout.as_deref_mut() {
                layout.parameters.insert(name.clone(), value_start..cursor);
            }
            match parameters.entry(name) {
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(value);
                }
                std::collections::btree_map::Entry::Occupied(entry) => {
                    bail!("duplicate parameter `{}`", entry.key());
                }
            }
            let blocked = (word_is(tokens.get(cursor + 1), "cache") && cursor + 2 == tokens.len())
                || (direct && is_discard_stderr_suffix(tokens, cursor))
                || is_timeout_suffix(tokens, cursor)
                || is_status_suffix(tokens, cursor)
                || is_result_suffix(tokens, cursor)
                || is_sensitive_suffix(tokens, cursor)
                || is_retry_suffix(tokens, cursor);
            if word_is(tokens.get(cursor), "and") && !blocked {
                cursor += 1;
                continue;
            }
            break;
        }
    }

    if let Some(layout) = layout.as_deref_mut() {
        // Place new named parameters after existing parameters and before suffixes.
        layout.parameter_insert_token = cursor;
    }

    let binding = if word_is(tokens.get(cursor), "as") {
        cursor += 1;
        let name = parse_binding_identifier(tokens.get(cursor), "binding name")?;
        cursor += 1;
        Some(name)
    } else {
        None
    };
    let discard_stderr = if direct && is_discard_stderr_suffix(tokens, cursor) {
        cursor += 3;
        true
    } else {
        false
    };
    let timeout = if is_timeout_suffix(tokens, cursor) {
        cursor += 2;
        Some(parse_timeout_suffix(tokens, &mut cursor)?)
    } else {
        None
    };
    let (timeout_ms, kill_after_ms, timeout_signal) = match timeout {
        Some((ms, kill_after, signal)) => (Some(ms), kill_after, signal),
        None => (None, None, None),
    };
    let status_binding = if is_status_suffix(tokens, cursor) {
        if !word_is(tokens.get(cursor + 2), "status") || !word_is(tokens.get(cursor + 3), "as") {
            bail!("expected `and keep status as <name>`");
        }
        cursor += 4;
        let name = parse_binding_identifier(tokens.get(cursor), "status binding name")?;
        cursor += 1;
        Some(name)
    } else {
        None
    };
    let result_binding = if is_result_suffix(tokens, cursor) {
        if !word_is(tokens.get(cursor + 2), "result") || !word_is(tokens.get(cursor + 3), "as") {
            bail!("expected `and keep result as <name>`");
        }
        cursor += 4;
        let name = parse_binding_identifier(tokens.get(cursor), "execution result binding name")?;
        cursor += 1;
        Some(name)
    } else {
        None
    };
    let sensitive_binding = if is_sensitive_suffix(tokens, cursor) {
        cursor += 3;
        if binding.is_none() {
            bail!("`and keep secret` requires a named output binding");
        }
        true
    } else {
        false
    };
    let cache = if word_is(tokens.get(cursor), "and")
        && word_is(tokens.get(cursor + 1), "cache")
        && cursor + 2 == tokens.len()
    {
        cursor += 2;
        true
    } else {
        false
    };
    if discard_stderr && cache {
        bail!("`and discard stderr` cannot be combined with `and cache`");
    }
    if timeout_ms.is_some() && cache {
        bail!("`and timeout` cannot be combined with `and cache`");
    }
    if let Some(layout) = layout {
        layout.retry_insert_token = cursor;
    }
    let retry = if is_retry_suffix(tokens, cursor) {
        cursor += 2;
        Some(parse_retry_suffix(tokens, &mut cursor)?)
    } else {
        None
    };
    if retry.is_some() {
        if connection != Connection::Start {
            bail!("`and retry` applies to a `run` command, not `then` or `pipe to`");
        }
        if cache || status_binding.is_some() || result_binding.is_some() {
            bail!(
                "`and retry` cannot be combined with `and cache`, `and keep status`, or `and keep result`"
            );
        }
    }
    ensure_end(tokens, cursor)?;

    Ok(StepKind::Invoke {
        call: Invocation {
            operation,
            direct,
            discard_stderr,
            parameters,
            binding,
            cache,
            sensitive_binding,
            status_binding,
            result_binding,
            retry,
            timeout_ms,
            kill_after_ms,
            timeout_signal,
        },
        connection,
    })
}

/// Parser-derived byte spans for a single invocation, used by structured edits.
pub(crate) struct RepairInvocationLayout {
    #[cfg(feature = "records")]
    pub(crate) parameters: BTreeMap<String, Range<usize>>,
    #[cfg(feature = "records")]
    pub(crate) retry_insert: usize,
    pub(crate) parameter_insert: usize,
    #[cfg(feature = "records")]
    pub(crate) has_retry: bool,
}

pub(crate) fn repair_invocation_layout(source: &str) -> Result<RepairInvocationLayout> {
    let mut tokens = Vec::new();
    let mut ranges = Vec::new();
    tokenize_with_ranges_into(source, &mut tokens, Some(&mut ranges))?;
    if statement_label(&tokens, 1)?.is_some() {
        tokens.remove(0);
        ranges.remove(0);
    }
    // Use the same top-level grammar and suffix validation as execution.
    let steps = parse_simple_statement(&tokens).map_err(|error| {
        let message = format!("{error:#}");
        if message.contains("duplicate parameter `") {
            anyhow!("repair.ambiguous: {message}")
        } else {
            error
        }
    })?;
    let program_call = matches!(steps.last(), Some(StepKind::CallProgram { .. }));
    if !program_call && !matches!(steps.last(), Some(StepKind::Invoke { .. })) {
        bail!("structured edits require an invocation");
    }
    let program_file = program_call
        && word_is(tokens.get(2), "file")
        && matches!(tokens.get(3), Some(Token::String(_)));
    let handoff_prefix = if word_is(tokens.first(), "hand")
        && word_is(tokens.get(1), "over")
        && word_is(tokens.get(2), "to")
    {
        3
    } else if word_is(tokens.first(), "launch") && word_is(tokens.get(1), "detached") {
        2
    } else {
        0
    };
    let detached_output = handoff_prefix == 2
        && tokens.len() >= 4
        && word_is(tokens.get(tokens.len() - 4), "and")
        && word_is(tokens.get(tokens.len() - 3), "output")
        && word_is(tokens.get(tokens.len() - 2), "to")
        && matches!(tokens.last(), Some(Token::String(_)));
    let interactive = word_is(tokens.last(), "interactively");
    let mut kept = Vec::new();
    let mut indices = Vec::new();
    if handoff_prefix != 0 {
        kept.push(Token::Word("run"));
        indices.push(0);
    }
    let mut index = handoff_prefix;
    while index < tokens.len() {
        if detached_output && index == tokens.len() - 4 {
            break;
        }
        if (program_file && index == 3) || (interactive && index + 1 == tokens.len()) {
            index += 1;
        } else if let Some((_, span)) = environment_suffix(&tokens, index)? {
            index += span;
        } else if let Some((_, span)) = redirect_suffix(&tokens, index) {
            index += span;
        } else {
            kept.push(tokens[index].clone());
            indices.push(index);
            index += 1;
        }
    }
    let mut layout = InvocationLayout::default();
    let StepKind::Invoke { call: _call, .. } =
        parse_invocation_with_layout(&kept, Some(&mut layout))?
    else {
        bail!("structured edits require an invocation");
    };
    #[cfg(feature = "records")]
    let mut parameters = BTreeMap::new();
    #[cfg(feature = "records")]
    for (name, token_span) in layout.parameters {
        let first = indices[token_span.start];
        let last = indices[token_span.end - 1];
        parameters.insert(name, ranges[first].start..ranges[last].end);
    }
    #[cfg(feature = "records")]
    let insert = if layout.retry_insert_token == 0 {
        bail!("no invocation suffix position");
    } else {
        ranges[indices[layout.retry_insert_token - 1]].end
    };
    let parameter_insert = if layout.parameter_insert_token == 0 {
        bail!("no invocation parameter position");
    } else {
        ranges[indices[layout.parameter_insert_token - 1]].end
    };
    Ok(RepairInvocationLayout {
        #[cfg(feature = "records")]
        parameters,
        #[cfg(feature = "records")]
        retry_insert: insert,
        parameter_insert,
        #[cfg(feature = "records")]
        has_retry: _call.retry.is_some(),
    })
}

/// Most retries one command may declare; each is a whole extra attempt.
const MAX_RETRIES: u32 = 100;
/// Longest single delay before a retry, one hour.
const MAX_RETRY_BACKOFF_MS: u64 = 3_600_000;

fn is_retry_suffix(tokens: &[Token<'_>], cursor: usize) -> bool {
    word_is(tokens.get(cursor), "and") && word_is(tokens.get(cursor + 1), "retry")
}

/// The words after `and retry`: `up to N times [even if uncertain] [with backoff
/// AMOUNT UNIT [doubling]]`.
fn parse_retry_suffix(tokens: &[Token<'_>], cursor: &mut usize) -> Result<RetryPolicy> {
    if !(word_is(tokens.get(*cursor), "up") && word_is(tokens.get(*cursor + 1), "to")) {
        bail!("expected `and retry up to N times`");
    }
    let retries = match tokens.get(*cursor + 2) {
        Some(Token::Word(count)) => count
            .parse::<u32>()
            .ok()
            .filter(|count| (1..=MAX_RETRIES).contains(count)),
        _ => None,
    }
    .with_context(|| format!("retry count must be between 1 and {MAX_RETRIES}"))?;
    if !(word_is(tokens.get(*cursor + 3), "times") || word_is(tokens.get(*cursor + 3), "time")) {
        bail!("expected `times` after the retry count");
    }
    *cursor += 4;
    let even_if_uncertain = word_is(tokens.get(*cursor), "even")
        && word_is(tokens.get(*cursor + 1), "if")
        && word_is(tokens.get(*cursor + 2), "uncertain");
    if even_if_uncertain {
        *cursor += 3;
    }
    let (backoff_ms, doubling) =
        if word_is(tokens.get(*cursor), "with") && word_is(tokens.get(*cursor + 1), "backoff") {
            let amount = match tokens.get(*cursor + 2) {
                Some(Token::Word(amount)) => amount.parse::<u64>().ok(),
                _ => None,
            }
            .context("backoff must be a whole number of a time unit")?;
            let unit = match tokens.get(*cursor + 3) {
                Some(Token::Word(unit)) => *unit,
                _ => bail!("expected a backoff unit: milliseconds, seconds, minutes, or hours"),
            };
            let factor = duration_unit_ms(unit)
                .with_context(|| format!("unsupported backoff unit `{unit}`"))?;
            let delay = amount
                .checked_mul(factor)
                .filter(|delay| *delay <= MAX_RETRY_BACKOFF_MS)
                .context("backoff must be at most one hour")?;
            *cursor += 4;
            let doubling = word_is(tokens.get(*cursor), "doubling");
            if doubling {
                *cursor += 1;
            }
            (Some(delay), doubling)
        } else {
            (None, false)
        };
    Ok(RetryPolicy {
        retries,
        even_if_uncertain,
        backoff_ms,
        doubling,
    })
}

/// Milliseconds in one duration unit word, as used by `with backoff`.
fn duration_unit_ms(unit: &str) -> Option<u64> {
    match unit {
        "millisecond" | "milliseconds" => Some(1),
        "second" | "seconds" => Some(1_000),
        "minute" | "minutes" => Some(60_000),
        "hour" | "hours" => Some(3_600_000),
        _ => None,
    }
}

/// Refuse `and retry` where the command's invocation is used without a retry loop.
pub(crate) fn forbid_retry(call: &Invocation, context: &str) -> Result<()> {
    if call.retry.is_some() {
        bail!("{context} cannot use `and retry`");
    }
    Ok(())
}

fn is_timeout_suffix(tokens: &[Token<'_>], cursor: usize) -> bool {
    word_is(tokens.get(cursor), "and") && word_is(tokens.get(cursor + 1), "timeout")
}

fn is_kill_after_clause(tokens: &[Token<'_>], cursor: usize) -> Option<usize> {
    if word_is(tokens.get(cursor), "and")
        && word_is(tokens.get(cursor + 1), "then")
        && word_is(tokens.get(cursor + 2), "kill")
        && word_is(tokens.get(cursor + 3), "after")
    {
        Some(4)
    } else if word_is(tokens.get(cursor), "and")
        && word_is(tokens.get(cursor + 1), "kill")
        && word_is(tokens.get(cursor + 2), "after")
    {
        Some(3)
    } else {
        None
    }
}

fn is_timeout_signal_clause(tokens: &[Token<'_>], cursor: usize) -> bool {
    word_is(tokens.get(cursor), "with") && word_is(tokens.get(cursor + 1), "signal")
}

/// Length of a syntactically valid `and timeout AMOUNT UNIT [and [then] kill
/// after AMOUNT UNIT] [with signal NAME]` suffix starting at `cursor` (`and`
/// included), or `None` when the words do not form a valid timeout suffix.
/// Reuses the duration units of `with backoff`.
fn timeout_suffix_len(tokens: &[Token<'_>], cursor: usize) -> Option<usize> {
    if !is_timeout_suffix(tokens, cursor) {
        return None;
    }
    let amount = match tokens.get(cursor + 2) {
        Some(Token::Word(amount)) => amount.parse::<u64>().ok()?,
        _ => return None,
    };
    let unit = match tokens.get(cursor + 3) {
        Some(Token::Word(unit)) => *unit,
        _ => return None,
    };
    let factor = duration_unit_ms(unit)?;
    let delay = amount.checked_mul(factor)?;
    if delay == 0 {
        return None;
    }
    let mut len = 4;
    let mut saw_kill_after = false;
    let mut saw_signal = false;
    loop {
        if let Some(prefix_len) = is_kill_after_clause(tokens, cursor + len) {
            if saw_kill_after {
                return None;
            }
            let grace_amount = match tokens.get(cursor + len + prefix_len) {
                Some(Token::Word(amount)) => amount.parse::<u64>().ok()?,
                _ => return None,
            };
            let grace_unit = match tokens.get(cursor + len + prefix_len + 1) {
                Some(Token::Word(unit)) => *unit,
                _ => return None,
            };
            let grace_factor = duration_unit_ms(grace_unit)?;
            let grace = grace_amount.checked_mul(grace_factor)?;
            if grace == 0 {
                return None;
            }
            saw_kill_after = true;
            len += prefix_len + 2;
        } else if is_timeout_signal_clause(tokens, cursor + len) {
            if saw_signal {
                return None;
            }
            let name = match tokens.get(cursor + len + 2) {
                Some(Token::Word(name)) => *name,
                _ => return None,
            };
            TimeoutSignal::parse(name)?;
            saw_signal = true;
            len += 3;
        } else {
            break;
        }
    }
    Some(len)
}

/// The words after `and timeout`: `AMOUNT UNIT`, optionally followed in either
/// order by `and [then] kill after AMOUNT UNIT` and `with signal NAME`.
fn parse_timeout_duration(tokens: &[Token<'_>], cursor: &mut usize, label: &str) -> Result<u64> {
    let amount = match tokens.get(*cursor) {
        Some(Token::Word(amount)) => amount.parse::<u64>().ok(),
        _ => None,
    }
    .with_context(|| format!("{label} must be a whole number of a time unit"))?;
    let unit = match tokens.get(*cursor + 1) {
        Some(Token::Word(unit)) => *unit,
        _ => bail!("expected a {label} unit: milliseconds, seconds, minutes, or hours"),
    };
    let factor =
        duration_unit_ms(unit).with_context(|| format!("unsupported {label} unit `{unit}`"))?;
    let delay = amount
        .checked_mul(factor)
        .with_context(|| format!("{label} is too large"))?;
    if delay == 0 {
        bail!("{label} must be greater than zero");
    }
    *cursor += 2;
    Ok(delay)
}

fn parse_timeout_suffix(
    tokens: &[Token<'_>],
    cursor: &mut usize,
) -> Result<(u64, Option<u64>, Option<TimeoutSignal>)> {
    let timeout_ms = parse_timeout_duration(tokens, cursor, "timeout")?;
    let mut kill_after_ms = None;
    let mut signal = None;
    loop {
        if let Some(prefix_len) = is_kill_after_clause(tokens, *cursor) {
            if kill_after_ms.is_some() {
                bail!("duplicate `kill after` clause on `and timeout`");
            }
            *cursor += prefix_len;
            kill_after_ms = Some(parse_timeout_duration(tokens, cursor, "kill after")?);
        } else if is_timeout_signal_clause(tokens, *cursor) {
            if signal.is_some() {
                bail!("duplicate `with signal` clause on `and timeout`");
            }
            *cursor += 2;
            let name = match tokens.get(*cursor) {
                Some(Token::Word(name)) => *name,
                _ => bail!("expected a timeout signal name: TERM, INT, HUP, or KILL"),
            };
            let parsed = TimeoutSignal::parse(name).with_context(|| {
                format!("unsupported timeout signal `{name}`; expected TERM, INT, HUP, or KILL")
            })?;
            *cursor += 1;
            signal = Some(parsed);
        } else {
            break;
        }
    }
    Ok((timeout_ms, kill_after_ms, signal))
}

/// Refuse `and timeout` where the command's invocation runs without a native
/// pipeline group to bound, so a declared bound is never silently ignored.
pub(crate) fn forbid_timeout(call: &Invocation, context: &str) -> Result<()> {
    if call.timeout_ms.is_some() || call.kill_after_ms.is_some() || call.timeout_signal.is_some() {
        bail!("{context} cannot use `and timeout`");
    }
    Ok(())
}

const MAX_VALUE_NESTING: usize = 64;

fn parse_value(tokens: &[Token<'_>], cursor: &mut usize) -> Result<Value> {
    parse_value_depth(tokens, cursor, 0)
}

fn parse_value_depth(tokens: &[Token<'_>], cursor: &mut usize, depth: usize) -> Result<Value> {
    let token = tokens
        .get(*cursor)
        .ok_or_else(|| anyhow!("missing value"))?;
    match token {
        Token::String(value) => {
            *cursor += 1;
            Ok(Value::String(value.clone().into_owned()))
        }
        Token::Word(word) if *word == "true" || *word == "false" => {
            *cursor += 1;
            Ok(Value::Bool(*word == "true"))
        }
        Token::Word("null") => {
            *cursor += 1;
            Ok(Value::Null)
        }
        Token::Word(word) => {
            *cursor += 1;
            if word
                .as_bytes()
                .first()
                .is_some_and(|byte| byte.is_ascii_digit() || matches!(*byte, b'-' | b'+'))
            {
                let number = word.parse::<serde_json::Number>().map_err(|_| {
                    anyhow!("invalid JSON number `{word}`; quote it as a string if it is a mode or identifier")
                })?;
                Ok(number
                    .as_i64()
                    .map_or(Value::Number(number), Value::Integer))
            } else if is_identifier(word) {
                Ok(Value::Reference((*word).to_owned()))
            } else {
                bail!("invalid value `{word}`; quote strings containing spaces or punctuation")
            }
        }
        Token::LeftBracket => {
            if depth >= MAX_VALUE_NESTING {
                bail!("value nesting exceeds the maximum depth of {MAX_VALUE_NESTING}");
            }
            *cursor += 1;
            let mut values = Vec::new();
            if matches!(tokens.get(*cursor), Some(Token::RightBracket)) {
                *cursor += 1;
                return Ok(Value::List(values));
            }
            loop {
                values.push(parse_value_depth(tokens, cursor, depth + 1)?);
                match tokens.get(*cursor) {
                    Some(Token::Comma) => {
                        *cursor += 1;
                        if matches!(tokens.get(*cursor), Some(Token::RightBracket)) {
                            bail!("trailing comma in list");
                        }
                    }
                    Some(Token::RightBracket) => {
                        *cursor += 1;
                        break;
                    }
                    _ => bail!("expected `,` or `]` in list"),
                }
            }
            Ok(Value::List(values))
        }
        Token::LeftBrace => {
            if depth >= MAX_VALUE_NESTING {
                bail!("value nesting exceeds the maximum depth of {MAX_VALUE_NESTING}");
            }
            *cursor += 1;
            let mut fields = BTreeMap::new();
            if matches!(tokens.get(*cursor), Some(Token::RightBrace)) {
                *cursor += 1;
                return Ok(Value::Record(fields));
            }
            loop {
                let Some(Token::String(key)) = tokens.get(*cursor) else {
                    bail!("JSON object keys must be quoted strings");
                };
                let key = key.clone().into_owned();
                *cursor += 1;
                if !matches!(tokens.get(*cursor), Some(Token::Colon)) {
                    bail!("expected `:` after JSON object key");
                }
                *cursor += 1;
                let value = parse_value_depth(tokens, cursor, depth + 1)?;
                if fields.insert(key.clone(), value).is_some() {
                    bail!("duplicate JSON object key {key:?}");
                }
                match tokens.get(*cursor) {
                    Some(Token::Comma) => {
                        *cursor += 1;
                        if matches!(tokens.get(*cursor), Some(Token::RightBrace)) {
                            bail!("trailing comma in JSON object");
                        }
                    }
                    Some(Token::RightBrace) => {
                        *cursor += 1;
                        break;
                    }
                    _ => bail!("expected `,` or `}}` in JSON object"),
                }
            }
            Ok(Value::Record(fields))
        }
        Token::RightBracket => bail!("unexpected `]` while reading value"),
        Token::RightBrace => bail!("unexpected `}}` while reading value"),
        Token::Comma => bail!("unexpected `,` while reading value"),
        Token::Colon => bail!("unexpected `:` while reading value"),
    }
}

fn parse_identifier(token: Option<&Token<'_>>, description: &str) -> Result<String> {
    match token {
        Some(Token::Word(word)) if is_identifier(word) => Ok((*word).to_owned()),
        Some(_) => bail!("invalid {description}; expected an identifier"),
        None => bail!("missing {description}"),
    }
}

fn parse_binding_identifier(token: Option<&Token<'_>>, description: &str) -> Result<String> {
    let name = parse_identifier(token, description)?;
    if matches!(name.as_str(), "true" | "false" | "null") {
        bail!("reserved literal `{name}` cannot be used as a {description}");
    }
    Ok(name)
}

pub(crate) fn is_identifier(word: &str) -> bool {
    let mut bytes = word.bytes();
    matches!(bytes.next(), Some(b'_' | b'A'..=b'Z' | b'a'..=b'z'))
        && bytes.all(|byte| matches!(byte, b'_' | b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9'))
}

fn word_is(token: Option<&Token<'_>>, expected: &str) -> bool {
    matches!(token, Some(Token::Word(word)) if *word == expected)
}

fn ensure_end(tokens: &[Token<'_>], cursor: usize) -> Result<()> {
    if cursor == tokens.len() {
        Ok(())
    } else {
        Err(LocatedParseError::token(
            format!("stray token `{}`", token_text(&tokens[cursor])),
            cursor,
        )
        .into())
    }
}

fn token_text(token: &Token<'_>) -> String {
    match token {
        Token::Word(word) => (*word).to_owned(),
        Token::String(value) => format!("\"{value}\""),
        Token::LeftBracket => "[".into(),
        Token::RightBracket => "]".into(),
        Token::Comma => ",".into(),
        Token::LeftBrace => "{".into(),
        Token::RightBrace => "}".into(),
        Token::Colon => ":".into(),
    }
}

/// One statement form in the machine-readable grammar. `rule` names the production,
/// `body` is its right-hand side in GBNF syntax (terminal rules come from
/// `gbnf_grammar`), and `example` is program text that uses the form. Each example
/// must parse and appear verbatim in docs/grammar.md, which the grammar tests check.
#[derive(Debug, Clone, Copy)]
pub struct GrammarForm {
    pub rule: &'static str,
    pub body: &'static str,
    pub example: &'static str,
}

/// The single table of statement forms behind `gbnf_grammar`. Only forms that
/// are one logical line and unindented are listed here; blocks, declarations
/// with options, and the other forms in docs/grammar.md are not yet encoded.
pub const GRAMMAR_FORMS: &[GrammarForm] = &[
    GrammarForm {
        rule: "accept-decl",
        body: r#""accept " name " as " type-name"#,
        example: r#"accept name as text
"#,
    },
    GrammarForm {
        rule: "produce-decl",
        body: r#""produce " output-type (" described as " text)?"#,
        example: r#"produce json described as "Report with per-host status"
"#,
    },
    GrammarForm {
        rule: "run-direct",
        body: r#""run " text (" with " argument (" and " argument)*)? (" as " name)?"#,
        example: r#"run "printf" with arguments ["count"] as label
"#,
    },
    GrammarForm {
        rule: "run-applet",
        body: r#""run " applet (" with " argument (" and " argument)*)? (" as " name)?"#,
        example: r#"accept text as text
run text.trim_final_lf with text text as trimmed
"#,
    },
    GrammarForm {
        rule: "then-stmt",
        body: r#""then " target (" with " argument (" and " argument)*)? (" as " name)?"#,
        example: r#"run "printf" with arguments ["a\nb\n"]
then "wc" with arguments ["-l"]
"#,
    },
    GrammarForm {
        rule: "pipe-stmt",
        body: r#""pipe to " target (" with " argument (" and " argument)*)? (" as " name)?"#,
        example: r#"run "printf" with arguments ["a\nb\n"]
pipe to "wc" with arguments ["-l"]
"#,
    },
    GrammarForm {
        rule: "use-value",
        body: r#""use value " value (" as " name)?"#,
        example: r#"use value "hello"
then tr with from "[:lower:]" and to "[:upper:]"
"#,
    },
    GrammarForm {
        rule: "use-folder",
        body: r#""use folder " value"#,
        example: r#"use folder "work"
run pwd
"#,
    },
];

/// Terminal and shared rules of the generated GBNF, following the notation in
/// docs/grammar.md. Lists take no nested lists and no line breaks.
const GBNF_TERMINALS: &str = r#"root ::= statement ("\n" statement)* "\n"
text ::= "\"" ([^"\\\n] | "\\" [^\n])* "\""
integer ::= "-"? [0-9]+
boolean ::= "true" | "false"
name ::= [A-Za-z_] [A-Za-z0-9_]*
applet ::= name ("." name)*
target ::= text | applet
type-name ::= "text" | "integer" | "boolean" | "list of text" | "json"
output-type ::= "text" | "integer" | "boolean" | "list of text" | "json" | "none"
item ::= text | integer | boolean | name
list ::= "[" " "? (item (" "? "," " "? item)*)? "]"
value ::= text | integer | boolean | name | list
argument ::= "arguments " list | "flags " list | name " " value
"#;

/// GBNF (llama.cpp grammar format) for the statement forms in `GRAMMAR_FORMS`.
/// The `statement` rule is the alternation of every form rule, so the generated
/// text cannot list a form the table does not have.
pub fn gbnf_grammar() -> String {
    let forms: Vec<&str> = GRAMMAR_FORMS.iter().map(|form| form.rule).collect();
    let mut grammar = format!("statement ::= {}\n", forms.join(" | "));
    grammar.push_str(GBNF_TERMINALS);
    for form in GRAMMAR_FORMS {
        grammar.push_str(&format!("{} ::= {}\n", form.rule, form.body));
    }
    grammar
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_nul_in_command_environment_is_rejected_during_parse() {
        let error = parse("run \"env\" and environment {\"A\": \"x\\u0000y\"}\n").unwrap_err();
        assert!(error.to_string().contains("environment value"));
        assert!(error.to_string().contains("NUL byte"));
    }

    #[test]
    fn control_characters_in_command_environment_names_are_rejected_during_parse() {
        for name in ["BAD\\u001bNAME", "BAD\\u009bNAME"] {
            let source = format!("run \"env\" and environment {{\"{name}\": \"x\"}}\n");
            let error = parse(&source).unwrap_err();
            assert!(
                error.to_string().contains("invalid environment name"),
                "{error}"
            );
        }

        let source = "run \"env\" and without environment [\"BAD\\u001bNAME\"]\n";
        let error = parse(source).unwrap_err();
        assert!(
            error.to_string().contains("invalid environment name"),
            "{error}"
        );
    }

    #[test]
    fn produce_declares_each_result_type_with_and_without_a_description() {
        for (line, kind) in [
            ("produce text", OutputType::Text),
            ("produce integer", OutputType::Integer),
            ("produce boolean", OutputType::Boolean),
            ("produce list of text", OutputType::TextList),
            ("produce json", OutputType::Json),
            ("produce none", OutputType::None),
        ] {
            let plain = parse(&format!("{line}\n")).expect(line);
            let output = plain.output.expect(line);
            assert_eq!(
                (output.kind, output.description, output.line),
                (kind, None, 1)
            );
            let described = parse(&format!("{line} described as \"Result\"\n")).expect(line);
            let output = described.output.expect(line);
            assert_eq!(output.kind, kind);
            assert_eq!(output.description.as_deref(), Some("Result"));
        }
    }

    #[test]
    fn produce_is_optional_and_takes_its_place_before_statements() {
        assert!(parse("run \"true\"\n").unwrap().output.is_none());
        let program = parse("accept name as text\nproduce text\nrun \"true\"\n").unwrap();
        assert_eq!(program.output.map(|output| output.line), Some(2));
        assert_eq!(program.inputs.len(), 1);
    }

    #[test]
    fn produce_near_misses_are_parse_errors() {
        for (source, expected) in [
            ("produce\n", "output type must be"),
            (
                "produce text described as\n",
                "must be followed by a quoted",
            ),
            (
                "produce text described \"Result\"\n",
                "stray token `described`",
            ),
            ("produce text extra\n", "stray token `extra`"),
            ("produce bytes\n", "output type must be"),
            ("produce list of integer\n", "output type must be"),
            ("produce list of json\n", "output type must be"),
            (
                "produce integer one of [\"a\", \"b\"]\n",
                "applies only to text outputs",
            ),
            ("produce schema.json\n", "output type must be"),
            ("produce text\nproduce json\n", "already declares it"),
            (
                "run \"true\"\nproduce text\n",
                "must precede executable statements",
            ),
            ("result: produce text\n", "cannot precede a declaration"),
        ] {
            let error = parse(source).expect_err(source);
            let message = format!("{error:#}");
            assert!(message.contains(expected), "{source}: {message}");
        }
    }

    #[test]
    fn a_second_produce_names_both_lines() {
        let error = parse("accept x as text\nproduce text\nproduce json\n").unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message
                .contains("line 3: a program declares one output, and line 2 already declares it"),
            "{message}"
        );
    }

    #[test]
    fn produce_is_a_reserved_statement_head() {
        assert!(STATEMENT_KEYWORDS.contains(&"produce"));
        assert!(parse("produce text\n").is_ok());
    }

    #[test]
    fn null_is_reserved_for_binding_names() {
        let tokens = tokenize("null").unwrap();
        let error = parse_binding_identifier(tokens.first(), "binding name").unwrap_err();
        assert!(error.to_string().contains("reserved literal `null`"));
    }

    #[cfg(feature = "lsp")]
    #[test]
    fn statement_completion_covers_every_keyword() {
        // `cd` names an applet operation completed after `run`, `interactively`
        // and `redirect` are suffixes covered by `invocation_suffix_forms`, and
        // `until` reserves a future loop word: it appears in no parser, a
        // `grep` for `until` outside this list and the keyword table finds no
        // consumer, so it intentionally has no statement form yet.
        // (`stream from` is the streaming DSL in `stream.rs`, not program
        // grammar, so it is correctly absent here too.)
        const NON_STATEMENT_HEADS: &[&str] = &["cd", "interactively", "redirect", "until"];
        let forms = statement_completion_forms();
        for keyword in STATEMENT_KEYWORDS {
            if NON_STATEMENT_HEADS.contains(keyword) {
                continue;
            }
            let covered = forms
                .iter()
                .any(|form| form.label.split(' ').next() == Some(*keyword));
            assert!(
                covered,
                "completion is missing a form for statement keyword `{keyword}`; \
                 add one to `statement_completion_forms`"
            );
        }
        // Full-label coverage: the first-word check above would miss a new
        // head sharing an existing first word (another `with ...` form), so
        // every form label is listed. Adding or removing a statement form
        // must update this list.
        const REQUIRED_FORMS: &[&str] = &[
            "accept",
            "break",
            "cancel",
            "catch",
            "continue",
            "define a program named",
            "every",
            "execute 1",
            "exit with status",
            "fail with message",
            "finally",
            "for each",
            "hand over to",
            "if",
            "inspect",
            "launch detached",
            "listen to",
            "on exit",
            "on interrupt",
            "on schedule",
            "otherwise",
            "otherwise if",
            "parallel",
            "parallel for each",
            "pipe to",
            "produce",
            "race",
            "read",
            "read from stdin",
            "repeat",
            "return",
            "run",
            "run program",
            "run program file",
            "spawn as",
            "await",
            "take",
            "then",
            "then append to",
            "then capture bytes as",
            "then encode",
            "then parse json as",
            "then save to",
            "try",
            "use bytes",
            "use environment",
            "use folder",
            "use value",
            "use without environment",
            "whenever a line arrives as",
            "while",
            "with temporary directory as",
            "with temporary file as",
        ];
        for required in REQUIRED_FORMS {
            assert!(
                forms.iter().any(|form| form.label == *required),
                "completion is missing the `{required}` statement form"
            );
        }
        let distinct: std::collections::BTreeSet<&str> =
            forms.iter().map(|form| form.label).collect();
        assert_eq!(
            distinct.len(),
            forms.len(),
            "statement completion form labels must be distinct"
        );
        assert_eq!(
            forms.len(),
            REQUIRED_FORMS.len(),
            "statement completion added or dropped a form; update REQUIRED_FORMS"
        );
        const REQUIRED_SUFFIXES: &[&str] = &[
            "as",
            "and discard stderr",
            "and timeout",
            "and keep status as",
            "and keep result as",
            "and keep secret",
            "and cache",
            "and retry up to",
            "and stdin from",
            "and stderr to",
            "and stderr appended to",
            "and stderr merged",
            "and stdout to stderr",
            "and environment",
            "and without environment",
            "and output to",
            "interactively",
        ];
        let suffixes = invocation_suffix_forms();
        for required in REQUIRED_SUFFIXES {
            assert!(
                suffixes.iter().any(|form| form.label == *required),
                "completion is missing the `{required}` invocation suffix"
            );
        }
        assert_eq!(
            suffixes.len(),
            REQUIRED_SUFFIXES.len(),
            "invocation suffixes added or dropped a form; update REQUIRED_SUFFIXES"
        );
        // The core families must follow the canonical `suffixes` grammar
        // order enforced by `suffix_kind_rank` and the `parse.suffix_order`
        // diagnostic, so following a suggestion never needs a reorder fix.
        let position = |label: &str| {
            suffixes
                .iter()
                .position(|form| form.label == label)
                .unwrap_or(usize::MAX)
        };
        let core = [
            "as",
            "and discard stderr",
            "and timeout",
            "and keep status as",
            "and keep result as",
            "and keep secret",
            "and cache",
            "and retry up to",
        ];
        let order: Vec<usize> = core.iter().map(|label| position(label)).collect();
        let mut sorted = order.clone();
        sorted.sort_unstable();
        assert_eq!(
            order, sorted,
            "invocation suffixes are out of canonical order"
        );
    }

    #[test]
    fn parses_readable_sample_and_keeps_source_lines() {
        let program = parse(
            "# input\nuse folder \"work\"\nread file \"notes.txt\" as notes\ncount lines with source notes and limit 10 as total and cache\nthen save to file \"summary.txt\" # output\n",
        )
        .unwrap();
        assert_eq!(program.steps.len(), 4);
        assert_eq!(program.steps[0].line, 2);
        assert_eq!(program.steps[1].line, 3);
        assert_eq!(program.steps[2].line, 4);
        assert_eq!(program.steps[3].line, 5);
        assert_eq!(program.trigger, None);
        assert!(matches!(&program.steps[2].kind,
            StepKind::Invoke { call, connection: Connection::Start }
                if call.operation == "count lines"
                    && call.binding.as_deref() == Some("total")
                    && call.cache
                    && call.parameters.get("limit") == Some(&Value::Integer(10))));
    }

    #[test]
    fn strings_keep_keywords_comments_and_escapes_as_literals() {
        let program = parse(
            r##"run printf with text "and discard stderr # as then \"quoted\"" as output # comment"##,
        )
        .unwrap();
        let StepKind::Invoke { call, .. } = &program.steps[0].kind else {
            panic!()
        };
        assert_eq!(
            call.parameters.get("text"),
            Some(&Value::String(
                "and discard stderr # as then \"quoted\"".into()
            ))
        );
        assert_eq!(call.binding.as_deref(), Some("output"));
    }

    #[test]
    fn direct_stderr_discard_precedes_status_and_result_and_keeps_legacy_serde() {
        let program = parse(
            "run \"printf\" with arguments [\"x\"] as output and discard stderr and keep status as code and keep result as execution\n",
        )
        .unwrap();
        let StepKind::Invoke { call, .. } = &program.steps[0].kind else {
            panic!();
        };
        assert!(call.direct);
        assert!(call.discard_stderr);
        assert_eq!(call.binding.as_deref(), Some("output"));
        assert_eq!(call.status_binding.as_deref(), Some("code"));
        assert_eq!(call.result_binding.as_deref(), Some("execution"));
        assert!(serde_json::to_string(&program)
            .unwrap()
            .contains("\"discard_stderr\":true"));

        let legacy = parse("run printf with arguments [\"x\"]\n").unwrap();
        let serialized = serde_json::to_value(&legacy).unwrap();
        assert!(!serialized.to_string().contains("discard_stderr"));
        let decoded: Program = serde_json::from_value(serialized).unwrap();
        assert_eq!(legacy, decoded);

        let comment =
            parse("run \"printf\" with arguments [\"x\"] # and discard stderr\n").unwrap();
        let StepKind::Invoke { call, .. } = &comment.steps[0].kind else {
            panic!();
        };
        assert!(!call.discard_stderr);
    }

    #[test]
    fn parses_secret_output_modifier_only_with_a_named_binding() {
        let program =
            parse("run \"pass\" with arguments [\"show\", \"api\"] as token and keep secret\n")
                .unwrap();
        let StepKind::Invoke { call, .. } = &program.steps[0].kind else {
            panic!();
        };
        assert_eq!(call.binding.as_deref(), Some("token"));
        assert!(call.sensitive_binding);
        assert!(parse("run \"pass\" and keep secret\n").is_err());
        // The name comes after `as`, never after the `and keep secret` suffix.
        assert!(parse("run \"pass\" and keep secret as token\n").is_err());
        assert!(parse("run \"pass\" as token and keep secret and keep secret\n").is_err());
        // `secret` is not a reserved word, so it is a valid binding name.
        let program =
            parse("run \"pass\" with arguments [\"show\"] as secret and keep secret\n").unwrap();
        let StepKind::Invoke { call, .. } = &program.steps[0].kind else {
            panic!();
        };
        assert_eq!(call.binding.as_deref(), Some("secret"));
        assert!(call.sensitive_binding);
    }

    #[test]
    fn stderr_discard_is_restricted_to_supported_direct_calls() {
        for source in [
            "run \"printf\" with arguments [\"x\"] and discard stderr and cache\n",
            "spawn as child\n  run \"printf\" with arguments [\"x\"] and discard stderr\n",
        ] {
            let error = parse(source).unwrap_err();
            assert!(
                format!("{error:#}").contains("discard stderr")
                    || format!("{error:#}").contains("discard stdout"),
                "unexpected error for {source:?}: {error:#}"
            );
        }
        assert!(parse("run program child and discard stderr\n").is_err());
    }

    #[test]
    fn run_program_calls_reject_interactively() {
        for source in [
            "run program emit interactively\n",
            "define a program named emit\n  run pwd\nrun program emit interactively\n",
        ] {
            let error = parse(source).unwrap_err();
            assert!(
                format!("{error:#}").contains("`interactively`"),
                "unexpected error for {source:?}: {error:#}"
            );
        }
    }

    #[test]
    fn named_app_parameters_and_operations_keep_discard_words_as_literals() {
        let program = parse("run renderer with text label and discard \"stderr\"\n").unwrap();
        let StepKind::Invoke { call, .. } = &program.steps[0].kind else {
            panic!();
        };
        assert!(!call.direct);
        assert!(!call.discard_stderr);
        assert_eq!(call.operation, "renderer");
        assert_eq!(
            call.parameters.get("discard"),
            Some(&Value::String("stderr".into()))
        );

        let program = parse("run renderer and discard stderr\n").unwrap();
        let StepKind::Invoke { call, .. } = &program.steps[0].kind else {
            panic!();
        };
        assert!(!call.discard_stderr);
        assert_eq!(call.operation, "renderer and discard stderr");
    }

    #[test]
    fn tokenization_preserves_multibyte_words_and_quoted_values() {
        let program = parse("run café printer with label \"naïve 🐈\"").unwrap();
        let StepKind::Invoke { call, .. } = &program.steps[0].kind else {
            panic!()
        };
        assert_eq!(call.operation, "café printer");
        assert_eq!(
            call.parameters.get("label"),
            Some(&Value::String("naïve 🐈".into()))
        );
    }

    #[test]
    fn tokenizer_words_borrow_the_original_utf8_source() {
        let source = String::from("café printer");
        let tokens = tokenize(&source).unwrap();
        let Token::Word(word) = &tokens[0] else {
            panic!()
        };
        assert_eq!(*word, "café");
        assert!(std::ptr::eq::<str>(*word, &source[.."café".len()]));
    }

    #[test]
    fn plain_unicode_json_string_tokens_borrow_and_keep_debug_format() {
        let source = String::from("\"snow 雪\"");
        let tokens = tokenize(&source).unwrap();
        let Token::String(Cow::Borrowed(value)) = &tokens[0] else {
            panic!("unescaped string should borrow from the input")
        };
        assert_eq!(*value, "snow 雪");
        assert!(std::ptr::eq::<str>(*value, &source[1..source.len() - 1]));
        assert_eq!(format!("{:?}", tokens[0]), "String(\"snow 雪\")");
        assert_eq!(
            format!("{:?}", Token::String(Cow::Owned(String::from("plain")))),
            "String(\"plain\")"
        );
    }

    #[test]
    fn escaped_json_strings_keep_serde_decoding_and_owned_values() {
        let literal = r#""line\nquote: \" slash: \\ solidus: \/ nul: \u0000 astral: \uD83D\uDE00""#;
        let tokens = tokenize(literal).unwrap();
        let Token::String(Cow::Owned(value)) = &tokens[0] else {
            panic!("escaped string should use the JSON decoder")
        };
        assert_eq!(
            value,
            "line\nquote: \" slash: \\ solidus: / nul: \0 astral: 😀"
        );
    }

    #[test]
    fn raw_json_controls_fall_back_to_the_same_malformed_string_error() {
        for control in 0..=0x1f {
            let control = char::from_u32(control).unwrap();
            let literal = format!("\"before{control}after\"");
            let error = tokenize(&literal).unwrap_err().to_string();
            assert_eq!(error, format!("malformed quoted string {literal}"));
        }
    }

    #[test]
    fn malformed_escape_keeps_later_lexical_error_precedence_and_line_number() {
        let error = parse("run\nrun printf with message \"bad\\q\"").unwrap_err();
        assert_eq!(
            format!("{error:#}"),
            "line 2: malformed quoted string \"bad\\q\""
        );
    }

    #[test]
    fn parsed_plain_string_values_are_owned_after_source_is_dropped() {
        let program = {
            let source = String::from("run printf with message \"plain 雪\"");
            parse(&source).unwrap()
        };
        let StepKind::Invoke { call, .. } = &program.steps[0].kind else {
            panic!()
        };
        assert_eq!(
            call.parameters.get("message"),
            Some(&Value::String("plain 雪".into()))
        );
    }

    #[test]
    fn borrowed_word_errors_keep_the_same_token_text() {
        let error = parse("read file \"notes.txt\" naïve")
            .unwrap_err()
            .to_string();
        assert_eq!(error, "line 1: stray token `naïve`");
    }

    #[test]
    fn parses_lists_booleans_references_and_connections() {
        let program = parse(
            "run printf with values [1, true, name, \"two words\"] and enabled false\nthen count lines\npipe to filter with pattern \"x\"\n",
        )
        .unwrap();
        assert!(matches!(&program.steps[0].kind,
        StepKind::Invoke { call, connection: Connection::Start }
            if call.operation == "printf"
                && call.parameters.get("values") == Some(&Value::List(vec![
                    Value::Integer(1), Value::Bool(true), Value::Reference("name".into()), Value::String("two words".into())
                ]))));
        assert!(matches!(
            &program.steps[1].kind,
            StepKind::Invoke {
                connection: Connection::Then,
                ..
            }
        ));
        assert!(matches!(
            &program.steps[2].kind,
            StepKind::Invoke {
                connection: Connection::Pipe,
                ..
            }
        ));
    }

    #[test]
    fn allows_keyword_command_names_and_parameter_named_cache() {
        let as_command = parse("run as with path \"input.s\" as result").unwrap();
        assert!(matches!(
            &as_command.steps[0].kind,
            StepKind::Invoke { call, .. }
                if call.operation == "as"
                    && call.parameters.get("path") == Some(&Value::String("input.s".into()))
                    && call.binding.as_deref() == Some("result")
        ));

        for (value, expected) in [
            ("false", Value::Bool(false)),
            ("\"off\"", Value::String("off".into())),
            ("cached", Value::Reference("cached".into())),
        ] {
            let source = format!("run tool with mode \"x\" and cache {value}");
            let program = parse(&source).unwrap();
            let StepKind::Invoke { call, .. } = &program.steps[0].kind else {
                panic!()
            };
            assert_eq!(call.parameters.get("cache"), Some(&expected), "{source}");
            assert!(!call.cache, "{source}");
        }

        let modifier = parse("run tool with mode \"x\" and cache").unwrap();
        assert!(matches!(
            &modifier.steps[0].kind,
            StepKind::Invoke { call, .. }
                if call.cache && !call.parameters.contains_key("cache")
        ));
    }

    #[test]
    fn rejects_bad_syntax_with_line_number() {
        for source in [
            "run printf with value",
            "run printf with x [1,]",
            "read file \"unterminated",
            "run printf trailing [",
            "read file path as 3bad",
        ] {
            let error = parse(source).unwrap_err().to_string();
            assert!(error.contains("line 1"), "{source:?}: {error}");
        }
    }

    #[test]
    fn rejects_duplicate_parameters_and_empty_control_blocks() {
        let duplicate = parse("run printf with x 1 and x 2")
            .unwrap_err()
            .to_string();
        assert!(duplicate.contains("line 1") && duplicate.contains("duplicate parameter `x`"));
        let loop_error = parse("for each file in inputs").unwrap_err().to_string();
        assert_eq!(
            loop_error,
            "line 1: loop body must contain an indented statement"
        );
    }

    #[test]
    fn parses_every_and_cron_triggers_with_body_line_numbers() {
        let every =
            parse("use folder \"work\"\nevery 2 minutes\n  count lines\n  then summarize\n")
                .unwrap();
        assert_eq!(
            every.trigger,
            Some(Trigger::Every {
                interval_ms: 120_000,
                line: 2
            })
        );
        assert_eq!(
            every.steps.iter().map(|step| step.line).collect::<Vec<_>>(),
            vec![1, 3, 4]
        );

        let cron = parse("on schedule \"*/5 * * * *\"\n    refresh\n").unwrap();
        assert_eq!(
            cron.trigger,
            Some(Trigger::Cron {
                expression: "*/5 * * * *".into(),
                line: 1
            })
        );
        assert_eq!(cron.steps[0].line, 2);
    }

    #[test]
    fn shared_token_arena_preserves_blank_and_comment_line_positions() {
        let program = parse(
            "# heading\n\nuse folder \"work\"\n\n# interval\nevery 2 minutes\n\n  count lines\n\n  then summarize\n\n# trailing comment\n",
        )
        .unwrap();
        assert_eq!(
            program.trigger,
            Some(Trigger::Every {
                interval_ms: 120_000,
                line: 6,
            })
        );
        assert_eq!(
            program
                .steps
                .iter()
                .map(|step| step.line)
                .collect::<Vec<_>>(),
            vec![3, 8, 10]
        );
    }

    #[test]
    fn parses_stdin_and_applet_listeners() {
        let stdin = parse("listen to stdin\nwhenever a line arrives as message\n  count words with text message\n").unwrap();
        assert_eq!(
            stdin.trigger,
            Some(Trigger::Listen {
                source: ListenSource::Stdin,
                binding: "message".into(),
                line: 1,
            })
        );
        assert_eq!(stdin.steps[0].line, 3);

        let applet = parse("listen to watch queue with topic \"jobs\" and limit 5\nwhenever a line arrives as item\n  process with input item\n").unwrap();
        let Some(Trigger::Listen {
            source: ListenSource::Applet(call),
            binding,
            line,
        }) = applet.trigger
        else {
            panic!()
        };
        assert_eq!(line, 1);
        assert_eq!(binding, "item");
        assert_eq!(call.operation, "watch queue");
        assert_eq!(call.parameters.get("limit"), Some(&Value::Integer(5)));

        let no_parameters = parse(
            "listen to kernel messages\nwhenever a line arrives as event\n  process with input event\n",
        )
        .unwrap();
        let Some(Trigger::Listen {
            source: ListenSource::Applet(call),
            binding,
            ..
        }) = no_parameters.trigger
        else {
            panic!()
        };
        assert_eq!(call.operation, "kernel messages");
        assert!(call.parameters.is_empty());
        assert_eq!(binding, "event");

        let one_word =
            parse("listen to pwd\nwhenever a line arrives as record\n  count lines\n").unwrap();
        assert!(matches!(
            one_word.trigger,
            Some(Trigger::Listen {
                source: ListenSource::Applet(Invocation { ref operation, ref parameters, .. }),
                ..
            }) if operation == "pwd" && parameters.is_empty()
        ));
    }

    #[test]
    fn keeps_builtin_cd_as_setup_before_listener_trigger() {
        let program = parse(
            "run cd with path \"./spool\"\nlisten to stdin\nwhenever a line arrives as message\n  process with input message\n",
        )
        .unwrap();
        assert_eq!(program.steps[0].line, 1);
        assert!(matches!(
            &program.steps[0].kind,
            StepKind::Invoke {
                call,
                connection: Connection::Start
            } if call.operation == "cd"
        ));
        assert_eq!(program.steps[1].line, 4);
        assert!(matches!(
            program.trigger,
            Some(Trigger::Listen { line: 2, .. })
        ));
    }

    #[test]
    fn rejects_invalid_trigger_blocks_and_durations() {
        for source in [
            "every 0 seconds\n  task",
            "every 18446744073709551615 hours\n  task",
            "every 1.5 seconds\n  task",
            "on schedule \"\"\n  task",
            "every 1 seconds\n",
            "every 1 seconds\n  task\n   nested",
            "every 1 seconds\n  task\nnext",
            "run first\nevery 1 seconds\n  task",
            "every 1 seconds\n  task\n  on schedule \"* * * * *\"\n    nested",
            "listen to watch queue with topic \"jobs\" and cache\nwhenever a line arrives as item\n  task",
            "listen to stdin\nwhenever a line arrives as 3bad\n  task",
        ] {
            let error = parse(source).unwrap_err().to_string();
            assert!(error.contains("line "), "{source:?}: {error}");
        }
    }

    #[test]
    fn rejects_literal_words_as_result_bindings() {
        for source in [
            "run printf with message \"hello\" as true",
            "read file \"input.txt\" as false",
            "run printf with message \"hello\" as null",
            "listen to stdin\nwhenever a line arrives as true\n  run printf with message \"ok\"",
        ] {
            let error = parse(source).unwrap_err().to_string();
            assert!(error.contains("reserved literal"), "{source:?}: {error}");
        }
    }

    #[test]
    fn rejects_excessively_nested_lists_without_recursing_unboundedly() {
        let depth = MAX_VALUE_NESTING + 1;
        let source = format!(
            "run printf with message {}1{}",
            "[".repeat(depth),
            "]".repeat(depth)
        );
        let list = format!("{}1{}", "[".repeat(depth), "]".repeat(depth));
        let tokens = tokenize(&list).unwrap();
        let mut cursor = 0;
        let error = parse_value(&tokens, &mut cursor).unwrap_err().to_string();
        assert!(error.contains("maximum depth of 64"), "{error}");
        assert!(parse(&source).is_err());
    }
    #[test]
    fn chained_cd_setup_is_allowed_before_a_trigger() {
        let program = parse("run cd with path \"sub\"\nthen cd with path \"..\"\nlisten to stdin\nwhenever a line arrives as record\n  then cat\n").unwrap();
        assert!(matches!(
            program.steps[1].kind,
            StepKind::Invoke {
                connection: Connection::Then,
                ..
            }
        ));
        assert!(matches!(
            program.trigger,
            Some(Trigger::Listen { line: 3, .. })
        ));
    }

    #[test]
    fn loops_lower_to_relative_markers_without_unrolling() {
        let program = parse("repeat 3 times\n  for each path in [\"a.txt\", \"b.txt\"]\n    while ready is not false\n      run \"cat\" with arguments [path]\nthen save to \"report.txt\"\n").unwrap();
        assert_eq!(program.steps.len(), 8);
        assert!(matches!(
            &program.steps[0].kind,
            StepKind::Loop {
                kind: LoopKind::Repeat {
                    count: Value::Integer(3)
                },
                end: 7
            }
        ));
        assert!(matches!(&program.steps[1].kind, StepKind::Loop {
            kind: LoopKind::ForEach { binding, values: Value::List(values) }, end: 5
        } if binding == "path" && values.len() == 2));
        assert!(matches!(&program.steps[2].kind, StepKind::Loop {
            kind: LoopKind::While { condition: Condition {
                left: Value::Reference(left), right: Value::Bool(false), negated: true,
                operator: ConditionOperator::Equals,
            } }, end: 3
        } if left == "ready"));
        for (index, back) in [(4, 2), (5, 4), (6, 6)] {
            assert!(
                matches!(program.steps[index].kind, StepKind::EndLoop { back: actual } if actual == back)
            );
        }
        assert_eq!(
            program
                .steps
                .iter()
                .map(|step| step.line)
                .collect::<Vec<_>>(),
            [1, 2, 3, 4, 3, 2, 1, 5]
        );
    }

    #[test]
    fn loop_headers_accept_input_references_and_empty_lists() {
        for (source, expected) in [
            (
                "repeat count times\n  run pwd",
                LoopKind::Repeat {
                    count: Value::Reference("count".into()),
                },
            ),
            (
                "for each item in files\n  run pwd",
                LoopKind::ForEach {
                    binding: "item".into(),
                    values: Value::Reference("files".into()),
                },
            ),
            (
                "for each item in []\n  run pwd",
                LoopKind::ForEach {
                    binding: "item".into(),
                    values: Value::List(vec![]),
                },
            ),
        ] {
            let program = parse(source).unwrap();
            assert!(
                matches!(&program.steps[0].kind, StepKind::Loop { kind, end: 3 } if kind == &expected)
            );
        }
    }

    #[test]
    fn loop_and_conditional_offsets_survive_reusable_expansion() {
        let program = parse("define a program named emit\n  run pwd\n  then cat\nrepeat 2 times\n  if true is true\n    run program emit\n  otherwise\n    for each item in []\n      run program emit\nthen cat\n").unwrap();
        let steps = &program.steps;
        assert!(matches!(steps[0].kind, StepKind::Loop { end: 15, .. }));
        assert!(matches!(
            steps[1].kind,
            StepKind::If {
                otherwise: 6,
                end: 13,
                ..
            }
        ));
        assert!(matches!(
            steps[2].kind,
            StepKind::CallProgram { end: 4, .. }
        ));
        assert!(matches!(steps[6].kind, StepKind::Otherwise { end: 8 }));
        assert!(matches!(steps[7].kind, StepKind::Loop { end: 6, .. }));
        assert!(matches!(steps[12].kind, StepKind::EndLoop { back: 5 }));
        assert!(matches!(steps[14].kind, StepKind::EndLoop { back: 14 }));
    }

    #[test]
    fn loops_inside_reusable_programs_rebase_relative_to_their_header() {
        let program = parse("define a program named emit\n  run pwd\n  then cat\ndefine a program named twice\n  repeat 2 times\n    run program emit\nrun program twice\n").unwrap();
        assert!(matches!(
            program.steps[0].kind,
            StepKind::CallProgram { end: 8, .. }
        ));
        assert!(matches!(
            program.steps[1].kind,
            StepKind::Loop { end: 6, .. }
        ));
        assert!(matches!(
            program.steps[6].kind,
            StepKind::EndLoop { back: 5 }
        ));
        assert!(matches!(program.steps[7].kind, StepKind::EndCall));
    }

    #[test]
    fn rejects_malformed_loop_headers_and_bodies_with_source_lines() {
        for source in [
            "repeat 3\n  run pwd",
            "repeat 3 times extra\n  run pwd",
            "repeat times\n  run pwd",
            "repeat 1 times",
            "repeat 1 times\nrun pwd",
            "for item in []\n  run pwd",
            "for each item []\n  run pwd",
            "for each true in []\n  run pwd",
            "for each item in [\"a\",]\n  run pwd",
            "for each item in [] extra\n  run pwd",
            "while ready\n  run pwd",
            "while ready is\n  run pwd",
            "while ready is true extra\n  run pwd",
            "repeat 1 times\n  run pwd\n   run pwd",
            "repeat 1 times\n  otherwise\n    run pwd",
            "repeat 1 times\n  every 1 second\n    run pwd",
        ] {
            let error = parse(source).unwrap_err().to_string();
            assert!(error.contains("line "), "{source:?}: {error}");
        }
    }

    #[test]
    fn mixed_loop_and_conditional_nesting_is_bounded() {
        let mut source = String::new();
        for depth in 0..=MAX_CONTROL_DEPTH {
            source.push_str(&"  ".repeat(depth));
            source.push_str(if depth % 2 == 0 {
                "repeat 1 times\n"
            } else {
                "if true is true\n"
            });
        }
        source.push_str(&"  ".repeat(MAX_CONTROL_DEPTH + 1));
        source.push_str("run pwd\n");
        let error = parse(&source).unwrap_err().to_string();
        assert!(error.contains("nesting exceeds 64 levels"), "{error}");

        // Exactly 64 nested controls remain accepted; the guard is not off by one.
        let mut accepted = String::new();
        for depth in 0..MAX_CONTROL_DEPTH {
            accepted.push_str(&"  ".repeat(depth));
            accepted.push_str(if depth % 2 == 0 {
                "repeat 1 times\n"
            } else {
                "if true is true\n"
            });
        }
        accepted.push_str(&"  ".repeat(MAX_CONTROL_DEPTH));
        accepted.push_str("run pwd\n");
        assert!(parse(&accepted).is_ok());
    }

    #[test]
    fn loops_parse_inside_scheduled_and_listener_handlers() {
        for source in [
            "every 1 second\n  repeat 2 times\n    run pwd",
            "listen to stdin\nwhenever a line arrives as message\n  for each item in [message]\n    while false is true\n      run pwd",
        ] {
            let program = parse(source).unwrap();
            assert!(program.trigger.is_some());
            assert!(matches!(program.steps[0].kind, StepKind::Loop { .. }));
            assert!(matches!(
                program.steps.last().unwrap().kind,
                StepKind::EndLoop { .. }
            ));
        }
    }

    #[test]
    fn per_command_timeout_suffix_parses_before_keep_status() {
        // The issue #310 acceptance shape: timeout precedes keep status.
        let program =
            parse("run \"sleep\" with arguments [5] and timeout 1 seconds and keep status as st\n")
                .unwrap();
        let StepKind::Invoke { call, .. } = &program.steps[0].kind else {
            panic!("expected an invocation");
        };
        assert_eq!(call.timeout_ms, Some(1_000));
        assert_eq!(call.kill_after_ms, None);
        assert_eq!(call.timeout_signal, None);
        assert_eq!(call.status_binding.as_deref(), Some("st"));
    }

    #[test]
    fn per_command_timeout_parses_kill_after_and_signal_in_either_order() {
        for (source, expected_ms, expected_grace, expected_signal) in [
            (
                "run \"sleep\" with arguments [5] and timeout 2 seconds and kill after 500 milliseconds\n",
                2_000,
                Some(500),
                None,
            ),
            (
                "run \"sleep\" with arguments [5] and timeout 2 seconds and then kill after 1 second\n",
                2_000,
                Some(1_000),
                None,
            ),
            (
                "run \"sleep\" with arguments [5] and timeout 2 seconds with signal INT\n",
                2_000,
                None,
                Some(TimeoutSignal::Int),
            ),
            (
                "run \"sleep\" with arguments [5] and timeout 2 seconds with signal sighup and kill after 300 milliseconds\n",
                2_000,
                Some(300),
                Some(TimeoutSignal::Hup),
            ),
            (
                "run \"sleep\" with arguments [5] and timeout 1 seconds and then kill after 200 milliseconds with signal KILL and keep status as st\n",
                1_000,
                Some(200),
                Some(TimeoutSignal::Kill),
            ),
        ] {
            let program = parse(source).unwrap();
            let StepKind::Invoke { call, .. } = &program.steps[0].kind else {
                panic!("expected an invocation for {source}");
            };
            assert_eq!(call.timeout_ms, Some(expected_ms), "{source}");
            assert_eq!(call.kill_after_ms, expected_grace, "{source}");
            assert_eq!(call.timeout_signal, expected_signal, "{source}");
        }
    }

    #[test]
    fn per_command_timeout_rejects_bad_kill_after_and_signal_clauses() {
        for (source, expected) in [
            (
                "run \"x\" and timeout 1 seconds and kill after 0 milliseconds\n",
                "greater than zero",
            ),
            (
                "run \"x\" and timeout 1 seconds and kill after fast seconds\n",
                "whole number",
            ),
            (
                "run \"x\" and timeout 1 seconds and kill after 1\n",
                "expected a kill after unit",
            ),
            (
                "run \"x\" and timeout 1 seconds and kill after 1 epochs\n",
                "unsupported kill after unit",
            ),
            (
                "run \"x\" and timeout 1 seconds with signal\n",
                "expected a timeout signal name",
            ),
            (
                "run \"x\" and timeout 1 seconds with signal USR1\n",
                "unsupported timeout signal",
            ),
            (
                "run \"x\" and timeout 1 seconds and kill after 1 seconds and kill after 2 seconds\n",
                "duplicate `kill after`",
            ),
            (
                "run \"x\" and timeout 1 seconds with signal TERM with signal INT\n",
                "duplicate `with signal`",
            ),
        ] {
            let error = parse(source).expect_err(source);
            let message = format!("{error:#}");
            assert!(message.contains(expected), "{source}: {message}");
        }
    }

    #[test]
    fn per_command_timeout_reuses_backoff_duration_units() {
        for (source, expected) in [
            ("run \"x\" and timeout 2 seconds\n", 2_000),
            ("run \"x\" and timeout 1 second\n", 1_000),
            ("run \"x\" and timeout 500 milliseconds\n", 500),
            ("run \"x\" and timeout 1 millisecond\n", 1),
            ("run \"x\" and timeout 2 minutes\n", 120_000),
            ("run \"x\" and timeout 1 hour\n", 3_600_000),
            (
                "run \"x\" and timeout 2 seconds and retry up to 1 times even if uncertain\n",
                2_000,
            ),
        ] {
            let program = parse(source).unwrap();
            let StepKind::Invoke { call, .. } = &program.steps[0].kind else {
                panic!("expected an invocation for {source}");
            };
            assert_eq!(call.timeout_ms, Some(expected), "{source}");
        }
    }

    #[test]
    fn per_command_timeout_rejects_bad_bounds_and_combinations() {
        for (source, expected) in [
            ("run \"x\" and timeout 0 seconds\n", "greater than zero"),
            ("run \"x\" and timeout two seconds\n", "whole number"),
            (
                "run \"x\" and timeout 2 fortnights\n",
                "unsupported timeout unit",
            ),
            ("run \"x\" and timeout 2\n", "expected a timeout unit"),
            (
                "run \"x\" and timeout 2 seconds and cache\n",
                "cannot be combined",
            ),
            (
                "run \"x\" and keep status as st and timeout 1 seconds\n",
                "stray token",
            ),
        ] {
            let error = parse(source).expect_err(source);
            let message = format!("{error:#}");
            assert!(message.contains(expected), "{source}: {message}");
        }
        for source in [
            "if run \"x\" and timeout 1 seconds succeeds\n",
            "run \"x\" and timeout 1 seconds interactively\n",
        ] {
            let error = parse(source).expect_err(source);
            assert!(
                format!("{error:#}").contains("cannot use `and timeout`"),
                "{source}"
            );
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod lane_g1_tests {
    #[test]
    fn bound_value_suffix_parses() {
        super::parse("use value 7 as count\n").expect("typed value binding");
    }

    #[test]
    fn bound_final_value_is_not_program_stdout() {
        let program = super::parse("run text.concat with parts [\"internal\"] as name\n").unwrap();
        let registry = crate::manifest::Registry::from_sources(&[include_str!(
            "../manifests/core.text_concat.json"
        )])
        .unwrap();
        let options = crate::runtime::RunOptions::new(std::env::current_dir().unwrap());
        let result = crate::runtime::with_streamed_stdout(|| {
            crate::runtime::run(&program, &registry, &options)
        })
        .unwrap();
        assert!(
            result.output.is_empty(),
            "bound bytes leaked: {:?}",
            result.output
        );
    }
}
