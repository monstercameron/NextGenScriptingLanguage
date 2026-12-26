//! Structured static diagnostics for `.program` source.
//!
//! Spans use UTF-8 byte offsets in a half-open range and one-based Unicode-scalar
//! columns. A `line` span is intentionally broad when the parser only identifies
//! a line; token spans are emitted only when the token can be located reliably.

use crate::ast::{
    Connection, InputDeclaration, InputSource, Invocation, Program, Step, StepKind, Value,
};
use crate::contracts::{
    text_schema_guarantees_nonempty, text_schema_guarantees_single_line, AppletBackend, OutputType,
    StringPattern, ValueSchema,
};
use crate::manifest::{Manifest, Registry};
use crate::parser::{self, Token};
use crate::suggest;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::IpAddr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiagnosticSeverity {
    Error,
    Warning,
    Information,
    Hint,
}

/// One diagnostic code that `execute check --json` can emit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodeInfo {
    /// The stable code. Published codes never change text or meaning.
    pub code: &'static str,
    /// The stage that finds the problem: parse, resolve, type, policy or validate.
    pub family: &'static str,
    pub meaning: &'static str,
    /// Default severity emitted by static analysis for this code.
    pub severity: DiagnosticSeverity,
    /// A minimal source fragment that commonly produces this diagnostic.
    pub example: &'static str,
    /// The usual repair, stated for humans rather than as an edit.
    pub typical_fix: &'static str,
}

/// Every code `execute check --json` can emit. A code is never renamed. A new
/// meaning gets a new code, and the family is documented per code.
pub const CODES: &[CodeInfo] = &[
    CodeInfo {
        code: "check.duplicate_name",
        family: "validate",
        meaning: "a declaration, parameter, binding, or object repeats a name",
        example: "run \"true\" as result\nrun \"true\" as result",
        typical_fix: "Rename one binding so every result name is unique in its scope.",
        severity: DiagnosticSeverity::Error,
    },
    CodeInfo {
        code: "check.scope",
        family: "validate",
        meaning: "a control-flow, job, declaration, or trigger is outside its valid scope or order",
        example: "break",
        typical_fix: "Move the statement into a valid loop, program, or job lifetime.",
        severity: DiagnosticSeverity::Error,
    },
    CodeInfo {
        code: "check.program.unknown",
        family: "resolve",
        meaning: "a called reusable program is not defined",
        example: "run program workre",
        typical_fix: "Correct the program name or define the called program.",
        severity: DiagnosticSeverity::Error,
    },
    CodeInfo {
        code: "check.program.file.unknown",
        family: "resolve",
        meaning: "a called program file path does not exist",
        example: "run program file \"missing.program\"",
        typical_fix: "Correct the path or restore the missing program file.",
        severity: DiagnosticSeverity::Error,
    },
    CodeInfo {
        code: "check.program.cycle",
        family: "validate",
        meaning: "a reusable program call graph contains a recursive cycle",
        example: "define a program named worker\n  run program worker",
        typical_fix: "Remove the recursive call or restructure it without a cycle.",
        severity: DiagnosticSeverity::Error,
    },
    CodeInfo {
        code: "check.program.input.unknown",
        family: "validate",
        meaning: "a reusable program call supplies an input it does not declare",
        example: "run program worker with typo \"value\"",
        typical_fix: "Rename the supplied input to one declared by the program.",
        severity: DiagnosticSeverity::Error,
    },
    CodeInfo {
        code: "check.program.input.required",
        family: "validate",
        meaning: "a reusable program call omits a required input",
        example: "define a program named worker\n  accept input as text\n  use value input\nrun program worker",
        typical_fix: "Supply the required input, or declare a default value.",
        severity: DiagnosticSeverity::Error,
    },
    CodeInfo {
        code: "check.range",
        family: "validate",
        meaning: "a literal is outside the supported range for its setting",
        example: "exit with status 300",
        typical_fix: "Choose an integer within the documented range.",
        severity: DiagnosticSeverity::Error,
    },
    CodeInfo {
        code: "check.value.constraint",
        family: "validate",
        meaning: "a literal violates a declared value or input constraint",
        example: "accept color as text one of [\"red\"] with default \"blue\"",
        typical_fix: "Choose a value that satisfies the declaration's constraints.",
        severity: DiagnosticSeverity::Error,
    },
    CodeInfo {
        code: "check.parameter.direct",
        family: "validate",
        meaning: "a direct executable call uses named applet parameters",
        example: "run \"grep\" with args [\"needle\"]",
        typical_fix: "Use the `arguments` parameter for the direct executable's argv list.",
        severity: DiagnosticSeverity::Error,
    },
    CodeInfo {
        code: "check.secret_in_argument",
        family: "validate",
        meaning: "a secret binding is passed as a native command argument, where process listings can expose it",
        example: "run \"printf\" with arguments [\"%s\", token]",
        typical_fix: "Pass the secret via stdin (`use value token` then the command) or `and environment`.",
        severity: DiagnosticSeverity::Error,
    },
    CodeInfo {
        code: "check.bound_output_withheld",
        family: "validate",
        meaning: "a final bound value is internal; explicitly reuse it to produce program stdout",
        example: "run text.trim with text \" value \" as result",
        typical_fix: "Use an unbound `use value result` or encode the value to stdout.",
        severity: DiagnosticSeverity::Warning,
    },
    CodeInfo {
        code: "parse.lexical",
        family: "parse",
        meaning: "a line has an unterminated or invalid quoted or bracketed token",
        example: "run \"printf\" with arguments [\"missing quote]",
        typical_fix: "Close the string and use valid escapes and balanced brackets.",
        severity: DiagnosticSeverity::Error,
    },
    CodeInfo {
        code: "parse.syntax",
        family: "parse",
        meaning: "a statement does not match the grammar",
        example: "rnu \"printf\" with arguments [\"x\"]",
        typical_fix: "Rewrite the statement using a supported language form.",
        severity: DiagnosticSeverity::Error,
    },
    CodeInfo {
        code: "parse.foreign.pipe",
        family: "parse",
        meaning: "a shell pipe `|` between commands, which Execute spells as `pipe to` lines",
        example: "run \"ls\" | \"wc\"",
        typical_fix: "Write each stage after the first on its own line as `pipe to \"NAME\"` at the same indentation as the `run` line.",
        severity: DiagnosticSeverity::Error,
    },
    CodeInfo {
        code: "parse.foreign.discard_stderr",
        family: "parse",
        meaning: "a shell stderr redirect to /dev/null, which Execute spells as `and discard stderr`",
        example: "run \"ls\" 2>/dev/null",
        typical_fix: "Replace the redirect with `and discard stderr` after the command's other arguments.",
        severity: DiagnosticSeverity::Error,
    },
    CodeInfo {
        code: "parse.foreign.else",
        family: "parse",
        meaning: "an `else` block, which Execute spells as `otherwise` under the `if` it follows",
        example: "else\n  run \"true\"",
        typical_fix: "Replace `else` with `otherwise` at the same indentation as the `if` line.",
        severity: DiagnosticSeverity::Error,
    },
    CodeInfo {
        code: "parse.foreign.for_in",
        family: "parse",
        meaning: "a `for X in` loop, which Execute spells as `for each X in`",
        example: "for file in files\n  run \"true\"",
        typical_fix: "Insert `each` after `for`: `for each <name> in <list>`.",
        severity: DiagnosticSeverity::Error,
    },
    CodeInfo {
        code: "parse.foreign.redirect_stdout",
        family: "parse",
        meaning: "a shell stdout redirect `>` or `>>`, which Execute spells as `then save to` or `then append to`",
        example: "run \"ls\" > \"out.txt\"",
        typical_fix: "Write the redirect on the next line as `then save to \"FILE\"` (for `>`) or `then append to \"FILE\"` (for `>>`).",
        severity: DiagnosticSeverity::Error,
    },
    CodeInfo {
        code: "parse.foreign.redirect_stderr",
        family: "parse",
        meaning: "a shell stderr redirect `2>FILE` or `2>>FILE`, which Execute spells as `and stderr to` or `and stderr appended to`",
        example: "run \"ls\" 2> \"err.txt\"",
        typical_fix: "Replace the redirect with `and stderr to \"FILE\"` (or `and stderr appended to \"FILE\"` for `2>>`).",
        severity: DiagnosticSeverity::Error,
    },
    CodeInfo {
        code: "parse.foreign.elif",
        family: "parse",
        meaning: "an `elif` branch, which Execute spells as `otherwise if` under the `if` it follows",
        example: "elif true is true\n  run \"true\"",
        typical_fix: "Replace `elif` with `otherwise if` at the same indentation as the `if` line.",
        severity: DiagnosticSeverity::Error,
    },
    CodeInfo {
        code: "parse.foreign.arguments",
        family: "parse",
        meaning: "a shell or script reference to `args` or `argv`, which Execute declares with `from arguments`",
        example: "run \"printf\" with arguments args",
        typical_fix: "Declare `accept args as list of text from arguments` at the top of the program (or use `from arguments`).",
        severity: DiagnosticSeverity::Error,
    },
    CodeInfo {
        code: "parse.foreign.type_alias",
        family: "parse",
        meaning: "a foreign type name (`string`, `str`, `int`, or `number`) in an input or output declaration",
        example: "accept name as string",
        typical_fix: "Use `text` for `string`/`str`, or `integer` for `int`/`number` (`number` is not an input type; use `json` for decimals).",
        severity: DiagnosticSeverity::Error,
    },
    CodeInfo {
        code: "parse.foreign.compound_condition",
        family: "parse",
        meaning: "a compound `&&` or `and` condition, which Execute expresses with nested `if` blocks",
        example: "if a is 1 && b is 2\n  run \"true\"",
        typical_fix: "Nest a second `if` inside the first `if` body, or compute a boolean with an applet first.",
        severity: DiagnosticSeverity::Error,
    },
    CodeInfo {
        code: "parse.foreign.comparison",
        family: "parse",
        meaning: "a numeric comparison operator (`>`, `<`, `>=`, or `<=`) in a condition, which Execute computes with `number.compare`",
        example: "if count > 3\n  run \"true\"",
        typical_fix: "Call `run number.compare with left A and right B as cmp` and test `cmp is 1`, `cmp is -1`, `cmp is not -1`, or `cmp is not 1`.",
        severity: DiagnosticSeverity::Error,
    },
    CodeInfo {
        code: "parse.foreign.save_missing_to",
        family: "parse",
        meaning: "a `then save` or `then append` statement omitting `to`, which Execute spells as `then save to` or `then append to`",
        example: "then save \"out.txt\"",
        typical_fix: "Insert `to` before the destination path: `then save to \"FILE\"`.",
        severity: DiagnosticSeverity::Error,
    },
    CodeInfo {
        code: "parse.foreign.assignment",
        family: "parse",
        meaning: "a `set` or `let` variable assignment, which Execute spells as `use value V as X`",
        example: "set x to 5",
        typical_fix: "Replace the assignment with `use value V as X`.",
        severity: DiagnosticSeverity::Error,
    },
    CodeInfo {
        code: "parse.suffix_order",
        family: "parse",
        meaning: "invocation suffixes are out of canonical order",
        example: "run \"ls\" and keep status as s as out",
        typical_fix: "Reorder the suffixes to `as`, `and discard stderr`, `and timeout`, `and keep status as`, `and keep result as`, `and keep secret`, `and cache`, `and retry`.",
        severity: DiagnosticSeverity::Error,
    },
    CodeInfo {
        code: "parse.indentation",
        family: "parse",
        meaning: "a line is indented with tabs, or its indentation does not nest",
        example: "\tuse value result",
        typical_fix: "Use spaces and indent the line under its containing block.",
        severity: DiagnosticSeverity::Error,
    },
    CodeInfo {
        code: "parse.control",
        family: "parse",
        meaning: "a control construct is unsupported or nested beyond the supported depth",
        example: "try\n  try\n    run \"true\"",
        typical_fix: "Use a supported control construct and stay within its nesting limit.",
        severity: DiagnosticSeverity::Error,
    },
    CodeInfo {
        code: "source.invisible_format",
        family: "validate",
        meaning: "source contains a Unicode format control that can change how it is displayed",
        example: "a source line containing U+200B ZERO WIDTH SPACE",
        typical_fix: "Remove the invisible Unicode format character.",
        severity: DiagnosticSeverity::Error,
    },
    CodeInfo {
        code: "check.undefined_name",
        family: "validate",
        meaning: "a referenced result or input name is not defined at this point",
        example: "use value result",
        typical_fix: "Define the name first or correct it to an existing name.",
        severity: DiagnosticSeverity::Error,
    },
    CodeInfo {
        code: "check.pointer.unknown",
        family: "validate",
        meaning: "a literal `take` pointer names a field the producer's declared JSON output does not have",
        example: "take text at \"/lable\" from verdict as label",
        typical_fix: "Correct the pointer to a field declared by the producer's output schema.",
        severity: DiagnosticSeverity::Error,
    },
    CodeInfo {
        code: "check.type_mismatch",
        family: "type",
        meaning: "statically known value types are incompatible at a use site",
        example: "if count equals \"many\"",
        typical_fix: "Convert the value or use operands with compatible types.",
        severity: DiagnosticSeverity::Error,
    },
    CodeInfo {
        code: "check.literal_not_in_set",
        family: "type",
        meaning: "a value bound from a closed set of outputs is compared with a literal outside that set",
        example: "if label is \"biling\"",
        typical_fix: "Compare with one of the declared values, such as the suggested replacement.",
        severity: DiagnosticSeverity::Error,
    },
    CodeInfo {
        code: "check.diagnostics.truncated",
        family: "validate",
        meaning: "more diagnostics were found than the response limit permits",
        example: "a source file with more than 10,000 independent errors",
        typical_fix: "Fix the reported diagnostics, then check again for the remaining errors.",
        severity: DiagnosticSeverity::Error,
    },
    CodeInfo {
        code: "applet.unknown",
        family: "resolve",
        meaning: "the operation names no declared applet and is not a quoted executable",
        example: "run text.trim_finall_lf with text \"x\"",
        typical_fix: "Correct the applet name or quote a direct executable name.",
        severity: DiagnosticSeverity::Error,
    },
    CodeInfo {
        code: "exec.not_found",
        family: "resolve",
        meaning: "an explicitly resolved quoted executable was not found on PATH",
        example: "run \"prinft\" with arguments [\"x\"]",
        typical_fix: "Correct the executable name, install it on PATH, or omit --resolve for a portable check.",
        severity: DiagnosticSeverity::Warning,
    },
    CodeInfo {
        code: "applet.parameter.unknown",
        family: "resolve",
        meaning: "the applet declares no parameter with this name",
        example: "run fixture.reader with argumens \"x\"",
        typical_fix: "Rename the parameter to one declared by the applet.",
        severity: DiagnosticSeverity::Error,
    },
    CodeInfo {
        code: "applet.parameter.type",
        family: "type",
        meaning: "a literal value does not match the parameter's declared type",
        example: "run fixture.reader with text 42",
        typical_fix: "Provide a value matching the parameter's declared type.",
        severity: DiagnosticSeverity::Error,
    },
    CodeInfo {
        code: "applet.parameter.required",
        family: "validate",
        meaning: "a required parameter is missing from the call",
        example: "run fixture.reader",
        typical_fix: "Supply a value for the required parameter.",
        severity: DiagnosticSeverity::Error,
    },
    CodeInfo {
        code: "applet.parameter.constraint",
        family: "validate",
        meaning: "a literal parameter value violates a statically known applet constraint",
        example: "run wait.until with probe \"tcp_port_open\" and host \"8.8.8.8\" and port 443 and timeout_ms 0",
        typical_fix: "Use a loopback IP address for the TCP port probe.",
        severity: DiagnosticSeverity::Error,
    },
    CodeInfo {
        code: "applet.pipeline.incompatible",
        family: "type",
        meaning: "a pipeline stage's declared output does not satisfy the next stage's input",
        example: "then text.decode",
        typical_fix: "Add a conversion or connect stages with compatible schemas and encodings.",
        severity: DiagnosticSeverity::Error,
    },
    CodeInfo {
        code: "data_flow_policy_not_configured",
        family: "policy",
        meaning: "a capability policy is set without a data-flow policy, so remote egress and persistence are unprotected",
        example: "execute check workflow.program --capability-policy allow.json",
        typical_fix: "Add a data-flow policy that grants the intended egress and persistence.",
        severity: DiagnosticSeverity::Warning,
    },
    CodeInfo {
        code: "check_failed",
        family: "validate",
        meaning: "validation failed without a static diagnostic; the causes list explains why",
        example: "a check failure that has no source-aware diagnostic yet",
        typical_fix: "Follow the causes and report any reproducible source case without a specific code.",
        severity: DiagnosticSeverity::Error,
    },
    CodeInfo {
        code: "lint.shell_expansion_literal",
        family: "lint",
        meaning: "shell-like expansion syntax in a literal argument or path is passed literally",
        example: "run \"echo\" with arguments [\"$HOME/path\"]",
        typical_fix: "Declare and use the environment value, or format a checked value explicitly.",
        severity: DiagnosticSeverity::Warning,
    },
    CodeInfo {
        code: "lint.executable_name_whitespace",
        family: "lint",
        meaning: "a quoted executable name contains shell metacharacters and is looked up as one filename",
        example: "run \"ls *.txt\"",
        typical_fix: "Put the executable in the command name and the remaining words in `arguments`.",
        severity: DiagnosticSeverity::Warning,
    },
    CodeInfo {
        code: "lint.empty_loop",
        family: "lint",
        meaning: "a loop is guaranteed to execute zero times",
        example: "repeat 0 times\n  run \"true\"",
        typical_fix: "Use a positive repeat count or remove the loop.",
        severity: DiagnosticSeverity::Warning,
    },
    CodeInfo {
        code: "lint.unused_binding",
        family: "lint",
        meaning: "a result binding is not read in its lexical program body",
        example: "run \"printf\" with arguments [\"x\"] as unused",
        typical_fix: "Remove the binding or use its value later in the same program body.",
        severity: DiagnosticSeverity::Warning,
    },
    CodeInfo {
        code: "lint.unused_input",
        family: "lint",
        meaning: "a declared input is not read in its lexical program body",
        example: "accept unused as text\nrun \"true\"",
        typical_fix: "Remove the input declaration or reference the input in the program body.",
        severity: DiagnosticSeverity::Warning,
    },
    CodeInfo {
        code: "model.result_unchecked",
        family: "lint",
        meaning: "a model result is consumed without checking its acceptance gate",
        example: "take text at \"/label\" from result as label",
        typical_fix: "Check `/accepted` before using the model label, decision, or score.",
        severity: DiagnosticSeverity::Warning,
    },
    CodeInfo {
        code: "model.threshold_missing",
        family: "lint",
        meaning: "a classification or scoring call omits its minimum confidence threshold",
        example: "run jev.classify with question \"route\" and labels [\"a\", \"b\"]",
        typical_fix: "Set a positive `minimum` appropriate to the workflow.",
        severity: DiagnosticSeverity::Warning,
    },
    CodeInfo {
        code: "model.text_to_command",
        family: "lint",
        meaning: "model-generated text is passed to a shell command interpreter",
        example: "run \"sh\" with arguments [\"-c\", generated_text]",
        typical_fix: "Keep model output as data and pass it only to a fixed, reviewed command.",
        severity: DiagnosticSeverity::Warning,
    },
    CodeInfo {
        code: "lint.unreachable",
        family: "lint",
        meaning: "a statement follows an unconditional exit in the same body",
        example: "exit with status 0\nrun \"true\"",
        typical_fix: "Remove the unreachable statement or move it before the exit.",
        severity: DiagnosticSeverity::Warning,
    },
];

/// The registry entry for a code, if the code is published.
pub fn code_info(code: &str) -> Option<&'static CodeInfo> {
    CODES.iter().find(|info| info.code == code)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SpanPrecision {
    Token,
    Line,
}

/// Stable source location. Byte offsets are UTF-8 offsets and end-exclusive;
/// line and column fields are one-based, with columns counting Unicode scalars.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceSpan {
    pub start_byte: usize,
    pub end_byte: usize,
    pub line: usize,
    pub column: usize,
    pub end_line: usize,
    pub end_column: usize,
    pub precision: SpanPrecision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_bytes: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Diagnostic {
    pub severity: DiagnosticSeverity,
    pub code: String,
    pub message: String,
    pub span: SourceSpan,
    /// Machine-applicable repairs, most likely first. Each fix is independent:
    /// applying one should resolve the diagnostic it is attached to.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fixes: Vec<SuggestedFix>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub related: Vec<RelatedInformation>,
}

/// The JSON shape of a [`Diagnostic`]. Its message drops a leading `line N: ` that repeats
/// the span's own line; the in-memory message, which human output prints, keeps it.
#[derive(Serialize)]
struct DiagnosticJson<'a> {
    severity: DiagnosticSeverity,
    code: &'a str,
    message: &'a str,
    span: &'a SourceSpan,
    #[serde(skip_serializing_if = "no_items")]
    fixes: &'a [SuggestedFix],
    #[serde(skip_serializing_if = "no_items")]
    related: &'a [RelatedInformation],
}

fn no_items<T>(items: &&[T]) -> bool {
    items.is_empty()
}

impl Serialize for Diagnostic {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        DiagnosticJson {
            severity: self.severity,
            code: &self.code,
            message: message_without_span_line(&self.message, self.span.line),
            span: &self.span,
            fixes: &self.fixes,
            related: &self.related,
        }
        .serialize(serializer)
    }
}

/// Returns `message` without a leading `line N: ` when N is `line`, the line the span
/// already names. A prefix with another number, or a message that would be empty, is kept.
fn message_without_span_line(message: &str, line: usize) -> &str {
    let Some(rest) = message.strip_prefix("line ") else {
        return message;
    };
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 || rest[..digits].parse::<usize>().ok() != Some(line) {
        return message;
    }
    match rest[digits..].strip_prefix(": ") {
        Some(text) if !text.is_empty() => text,
        _ => message,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelatedInformation {
    pub message: String,
    pub span: SourceSpan,
    /// The original source's UTF-16 range for LSP routing when the caller is
    /// closed. This is captured during analysis so publishing diagnostics does
    /// not need to reopen or read the caller file.
    #[cfg(feature = "lsp")]
    #[serde(skip)]
    pub lsp_range: Option<RelatedSourceRange>,
}

#[cfg(feature = "lsp")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RelatedSourceRange {
    pub start_line: usize,
    pub start_character: usize,
    pub end_line: usize,
    pub end_character: usize,
}

/// A repair described as text replacements over the checked source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuggestedFix {
    pub message: String,
    pub edits: Vec<TextEdit>,
}

/// Replace the text covered by `span` with `replacement`. Span offsets are the same
/// UTF-8 byte offsets used by diagnostics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextEdit {
    pub span: SourceSpan,
    pub replacement: String,
}

impl SuggestedFix {
    fn replace(
        message: impl Into<String>,
        span: SourceSpan,
        replacement: impl Into<String>,
    ) -> Self {
        Self {
            message: message.into(),
            edits: vec![TextEdit {
                span,
                replacement: replacement.into(),
            }],
        }
    }
}

impl Diagnostic {
    fn error(code: impl Into<String>, message: impl Into<String>, span: SourceSpan) -> Self {
        Self {
            severity: DiagnosticSeverity::Error,
            code: code.into(),
            message: message.into(),
            span,
            fixes: Vec::new(),
            related: Vec::new(),
        }
    }
}

/// Parse and statically validate source, retaining independent diagnostics when
/// one malformed line does not prevent checking another line or invocation.
pub fn analyze_source(source: &str, registry: &Registry) -> Vec<Diagnostic> {
    analyze_source_at(source, None, registry)
}

/// Like `analyze_source`, for text read from `path`, so its program file calls
/// and location inputs resolve from that file's directory.
pub fn analyze_source_at(
    source: &str,
    path: Option<&std::path::Path>,
    registry: &Registry,
) -> Vec<Diagnostic> {
    analyze_source_impl(
        source,
        path,
        registry,
        #[cfg(feature = "lsp")]
        None,
        None,
    )
}

#[cfg(feature = "lsp")]
pub(crate) fn analyze_source_scoped<'a>(
    source: &str,
    path: Option<&std::path::Path>,
    registry: &'a Registry,
    scope: Option<&'a crate::program_files::SourceScope<'a>>,
) -> Vec<Diagnostic> {
    analyze_source_impl(source, path, registry, scope, None)
}

fn analyze_source_impl(
    source: &str,
    path: Option<&std::path::Path>,
    registry: &Registry,
    #[cfg(feature = "lsp")] scope: Option<&crate::program_files::SourceScope<'_>>,
    snapshot: Option<&crate::program_files::SourceLoadSnapshot>,
) -> Vec<Diagnostic> {
    const MAX_DIAGNOSTICS: usize = 10_000;
    let mut diagnostics = Vec::new();
    let mut local_error_lines = BTreeSet::new();
    let mut assignment_lines = BTreeSet::new();

    let line_starts = LineStarts::new(source);
    for (offset, character) in source.char_indices() {
        // A leading byte-order mark is stripped by the parser, as run does, so it is
        // not an invisible character inside the program.
        if offset == 0 && character == '\u{feff}' {
            continue;
        }
        if is_invisible_format(character) {
            diagnostics.push(Diagnostic::error(
                "source.invisible_format",
                format!(
                    "source contains invisible format character U+{:04X}",
                    character as u32
                ),
                line_starts.span_at(
                    source,
                    offset,
                    offset + character.len_utf8(),
                    SpanPrecision::Token,
                ),
            ));
        }
    }
    for statement in parser::logical_lines(source).unwrap_or_default() {
        let line_number = statement.number;
        if let Some(tab) = indentation_tab(&statement.text) {
            diagnostics.push(Diagnostic::error(
                "parse.indentation",
                "tabs are not allowed for indentation",
                line_starts.span_at(
                    source,
                    line_starts.start(line_number) + tab,
                    line_starts.start(line_number) + tab + 1,
                    SpanPrecision::Token,
                ),
            ));
            local_error_lines.insert(line_number);
            continue;
        }

        let content = statement.text.as_str();
        let physical_line = source
            .lines()
            .nth(line_number.saturating_sub(1))
            .unwrap_or("");
        let bom_bytes = if line_number == 1 && physical_line.starts_with('\u{feff}') {
            '\u{feff}'.len_utf8()
        } else {
            0
        };
        let physical_line = &physical_line[bom_bytes..];
        let content_source_offset = (parser::strip_comment(physical_line).trim_start_matches(' ')
            == content)
            .then(|| line_starts.start(line_number) + bom_bytes + statement.indent);
        let (tokens, token_ranges) = match parser::tokenize_with_ranges(content) {
            Ok(parsed) => parsed,
            Err(error) => {
                let span = error
                    .downcast_ref::<parser::LocatedParseError>()
                    .and_then(parser::LocatedParseError::source_range)
                    .and_then(|range| {
                        content_source_offset.map(|offset| {
                            line_starts.span_at(
                                source,
                                offset + range.start,
                                offset + range.end,
                                SpanPrecision::Token,
                            )
                        })
                    })
                    .unwrap_or_else(|| line_starts.span(source, line_number));
                diagnostics.push(Diagnostic::error(
                    "parse.lexical",
                    lexical_message(content),
                    span,
                ));
                local_error_lines.insert(line_number);
                continue;
            }
        };
        if tokens.is_empty() {
            continue;
        }
        let label = match parser::statement_label(&tokens, line_number) {
            Ok(label) => label,
            Err(error) => {
                let message = format!("{error:#}");
                diagnostics.push(Diagnostic::error(
                    syntax_code(&message),
                    message,
                    line_starts.span(source, line_number),
                ));
                local_error_lines.insert(line_number);
                continue;
            }
        };
        let (tokens, token_ranges) = if label.is_some() {
            (&tokens[1..], &token_ranges[1..])
        } else {
            (&tokens[..], &token_ranges[..])
        };
        // A `for X in` header is a contextual header, so it is never validated here;
        // its foreign form is recognised before that skip.
        if matches!(tokens.first(), Some(parser::Token::Word("for")))
            && !matches!(tokens.get(1), Some(parser::Token::Word("each")))
        {
            if let Some(repair) = control_foreign_repair(
                source,
                content,
                tokens,
                token_ranges,
                content_source_offset,
                &line_starts,
            ) {
                diagnostics.push(repair);
                local_error_lines.insert(line_number);
                continue;
            }
        }
        if matches!(tokens.first(), Some(parser::Token::Word("elif")))
            && !registry.applet_names().contains(&"elif")
        {
            if let Some(repair) = control_foreign_repair(
                source,
                content,
                tokens,
                token_ranges,
                content_source_offset,
                &line_starts,
            ) {
                diagnostics.push(repair);
                local_error_lines.insert(line_number);
                continue;
            }
        }
        if matches!(tokens.first(), Some(parser::Token::Word(head @ ("set" | "let"))) if !registry.applet_names().contains(head))
        {
            if let Some(repair) = assignment_foreign_repair(
                source,
                content,
                tokens,
                token_ranges,
                content_source_offset,
                &line_starts,
            ) {
                diagnostics.push(repair);
                local_error_lines.insert(line_number);
                assignment_lines.insert(line_number);
                continue;
            }
        }
        if matches!(
            tokens.first(),
            Some(parser::Token::Word("accept" | "produce"))
        ) {
            if let Some(repair) = declaration_foreign_repair(
                source,
                content,
                tokens,
                token_ranges,
                content_source_offset,
                &line_starts,
            ) {
                diagnostics.push(repair);
                local_error_lines.insert(line_number);
                continue;
            }
        }
        if matches!(
            tokens.first(),
            Some(parser::Token::Word("if" | "otherwise" | "while"))
        ) {
            if let Some(repair) = condition_foreign_repair(
                source,
                content,
                tokens,
                token_ranges,
                content_source_offset,
                &line_starts,
            ) {
                diagnostics.push(repair);
                local_error_lines.insert(line_number);
                continue;
            }
        }
        if is_contextual_header(tokens) {
            continue;
        }
        if let Err(error) = parser::validate_statement(tokens) {
            let message = format!("{error:#}");
            let mut diagnostic =
                classified_parse_error(source, &message, line_number, &line_starts);
            let mut repaired = false;
            if message.contains("stray token") {
                let repair = foreign_construct_repair(
                    source,
                    content,
                    tokens,
                    token_ranges,
                    content_source_offset,
                    statement.indent,
                    &line_starts,
                )
                .or_else(|| {
                    suffix_order_repair(
                        source,
                        content,
                        tokens,
                        token_ranges,
                        content_source_offset,
                        line_number,
                        &line_starts,
                    )
                });
                if let Some(repair) = repair {
                    diagnostic = repair;
                    repaired = true;
                }
            } else if message.contains("unsupported control") {
                if let Some(repair) = control_foreign_repair(
                    source,
                    content,
                    tokens,
                    token_ranges,
                    content_source_offset,
                    &line_starts,
                ) {
                    diagnostic = repair;
                    repaired = true;
                }
            } else if message.contains("expected `then save to")
                || message.contains("expected `then append to")
            {
                if let Some(repair) = save_missing_to_repair(
                    source,
                    content,
                    tokens,
                    token_ranges,
                    content_source_offset,
                    &line_starts,
                ) {
                    diagnostic = repair;
                    repaired = true;
                }
            }
            if !repaired {
                if let Some(span) = error
                    .downcast_ref::<parser::LocatedParseError>()
                    .and_then(parser::LocatedParseError::token_index)
                    .and_then(|index| token_ranges.get(index))
                    .and_then(|range| {
                        content_source_offset.map(|offset| {
                            line_starts.span_at(
                                source,
                                offset + range.start,
                                offset + range.end,
                                SpanPrecision::Token,
                            )
                        })
                    })
                {
                    // Preserve semantic classifier ranges when the parser has no
                    // concrete unexpected token. Replace only with a proven range.
                    diagnostic.span = span;
                }
            }
            let content_start = content_source_offset
                .unwrap_or_else(|| line_starts.start(line_number) + statement.indent);
            if let Some(first) = content.split_whitespace().next() {
                // A first word that is already a known applet or statement head is
                // not a misspelling of another keyword, so it gets no keyword fix.
                let known_head = suggest::STATEMENT_KEYWORDS.contains(&first)
                    || registry.applet_names().contains(&first);
                if let Some(keyword) = suggest::keyword_for(first).filter(|_| !known_head) {
                    let span = line_starts.span_at(
                        source,
                        content_start,
                        content_start + first.len(),
                        SpanPrecision::Token,
                    );
                    diagnostic
                        .message
                        .push_str(&format!("; did you mean {keyword:?}?"));
                    diagnostic.fixes.push(SuggestedFix::replace(
                        format!("replace {first:?} with the keyword {keyword:?}"),
                        span,
                        keyword,
                    ));
                }
            }
            diagnostics.push(diagnostic);
            local_error_lines.insert(line_number);
        }
    }

    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let access = crate::program_files::Access {
        registry,
        cwd: &cwd,
    };
    let source_path = path.map(|path| {
        snapshot
            .and_then(|snapshot| snapshot.canonical_root_path(path))
            .unwrap_or_else(|| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()))
    });
    #[cfg(feature = "lsp")]
    let (parsed, captured_snapshot) = if scope.is_some() {
        (
            crate::program_files::parse_at_scoped(source, path, Some(access), scope),
            None,
        )
    } else {
        let (parsed, loaded) =
            crate::program_files::parse_at_with_snapshot(source, path, Some(access), snapshot);
        (parsed, Some(loaded))
    };
    #[cfg(not(feature = "lsp"))]
    let (parsed, captured_snapshot) = {
        let (parsed, loaded) =
            crate::program_files::parse_at_with_snapshot(source, path, Some(access), snapshot);
        (parsed, Some(loaded))
    };
    match parsed {
        Ok(program) => {
            collect_lint_diagnostics(
                source,
                &program,
                supports_text_format_fix(registry),
                &line_starts,
                &mut diagnostics,
            );
            if let Some(step) = program
                .steps
                .last()
                .filter(|step| step.kind.program_stdout() == Some(false))
            {
                diagnostics.push(Diagnostic {
                    severity: DiagnosticSeverity::Warning,
                    code: "check.bound_output_withheld".into(),
                    message: "the final bound value is internal and will not be printed; use an unbound `use value NAME` for text or `then encode NAME as json` to emit it".into(),
                    span: line_starts.span(source, step.line),
                    fixes: Vec::new(),
                    related: Vec::new(),
                });
            }
            let mut local_program = program.clone();
            local_program.definitions = std::sync::Arc::new(
                program
                    .definitions
                    .iter()
                    .filter(|(name, _)| !name.starts_with("file:"))
                    .map(|(name, definition)| (name.clone(), definition.clone()))
                    .collect(),
            );
            collect_program_diagnostics(
                source,
                &local_program,
                registry,
                &line_starts,
                &mut diagnostics,
            );
            collect_pipeline_diagnostics(
                source,
                &local_program,
                registry,
                &line_starts,
                &mut diagnostics,
            );
            if let Some(parent_path) = path {
                #[cfg(feature = "lsp")]
                let replay_scope = scope.map(|scope| scope.replay());
                let replay_snapshot = captured_snapshot
                    .as_ref()
                    .map(crate::program_files::SourceLoadSnapshot::replay);
                let mut calls = Vec::new();
                collect_file_calls(&program.steps, &mut calls);
                for (name, definition) in program.definitions.iter() {
                    if name.starts_with("file:") {
                        continue;
                    }
                    collect_file_calls(&definition.steps, &mut calls);
                }
                for (line, _call) in calls
                    .iter()
                    .filter(|(_, call)| call.operation.starts_with("file:"))
                {
                    let caller_path = source_path.as_deref().unwrap_or(parent_path);
                    let child_path = captured_snapshot
                        .as_ref()
                        .and_then(|snapshot| snapshot.canonical_path_for_call(caller_path, *line));
                    #[cfg(feature = "lsp")]
                    let child_path = child_path.or_else(|| {
                        scope.and_then(|scope| scope.canonical_path_for_call(caller_path, *line))
                    });
                    let Some(child_path) = child_path else {
                        continue;
                    };
                    #[cfg(feature = "lsp")]
                    let child_source = scope
                        .and_then(|scope| scope.loaded_source(&child_path))
                        .or_else(|| captured_snapshot.as_ref()?.loaded_source(&child_path));
                    #[cfg(not(feature = "lsp"))]
                    let child_source = captured_snapshot
                        .as_ref()
                        .and_then(|snapshot| snapshot.loaded_source(&child_path));
                    let Some(child_source) = child_source else {
                        continue;
                    };
                    let mut child = analyze_child_source(
                        &child_source,
                        &child_path,
                        registry,
                        #[cfg(feature = "lsp")]
                        replay_scope.as_ref(),
                        replay_snapshot.as_ref(),
                    );
                    let parent_path = source_path.as_deref().unwrap_or(parent_path);
                    let mut callsite = line_starts.span(source, *line);
                    callsite.path = Some(parent_path.display().to_string());
                    callsite.path_bytes = Some(parent_path.as_os_str().as_encoded_bytes().to_vec());
                    for diagnostic in &mut child {
                        diagnostic.related.push(RelatedInformation {
                            message: "called from here".into(),
                            span: callsite.clone(),
                            #[cfg(feature = "lsp")]
                            lsp_range: Some(line_starts.lsp_range(
                                source,
                                callsite.start_byte,
                                callsite.end_byte,
                            )),
                        });
                    }
                    diagnostics.append(&mut child);
                }
            }
        }
        Err(error) => {
            let message = format!("{error:#}");
            #[cfg(feature = "lsp")]
            let replay_scope = scope.map(|scope| scope.replay());
            let replay_snapshot = captured_snapshot
                .as_ref()
                .map(crate::program_files::SourceLoadSnapshot::replay);
            if message.contains("called program file ")
                && message.contains(" is not valid program text")
            {
                let failed_file = captured_snapshot
                    .as_ref()
                    .and_then(crate::program_files::SourceLoadSnapshot::failed_file);
                #[cfg(feature = "lsp")]
                let failed_file =
                    failed_file.or_else(|| scope.and_then(|scope| scope.failed_file()));
                if let Some(failed_file) = failed_file {
                    if path.is_some() {
                        let mut child = analyze_child_source(
                            &failed_file.source,
                            &failed_file.path,
                            registry,
                            #[cfg(feature = "lsp")]
                            replay_scope.as_ref(),
                            replay_snapshot.as_ref(),
                        );
                        for (caller_path, call_line) in failed_file.call_chain.into_iter().rev() {
                            let caller_source = source_path
                                .as_deref()
                                .filter(|path| {
                                    crate::program_files::identity_key(path)
                                        == crate::program_files::identity_key(&caller_path)
                                })
                                .map(|_| source.to_owned())
                                .or_else(|| {
                                    captured_snapshot
                                        .as_ref()
                                        .and_then(|snapshot| snapshot.loaded_source(&caller_path))
                                });
                            #[cfg(feature = "lsp")]
                            let caller_source = caller_source.or_else(|| {
                                scope.and_then(|scope| scope.loaded_source(&caller_path))
                            });
                            let Some(caller_source) = caller_source else {
                                continue;
                            };
                            let starts = LineStarts::new(&caller_source);
                            let mut callsite = starts.span(&caller_source, call_line);
                            callsite.path = Some(caller_path.display().to_string());
                            callsite.path_bytes =
                                Some(caller_path.as_os_str().as_encoded_bytes().to_vec());
                            for diagnostic in &mut child {
                                diagnostic.related.push(RelatedInformation {
                                    message: "called from here".into(),
                                    span: callsite.clone(),
                                    #[cfg(feature = "lsp")]
                                    lsp_range: Some(starts.lsp_range(
                                        &caller_source,
                                        callsite.start_byte,
                                        callsite.end_byte,
                                    )),
                                });
                            }
                        }
                        diagnostics.append(&mut child);
                    }
                }
            }
            let error_line = find_line_number(&message).unwrap_or(1);
            let callee_parse_error = message.contains("called program file ")
                && message.contains(" is not valid program text");
            if !callee_parse_error && !local_error_lines.contains(&error_line) {
                diagnostics.push(classified_parse_error(
                    source,
                    &message,
                    error_line,
                    &line_starts,
                ));
            }
            if !callee_parse_error {
                // The same pass reports every independent syntax error (#470). The first
                // collected error is the one reported above, so only the later ones are
                // added, each on a line that no other diagnostic already names.
                let report = parser::parse_collecting_errors(source);
                let mut named_lines = local_error_lines.clone();
                named_lines.insert(error_line);
                for error in report.errors.iter().skip(1) {
                    let line = error.line.unwrap_or(1);
                    if named_lines.insert(line) {
                        diagnostics.push(classified_parse_error(
                            source,
                            &error.message,
                            line,
                            &line_starts,
                        ));
                    }
                }
                if report.truncated {
                    diagnostics.push(Diagnostic::error(
                        "check.diagnostics.truncated",
                        "diagnostic output limit reached; further syntax errors omitted",
                        line_starts.span_at(
                            source,
                            source.len(),
                            source.len(),
                            SpanPrecision::Line,
                        ),
                    ));
                }
            }
        }
    }

    diagnostics.retain(|diagnostic| {
        !(diagnostic.code == "applet.unknown" && assignment_lines.contains(&diagnostic.span.line))
    });
    diagnostics.retain(|diagnostic| {
        diagnostic.severity != DiagnosticSeverity::Warning
            || !warning_suppressed(source, diagnostic.span.line, &diagnostic.code)
    });
    diagnostics.sort_by(|left, right| {
        (
            &left.span.path,
            left.span.start_byte,
            &left.code,
            &left.message,
        )
            .cmp(&(
                &right.span.path,
                right.span.start_byte,
                &right.code,
                &right.message,
            ))
    });
    if let Some(path) = source_path.as_deref() {
        let display = path.display().to_string();
        let bytes = path.as_os_str().as_encoded_bytes().to_vec();
        for diagnostic in &mut diagnostics {
            if diagnostic.span.path.is_none() {
                diagnostic.span.path = Some(display.clone());
                diagnostic.span.path_bytes = Some(bytes.clone());
            }
            for fix in &mut diagnostic.fixes {
                for edit in &mut fix.edits {
                    if edit.span.path.is_none() {
                        edit.span.path = Some(display.clone());
                        edit.span.path_bytes = Some(bytes.clone());
                    }
                }
            }
        }
    }
    diagnostics.dedup_by(|left, right| {
        left.code == right.code
            && left.message == right.message
            && left.span.path == right.span.path
            && left.span.start_byte == right.span.start_byte
            && left.span.end_byte == right.span.end_byte
    });
    if diagnostics.len() > MAX_DIAGNOSTICS {
        let omitted = diagnostics.len() - (MAX_DIAGNOSTICS - 1);
        diagnostics.truncate(MAX_DIAGNOSTICS - 1);
        diagnostics.push(Diagnostic::error(
            "check.diagnostics.truncated",
            format!("diagnostic output limit reached; {omitted} additional diagnostics omitted"),
            line_starts.span_at(source, source.len(), source.len(), SpanPrecision::Line),
        ));
    }
    diagnostics
}

/// Parser errors include both grammar failures and semantic constraints checked
/// while building the AST. Keep those constraints out of the `parse.*` family.
fn classified_parse_error(
    source: &str,
    message: &str,
    line: usize,
    line_starts: &LineStarts,
) -> Diagnostic {
    let lower = message.to_ascii_lowercase();
    let code = if lower.contains("recursive program call")
        || lower.contains("program file calls form a cycle")
    {
        "check.program.cycle"
    } else if (lower.contains("duplicate")
        || lower.contains("more than once")
        || lower.contains("both set and removed"))
        && (lower.contains("label")
            || lower.contains("input")
            || lower.contains("program")
            || lower.contains("binding")
            || lower.contains("name")
            || lower.contains("identifier")
            || lower.contains("parameter")
            || lower.contains("object key")
            || lower.contains("choice")
            || lower.contains("environment"))
        || lower.contains("cannot match the group result binding")
    {
        "check.duplicate_name"
    } else if (lower.contains("only valid inside") || lower.contains("only valid in"))
        && (lower.contains("loop") || lower.contains("reusable program"))
        || lower.contains("must be awaited inside")
        || lower.contains("cannot be cancelled outside")
        || lower.contains("must follow only initial folder setup")
        || lower.contains("listener event header must follow")
        || lower.contains("on exit and on interrupt apply to one-shot programs")
        || lower.contains("input declarations must precede executable statements")
        || lower.contains("program definitions must precede executable statements")
        || lower.contains("program inputs must precede")
        || lower.contains("reusable stdin must be read at the start")
        || lower.contains("program definitions must be top-level")
        || lower.contains("the `execute n` version marker must be the first statement")
        || lower.contains("otherwise must follow a matching if body")
        || lower.contains("catch and finally must belong to a try block")
        || lower.contains("task groups require named applets")
        || lower.contains("task group bodies accept only independent")
        || lower.contains("task group entries")
        || lower.contains("background pipeline")
        || lower.contains("program calls cannot")
        || lower.contains("listener source must be an applet")
        || lower.contains("listener source cannot bind")
        || lower.contains("command condition takes only")
        || lower.contains("redirection and environment apply only")
        || lower.contains("stdin from` applies only")
        || lower.contains("applies only to") && !lower.contains("applies only to text inputs")
        || lower.contains("applies to one")
        || lower.contains("applies to a single")
        || lower.contains("cannot be combined")
    {
        "check.scope"
    } else if lower.contains("program file") && lower.contains("not found") {
        "check.program.file.unknown"
    } else if lower.contains("undefined program")
        || lower.contains("program") && lower.contains("not found")
    {
        "check.program.unknown"
    } else if lower.contains("input")
        && (lower.contains("not declared")
            || lower.contains("unknown input")
            || lower.contains("has no input"))
    {
        "check.program.input.unknown"
    } else if lower.contains("required input")
        || lower.contains("missing required input")
        || lower.contains("requires input")
    {
        "check.program.input.required"
    } else if lower.contains("outside the supported")
        || lower.contains("must be between")
        || lower.contains("must be a positive integer")
        || lower.contains("must be greater than zero")
        || lower.contains("interval is too large")
        || lower.contains("cannot contain more than")
        || lower.contains("backoff must be at most")
        || lower.contains("interval must be")
        || lower.contains("task limit") && lower.contains("range")
        || lower.contains("must be a positive integer in range")
        || lower.contains("status must be")
        || lower.contains("retry count") && lower.contains("range")
    {
        "check.range"
    } else if (lower.contains("default") && lower.contains("one of the allowed values"))
        || lower.contains("must be one of")
        || lower.contains("contains a nul byte")
        || lower.contains("question must be nonempty")
        || lower.contains("cron expression cannot be empty")
        || lower.contains("output path must be nonempty")
        || lower.contains("invalid environment name")
        || lower.contains("unsupported interval unit")
        || lower.contains("one of") && lower.contains("more than once")
        || lower.contains("program location inputs take their value")
    {
        "check.value.constraint"
    } else if lower.contains("applies only to text inputs")
        || lower.contains("program location inputs must be text")
        || lower.contains("secret prompt must be a text input")
        || lower.contains("from arguments` requires list of text")
        || lower.contains("always supplies a list; omit its default")
        || lower.contains("backoff must be a whole number")
        || lower.contains("expects")
        || lower.contains("requires true or false")
        || lower.contains("expects list of text")
        || lower.contains("expects text list items")
        || lower.contains("environment value") && lower.contains("must be")
        || lower.contains("flag") && lower.contains("must be a boolean input")
    {
        "check.type_mismatch"
    } else if lower.contains("direct executable") && lower.contains("parameter") {
        "check.parameter.direct"
    } else {
        syntax_code(message)
    };
    let line_span = line_starts.span(source, line);
    let words = line_words_from_start(source, line_span.start_byte);
    let semantic_match =
        |word: &&(String, usize, usize, bool)| semantic_token_matches(&word.0, &lower);
    let token = if code == "check.program.file.unknown" {
        words
            .windows(2)
            .find(|pair| pair[0].0 == "file" && pair[1].3)
            .map(|pair| &pair[1])
    } else if code == "check.duplicate_name" || code == "check.value.constraint" {
        words.iter().rev().find(semantic_match)
    } else {
        words.iter().find(semantic_match)
    }
    .or_else(|| {
        (code == "check.duplicate_name")
            .then(|| {
                words
                    .windows(2)
                    .rev()
                    .find(|pair| pair[0].0 == "as" && !pair[1].3)
                    .map(|pair| &pair[1])
            })
            .flatten()
    })
    .or_else(|| {
        (code == "check.scope" || code == "check.value.constraint")
            .then(|| words.iter().find(|word| !word.3))
            .flatten()
    })
    .or_else(|| {
        (code == "check.range")
            .then(|| {
                words
                    .iter()
                    .rev()
                    .find(|word| !word.3 && word.0.parse::<i128>().is_ok())
            })
            .flatten()
    });
    let span = token
        .map(|word| line_starts.span_at(source, word.1, word.2, SpanPrecision::Token))
        .unwrap_or(line_span);
    let mut diagnostic = Diagnostic::error(code, message, span.clone());
    if code == "check.program.unknown" && span.precision == SpanPrecision::Token {
        let names = parser::logical_lines(source)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|statement| {
                let tokens = parser::tokenize(&statement.text).ok()?;
                match tokens.as_slice() {
                    [
                        Token::Word("define"),
                        Token::Word("a"),
                        Token::Word("program"),
                        Token::Word("named"),
                        Token::Word(name),
                        ..
                    ] => Some((*name).to_owned()),
                    [Token::Word("define"), Token::Word(name), ..] => Some((*name).to_owned()),
                    _ => None,
                }
            })
            .collect::<Vec<_>>();
        if let Some(suggestion) = suggest::closest(
            &source[span.start_byte..span.end_byte],
            names.iter().map(String::as_str),
        ) {
            diagnostic
                .message
                .push_str(&format!("; did you mean {suggestion:?}?"));
            diagnostic.fixes.push(SuggestedFix::replace(
                format!("replace the program name with {suggestion:?}"),
                span,
                suggestion,
            ));
        }
    }
    diagnostic
}

fn semantic_token_matches(token: &str, message: &str) -> bool {
    let token = token.trim_matches(['"', '`']).to_ascii_lowercase();
    [
        "break",
        "continue",
        "return",
        "await",
        "cancel",
        "status",
        "retry",
        "repeat",
        "interval",
        "limit",
        "position",
        "count",
        "times",
        "input",
        "default",
        "parameter",
        "key",
        "choice",
        "task",
        "direct",
        "retry",
        "interactively",
        "environment",
        "trigger",
        "one",
    ]
    .iter()
    .any(|candidate| token == *candidate && message.contains(candidate))
        || message.contains(&format!("{token:?}"))
        || message.contains(&format!("`{token}`"))
        || token.bytes().all(|byte| byte.is_ascii_digit()) && message.contains(&token)
}

fn warning_suppressed(source: &str, line: usize, code: &str) -> bool {
    let Some(line_text) = source.lines().nth(line.saturating_sub(1)) else {
        return false;
    };
    let bytes = line_text.as_bytes();
    let mut quoted = false;
    let mut escaped = false;
    for (index, byte) in bytes.iter().copied().enumerate() {
        if quoted {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                quoted = false;
            }
        } else if byte == b'"' {
            quoted = true;
        } else if byte == b'#' {
            return line_text[index + 1..]
                .trim()
                .strip_prefix("execute-allow:")
                .is_some_and(|codes| {
                    codes
                        .split_ascii_whitespace()
                        .any(|allowed| allowed == code)
                });
        }
    }
    false
}

fn executable_name_is_path_like(operation: &str) -> bool {
    operation.contains('\\')
        || operation.contains('/')
        || operation.split_whitespace().next().is_some_and(|first| {
            let bytes = first.as_bytes();
            bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
        })
}

fn collect_lint_diagnostics(
    source: &str,
    program: &Program,
    text_format_available: bool,
    line_starts: &LineStarts,
    diagnostics: &mut Vec<Diagnostic>,
) {
    collect_step_lints(source, &program.steps, line_starts, diagnostics);
    collect_model_lints(source, &program.steps, line_starts, diagnostics);
    let listener_binding = match program.trigger.as_ref() {
        Some(crate::ast::Trigger::Listen { binding, .. }) => Some(binding.as_str()),
        _ => None,
    };
    collect_unused_names(
        source,
        &program.inputs,
        &program.steps,
        line_starts,
        diagnostics,
        listener_binding,
        program.trigger.as_ref(),
    );
    for definition in program.definitions.values() {
        collect_step_lints(source, &definition.steps, line_starts, diagnostics);
        collect_model_lints(source, &definition.steps, line_starts, diagnostics);
        collect_unused_names(
            source,
            &definition.inputs,
            &definition.steps,
            line_starts,
            diagnostics,
            None,
            None,
        );
    }
    collect_path_literal_diagnostics(
        source,
        &program.steps,
        Some(program),
        text_format_available,
        line_starts,
        diagnostics,
    );
    for definition in program.definitions.values() {
        collect_path_literal_diagnostics(
            source,
            &definition.steps,
            None,
            text_format_available,
            line_starts,
            diagnostics,
        );
    }
    let mut calls = Vec::new();
    collect_calls(&program.steps, &mut calls);
    for definition in program.definitions.values() {
        collect_calls(&definition.steps, &mut calls);
    }
    for (line, call) in calls {
        if call.direct
            && call
                .operation
                .chars()
                .any(|ch| matches!(ch, ' ' | '*' | '?' | '|' | ';'))
        {
            // Compare the decoded quoted token: raw source escapes (for
            // example `\\` in a Windows path) never equal the decoded name.
            let token_span = line_words_from_start(source, line_starts.start(line))
                .into_iter()
                .find(|word| {
                    word.3
                        && serde_json::from_str::<String>(&word.0)
                            .is_ok_and(|decoded| decoded == call.operation)
                })
                .map(|word| line_starts.span_at(source, word.1, word.2, SpanPrecision::Token));
            let span = token_span
                .clone()
                .unwrap_or_else(|| line_starts.span(source, line));
            let mut diagnostic = Diagnostic {
                severity: DiagnosticSeverity::Warning,
                code: "lint.executable_name_whitespace".into(),
                message: format!("quoted executable name {:?} is treated as one filename; split the executable from its arguments", call.operation),
                span,
                fixes: Vec::new(),
                related: Vec::new(),
            };
            // Offer the split only with a precise token span and a name
            // that is reliably executable-plus-arguments: a path-like name
            // (for example a Windows path with spaces) is one filename,
            // and embedded quotes make word boundaries unreliable.
            if token_span.is_some()
                && !executable_name_is_path_like(&call.operation)
                && !call.operation.contains(['"', '\''])
                && !call.parameters.contains_key("arguments")
            {
                let mut words = call.operation.split_whitespace();
                if let Some(executable) = words.next() {
                    let arguments = words.map(str::to_owned).collect::<Vec<_>>();
                    let executable_literal = serde_json::to_string(executable).unwrap_or_default();
                    let replacement = if arguments.is_empty() {
                        executable_literal
                    } else {
                        format!(
                            "{executable_literal} with arguments {}",
                            serde_json::to_string(&arguments).unwrap_or_default()
                        )
                    };
                    diagnostic.fixes.push(SuggestedFix::replace(
                        "split executable name and arguments",
                        diagnostic.span.clone(),
                        replacement,
                    ));
                }
            }
            diagnostics.push(diagnostic);
        }
        if let Some(Value::List(arguments)) = call.parameters.get("arguments") {
            let mini_language_arguments = call
                .direct
                .then(|| mini_language_program_arguments(&call.operation, arguments))
                .flatten();
            for (index, argument) in arguments.iter().enumerate() {
                if call.direct
                    && (shell_command_argument_index(&call.operation, arguments) == Some(index)
                        || mini_language_arguments
                            .as_ref()
                            .is_some_and(|indices| indices.contains(&index)))
                {
                    continue;
                }
                let Value::String(value) = argument else {
                    continue;
                };
                if !has_shell_expansion(value) {
                    continue;
                }
                let span =
                    parameter_list_item_span_at(source, line, "arguments", index, line_starts)
                        .unwrap_or_else(|| {
                            parameter_value_span_at(source, line, "arguments", line_starts)
                                .unwrap_or_else(|| line_starts.span(source, line))
                        });
                let fixes = if text_format_available {
                    shell_expansion_argument_fix(
                        source,
                        program,
                        line,
                        call,
                        index,
                        value,
                        line_starts,
                    )
                    .into_iter()
                    .collect()
                } else {
                    Vec::new()
                };
                diagnostics.push(Diagnostic {
                    severity: DiagnosticSeverity::Warning,
                    code: "lint.shell_expansion_literal".into(),
                    message: format!("argument {index} contains shell expansion syntax, but Execute passes it literally; declare an environment input or format the value explicitly"),
                    span,
                    fixes,
                    related: Vec::new(),
                });
            }
        }
    }
}

fn supports_text_format_fix(registry: &Registry) -> bool {
    let Ok(manifest) = registry.resolve("text.format") else {
        return false;
    };
    let Some(contract) = manifest.execution_contract() else {
        return false;
    };
    if manifest.execution_backend() != AppletBackend::InProcess
        || !contract.effects.is_empty()
        || !contract
            .output
            .as_ref()
            .is_some_and(|output| output.kind == OutputType::Text)
    {
        return false;
    }

    let schema = manifest.contract();
    let Some(properties) = schema
        .pointer("/parameters_schema/properties")
        .and_then(JsonValue::as_object)
    else {
        return false;
    };
    let Some(required) = schema
        .pointer("/parameters_schema/required")
        .and_then(JsonValue::as_array)
    else {
        return false;
    };
    [
        ("template", "string"),
        ("values", "object"),
        ("escape", "string"),
    ]
    .into_iter()
    .all(|(name, expected_type)| {
        required.iter().any(|value| value.as_str() == Some(name))
            && properties
                .get(name)
                .and_then(|property| property.get("type"))
                .and_then(JsonValue::as_str)
                == Some(expected_type)
    })
}

fn shell_command_argument_index(executable: &str, arguments: &[Value]) -> Option<usize> {
    fn executable_name(value: &str) -> &str {
        std::path::Path::new(value)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(value)
    }
    fn shell_name(value: &str) -> bool {
        matches!(
            executable_name(value),
            "sh" | "bash" | "dash" | "zsh" | "ksh" | "fish"
        )
    }
    let executable = executable_name(executable);
    fn shell_script_index(shell: &str, arguments: &[Value]) -> Option<usize> {
        fn simple_option(shell: &str, flag: char) -> bool {
            match shell {
                "bash" => "abefhiklmnprstuvxB".contains(flag),
                "sh" | "dash" => "aefhkmnuvx".contains(flag),
                "zsh" => "aefhklmnuvx".contains(flag),
                "ksh" => "aefhkmnuvx".contains(flag),
                "fish" => "ilnpsqvx".contains(flag),
                _ => false,
            }
        }
        let mut index = 0;
        while let Some(value) = arguments.get(index) {
            let Value::String(argument) = value else {
                return None;
            };
            if argument == "-c" {
                return Some(index + 1);
            }
            if argument == "--" || !argument.starts_with('-') {
                return None;
            }
            if shell == "bash" && matches!(argument.as_str(), "-O" | "--rcfile" | "--init-file")
                || matches!(shell, "sh" | "bash" | "dash" | "zsh" | "ksh") && argument == "-o"
            {
                if !matches!(arguments.get(index + 1), Some(Value::String(_))) {
                    return None;
                }
                index += 2;
                continue;
            }
            let flags = argument.strip_prefix('-')?;
            let chars = flags.chars().collect::<Vec<_>>();
            if chars.last() == Some(&'c')
                && chars[..chars.len() - 1]
                    .iter()
                    .all(|flag| simple_option(shell, *flag))
            {
                return Some(index + 1);
            }
            if !chars.is_empty() && chars.iter().all(|flag| simple_option(shell, *flag)) {
                index += 1;
                continue;
            }
            return None;
        }
        None
    }
    fn env_command_index(arguments: &[Value]) -> Option<usize> {
        let mut index = 0;
        while let Some(Value::String(argument)) = arguments.get(index) {
            if argument == "--" {
                index += 1;
                break;
            }
            if argument.starts_with('-') {
                if matches!(argument.as_str(), "-S" | "--split-string") {
                    return None;
                }
                if matches!(argument.as_str(), "-u" | "--unset" | "-C" | "--chdir") {
                    index += 2;
                    continue;
                }
                if argument.starts_with("--unset=")
                    || argument.starts_with("--chdir=")
                    || argument.starts_with("--split-string=")
                    || matches!(
                        argument.as_str(),
                        "-i" | "--ignore-environment" | "-0" | "--null" | "--debug"
                    )
                {
                    index += 1;
                    continue;
                }
                return None;
            }
            let Some((name, _)) = argument.split_once('=') else {
                return Some(index);
            };
            if name.is_empty()
                || !name.chars().enumerate().all(|(position, ch)| {
                    ch == '_'
                        || ch.is_ascii_alphanumeric() && (position > 0 || !ch.is_ascii_digit())
                })
            {
                return Some(index);
            }
            index += 1;
        }
        arguments.get(index).and_then(|value| match value {
            Value::String(_) => Some(index),
            _ => None,
        })
    }
    if shell_name(executable) {
        return shell_script_index(executable, arguments);
    }
    let (child_index, child_args) = match executable {
        "env" => {
            let child_index = env_command_index(arguments)?;
            (child_index, &arguments[child_index + 1..])
        }
        "busybox" => {
            let applet_index =
                usize::from(matches!(arguments.first(), Some(Value::String(flag)) if flag == "--"));
            (applet_index, arguments.get(applet_index + 1..)?)
        }
        _ => return None,
    };
    let Value::String(child) = arguments.get(child_index)? else {
        return None;
    };
    shell_name(child)
        .then(|| {
            shell_script_index(executable_name(child), child_args)
                .map(|index| child_index + 1 + index)
        })
        .flatten()
}

/// The argument index at which a value stops being data and becomes the
/// command that runs, for positions [`shell_command_argument_index`] does
/// not cover (#522, #373): the child command name an `env`/`busybox`
/// wrapper execs, an `env -S` command line, and an interpreter's inline
/// program (`-c`/`-e`). Ordinary argv items of a fixed command are data
/// and never match. The returned index only matters when the argument
/// there is a reference to model-generated text.
fn model_command_argument_index(executable: &str, arguments: &[Value]) -> Option<usize> {
    if let Some(index) = shell_command_argument_index(executable, arguments) {
        return Some(index);
    }
    fn executable_name(value: &str) -> &str {
        std::path::Path::new(value)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(value)
    }
    fn inline_program_index(arguments: &[Value], flags: &[&str]) -> Option<usize> {
        let mut index = 0;
        while let Some(Value::String(argument)) = arguments.get(index) {
            if flags.contains(&argument.as_str()) {
                return Some(index + 1);
            }
            if argument == "--" || argument == "-" || !argument.starts_with('-') {
                // The first non-option argument is a script file; the
                // interpreter's own option region has ended.
                return None;
            }
            // A short flag cluster ending in the program flag (`perl -ne`,
            // `node -pe`) still takes the next argument as the program.
            let cluster = argument.strip_prefix('-').unwrap_or_default();
            if cluster.len() > 1
                && !cluster.starts_with('-')
                && cluster.bytes().all(|byte| byte.is_ascii_alphabetic())
                && flags
                    .iter()
                    .any(|flag| flag.len() == 2 && flag.ends_with(cluster.chars().last().unwrap()))
            {
                return Some(index + 1);
            }
            index += 1;
        }
        None
    }
    fn env_child_index(arguments: &[Value]) -> Option<usize> {
        let mut index = 0;
        loop {
            let Value::String(argument) = arguments.get(index)? else {
                // The first non-literal where the child command belongs
                // names the command `env` will exec.
                return Some(index);
            };
            if argument == "--" {
                return arguments.get(index + 1).map(|_| index + 1);
            }
            if argument.starts_with('-') {
                if matches!(argument.as_str(), "-S" | "--split-string") {
                    // The split string itself is the command line.
                    return Some(index + 1);
                }
                if matches!(argument.as_str(), "-u" | "--unset" | "-C" | "--chdir") {
                    index += 2;
                    continue;
                }
                if argument.starts_with("--unset=")
                    || argument.starts_with("--chdir=")
                    || argument.starts_with("--split-string=")
                    || matches!(
                        argument.as_str(),
                        "-i" | "--ignore-environment" | "-0" | "--null" | "--debug"
                    )
                {
                    index += 1;
                    continue;
                }
                return None;
            }
            match argument.split_once('=') {
                // A `NAME=value` assignment precedes the child command.
                Some((name, _))
                    if !name.is_empty()
                        && name.chars().enumerate().all(|(position, ch)| {
                            ch == '_'
                                || ch.is_ascii_alphanumeric()
                                    && (position > 0 || !ch.is_ascii_digit())
                        }) =>
                {
                    index += 1;
                }
                _ => return Some(index),
            }
        }
    }
    match executable_name(executable) {
        "env" => env_child_index(arguments),
        "busybox" => {
            let applet_index =
                usize::from(matches!(arguments.first(), Some(Value::String(flag)) if flag == "--"));
            arguments.get(applet_index).map(|_| applet_index)
        }
        "python" | "python3" => inline_program_index(arguments, &["-c"]),
        "node" | "nodejs" => inline_program_index(arguments, &["-e", "--eval"]),
        "perl" => inline_program_index(arguments, &["-e", "-E"]),
        "ruby" => inline_program_index(arguments, &["-e"]),
        _ => None,
    }
}

fn mini_language_program_arguments(
    executable: &str,
    arguments: &[Value],
) -> Option<BTreeSet<usize>> {
    fn executable_name(value: &str) -> &str {
        std::path::Path::new(value)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(value)
    }
    fn string_argument(arguments: &[Value], index: usize) -> Option<&str> {
        match arguments.get(index)? {
            Value::String(value) => Some(value),
            _ => None,
        }
    }

    match executable_name(executable) {
        "jq" => {
            let mut index = 0;
            while index < arguments.len() {
                let argument = string_argument(arguments, index)?;
                if argument == "--" {
                    return string_argument(arguments, index + 1)
                        .map(|_| BTreeSet::from([index + 1]));
                }
                if !argument.starts_with('-') || argument == "-" {
                    return Some(BTreeSet::from([index]));
                }
                if matches!(
                    argument,
                    "-n" | "--null-input"
                        | "-r"
                        | "--raw-output"
                        | "-j"
                        | "--join-output"
                        | "-c"
                        | "--compact-output"
                        | "-C"
                        | "--color-output"
                        | "-M"
                        | "--monochrome-output"
                        | "-S"
                        | "--sort-keys"
                        | "-s"
                        | "--slurp"
                        | "--seq"
                        | "--stream"
                        | "--stream-errors"
                        | "--tab"
                        | "--unbuffered"
                        | "--raw-output0"
                        | "--run-tests"
                        | "-R"
                        | "--raw-input"
                        | "-e"
                        | "--exit-status"
                        | "-a"
                        | "--ascii-output"
                ) {
                    index += 1;
                    continue;
                }
                if matches!(
                    argument,
                    "--arg" | "--argjson" | "--argfile" | "--rawfile" | "--slurpfile"
                ) {
                    arguments.get(index + 1)?;
                    arguments.get(index + 2)?;
                    index += 3;
                    continue;
                }
                if matches!(argument, "--indent" | "-L") {
                    arguments.get(index + 1)?;
                    index += 2;
                    continue;
                }
                if [
                    "--arg=",
                    "--argjson=",
                    "--argfile=",
                    "--rawfile=",
                    "--slurpfile=",
                    "--indent=",
                    "--library-path=",
                ]
                .iter()
                .any(|option| argument.starts_with(option))
                {
                    index += 1;
                    continue;
                }
                // Unknown or script-file options make the filter position ambiguous.
                return None;
            }
            None
        }
        "awk" | "gawk" | "mawk" | "nawk" => {
            let mut index = 0;
            let mut programs = BTreeSet::new();
            let mut inline_program = false;
            while index < arguments.len() {
                let Some(argument) = string_argument(arguments, index) else {
                    return inline_program.then_some(programs);
                };
                if argument == "--" {
                    if inline_program {
                        return Some(programs);
                    }
                    return string_argument(arguments, index + 1)
                        .map(|_| BTreeSet::from([index + 1]));
                }
                if !argument.starts_with('-') || argument == "-" {
                    if inline_program {
                        return Some(programs);
                    }
                    return Some(BTreeSet::from([index]));
                }
                if matches!(argument, "-e" | "--source") {
                    string_argument(arguments, index + 1)?;
                    programs.insert(index + 1);
                    inline_program = true;
                    index += 2;
                    continue;
                }
                if matches!(argument, "-f" | "--file") {
                    // A file path is data, not an inline awk program.
                    return None;
                }
                if matches!(
                    argument,
                    "-F" | "-v" | "-W" | "--assign" | "--field-separator"
                ) {
                    arguments.get(index + 1)?;
                    index += 2;
                    continue;
                }
                if argument.starts_with("--source=") {
                    programs.insert(index);
                    inline_program = true;
                    index += 1;
                    continue;
                }
                if argument.starts_with("--file=") {
                    return None;
                }
                if argument.starts_with("--assign=")
                    || argument.starts_with("--field-separator=")
                    || argument.starts_with("-F")
                    || argument.starts_with("-v")
                    || argument.starts_with("-W")
                {
                    if argument.starts_with("--source=") {
                        programs.insert(index);
                        inline_program = true;
                    }
                    index += 1;
                    continue;
                }
                return None;
            }
            inline_program.then_some(programs)
        }
        _ => None,
    }
}

/// The existing input that actually reads environment variable `variable`, if any.
/// A same-named input from another source (default, argument, option, ...) does not
/// hold the environment value, so it must never be substituted for `$variable`.
fn environment_input_for<'a>(program: &'a Program, variable: &str) -> Option<&'a InputDeclaration> {
    program.inputs.iter().find(|input| {
        input
            .source
            .as_ref()
            .and_then(InputSource::environment_name)
            == Some(variable)
    })
}

fn shell_expansion_argument_fix(
    source: &str,
    program: &Program,
    line: usize,
    call: &Invocation,
    argument_index: usize,
    value: &str,
    line_starts: &LineStarts,
) -> Option<SuggestedFix> {
    let first = program.steps.first()?;
    if program.trigger.is_some()
        || !matches!(
            &first.kind,
            StepKind::Invoke {
                call: first_call,
                connection: Connection::Start,
            } if first.line == line && first_call.operation == call.operation
        )
        || source.starts_with('\u{feff}')
    {
        return None;
    }
    let line_text = source.lines().nth(line.saturating_sub(1))?;
    if line_text.trim_start() != line_text || !line_text.starts_with("run ") {
        return None;
    }
    let (template, variables) = shell_variable_template(value)?;
    if variables.iter().any(|variable| {
        environment_input_for(program, variable)
            .is_some_and(|input| !format_input_is_scalar(input.kind))
    }) {
        return None;
    }
    let argument_span =
        parameter_list_item_span_at(source, line, "arguments", argument_index, line_starts)?;
    let insert_at = line_starts.start(line);
    let insertion_span = line_starts.span_at(source, insert_at, insert_at, SpanPrecision::Token);
    let mut declarations = Vec::new();
    let mut values = Vec::new();
    let mut variable_bindings = BTreeMap::new();
    for (index, variable) in variables.iter().enumerate() {
        let field = format!("v{index}");
        let reusable = environment_input_for(program, variable);
        let binding = variable_bindings
            .entry(variable.clone())
            .or_insert_with(|| match reusable {
                Some(input) => input.name.clone(),
                None => fresh_binding_name(
                    source,
                    &format!("execute_{}", variable.to_ascii_lowercase()),
                ),
            });
        if reusable.is_none() {
            declarations.push(format!(
                "accept {binding} as text from environment {} with default \"\"\n",
                serde_json::to_string(variable).ok()?
            ));
        }
        values.push(format!("\"{field}\": {binding}"));
    }
    let values = format!("{{{}}}", values.join(", "));
    let format_binding = fresh_binding_name(source, "execute_formatted_argument");
    let format_line = format!(
        "run text.format with template {} and values {values} and escape \"plain\" as {format_binding}\n",
        serde_json::to_string(&template).ok()?
    );
    let insertion = format!("{}{format_line}", declarations.concat());
    Some(SuggestedFix {
        message: "read the environment value explicitly and format the argument".into(),
        edits: vec![
            TextEdit {
                span: argument_span,
                replacement: format_binding,
            },
            TextEdit {
                span: insertion_span,
                replacement: insertion,
            },
        ],
    })
}

fn parameter_list_item_span_at(
    source: &str,
    line: usize,
    parameter: &str,
    item_index: usize,
    line_starts: &LineStarts,
) -> Option<SourceSpan> {
    let words = line_words_from_start(source, line_starts.start(line));
    let index = find_parameter_index(&words, parameter)?.checked_add(1 + item_index)?;
    let item = words.get(index)?;
    item.3
        .then(|| line_starts.span_at(source, item.1, item.2, SpanPrecision::Token))
}

fn fresh_binding_name(source: &str, base: &str) -> String {
    let used = |candidate: &str| {
        let mut offset = 0;
        for raw_line in source.split_inclusive('\n') {
            if line_words_from_start(source, offset)
                .iter()
                .any(|word| !word.3 && word.0 == candidate)
            {
                return true;
            }
            offset += raw_line.len();
        }
        false
    };
    if !used(base) {
        return base.to_owned();
    }
    (2..)
        .map(|suffix| format!("{base}_{suffix}"))
        .find(|candidate| !used(candidate))
        .unwrap_or_else(|| format!("{base}_generated"))
}

fn shell_variable_template(value: &str) -> Option<(String, Vec<String>)> {
    if value.contains("{{") || value.contains("}}") {
        return None;
    }
    let chars = value.char_indices().collect::<Vec<_>>();
    let mut output = String::new();
    let mut variables = Vec::new();
    let mut cursor = 0;
    let mut index = 0;
    while index < chars.len() {
        let (offset, ch) = chars[index];
        if ch == '\\' {
            // Backslash-escaped dollar/backtick is literal in the shell syntax
            // this lint is intended to recognize.
            if chars
                .get(index + 1)
                .is_some_and(|(_, next)| matches!(next, '$' | '`'))
            {
                output.push_str(&value[cursor..offset + ch.len_utf8()]);
                let (next_offset, next) = chars[index + 1];
                output.push(next);
                cursor = next_offset + next.len_utf8();
                index += 2;
                continue;
            }
        }
        if ch == '`' {
            return None;
        }
        if ch != '$' {
            index += 1;
            continue;
        }
        let start = index;
        let (variable, after) = if chars.get(index + 1).is_some_and(|(_, next)| *next == '{') {
            let close = (index + 2..chars.len()).find(|cursor| chars[*cursor].1 == '}')?;
            let variable = value[chars[index + 2].0..chars[close].0].to_owned();
            (variable, close + 1)
        } else {
            let next = chars.get(index + 1)?.1;
            if !(next == '_' || next.is_ascii_alphabetic()) {
                return None;
            }
            let mut end = index + 2;
            while end < chars.len() && (chars[end].1 == '_' || chars[end].1.is_ascii_alphanumeric())
            {
                end += 1;
            }
            (
                value[offset + 1..chars.get(end).map_or(value.len(), |(offset, _)| *offset)]
                    .to_owned(),
                end,
            )
        };
        if variable.is_empty()
            || !variable
                .bytes()
                .all(|byte| byte == b'_' || byte.is_ascii_alphanumeric())
        {
            return None;
        }
        output.push_str(&value[cursor..offset]);
        let placeholder =
            if let Some(existing) = variables.iter().position(|existing| existing == &variable) {
                existing
            } else {
                variables.push(variable);
                variables.len() - 1
            };
        output.push_str(&format!("{{{{v{placeholder}}}}}"));
        cursor = if after > start {
            chars.get(after).map_or(value.len(), |(offset, _)| *offset)
        } else {
            value.len()
        };
        index = after;
    }
    if variables.is_empty() {
        return None;
    }
    output.push_str(&value[cursor..]);
    Some((output, variables))
}

fn collect_path_literal_diagnostics(
    source: &str,
    steps: &[Step],
    program: Option<&Program>,
    text_format_available: bool,
    line_starts: &LineStarts,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let mut calls = Vec::new();
    collect_calls(steps, &mut calls);
    for (line, call) in calls {
        for (name, value) in &call.parameters {
            if !matches!(
                name.as_str(),
                "path" | "file" | "directory" | "output" | "working_directory"
            ) {
                continue;
            }
            if matches!(value, Value::String(text) if has_shell_expansion(text)) {
                let fixes = text_format_available
                    .then_some(program)
                    .flatten()
                    .and_then(|program| match value {
                        Value::String(text) => shell_expansion_value_fix(
                            source,
                            program,
                            line,
                            call,
                            name,
                            None,
                            text,
                            line_starts,
                        ),
                        _ => None,
                    })
                    .into_iter()
                    .collect();
                diagnostics.push(Diagnostic {
                    severity: DiagnosticSeverity::Warning,
                    code: "lint.shell_expansion_literal".into(),
                    message: format!("path parameter {name:?} contains shell expansion syntax, but Execute passes it literally; use an explicit environment input or format the path"),
                    span: parameter_value_span_at(source, line, name, line_starts).unwrap_or_else(|| line_starts.span(source, line)),
                    fixes,
                    related: Vec::new(),
                });
            }
        }
    }
    for step in steps {
        let path = match &step.kind {
            StepKind::UseFolder { path }
            | StepKind::Read { path, .. }
            | StepKind::Save { path, .. }
            | StepKind::Append { path } => Some(path),
            StepKind::LaunchDetached { output } => output.as_ref(),
            StepKind::Redirect { path, .. } => path.as_ref(),
            _ => None,
        };
        if matches!(path, Some(Value::String(text)) if has_shell_expansion(text)) {
            diagnostics.push(Diagnostic {
                severity: DiagnosticSeverity::Warning,
                code: "lint.shell_expansion_literal".into(),
                message: "path contains shell expansion syntax, but Execute treats it literally; use an explicit environment input or format the path".into(),
                span: line_starts.span(source, step.line),
                fixes: Vec::new(),
                related: Vec::new(),
            });
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn shell_expansion_value_fix(
    source: &str,
    program: &Program,
    line: usize,
    call: &Invocation,
    parameter: &str,
    item_index: Option<usize>,
    value: &str,
    line_starts: &LineStarts,
) -> Option<SuggestedFix> {
    let first = program.steps.first()?;
    if program.trigger.is_some()
        || !matches!(
            &first.kind,
            StepKind::Invoke {
                call: first_call,
                connection: Connection::Start,
            } if first.line == line && first_call.operation == call.operation
        )
        || source.starts_with('\u{feff}')
    {
        return None;
    }
    let line_text = source.lines().nth(line.saturating_sub(1))?;
    if line_text.trim_start() != line_text || !line_text.starts_with("run ") {
        return None;
    }
    let (template, variables) = shell_variable_template(value)?;
    if variables.iter().any(|variable| {
        environment_input_for(program, variable)
            .is_some_and(|input| !format_input_is_scalar(input.kind))
    }) {
        return None;
    }
    let span = match item_index {
        Some(index) => parameter_list_item_span_at(source, line, parameter, index, line_starts)?,
        None => parameter_value_span_at(source, line, parameter, line_starts)?,
    };
    let insert_at = line_starts.start(line);
    let insertion_span = line_starts.span_at(source, insert_at, insert_at, SpanPrecision::Token);
    let mut declarations = Vec::new();
    let mut values = Vec::new();
    let mut variable_bindings = BTreeMap::new();
    for (index, variable) in variables.iter().enumerate() {
        let field = format!("v{index}");
        let reusable = environment_input_for(program, variable);
        let binding = variable_bindings
            .entry(variable.clone())
            .or_insert_with(|| match reusable {
                Some(input) => input.name.clone(),
                None => fresh_binding_name(
                    source,
                    &format!("execute_{}", variable.to_ascii_lowercase()),
                ),
            });
        if reusable.is_none() {
            declarations.push(format!(
                "accept {binding} as text from environment {} with default \"\"\n",
                serde_json::to_string(variable).ok()?
            ));
        }
        values.push(format!("\"{field}\": {binding}"));
    }
    let values = format!("{{{}}}", values.join(", "));
    let format_binding = fresh_binding_name(source, "execute_formatted_path");
    let format_line = format!(
        "run text.format with template {} and values {values} and escape \"plain\" as {format_binding}\n",
        serde_json::to_string(&template).ok()?
    );
    Some(SuggestedFix {
        message: "read the environment value explicitly and format the path".into(),
        edits: vec![
            TextEdit {
                span,
                replacement: format_binding,
            },
            TextEdit {
                span: insertion_span,
                replacement: format!("{}{format_line}", declarations.concat()),
            },
        ],
    })
}

fn format_input_is_scalar(kind: crate::ast::InputType) -> bool {
    matches!(
        kind,
        crate::ast::InputType::Text
            | crate::ast::InputType::Path
            | crate::ast::InputType::File
            | crate::ast::InputType::Directory
            | crate::ast::InputType::Integer
            | crate::ast::InputType::UnsignedInteger
            | crate::ast::InputType::Usize
            | crate::ast::InputType::Boolean
    )
}

fn collect_unused_names(
    source: &str,
    inputs: &[crate::ast::InputDeclaration],
    steps: &[Step],
    line_starts: &LineStarts,
    diagnostics: &mut Vec<Diagnostic>,
    implicit_listener_record: Option<&str>,
    trigger: Option<&crate::ast::Trigger>,
) {
    let mut reads = BTreeSet::new();
    collect_step_reads(steps, &mut reads);
    if let Some(crate::ast::Trigger::Listen {
        source: crate::ast::ListenSource::Applet(invocation),
        ..
    }) = trigger
    {
        fn collect_value_reads(value: &Value, reads: &mut BTreeSet<String>) {
            match value {
                Value::Reference(name) => {
                    reads.insert(name.clone());
                }
                Value::List(values) => {
                    for value in values {
                        collect_value_reads(value, reads);
                    }
                }
                Value::Record(values) => {
                    for value in values.values() {
                        collect_value_reads(value, reads);
                    }
                }
                _ => {}
            }
        }
        for parameter in invocation.parameters.values() {
            collect_value_reads(parameter, &mut reads);
        }
    }
    for input in inputs {
        if implicit_listener_record != Some(input.name.as_str()) && !reads.contains(&input.name) {
            diagnostics.push(Diagnostic {
                severity: DiagnosticSeverity::Warning,
                code: "lint.unused_input".into(),
                message: format!("input {:?} is declared but never read", input.name),
                span: binding_span(source, line_starts, input.line, &input.name),
                fixes: Vec::new(),
                related: Vec::new(),
            });
        }
    }
    let mut bindings = Vec::<(String, usize)>::new();
    collect_step_bindings(steps, &mut bindings);
    for (name, line) in bindings {
        if implicit_listener_record != Some(name.as_str()) && !reads.contains(&name) {
            let fix = unused_pipeline_binding_fix(source, steps, line_starts, line, &name).or_else(
                || unused_literal_printf_stdout_fix(source, steps, line_starts, line, &name),
            );
            let fixes = fix.into_iter().collect::<Vec<_>>();
            diagnostics.push(Diagnostic {
                severity: DiagnosticSeverity::Warning,
                code: "lint.unused_binding".into(),
                message: format!("binding {name:?} is never read"),
                span: binding_span(source, line_starts, line, &name),
                fixes,
                related: Vec::new(),
            });
        }
    }
}

fn unused_pipeline_binding_fix(
    source: &str,
    steps: &[Step],
    line_starts: &LineStarts,
    line: usize,
    name: &str,
) -> Option<SuggestedFix> {
    let (index, call, connection) = steps.iter().enumerate().find_map(|(index, step)| {
        if step.line != line {
            return None;
        }
        match &step.kind {
            StepKind::Invoke { call, connection } if call.binding.as_deref() == Some(name) => {
                Some((index, call, connection))
            }
            _ => None,
        }
    })?;
    // Dropping a binding is behavior-neutral only when a later step consumes
    // this command's stdout as pipeline input. Otherwise the binding changes
    // the normal implicit-stdout behavior of the command.
    fn contains_reference(value: &Value) -> bool {
        match value {
            Value::Reference(_) => true,
            Value::List(values) => values.iter().any(contains_reference),
            Value::Record(values) => values.values().any(contains_reference),
            _ => false,
        }
    }
    let literal_printf = call.direct
        && call.operation == "printf"
        && call.parameters.len() == 1
        && matches!(
            call.parameters.get("arguments"),
            Some(Value::List(arguments))
                if arguments.iter().all(|argument| matches!(argument, Value::String(_)))
        );
    if index != 0
        || *connection != Connection::Start
        || !literal_printf
        || call.sensitive_binding
        || call.marks_sensitive_output()
        || call.parameters.values().any(contains_reference)
        || !crate::ast::has_stdout_consumer(steps, index + 1)
    {
        return None;
    }
    binding_removal_fix(
        source,
        line_starts,
        line,
        name,
        "remove this unused binding; the pipeline consumer still receives the same stdout",
    )
}

fn unused_literal_printf_stdout_fix(
    source: &str,
    steps: &[Step],
    line_starts: &LineStarts,
    line: usize,
    name: &str,
) -> Option<SuggestedFix> {
    // In this single-step case, removing the capture makes the command's
    // stdout visible. Keep the behavior change explicit and avoid references,
    // sensitive outputs, and pipeline effects.
    if steps.len() != 1 {
        return None;
    }
    let step = &steps[0];
    let StepKind::Invoke { call, connection } = &step.kind else {
        return None;
    };
    let literal_arguments = matches!(
        call.parameters.get("arguments"),
        Some(Value::List(arguments))
            if arguments.iter().all(|argument| matches!(argument, Value::String(_)))
    );
    if step.line != line
        || *connection != Connection::Start
        || call.binding.as_deref() != Some(name)
        || !call.direct
        || call.operation != "printf"
        || call.parameters.len() != 1
        || !literal_arguments
        || call.status_binding.is_some()
        || call.result_binding.is_some()
        || call.sensitive_binding
        || call.marks_sensitive_output()
    {
        return None;
    }
    binding_removal_fix(
        source,
        line_starts,
        line,
        name,
        "remove the unused capture and make this command's stdout visible on program stdout (behavior change)",
    )
}

fn binding_removal_fix(
    source: &str,
    line_starts: &LineStarts,
    line: usize,
    name: &str,
    message: &'static str,
) -> Option<SuggestedFix> {
    let words = line_words_from_start(source, line_starts.start(line));
    let words = words
        .windows(2)
        .rfind(|pair| !pair[0].3 && !pair[1].3 && pair[0].0 == "as" && pair[1].0 == name)?;
    let as_word = &words[0];
    let name_word = &words[1];
    let mut start = as_word.1;
    while start > line_starts.start(line) && source.as_bytes()[start - 1] == b' ' {
        start -= 1;
    }
    let span = line_starts.span_at(source, start, name_word.2, SpanPrecision::Token);
    Some(SuggestedFix::replace(message, span, ""))
}

fn binding_span(source: &str, line_starts: &LineStarts, line: usize, name: &str) -> SourceSpan {
    line_words_from_start(source, line_starts.start(line))
        .into_iter()
        .find(|word| !word.3 && word.0 == name)
        .map(|word| line_starts.span_at(source, word.1, word.2, SpanPrecision::Token))
        .unwrap_or_else(|| line_starts.span(source, line))
}

fn collect_step_bindings(steps: &[Step], bindings: &mut Vec<(String, usize)>) {
    let mut index = 0;
    while index < steps.len() {
        let step = &steps[index];
        // Treat each reusable program as its own scope, while preserving bindings
        // across control-flow blocks just as the checker does.
        let nested_end = match &step.kind {
            StepKind::Loop { end, .. }
            | StepKind::If { end, .. }
            | StepKind::IfCommand { end, .. }
            | StepKind::Try { end, .. }
            | StepKind::OnInterrupt { end }
            | StepKind::TempScope { end, .. } => Some(*end),
            _ => None,
        };
        if let Some(end) = nested_end.filter(|end| *end > 1 && index + *end <= steps.len()) {
            match &step.kind {
                StepKind::TempScope { binding, .. } => bindings.push((binding.clone(), step.line)),
                StepKind::Loop {
                    kind: crate::ast::LoopKind::ForEach { binding, .. },
                    ..
                } => bindings.push((binding.clone(), step.line)),
                _ => {}
            }
            if let StepKind::If { otherwise, .. } | StepKind::IfCommand { otherwise, .. } =
                &step.kind
            {
                let then_end = if *otherwise < end {
                    index + *otherwise
                } else {
                    index + end - 1
                };
                if index + 1 < then_end {
                    collect_step_bindings(&steps[index + 1..then_end], bindings);
                }
                if *otherwise < end {
                    let else_start = index + *otherwise + 1;
                    let else_end = index + end - 1;
                    if else_start < else_end {
                        collect_step_bindings(&steps[else_start..else_end], bindings);
                    }
                }
            } else if matches!(
                step.kind,
                StepKind::Loop { .. }
                    | StepKind::TempScope { .. }
                    | StepKind::Try { .. }
                    | StepKind::OnInterrupt { .. }
            ) {
                let body_end = index + end - 1;
                if index + 1 < body_end {
                    collect_step_bindings(&steps[index + 1..body_end], bindings);
                }
            }
            index += end;
            continue;
        }
        match &step.kind {
            StepKind::Invoke { call, .. } | StepKind::CallProgram { call, .. } => {
                add_call_binding_rows(call, step.line, bindings)
            }
            StepKind::TaskGroup {
                binding,
                tasks,
                each,
                ..
            } => {
                bindings.push((binding.clone(), step.line));
                if let Some(each) = each {
                    bindings.push((each.binding.clone(), step.line));
                }
                for call in tasks {
                    add_call_binding_rows(call, step.line, bindings);
                }
            }
            StepKind::SpawnJob { name, stages } => {
                bindings.push((name.clone(), step.line));
                for stage in stages {
                    add_call_binding_rows(&stage.call, step.line, bindings);
                }
            }
            StepKind::InspectJob { binding, .. }
            | StepKind::Catch { binding, .. }
            | StepKind::TempScope { binding, .. }
            | StepKind::ParseJson { binding }
            | StepKind::BindValue { binding, .. }
            | StepKind::TakeJson { binding, .. }
            | StepKind::TakeJsonDynamic { binding, .. }
            | StepKind::CaptureBytes { binding } => bindings.push((binding.clone(), step.line)),
            StepKind::Read { binding, .. }
            | StepKind::ReadStdin { binding }
            | StepKind::ReadCallInput { binding } => {
                bindings.extend(binding.iter().cloned().map(|name| (name, step.line)));
            }
            StepKind::AwaitJob { result_binding, .. } => {
                bindings.extend(result_binding.iter().cloned().map(|name| (name, step.line)));
            }
            StepKind::Loop {
                kind: crate::ast::LoopKind::ForEach { binding, .. },
                ..
            } => bindings.push((binding.clone(), step.line)),
            _ => {}
        }
        index += 1;
    }
}

fn add_call_binding_rows(call: &Invocation, line: usize, bindings: &mut Vec<(String, usize)>) {
    bindings.extend(
        call.binding
            .iter()
            .chain(call.result_binding.iter())
            .cloned()
            .map(|name| (name, line)),
    );
}

fn collect_step_reads(steps: &[Step], reads: &mut BTreeSet<String>) {
    fn value(item_value: &Value, reads: &mut BTreeSet<String>) {
        match item_value {
            Value::Reference(name) => {
                reads.insert(name.clone());
            }
            Value::List(items) => {
                for item in items {
                    value(item, reads);
                }
            }
            Value::Record(items) => {
                for item in items.values() {
                    value(item, reads);
                }
            }
            _ => {}
        }
    }
    fn call(call: &Invocation, reads: &mut BTreeSet<String>) {
        for parameter in call.parameters.values() {
            value(parameter, reads);
        }
    }
    for step in steps {
        match &step.kind {
            StepKind::Invoke {
                call: invocation, ..
            }
            | StepKind::CallProgram {
                call: invocation, ..
            } => call(invocation, reads),
            StepKind::IfCommand {
                call: invocation, ..
            } => call(invocation, reads),
            StepKind::TaskGroup { tasks, each, .. } => {
                for invocation in tasks {
                    call(invocation, reads);
                }
                if let Some(each) = each {
                    value(&each.values, reads);
                }
            }
            StepKind::SpawnJob { stages, .. } => {
                for stage in stages {
                    call(&stage.call, reads);
                }
            }
            StepKind::InspectJob { name, .. }
            | StepKind::AwaitJob { name, .. }
            | StepKind::CancelJob { name } => {
                reads.insert(name.clone());
            }
            StepKind::UseBytes { binding } => {
                reads.insert(binding.clone());
            }
            _ => {}
        }
        let mut values: Vec<&Value> = Vec::new();
        match &step.kind {
            StepKind::If { condition, .. } => values.extend([&condition.left, &condition.right]),
            StepKind::Loop { kind, .. } => match kind {
                crate::ast::LoopKind::Repeat { count } => values.push(count),
                crate::ast::LoopKind::ForEach { values: list, .. } => values.push(list),
                crate::ast::LoopKind::While { condition } => {
                    values.extend([&condition.left, &condition.right])
                }
                crate::ast::LoopKind::WhileCommand { .. } => {}
            },
            StepKind::Exit { status } => values.push(status),
            StepKind::Fail { message, status } => {
                values.push(message);
                values.extend(status.iter());
            }
            StepKind::UseFolder { path } | StepKind::Read { path, .. } => values.push(path),
            StepKind::UseValue { source }
            | StepKind::BindValue { source, .. }
            | StepKind::EncodeJson { source }
            | StepKind::TakeJson { source, .. } => values.push(source),
            StepKind::TakeJsonDynamic {
                pointer, source, ..
            } => values.extend([pointer, source]),
            StepKind::Save { path, .. } | StepKind::Append { path } => values.push(path),
            StepKind::Environment { set, .. } => values.extend(set.values()),
            StepKind::LaunchDetached { output: Some(path) } => values.push(path),
            StepKind::Redirect {
                path: Some(path), ..
            } => values.push(path),
            _ => {}
        }
        for item in values {
            value(item, reads);
        }
    }
    // A task group's collected result contains each task invocation's named
    // output. Those task-local names are reads when the group result itself is
    // consumed, even though the names do not appear elsewhere in source.
    for step in steps {
        if let StepKind::TaskGroup { binding, tasks, .. } = &step.kind {
            if reads.contains(binding) {
                reads.extend(tasks.iter().filter_map(|task| task.binding.clone()));
            }
        }
    }
}

fn collect_step_lints(
    source: &str,
    steps: &[Step],
    line_starts: &LineStarts,
    diagnostics: &mut Vec<Diagnostic>,
) {
    collect_unreachable_lints(source, steps, line_starts, diagnostics);
    for step in steps {
        if let StepKind::Loop {
            kind:
                crate::ast::LoopKind::Repeat {
                    count: Value::Integer(0),
                },
            ..
        } = &step.kind
        {
            diagnostics.push(Diagnostic {
                severity: DiagnosticSeverity::Warning,
                code: "lint.empty_loop".into(),
                message: "repeat 0 times never executes its body".into(),
                span: line_starts.span(source, step.line),
                fixes: Vec::new(),
                related: Vec::new(),
            });
        }
    }
}

fn collect_unreachable_lints(
    source: &str,
    steps: &[Step],
    line_starts: &LineStarts,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let mut index = 0;
    let mut exited = false;
    while index < steps.len() {
        let step = &steps[index];
        let nested_end = match &step.kind {
            StepKind::Loop { end, .. }
            | StepKind::If { end, .. }
            | StepKind::IfCommand { end, .. }
            | StepKind::Try { end, .. }
            | StepKind::TempScope { end, .. } => Some(*end),
            _ => None,
        };
        if exited
            && !matches!(
                step.kind,
                StepKind::EndLoop { .. }
                    | StepKind::EndIf
                    | StepKind::Otherwise { .. }
                    | StepKind::EndCall
                    | StepKind::EndTry
                    | StepKind::EndTempScope { .. }
            )
        {
            diagnostics.push(Diagnostic {
                severity: DiagnosticSeverity::Warning,
                code: "lint.unreachable".into(),
                message:
                    "this statement follows an unconditional `exit` or `fail` in the same body"
                        .into(),
                span: line_starts.span(source, step.line),
                fixes: Vec::new(),
                related: Vec::new(),
            });
        }
        if matches!(step.kind, StepKind::Exit { .. } | StepKind::Fail { .. }) {
            exited = true;
        }
        if let Some(end) = nested_end.filter(|end| *end > 1 && index + *end <= steps.len()) {
            if let StepKind::If { otherwise, .. } = &step.kind {
                let then_end = if *otherwise < end {
                    index + *otherwise
                } else {
                    index + end - 1
                };
                if index + 1 < then_end {
                    collect_unreachable_lints(
                        source,
                        &steps[index + 1..then_end],
                        line_starts,
                        diagnostics,
                    );
                }
                if *otherwise < end {
                    let else_start = index + *otherwise + 1;
                    let else_end = index + end - 1;
                    if else_start < else_end {
                        collect_unreachable_lints(
                            source,
                            &steps[else_start..else_end],
                            line_starts,
                            diagnostics,
                        );
                    }
                }
            } else if matches!(
                step.kind,
                StepKind::Loop { .. } | StepKind::TempScope { .. }
            ) {
                let body_end = index + end - 1;
                if index + 1 < body_end {
                    collect_unreachable_lints(
                        source,
                        &steps[index + 1..body_end],
                        line_starts,
                        diagnostics,
                    );
                }
            }
            // Try/catch/finally transfer semantics are intentionally skipped here.
            index += end;
        } else {
            index += 1;
        }
    }
}

fn collect_model_lints(
    source: &str,
    steps: &[Step],
    line_starts: &LineStarts,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let mut calls = Vec::new();
    collect_calls(steps, &mut calls);
    let reads = {
        let mut reads = BTreeSet::new();
        collect_step_reads(steps, &mut reads);
        reads
    };
    for (line, call) in &calls {
        if matches!(
            call.operation.as_str(),
            "jev.classify" | "jev.judge" | "jev.score"
        ) && !call.parameters.contains_key("minimum")
        {
            diagnostics.push(Diagnostic {
                severity: DiagnosticSeverity::Warning,
                code: "model.threshold_missing".into(),
                message: format!(
                    "{} omits `minimum`, so its default confidence threshold is zero",
                    call.operation
                ),
                span: find_phrase_span_at(source, *line, &call.operation, line_starts)
                    .unwrap_or_else(|| line_starts.span(source, *line)),
                fixes: Vec::new(),
                related: Vec::new(),
            });
        }
    }

    for (line, call) in calls.iter().filter(|(_, call)| {
        matches!(
            call.operation.as_str(),
            "jev.classify" | "jev.judge" | "jev.score"
        )
    }) {
        let Some(raw_name) = call.binding.as_ref() else {
            continue;
        };
        let mut result_names = BTreeSet::from([raw_name.clone()]);
        if let Some(parse_binding) = steps.iter().find_map(|step| {
            (step.line > *line)
                .then_some(&step.kind)
                .and_then(|kind| match kind {
                    StepKind::ParseJson { binding } => Some(binding.clone()),
                    _ => None,
                })
        }) {
            result_names.insert(parse_binding);
        }
        let mut accepted_bindings = BTreeMap::<String, usize>::new();
        let mut inspected_result_bindings = BTreeSet::new();
        for step in steps {
            if let StepKind::TakeJson {
                pointer,
                source: Value::Reference(source_name),
                binding,
                ..
            } = &step.kind
            {
                if step.line <= *line || !result_names.contains(source_name) {
                    continue;
                }
                if pointer == "/accepted" {
                    accepted_bindings.insert(binding.clone(), step.line);
                }
                if matches!(pointer.as_str(), "/label" | "/decision" | "/score")
                    && reads.contains(binding)
                {
                    inspected_result_bindings.insert(binding.clone());
                }
            }
        }
        if inspected_result_bindings.is_empty() {
            continue;
        }
        let acceptance_checked = !has_ungated_model_result_use(
            steps,
            &accepted_bindings,
            &inspected_result_bindings,
            *line,
        );
        if !acceptance_checked {
            diagnostics.push(Diagnostic {
                severity: DiagnosticSeverity::Warning,
                code: "model.result_unchecked".into(),
                message: format!(
                    "model result {raw_name:?} is consumed without testing its `/accepted` field"
                ),
                span: line_starts.span(source, *line),
                fixes: Vec::new(),
                related: Vec::new(),
            });
        }
    }

    let mut generated_text = BTreeSet::<String>::new();
    for (_, call) in &calls {
        if call.operation == "llm.ask" {
            generated_text.extend(call.binding.iter().cloned());
            if let Some(raw) = call.binding.as_ref() {
                let parsed = steps.iter().find_map(|step| {
                    (step.line
                        > calls
                            .iter()
                            .find(|(_, call)| call.binding.as_ref() == Some(raw))
                            .map_or(0, |(line, _)| *line))
                    .then_some(&step.kind)
                    .and_then(|kind| match kind {
                        StepKind::ParseJson { binding } => Some(binding.clone()),
                        _ => None,
                    })
                });
                if let Some(parsed) = parsed {
                    generated_text.extend(steps.iter().filter_map(|step| match &step.kind {
                        StepKind::TakeJson {
                            pointer,
                            source: Value::Reference(source),
                            binding,
                            ..
                        } if source == &parsed && pointer == "/text" => Some(binding.clone()),
                        _ => None,
                    }));
                }
            }
        } else if call.operation == "llm.extract" {
            if let Some(raw) = call.binding.as_ref() {
                let parse_line = calls
                    .iter()
                    .find(|(_, candidate)| candidate.binding.as_ref() == Some(raw))
                    .map_or(0, |(line, _)| *line);
                let parsed = steps.iter().find_map(|step| {
                    (step.line > parse_line)
                        .then_some(&step.kind)
                        .and_then(|kind| match kind {
                            StepKind::ParseJson { binding } => Some(binding.clone()),
                            _ => None,
                        })
                });
                if let Some(parsed) = parsed {
                    generated_text.extend(steps.iter().filter_map(|step| match &step.kind {
                        StepKind::TakeJson {
                            pointer,
                            source: Value::Reference(source_name),
                            binding,
                            ..
                        } if source_name == &parsed
                            && matches!(pointer.as_str(), "/value" | "/text") =>
                        {
                            Some(binding.clone())
                        }
                        _ => None,
                    }));
                }
                for step in steps {
                    if let StepKind::TakeJson {
                        pointer,
                        source: Value::Reference(source_name),
                        binding,
                        ..
                    } = &step.kind
                    {
                        if source_name == raw && pointer == "/value" {
                            generated_text.insert(binding.clone());
                        }
                    }
                }
            }
        }
    }
    if generated_text.is_empty() {
        return;
    }
    for (line, call) in calls {
        if !call.direct {
            continue;
        }
        let Some(Value::List(arguments)) = call.parameters.get("arguments") else {
            continue;
        };
        let command_position = model_command_argument_index(&call.operation, arguments)
            .is_some_and(|index| {
                matches!(arguments.get(index), Some(Value::Reference(name)) if generated_text.contains(name))
            });
        if command_position {
            diagnostics.push(Diagnostic {
                severity: DiagnosticSeverity::Warning,
                code: "model.text_to_command".into(),
                message: "model-generated text is used as a command name or inline program; keep it as data and use fixed, reviewed commands".into(),
                span: parameter_value_span_at(source, line, "arguments", line_starts).unwrap_or_else(|| line_starts.span(source, line)),
                fixes: Vec::new(),
                related: Vec::new(),
            });
        }
    }
}

fn has_ungated_model_result_use(
    steps: &[Step],
    accepted_bindings: &BTreeMap<String, usize>,
    result_bindings: &BTreeSet<String>,
    model_line: usize,
) -> bool {
    fn positive_guard(
        condition: &crate::ast::Condition,
        accepted: &BTreeMap<String, usize>,
        line: usize,
        model_line: usize,
    ) -> bool {
        !condition.negated
            && condition.operator == crate::ast::ConditionOperator::Equals
            && accepted.iter().any(|(name, accepted_line)| {
                *accepted_line > model_line
                    && *accepted_line < line
                    && ((matches!(&condition.left, Value::Reference(value) if value == name)
                        && matches!(&condition.right, Value::Bool(true)))
                        || (matches!(&condition.right, Value::Reference(value) if value == name)
                            && matches!(&condition.left, Value::Bool(true))))
            })
    }

    fn scan(
        steps: &[Step],
        accepted: &BTreeMap<String, usize>,
        results: &BTreeSet<String>,
        model_line: usize,
    ) -> bool {
        let mut index = 0;
        while index < steps.len() {
            let step = &steps[index];
            let nested_end = match &step.kind {
                StepKind::Loop { end, .. }
                | StepKind::If { end, .. }
                | StepKind::IfCommand { end, .. }
                | StepKind::Try { end, .. }
                | StepKind::OnInterrupt { end }
                | StepKind::TempScope { end, .. } => Some(*end),
                _ => None,
            };
            if let Some(end) = nested_end.filter(|end| *end > 1 && index + *end <= steps.len()) {
                let mut header_reads = BTreeSet::new();
                collect_step_reads(&steps[index..index + 1], &mut header_reads);
                if header_reads.iter().any(|name| results.contains(name)) {
                    return true;
                }
                if let StepKind::If {
                    condition,
                    otherwise,
                    ..
                } = &step.kind
                {
                    let then_end = if *otherwise < end {
                        index + *otherwise
                    } else {
                        index + end - 1
                    };
                    let else_start = index + *otherwise + 1;
                    let else_end = index + end - 1;
                    if !(step.line > model_line
                        && positive_guard(condition, accepted, step.line, model_line))
                        && index + 1 < then_end
                        && scan(&steps[index + 1..then_end], accepted, results, model_line)
                    {
                        return true;
                    }
                    if *otherwise < end
                        && else_start < else_end
                        && scan(&steps[else_start..else_end], accepted, results, model_line)
                    {
                        return true;
                    }
                } else if let StepKind::IfCommand { otherwise, .. } = &step.kind {
                    let then_end = if *otherwise < end {
                        index + *otherwise
                    } else {
                        index + end - 1
                    };
                    let else_start = index + *otherwise + 1;
                    let else_end = index + end - 1;
                    if index + 1 < then_end
                        && scan(&steps[index + 1..then_end], accepted, results, model_line)
                    {
                        return true;
                    }
                    if *otherwise < end
                        && else_start < else_end
                        && scan(&steps[else_start..else_end], accepted, results, model_line)
                    {
                        return true;
                    }
                } else {
                    let body_end = index + end - 1;
                    if index + 1 < body_end
                        && scan(&steps[index + 1..body_end], accepted, results, model_line)
                    {
                        return true;
                    }
                }
                index += end;
                continue;
            }
            let mut reads = BTreeSet::new();
            collect_step_reads(&steps[index..index + 1], &mut reads);
            if reads.iter().any(|name| results.contains(name)) {
                return true;
            }
            index += 1;
        }
        false
    }

    scan(steps, accepted_bindings, result_bindings, model_line)
}

fn has_shell_expansion(value: &str) -> bool {
    let bytes = value.as_bytes();
    if value.starts_with('~')
        && !is_backslash_escaped(bytes, 0)
        && value
            .chars()
            .nth(1)
            .is_some_and(|ch| ch.is_alphanumeric() || ch == '/')
    {
        return true;
    }
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'$'
            && !is_backslash_escaped(bytes, index)
            && (bytes
                .get(index + 1)
                .is_some_and(|byte| byte.is_ascii_alphabetic() || *byte == b'_')
                || matches!(bytes.get(index + 1), Some(b'{') | Some(b'(')))
        {
            return true;
        }
        if bytes[index] == b'`' && !is_backslash_escaped(bytes, index) {
            return true;
        }
        index += 1;
    }
    false
}

fn is_backslash_escaped(bytes: &[u8], index: usize) -> bool {
    let mut cursor = index;
    let mut count = 0;
    while cursor > 0 && bytes[cursor - 1] == b'\\' {
        count += 1;
        cursor -= 1;
    }
    count % 2 == 1
}

/// Resolve quoted executable calls without launching them. This is opt-in because
/// PATH is host-specific and ordinary static checking remains portable.
pub fn resolve_executable_diagnostics(
    source: &str,
    path: Option<&std::path::Path>,
    registry: &Registry,
) -> Vec<Diagnostic> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let access = crate::program_files::Access {
        registry,
        cwd: &cwd,
    };
    let Ok(program) = crate::program_files::parse_at(source, path, Some(access)) else {
        return Vec::new();
    };
    let line_starts = LineStarts::new(source);
    let mut calls = Vec::new();
    collect_resolve_calls(&program.steps, &cwd, None, registry, &mut calls);
    for (name, definition) in program.definitions.iter() {
        // Called files keep their own source text and line numbers. This API
        // returns diagnostics against the caller source, so don't attach a child
        // executable warning or fix to a caller span.
        if name.starts_with(crate::parser::PROGRAM_FILE_PREFIX) {
            continue;
        }
        collect_resolve_calls(&definition.steps, &cwd, None, registry, &mut calls);
    }
    let inherited_path = std::env::var_os("PATH").unwrap_or_default();
    let mut diagnostics = calls.into_iter().filter_map(|(line, call, call_cwd, path)| {
        let path = match path {
            None => inherited_path.clone(),
            Some(Some(path)) => path,
            Some(None) => {
                // A PATH binding that is produced at runtime cannot be resolved
                // by static analysis; the run resolves it immediately before launch.
                return None;
            }
        };
        let path_note = path.to_string_lossy();
        if !call.direct
            || crate::runtime::binary_path_with_path(
                &call.operation,
                &call_cwd,
                Some(&path),
            )
            .is_ok()
        {
            return None;
        }
        let path_names = path_executable_names(&path, &call_cwd);
        let path_suggestion = crate::suggest::closest(
            &call.operation,
            path_names.iter().map(String::as_str),
        );
        let applet_suggestion = crate::suggest::closest(
            &call.operation,
            registry.applet_names(),
        );
        let start = line_starts.start(line);
        let end = source[start..]
            .find('\n')
            .map_or(source.len(), |offset| start + offset);
        let quoted = format!("\"{}\"", call.operation);
        let span = source[start..end]
            .find(&quoted)
            .map(|offset| {
                let token_start = start + offset + 1;
                line_starts.span_at(
                    source,
                    token_start,
                    token_start + call.operation.len(),
                    SpanPrecision::Token,
                )
            })
            .unwrap_or_else(|| line_starts.span(source, line));
        let message = match (path_suggestion, applet_suggestion) {
            (Some(name), _) => format!(
                "executable {:?} was not found; did you mean {name:?}? (PATH used: {path_note})",
                call.operation
            ),
            (None, Some(name)) => format!(
                "executable {:?} was not found (PATH used: {path_note}); catalog applet {name:?} is available when called without quotes using its declared parameters",
                call.operation
            ),
            (None, None) => format!(
                "executable {:?} was not found (PATH used: {path_note})",
                call.operation
            ),
        };
        let mut diagnostic = Diagnostic {
            severity: DiagnosticSeverity::Warning,
            code: "exec.not_found".into(),
            message,
            span: span.clone(),
            fixes: Vec::new(),
            related: Vec::new(),
        };
        if let Some(name) = path_suggestion {
            diagnostic.fixes.push(SuggestedFix::replace(
                format!("replace executable {:?} with {name:?}", call.operation),
                span,
                name,
            ));
        }
        Some(diagnostic)
    })
    .collect::<Vec<_>>();
    diagnostics.sort_by(|left, right| {
        (left.span.start_byte, &left.code, &left.message).cmp(&(
            right.span.start_byte,
            &right.code,
            &right.message,
        ))
    });
    diagnostics.dedup_by(|left, right| {
        left.code == right.code && left.span.start_byte == right.span.start_byte
    });
    diagnostics
}

fn path_executable_names(path: &std::ffi::OsStr, cwd: &std::path::Path) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for directory in std::env::split_paths(path) {
        let directory = if directory.is_absolute() {
            directory
        } else {
            cwd.join(directory)
        };
        let Ok(entries) = std::fs::read_dir(directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let executable = entry
                .metadata()
                .is_ok_and(|metadata| metadata.is_file() && crate::platform::executable(&metadata));
            if !executable {
                continue;
            }
            if let Some(name) = executable_candidate_name(&file_name) {
                names.insert(name);
            }
        }
    }
    names
}

fn executable_candidate_name(file_name: &std::ffi::OsStr) -> Option<String> {
    let name = file_name.to_str()?;
    if cfg!(windows) {
        let extension = std::path::Path::new(name)
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or("");
        if extension.eq_ignore_ascii_case("bat") || extension.eq_ignore_ascii_case("cmd") {
            return None;
        }
        if extension.eq_ignore_ascii_case("exe") {
            return std::path::Path::new(name)
                .file_stem()
                .and_then(|stem| stem.to_str())
                .map(str::to_owned);
        }
    }
    Some(name.to_owned())
}

fn collect_resolve_calls<'a>(
    steps: &'a [Step],
    start_cwd: &std::path::Path,
    start_path: Option<Option<std::ffi::OsString>>,
    registry: &Registry,
    calls: &mut Vec<(
        usize,
        &'a Invocation,
        std::path::PathBuf,
        Option<Option<std::ffi::OsString>>,
    )>,
) {
    let mut cwd = Some(start_cwd.to_path_buf());
    let mut command_path: Option<Option<std::ffi::OsString>> = None;
    let mut workflow_path = start_path;
    let mut index = 0;
    while index < steps.len() {
        let step = &steps[index];
        match &step.kind {
            StepKind::Environment {
                set,
                unset,
                workflow_scope,
            } => {
                let path_update = if let Some((_, value)) = set.iter().rev().find(|(name, _)| {
                    name.as_str() == "PATH" || (cfg!(windows) && name.eq_ignore_ascii_case("PATH"))
                }) {
                    Some(match value {
                        Value::String(path) => Some(std::ffi::OsString::from(path)),
                        _ => None,
                    })
                } else if unset.iter().any(|name| {
                    name.as_str() == "PATH" || (cfg!(windows) && name.eq_ignore_ascii_case("PATH"))
                }) {
                    Some(Some(std::ffi::OsString::new()))
                } else {
                    None
                };
                if *workflow_scope {
                    if let Some(update) = path_update {
                        workflow_path = Some(update);
                    }
                } else {
                    command_path = path_update;
                }
            }
            StepKind::UseFolder { path } => {
                if let Value::String(folder) = path {
                    let folder = std::path::Path::new(folder);
                    if let Some(current) = cwd.as_ref() {
                        let folder = if folder.is_absolute() {
                            folder.to_path_buf()
                        } else {
                            current.join(folder)
                        };
                        cwd = std::fs::canonicalize(folder).ok();
                    }
                } else {
                    cwd = None;
                }
            }
            StepKind::Invoke { call, .. } => {
                let call_path = command_path.take().or_else(|| workflow_path.clone());
                if let Some(current) = &cwd {
                    calls.push((step.line, call, current.clone(), call_path));
                }
                if registry
                    .resolve_call(call)
                    .is_ok_and(|manifest| manifest.builtin == Some(crate::manifest::Builtin::Cd))
                {
                    match call.parameters.get("path") {
                        Some(Value::String(folder)) => {
                            if let Some(current) = &cwd {
                                let folder = std::path::Path::new(folder);
                                let folder = if folder.is_absolute() {
                                    folder.to_path_buf()
                                } else {
                                    current.join(folder)
                                };
                                cwd = std::fs::canonicalize(folder).ok();
                            }
                        }
                        _ => cwd = None,
                    }
                }
            }
            StepKind::TaskGroup { tasks, .. } => {
                if let Some(current) = &cwd {
                    calls.extend(
                        tasks
                            .iter()
                            .map(|call| (step.line, call, current.clone(), workflow_path.clone())),
                    );
                }
            }
            StepKind::SpawnJob { stages, .. } => {
                if let Some(current) = &cwd {
                    calls.extend(stages.iter().map(|stage| {
                        (
                            stage.line,
                            &stage.call,
                            current.clone(),
                            workflow_path.clone(),
                        )
                    }));
                }
            }
            StepKind::IfCommand { call, .. }
            | StepKind::Loop {
                kind: crate::ast::LoopKind::WhileCommand { call, .. },
                ..
            } => {
                if let Some(current) = &cwd {
                    calls.push((step.line, call, current.clone(), workflow_path.clone()));
                }
            }
            StepKind::CallProgram { call, end, .. } => {
                let finish = index.saturating_add(*end).min(steps.len());
                if !call
                    .operation
                    .starts_with(crate::parser::PROGRAM_FILE_PREFIX)
                {
                    if let (Some(current), true) = (&cwd, finish > index + 1) {
                        collect_resolve_calls(
                            &steps[index + 1..finish - 1],
                            current,
                            workflow_path.clone(),
                            registry,
                            calls,
                        );
                    }
                }
                index = finish;
                continue;
            }
            _ => {}
        }
        index += 1;
    }
}
fn analyze_child_source(
    source: &str,
    path: &std::path::Path,
    registry: &Registry,
    #[cfg(feature = "lsp")] scope: Option<&crate::program_files::SourceScope<'_>>,
    snapshot: Option<&crate::program_files::SourceLoadSnapshot>,
) -> Vec<Diagnostic> {
    analyze_source_impl(
        source,
        Some(path),
        registry,
        #[cfg(feature = "lsp")]
        scope,
        snapshot,
    )
}

fn is_contextual_header(tokens: &[Token<'_>]) -> bool {
    let word = |index: usize, expected: &str| matches!(tokens.get(index), Some(Token::Word(value)) if *value == expected);
    word(0, "define")
        || word(0, "accept")
        || word(0, "produce")
        || word(0, "every")
        || (word(0, "on") && word(1, "schedule"))
        || (word(0, "listen") && word(1, "to"))
        || word(0, "whenever")
        || word(0, "if")
        || word(0, "repeat")
        || word(0, "for")
        || word(0, "while")
        || word(0, "parallel")
        || word(0, "race")
        || word(0, "spawn")
        || word(0, "inspect")
        || word(0, "await")
        || word(0, "cancel")
        || word(0, "otherwise")
        || word(0, "break")
        || word(0, "continue")
        || word(0, "return")
        || word(0, "try")
        || word(0, "catch")
        || word(0, "finally")
}

fn indentation_tab(line: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut index = 0;
    while index < bytes.len() && bytes[index] == b' ' {
        index += 1;
    }
    (bytes.get(index) == Some(&b'\t')).then_some(index)
}

fn lexical_message(line: &str) -> String {
    if line.contains('"') && !has_closed_quotes(line) {
        "unterminated quoted string".into()
    } else {
        "malformed quoted string or invalid escape".into()
    }
}

fn has_closed_quotes(line: &str) -> bool {
    let mut quoted = false;
    let mut escaped = false;
    for byte in line.bytes() {
        if quoted {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                quoted = false;
            }
        } else if byte == b'"' {
            quoted = true;
        }
    }
    !quoted
}

fn syntax_code(message: &str) -> &'static str {
    let message = message
        .split_once(": ")
        .map_or(message, |(_, message)| message);
    if message.starts_with("tabs are not allowed for indentation")
        || message.starts_with("inconsistent indentation")
    {
        "parse.indentation"
    } else if message.starts_with("unsupported control") || message.starts_with("control nesting") {
        "parse.control"
    } else {
        "parse.syntax"
    }
}

/// A shell habit with a local Execute form, found on a line that fails with a stray
/// token.
#[derive(Clone, Copy)]
enum ForeignForm {
    Pipe,
    DiscardStderr,
    RedirectStdout,
    RedirectStderr,
}

fn format_redirect_target(token: &parser::Token<'_>, raw: &str) -> Option<String> {
    match token {
        parser::Token::String(_) => Some(raw.to_owned()),
        parser::Token::Word(word) if !word.is_empty() => serde_json::to_string(word).ok(),
        _ => None,
    }
}

fn classify_redirect_word(text: &str) -> Option<ForeignForm> {
    if text == "|" {
        Some(ForeignForm::Pipe)
    } else if text == "2>/dev/null" {
        Some(ForeignForm::DiscardStderr)
    } else if text == "2>&1" || text == "2>" || text == "2>>" || text.starts_with("2>") {
        Some(ForeignForm::RedirectStderr)
    } else if text == ">>" || text == ">" || text.starts_with(">>") || text.starts_with('>') {
        Some(ForeignForm::RedirectStdout)
    } else {
        None
    }
}

/// Recognise a shell pipe `|`, a `2>/dev/null` redirect, a stdout redirect `>`/`>>`,
/// or a stderr redirect `2>FILE`/`2>>FILE`/`2>&1` on a line that already fails to
/// parse. The diagnostic is always returned, and its fix is attached only when the
/// rewritten line or lines parse, so an offered fix always checks.
fn foreign_construct_repair(
    source: &str,
    content: &str,
    tokens: &[parser::Token<'_>],
    token_ranges: &[std::ops::Range<usize>],
    content_source_offset: Option<usize>,
    indent: usize,
    line_starts: &LineStarts,
) -> Option<Diagnostic> {
    let offset = content_source_offset?;
    let (index, form) = tokens.iter().enumerate().find_map(|(index, token)| {
        let parser::Token::Word(text) = token else {
            return None;
        };
        let mut form = classify_redirect_word(text)?;
        if matches!(form, ForeignForm::RedirectStderr)
            && matches!(*text, "2>" | "2>>")
            && (matches!(
                tokens.get(index + 1),
                Some(parser::Token::String(target)) if target.as_ref() == "/dev/null"
            ) || matches!(
                tokens.get(index + 1),
                Some(parser::Token::Word("/dev/null"))
            ))
        {
            form = ForeignForm::DiscardStderr;
        }
        Some((index, form))
    })?;
    let token_text = match tokens.get(index) {
        Some(parser::Token::Word(text)) => *text,
        _ => return None,
    };
    let span_of = |range: &std::ops::Range<usize>| {
        line_starts.span_at(
            source,
            offset + range.start,
            offset + range.end,
            SpanPrecision::Token,
        )
    };
    let (code, message, fix_message) = match form {
        ForeignForm::Pipe => (
            "parse.foreign.pipe",
            "`|` is not Execute syntax; write the next stage on its own line as `pipe to \"NAME\"` at the same indentation as the `run` line",
            "write each `|` stage as a `pipe to` line",
        ),
        ForeignForm::DiscardStderr => (
            "parse.foreign.discard_stderr",
            "`2>/dev/null` is not Execute syntax; use `and discard stderr` after the command",
            "replace `2>/dev/null` with `and discard stderr`",
        ),
        ForeignForm::RedirectStdout => {
            if token_text.starts_with(">>") {
                (
                    "parse.foreign.redirect_stdout",
                    "`>>` is not Execute syntax; write `then append to \"FILE\"` on the next line at the same indentation",
                    "move `>>` redirect to a `then append to` line",
                )
            } else {
                (
                    "parse.foreign.redirect_stdout",
                    "`>` is not Execute syntax; write `then save to \"FILE\"` on the next line at the same indentation",
                    "move `>` redirect to a `then save to` line",
                )
            }
        }
        ForeignForm::RedirectStderr => {
            if token_text == "2>&1" {
                (
                    "parse.foreign.redirect_stderr",
                    "`2>&1` is not Execute syntax; use `and stderr merged` after the command",
                    "replace `2>&1` with `and stderr merged`",
                )
            } else if token_text.starts_with("2>>") {
                (
                    "parse.foreign.redirect_stderr",
                    "`2>>` is not Execute syntax; use `and stderr appended to \"FILE\"` after the command",
                    "replace `2>>` with `and stderr appended to`",
                )
            } else {
                (
                    "parse.foreign.redirect_stderr",
                    "`2>` is not Execute syntax; use `and stderr to \"FILE\"` after the command",
                    "replace `2>` with `and stderr to`",
                )
            }
        }
    };
    let mut diagnostic = Diagnostic::error(code, message, span_of(token_ranges.get(index)?));
    if let Some(edits) = foreign_rewrite(content, tokens, token_ranges, form, indent) {
        diagnostic.fixes.push(SuggestedFix {
            message: fix_message.into(),
            edits: edits
                .iter()
                .map(|(range, replacement)| TextEdit {
                    span: span_of(range),
                    replacement: replacement.clone(),
                })
                .collect(),
        });
    }
    Some(diagnostic)
}

/// The byte edits, in line-relative offsets, that rewrite every occurrence of a
/// foreign form. `None` when the rewritten text does not parse line by line.
fn foreign_rewrite(
    content: &str,
    tokens: &[parser::Token<'_>],
    token_ranges: &[std::ops::Range<usize>],
    form: ForeignForm,
    indent: usize,
) -> Option<Vec<(std::ops::Range<usize>, String)>> {
    let mut edits = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        let Some(parser::Token::Word(text)) = tokens.get(index) else {
            index += 1;
            continue;
        };
        let range = token_ranges.get(index)?;
        match form {
            ForeignForm::Pipe if *text == "|" => {
                // The next stage moves to its own line, so the edit also takes the
                // whitespace that separated it from the previous word.
                let previous = token_ranges.get(index.checked_sub(1)?)?;
                edits.push((
                    previous.end..range.end,
                    format!("\n{}pipe to", " ".repeat(indent)),
                ));
                index += 1;
            }
            ForeignForm::DiscardStderr if *text == "2>/dev/null" => {
                edits.push((range.clone(), "and discard stderr".to_owned()));
                index += 1;
            }
            ForeignForm::DiscardStderr
                if matches!(*text, "2>" | "2>>")
                    && (matches!(
                        tokens.get(index + 1),
                        Some(parser::Token::String(target)) if target.as_ref() == "/dev/null"
                    ) || matches!(
                        tokens.get(index + 1),
                        Some(parser::Token::Word("/dev/null"))
                    )) =>
            {
                let target_range = token_ranges.get(index + 1)?;
                edits.push((
                    range.start..target_range.end,
                    "and discard stderr".to_owned(),
                ));
                index += 2;
            }
            ForeignForm::RedirectStdout if text.starts_with('>') => {
                let (keyword, inline) = if let Some(rest) = text.strip_prefix(">>") {
                    ("then append to", rest)
                } else {
                    ("then save to", text.strip_prefix('>')?)
                };
                let previous = token_ranges.get(index.checked_sub(1)?)?;
                let (end, target) = if inline.is_empty() {
                    if index + 2 != tokens.len() {
                        return None;
                    }
                    let target_token = tokens.get(index + 1)?;
                    let target_range = token_ranges.get(index + 1)?;
                    let raw = content.get(target_range.clone())?;
                    (target_range.end, format_redirect_target(target_token, raw)?)
                } else {
                    if index + 1 != tokens.len() {
                        return None;
                    }
                    (range.end, serde_json::to_string(inline).ok()?)
                };
                edits.push((
                    previous.end..end,
                    format!("\n{}{keyword} {target}", " ".repeat(indent)),
                ));
                break;
            }
            ForeignForm::RedirectStderr if *text == "2>&1" => {
                edits.push((range.clone(), "and stderr merged".to_owned()));
                index += 1;
            }
            ForeignForm::RedirectStderr if text.starts_with("2>") => {
                let (keyword, inline) = if let Some(rest) = text.strip_prefix("2>>") {
                    ("and stderr appended to", rest)
                } else {
                    ("and stderr to", text.strip_prefix("2>")?)
                };
                let (end, target, step) = if inline.is_empty() {
                    let target_token = tokens.get(index + 1)?;
                    let target_range = token_ranges.get(index + 1)?;
                    let raw = content.get(target_range.clone())?;
                    (
                        target_range.end,
                        format_redirect_target(target_token, raw)?,
                        2,
                    )
                } else {
                    (range.end, serde_json::to_string(inline).ok()?, 1)
                };
                edits.push((range.start..end, format!("{keyword} {target}")));
                index += step;
            }
            _ => index += 1,
        }
    }
    if edits.is_empty() {
        return None;
    }
    let mut rewritten = String::with_capacity(content.len() + 32 * edits.len());
    let mut cursor = 0;
    for (range, replacement) in &edits {
        rewritten.push_str(content.get(cursor..range.start)?);
        rewritten.push_str(replacement);
        cursor = range.end;
    }
    rewritten.push_str(content.get(cursor..)?);
    // A pipe stage only follows a `run` stage, so other heads are not repaired.
    let head = content.split_whitespace().next();
    let head_ok = match form {
        ForeignForm::Pipe => head == Some("run"),
        ForeignForm::DiscardStderr => true,
        ForeignForm::RedirectStdout => {
            matches!(head, Some("run" | "then" | "pipe" | "use" | "read"))
        }
        ForeignForm::RedirectStderr => matches!(head, Some("run" | "then")),
    };
    let checks = head_ok
        && rewritten.split('\n').all(|line| {
            parser::tokenize_with_ranges(line)
                .is_ok_and(|(tokens, _)| parser::validate_statement(&tokens).is_ok())
        });
    checks.then_some(edits)
}

/// Recognise an `else`, `elif`, or `for X in` head on a line that fails as an
/// unsupported control block or foreign header. The diagnostic is always returned,
/// and its fix is attached only when the whole program parses after the one-line
/// rewrite, because a control head does not parse on its own line.
fn control_foreign_repair(
    source: &str,
    content: &str,
    tokens: &[parser::Token<'_>],
    token_ranges: &[std::ops::Range<usize>],
    content_source_offset: Option<usize>,
    line_starts: &LineStarts,
) -> Option<Diagnostic> {
    let offset = content_source_offset?;
    let word = |index: usize| match tokens.get(index) {
        Some(parser::Token::Word(text)) => Some(*text),
        _ => None,
    };
    let head_range = token_ranges.first()?;
    let span_of = |range: &std::ops::Range<usize>| {
        line_starts.span_at(
            source,
            offset + range.start,
            offset + range.end,
            SpanPrecision::Token,
        )
    };
    let (code, message, fix_message, edit) = match word(0)? {
        "else" => (
            "parse.foreign.else",
            "`else` is not Execute syntax; use `otherwise` under the `if` it follows",
            "replace `else` with `otherwise`",
            (head_range.clone(), "otherwise".to_owned()),
        ),
        "elif" => (
            "parse.foreign.elif",
            "`elif` is not Execute syntax; use `otherwise if` under the `if` it follows",
            "replace `elif` with `otherwise if`",
            (head_range.clone(), "otherwise if".to_owned()),
        ),
        "for" if word(1).is_some_and(|name| name != "each") && word(2) == Some("in") => {
            let name_range = token_ranges.get(1)?;
            (
                "parse.foreign.for_in",
                "`for X in` is not Execute syntax; use `for each X in`",
                "insert `each` after `for`",
                (
                    name_range.clone(),
                    format!("each {}", content.get(name_range.clone())?),
                ),
            )
        }
        _ => return None,
    };
    let mut diagnostic = Diagnostic::error(code, message, span_of(head_range));
    // The fix must leave the whole program parsing, not just the rewritten line.
    let (edit_range, replacement) = &edit;
    let rewritten_line = format!(
        "{}{}{}",
        content.get(..edit_range.start)?,
        replacement,
        content.get(edit_range.end..)?
    );
    if source.get(offset..offset + content.len()) == Some(content) {
        let whole = format!(
            "{}{}{}",
            source.get(..offset)?,
            rewritten_line,
            source.get(offset + content.len()..)?
        );
        if parser::parse(&whole).is_ok() {
            diagnostic.fixes.push(SuggestedFix {
                message: fix_message.into(),
                edits: vec![TextEdit {
                    span: span_of(edit_range),
                    replacement: replacement.clone(),
                }],
            });
        }
    }
    Some(diagnostic)
}

/// Recognise `set`/`let` assignments (`set x to 5`, `set x = 5`, `let x = 5`,
/// `set x=5`) and rewrite them to `use value <value> as <name>` instead of
/// falling through to `applet.unknown` (which would suggest `run "set"`).
fn assignment_foreign_repair(
    source: &str,
    content: &str,
    tokens: &[parser::Token<'_>],
    token_ranges: &[std::ops::Range<usize>],
    content_source_offset: Option<usize>,
    line_starts: &LineStarts,
) -> Option<Diagnostic> {
    let offset = content_source_offset?;
    let word = |index: usize| match tokens.get(index) {
        Some(parser::Token::Word(text)) => Some(*text),
        _ => None,
    };
    let head = word(0)?;
    if !matches!(head, "set" | "let") {
        return None;
    }
    let parsed_assignment = match (word(1), word(2)) {
        (Some(name), Some("to" | "=")) if parser::is_identifier(name) => {
            let value_text = token_ranges
                .get(3)
                .and_then(|first| content.get(first.start..))
                .map(str::trim)
                .filter(|text| !text.is_empty());
            Some((name.to_owned(), value_text.map(str::to_owned)))
        }
        (Some(assign), _) if assign.contains('=') => {
            let (name, rest) = assign.split_once('=')?;
            if !parser::is_identifier(name) {
                None
            } else if !rest.is_empty() {
                let tail = token_ranges
                    .get(2)
                    .and_then(|next| content.get(next.start..))
                    .map(str::trim)
                    .filter(|text| !text.is_empty());
                let value_text = match tail {
                    Some(tail) => format!("{rest} {tail}"),
                    None => rest.to_owned(),
                };
                Some((name.to_owned(), Some(value_text)))
            } else {
                let value_text = token_ranges
                    .get(2)
                    .and_then(|first| content.get(first.start..))
                    .map(str::trim)
                    .filter(|text| !text.is_empty());
                Some((name.to_owned(), value_text.map(str::to_owned)))
            }
        }
        _ => None,
    }?;
    let (name, value_text) = parsed_assignment;
    let span = line_starts.span_at(source, offset, offset + content.len(), SpanPrecision::Token);
    let Some(value_text) = value_text else {
        return Some(Diagnostic::error(
            "parse.foreign.assignment",
            format!("`{head}` assignment is not Execute syntax; use `use value <value> as {name}`"),
            span,
        ));
    };
    let replacement = format!("use value {value_text} as {name}");
    let mut diagnostic = Diagnostic::error(
        "parse.foreign.assignment",
        format!("`{content}` is not Execute syntax; use `{replacement}`"),
        span.clone(),
    );
    let checks = parser::tokenize_with_ranges(&replacement)
        .is_ok_and(|(repaired, _)| parser::validate_statement(&repaired).is_ok());
    if checks {
        diagnostic.fixes.push(SuggestedFix::replace(
            format!("replace `{head}` assignment with `{replacement}`"),
            span,
            replacement,
        ));
    }
    Some(diagnostic)
}

/// Recognise foreign type aliases (`string`, `str`, `int`, `number`) and
/// `from args`/`from argv` in `accept` and `produce` declarations.
fn declaration_foreign_repair(
    source: &str,
    content: &str,
    tokens: &[parser::Token<'_>],
    token_ranges: &[std::ops::Range<usize>],
    content_source_offset: Option<usize>,
    line_starts: &LineStarts,
) -> Option<Diagnostic> {
    let offset = content_source_offset?;
    let word = |index: usize| match tokens.get(index) {
        Some(parser::Token::Word(text)) => Some(*text),
        _ => None,
    };
    let span_of = |range: &std::ops::Range<usize>| {
        line_starts.span_at(
            source,
            offset + range.start,
            offset + range.end,
            SpanPrecision::Token,
        )
    };
    let head = word(0)?;
    let (type_start, is_input) = match head {
        "accept" if word(2) == Some("as") => (3, true),
        "produce" => (1, false),
        _ => return None,
    };
    let alias_index = if word(type_start) == Some("list") && word(type_start + 1) == Some("of") {
        type_start + 2
    } else {
        type_start
    };
    let mut fix_spec: Option<(&str, String, &str, usize, &str)> = None;
    if let Some(alias) = word(alias_index) {
        let replacement = match alias {
            "string" | "str" => Some(("text", None)),
            "int" => Some(("integer", None)),
            "number" => Some((
                "integer",
                Some(if is_input {
                    "`number` is not an input type in Execute; use `integer` for whole numbers or `json` for decimals"
                } else {
                    "`number` is not an output type in Execute; use `integer` for whole numbers or `json` for decimals"
                }),
            )),
            _ => None,
        };
        if let Some((target_type, custom_message)) = replacement {
            let message = match custom_message {
                Some(text) => text.to_owned(),
                None => format!("`{alias}` is not Execute syntax; use `{target_type}`"),
            };
            fix_spec = Some((
                "parse.foreign.type_alias",
                message,
                target_type,
                alias_index,
                if alias == "number" {
                    "replace `number` with `integer`"
                } else if target_type == "text" {
                    "replace type alias with `text`"
                } else {
                    "replace type alias with `integer`"
                },
            ));
        }
    }
    if fix_spec.is_none() && is_input {
        for index in type_start..tokens.len().saturating_sub(1) {
            if word(index) == Some("from") && matches!(word(index + 1), Some("args" | "argv")) {
                let bad = word(index + 1)?;
                fix_spec = Some((
                    "parse.foreign.arguments",
                    format!("`from {bad}` is not Execute syntax; use `from arguments`"),
                    "arguments",
                    index + 1,
                    "replace with `arguments`",
                ));
                break;
            }
        }
    }
    let (code, message, replacement, edit_index, fix_message) = fix_spec?;
    let edit_range = token_ranges.get(edit_index)?;
    let mut diagnostic = Diagnostic::error(code, message, span_of(edit_range));
    let rewritten_line = format!(
        "{}{}{}",
        content.get(..edit_range.start)?,
        replacement,
        content.get(edit_range.end..)?
    );
    if source.get(offset..offset + content.len()) == Some(content) {
        let whole = format!(
            "{}{}{}",
            source.get(..offset)?,
            rewritten_line,
            source.get(offset + content.len()..)?
        );
        if parser::parse(&whole).is_ok() {
            diagnostic.fixes.push(SuggestedFix::replace(
                fix_message,
                span_of(edit_range),
                replacement,
            ));
        }
    }
    Some(diagnostic)
}

/// Recognise compound boolean operators (`&&`, `and`) and numeric comparison
/// operators (`>`, `<`, `>=`, `<=`) inside `if`, `otherwise if`, or `while`
/// value conditions. Message only: Execute nests `if` blocks and calls
/// `number.compare`.
fn condition_foreign_repair(
    source: &str,
    content: &str,
    tokens: &[parser::Token<'_>],
    token_ranges: &[std::ops::Range<usize>],
    content_source_offset: Option<usize>,
    line_starts: &LineStarts,
) -> Option<Diagnostic> {
    let offset = content_source_offset?;
    let word = |index: usize| match tokens.get(index) {
        Some(parser::Token::Word(text)) => Some(*text),
        _ => None,
    };
    let (keyword, cond_start) = match (word(0), word(1)) {
        (Some("if"), _) => ("if", 1),
        (Some("otherwise"), Some("if")) => ("otherwise if", 2),
        (Some("while"), _) => ("while", 1),
        _ => return None,
    };
    if word(cond_start) == Some("run") {
        return None;
    }
    let span_of = |range: &std::ops::Range<usize>| {
        line_starts.span_at(
            source,
            offset + range.start,
            offset + range.end,
            SpanPrecision::Token,
        )
    };
    let mut depth = 0usize;
    let mut comparison_hit: Option<(usize, &str, String, String)> = None;
    for (index, token) in tokens.iter().enumerate().skip(cond_start) {
        match token {
            parser::Token::LeftBracket | parser::Token::LeftBrace => depth += 1,
            parser::Token::RightBracket | parser::Token::RightBrace => {
                depth = depth.saturating_sub(1);
            }
            parser::Token::Word(text) if depth == 0 => {
                if *text == "&&" || *text == "and" || text.contains("&&") {
                    let op = if *text == "and" { "and" } else { "&&" };
                    let range = token_ranges.get(index)?;
                    return Some(Diagnostic::error(
                        "parse.foreign.compound_condition",
                        format!(
                            "`{op}` is not supported in `{keyword}` conditions; nest a second `if` inside the first `if` body (or compute a boolean with an applet first)"
                        ),
                        span_of(range),
                    ));
                }
                if comparison_hit.is_none() {
                    if matches!(*text, ">" | "<" | ">=" | "<=") {
                        let left = if index > cond_start {
                            let start = token_ranges.get(cond_start)?.start;
                            let end = token_ranges.get(index - 1)?.end;
                            content.get(start..end).unwrap_or("<left>").to_owned()
                        } else {
                            "<left>".to_owned()
                        };
                        let right = if index + 1 < tokens.len() {
                            let start = token_ranges.get(index + 1)?.start;
                            let end = token_ranges.last()?.end;
                            content.get(start..end).unwrap_or("<right>").to_owned()
                        } else {
                            "<right>".to_owned()
                        };
                        comparison_hit = Some((index, *text, left, right));
                    } else if let Some((op, left, right)) = split_inline_comparison(text) {
                        comparison_hit = Some((index, op, left.to_owned(), right.to_owned()));
                    }
                }
            }
            _ => {}
        }
    }
    let (index, op, left, right) = comparison_hit?;
    let check = match op {
        ">" => "cmp is 1",
        "<" => "cmp is -1",
        ">=" => "cmp is not -1",
        "<=" => "cmp is not 1",
        _ => "cmp is 1",
    };
    let range = token_ranges.get(index)?;
    Some(Diagnostic::error(
        "parse.foreign.comparison",
        format!(
            "`{op}` is not supported in `{keyword}` conditions; use `run number.compare with left {left} and right {right} as cmp` and check `{keyword} {check}`"
        ),
        span_of(range),
    ))
}

fn split_inline_comparison(text: &str) -> Option<(&'static str, &str, &str)> {
    for op in [">=", "<=", ">", "<"] {
        if let Some((left, right)) = text.split_once(op) {
            if left.is_empty() || right.is_empty() {
                continue;
            }
            if op == ">" && (left.ends_with('-') || left.ends_with('=')) {
                continue;
            }
            return Some((op, left, right));
        }
    }
    None
}

/// Recognise `then save "file"` or `then append "file"` missing the `to` keyword.
fn save_missing_to_repair(
    source: &str,
    content: &str,
    tokens: &[parser::Token<'_>],
    token_ranges: &[std::ops::Range<usize>],
    content_source_offset: Option<usize>,
    line_starts: &LineStarts,
) -> Option<Diagnostic> {
    let offset = content_source_offset?;
    let word = |index: usize| match tokens.get(index) {
        Some(parser::Token::Word(text)) => Some(*text),
        _ => None,
    };
    if word(0) != Some("then") {
        return None;
    }
    let verb = match word(1) {
        Some(verb @ ("save" | "append")) => verb,
        _ => return None,
    };
    if word(2) == Some("to") {
        return None;
    }
    let span_of = |range: &std::ops::Range<usize>| {
        line_starts.span_at(
            source,
            offset + range.start,
            offset + range.end,
            SpanPrecision::Token,
        )
    };
    let Some(target_range) = token_ranges.get(2) else {
        let verb_range = token_ranges.get(1)?;
        return Some(Diagnostic::error(
            "parse.foreign.save_missing_to",
            format!("`then {verb}` requires `to`; write `then {verb} to <file>`"),
            span_of(verb_range),
        ));
    };
    let mut diagnostic = Diagnostic::error(
        "parse.foreign.save_missing_to",
        format!("`then {verb}` requires `to`; write `then {verb} to <file>`"),
        span_of(target_range),
    );
    let rewritten_line = format!(
        "{}to {}",
        content.get(..target_range.start)?,
        content.get(target_range.start..)?
    );
    let checks = parser::tokenize_with_ranges(&rewritten_line)
        .is_ok_and(|(repaired, _)| parser::validate_statement(&repaired).is_ok());
    if checks {
        let insert_span = line_starts.span_at(
            source,
            offset + target_range.start,
            offset + target_range.start,
            SpanPrecision::Token,
        );
        diagnostic.fixes.push(SuggestedFix::replace(
            format!("insert `to` in `then {verb} to`"),
            insert_span,
            "to ",
        ));
    }
    Some(diagnostic)
}

/// Find a safe top-level insertion offset for an `accept ... from arguments`
/// declaration. Returns `None` when `line` sits inside a `define` block so we
/// never inject a top-level input for a reusable program's local reference.
fn foreign_arguments_insert_offset(source: &str, line: usize) -> Option<usize> {
    let line_starts = LineStarts::new(source);
    let mut insert_after: Option<usize> = None;
    let mut in_definition = false;
    for statement in parser::logical_lines(source).unwrap_or_default() {
        if statement.number == line {
            if statement.indent == 0 {
                in_definition = false;
            }
            break;
        }
        if statement.number > line {
            break;
        }
        let Ok(tokens) = parser::tokenize(&statement.text) else {
            continue;
        };
        let Some(first) = tokens.first() else {
            continue;
        };
        if statement.indent == 0 {
            in_definition = matches!(first, parser::Token::Word("define"));
            if matches!(first, parser::Token::Word("execute" | "accept" | "produce")) {
                let line_start = line_starts.start(statement.number);
                let line_end = source[line_start..]
                    .find('\n')
                    .map_or(source.len(), |end| line_start + end + 1);
                insert_after = Some(line_end);
            }
        }
    }
    if in_definition {
        return None;
    }
    Some(insert_after.unwrap_or(0))
}

/// When a stray-token failure is only an invocation suffix-order error, build a
/// targeted `parse.suffix_order` diagnostic with a machine-applicable reorder
/// fix. Returns `None` when no safe reorder exists, so callers keep the generic
/// `parse.syntax` diagnostic instead of a misleading fix.
#[allow(clippy::too_many_arguments)]
fn suffix_order_repair(
    source: &str,
    content: &str,
    tokens: &[parser::Token<'_>],
    token_ranges: &[std::ops::Range<usize>],
    content_source_offset: Option<usize>,
    line_number: usize,
    line_starts: &LineStarts,
) -> Option<Diagnostic> {
    let offset = content_source_offset?;
    let repair = parser::suffix_order_fix(tokens)?;
    if repair.suffix_order.is_empty() || repair.suffix_start >= tokens.len() {
        return None;
    }
    let mut parts = Vec::with_capacity(repair.suffix_order.len());
    for pos in &repair.suffix_order {
        let range = token_ranges.get(*pos)?;
        parts.push(content.get(range.clone())?);
    }
    if parts.iter().any(|part| part.is_empty()) {
        return None;
    }
    let replacement = parts.join(" ");
    // Verify the replacement preserves syntax semantics: splicing it over the
    // suffix region must tokenize and validate, and must differ from the
    // original suffix text (otherwise there is nothing to fix).
    let original_suffix = content.get(token_ranges[repair.suffix_start].start..)?;
    if original_suffix == replacement {
        return None;
    }
    let mut reordered_content = String::with_capacity(content.len() + replacement.len());
    reordered_content.push_str(&content[..token_ranges[repair.suffix_start].start]);
    reordered_content.push_str(&replacement);
    let Ok((reordered_tokens, _)) = parser::tokenize_with_ranges(&reordered_content) else {
        return None;
    };
    // The reordered line must parse on its own; redirect and environment
    // handling is included because the repair keeps those suffixes trailing.
    if parser::validate_statement(&reordered_tokens).is_err() {
        return None;
    }
    let start_range = token_ranges.get(repair.suffix_start)?;
    let end_range = token_ranges.last()?;
    let span = line_starts.span_at(
        source,
        offset + start_range.start,
        offset + end_range.end,
        SpanPrecision::Token,
    );
    let mut diagnostic = Diagnostic::error(
        "parse.suffix_order",
        "suffixes are out of order; expected `as NAME` before `and discard stderr` before `and timeout ...` before `and keep status as NAME` before `and keep result as NAME` before `and keep secret` before `and cache` before `and retry ...`; reordering preserves meaning",
        span.clone(),
    );
    diagnostic.fixes.push(SuggestedFix::replace(
        "reorder the suffixes into canonical order",
        span,
        replacement,
    ));
    let _ = line_number;
    Some(diagnostic)
}

/// Return a line-precision span for a validation error tied to a source line.
pub fn source_line_span(source: &str, line: usize) -> SourceSpan {
    LineStarts::new(source).span(source, line)
}

struct LineStarts {
    starts: Vec<usize>,
    ends: Vec<usize>,
}

impl LineStarts {
    fn new(source: &str) -> Self {
        let mut starts =
            Vec::with_capacity(source.bytes().filter(|byte| *byte == b'\n').count() + 1);
        starts.push(0);
        starts.extend(source.match_indices('\n').map(|(offset, _)| offset + 1));
        let ends = starts
            .iter()
            .enumerate()
            .map(|(index, start)| {
                let mut end = starts.get(index + 1).map_or(source.len(), |next| next - 1);
                if end > *start && source.as_bytes()[end - 1] == b'\r' {
                    end -= 1;
                }
                end
            })
            .collect();
        Self { starts, ends }
    }

    fn start(&self, line: usize) -> usize {
        self.starts
            .get(line.saturating_sub(1))
            .copied()
            .unwrap_or_else(|| *self.starts.last().unwrap_or(&0))
    }

    fn span(&self, source: &str, line: usize) -> SourceSpan {
        let start = self.start(line);
        let end = self
            .ends
            .get(line.saturating_sub(1))
            .copied()
            .unwrap_or(start);
        self.span_at(source, start, end, SpanPrecision::Line)
    }

    fn span_at(
        &self,
        source: &str,
        start: usize,
        end: usize,
        precision: SpanPrecision,
    ) -> SourceSpan {
        let start = start.min(source.len());
        let end = end.max(start).min(source.len());
        let (line, column) = self.position(source, start);
        let (end_line, end_column) = self.position(source, end);
        SourceSpan {
            start_byte: start,
            end_byte: end,
            line,
            column,
            end_line,
            end_column,
            precision,
            path: None,
            path_bytes: None,
        }
    }

    #[cfg(feature = "lsp")]
    fn lsp_range(&self, source: &str, start: usize, end: usize) -> RelatedSourceRange {
        let position = |offset: usize| {
            let offset = offset.min(source.len());
            let line = self
                .starts
                .partition_point(|line_start| *line_start <= offset)
                .saturating_sub(1);
            let line_start = self.starts[line];
            (line, source[line_start..offset].encode_utf16().count())
        };
        let (start_line, start_character) = position(start);
        let (end_line, end_character) = position(end.max(start));
        RelatedSourceRange {
            start_line,
            start_character,
            end_line,
            end_character,
        }
    }

    fn position(&self, source: &str, offset: usize) -> (usize, usize) {
        let line_index = self
            .starts
            .partition_point(|start| *start <= offset)
            .saturating_sub(1);
        let start = self.starts[line_index];
        (line_index + 1, source[start..offset].chars().count() + 1)
    }
}

fn is_invisible_format(character: char) -> bool {
    matches!(character as u32,
        0x061c | 0x200b..=0x200f | 0x202a..=0x202e | 0x2060..=0x2069 | 0xfeff
    )
}

fn find_line_number(message: &str) -> Option<usize> {
    let bytes = message.as_bytes();
    let mut index = 0;
    while index + 5 <= bytes.len() {
        if &bytes[index..index + 5] == b"line " {
            let mut end = index + 5;
            while bytes.get(end).is_some_and(u8::is_ascii_digit) {
                end += 1;
            }
            if end > index + 5 && bytes.get(end) == Some(&b':') {
                if let Ok(line) = message[index + 5..end].parse() {
                    return Some(line);
                }
            }
        }
        index += 1;
    }
    None
}

fn collect_program_diagnostics(
    source: &str,
    program: &Program,
    registry: &Registry,
    line_starts: &LineStarts,
    diagnostics: &mut Vec<Diagnostic>,
) {
    collect_job_reference_diagnostics(source, &program.steps, line_starts, diagnostics);
    collect_duplicate_call_bindings(source, &program.steps, line_starts, diagnostics);
    collect_program_input_diagnostics(source, &program.steps, line_starts, diagnostics);
    collect_secret_argument_diagnostics(source, program, registry, line_starts, diagnostics);
    for definition in program.definitions.values() {
        collect_job_reference_diagnostics(source, &definition.steps, line_starts, diagnostics);
        collect_duplicate_call_bindings(source, &definition.steps, line_starts, diagnostics);
        collect_program_input_diagnostics(source, &definition.steps, line_starts, diagnostics);
    }
    collect_take_schema_diagnostics(source, &program.steps, registry, line_starts, diagnostics);
    for definition in program.definitions.values() {
        collect_take_schema_diagnostics(
            source,
            &definition.steps,
            registry,
            line_starts,
            diagnostics,
        );
    }
    let mut calls = Vec::new();
    collect_calls(&program.steps, &mut calls);
    if let Some(crate::ast::Trigger::Listen {
        source: crate::ast::ListenSource::Applet(call),
        line,
        ..
    }) = &program.trigger
    {
        calls.push((*line, call));
    }
    let top_level_call_count = calls.len();
    for definition in program.definitions.values() {
        collect_calls(&definition.steps, &mut calls);
    }

    let mut known_names = program
        .inputs
        .iter()
        .map(|input| input.name.as_str().to_owned())
        .collect::<BTreeSet<_>>();
    known_names.extend(declared_input_names(source));
    known_names.extend(listener_trigger_binding(program));
    collect_non_call_bindings(&program.steps, &mut known_names);
    for definition in program.definitions.values() {
        known_names.extend(definition.inputs.iter().map(|input| input.name.clone()));
        collect_non_call_bindings(&definition.steps, &mut known_names);
    }
    let mut known_types = BTreeMap::<String, OutputType>::new();
    let mut ambiguous_types = BTreeSet::<String>::new();
    let mut applet_suggestions = BTreeMap::<String, Option<String>>::new();
    for input in &program.inputs {
        let kind = match input.kind {
            crate::ast::InputType::Never => None,
            crate::ast::InputType::Text
            | crate::ast::InputType::Path
            | crate::ast::InputType::File
            | crate::ast::InputType::Directory => Some(OutputType::Text),
            crate::ast::InputType::Integer => Some(OutputType::Integer),
            crate::ast::InputType::UnsignedInteger => Some(OutputType::UnsignedInteger),
            crate::ast::InputType::Usize => Some(OutputType::Usize),
            crate::ast::InputType::Boolean => Some(OutputType::Boolean),
            crate::ast::InputType::TextList => Some(OutputType::List),
            crate::ast::InputType::IntegerList
            | crate::ast::InputType::UnsignedIntegerList
            | crate::ast::InputType::UsizeList
            | crate::ast::InputType::JsonList => Some(OutputType::List),
            crate::ast::InputType::Json => Some(OutputType::Json),
            crate::ast::InputType::Bytes => Some(OutputType::Bytes),
        };
        if let Some(kind) = kind {
            known_types.insert(input.name.clone(), kind);
        }
    }
    let mut list_item_types = BTreeMap::<String, OutputType>::new();
    for input in &program.inputs {
        let item_kind = match input.kind {
            crate::ast::InputType::Never => Some(OutputType::Json),
            crate::ast::InputType::TextList => Some(OutputType::Text),
            crate::ast::InputType::IntegerList => Some(OutputType::Integer),
            crate::ast::InputType::UnsignedIntegerList => Some(OutputType::UnsignedInteger),
            crate::ast::InputType::UsizeList => Some(OutputType::Usize),
            crate::ast::InputType::JsonList | crate::ast::InputType::Json => Some(OutputType::Json),
            _ => None,
        };
        if let Some(kind) = item_kind {
            list_item_types.insert(input.name.clone(), kind);
        }
    }
    let mut scoped_types = InferredTypeScope {
        known_types: known_types.clone(),
        list_item_types: list_item_types.clone(),
    };
    let mut call_type_scopes = HashMap::new();
    collect_scoped_call_types(
        &program.steps,
        registry,
        &mut scoped_types,
        &mut call_type_scopes,
        false,
    );
    let mut loop_scoped_lines = BTreeSet::new();
    collect_loop_scoped_lines(&program.steps, &mut loop_scoped_lines);
    let mut polymorphic_outputs = BTreeMap::<String, OutputType>::new();
    // Resolve list item contracts before checking call sites. A few bounded
    // passes allow an applet result to feed another list applet and then a loop.
    for _ in 0..top_level_call_count.saturating_add(1) {
        let mut changed = false;
        for (_, call) in calls.iter().take(top_level_call_count).copied() {
            if call_type_scopes
                .get(&(call as *const Invocation as usize))
                .is_some_and(|scope| scope.inside_loop)
            {
                continue;
            }
            let Some(binding) = &call.binding else {
                continue;
            };
            let Ok(manifest) = registry.resolve_call(call) else {
                continue;
            };
            let Some(output) = manifest
                .execution_contract()
                .and_then(|contract| contract.output.as_ref())
            else {
                continue;
            };
            let Some(parameter) = output.same_as_parameter.as_deref() else {
                continue;
            };
            let Some(value) = call.parameters.get(parameter) else {
                continue;
            };
            let Some(item_kind) = known_list_item_type(value, &known_types, &list_item_types)
            else {
                continue;
            };
            if output.kind == OutputType::List {
                let item_kind = runtime_list_item_type(item_kind);
                changed |= list_item_types.insert(binding.clone(), item_kind) != Some(item_kind);
            } else {
                let item_kind = runtime_json_item_type(item_kind);
                changed |=
                    polymorphic_outputs.insert(binding.clone(), item_kind) != Some(item_kind);
            }
        }
        for (name, kind) in &polymorphic_outputs {
            let before = known_types.get(name).copied();
            known_types.insert(name.clone(), *kind);
            changed |= before != Some(*kind);
        }
        if !changed {
            break;
        }
    }
    let mut top_level_types = known_types.clone();
    for step in &program.steps {
        if loop_scoped_lines.contains(&step.line) {
            continue;
        }
        if let StepKind::BindValue { source, binding } = &step.kind {
            if let Some(kind) = known_value_type(source, &known_types) {
                record_binding_type(&mut known_types, &mut ambiguous_types, binding, kind);
            }
        }
    }
    top_level_types.clone_from(&known_types);
    for (index, (line, call)) in calls.iter().copied().enumerate() {
        for value in call.parameters.values() {
            collect_undefined_references(
                source,
                line,
                value,
                &known_names,
                line_starts,
                diagnostics,
            );
        }
        if call.direct {
            for name in call.parameters.keys() {
                if name == "arguments" {
                    continue;
                }
                let span = find_parameter_span_at(source, line, name, line_starts)
                    .unwrap_or_else(|| line_starts.span(source, line));
                let mut diagnostic = Diagnostic::error(
                    "check.parameter.direct",
                    format!(
                        "direct executable {:?} does not accept parameter {name:?}; use `arguments` for its argument list",
                        call.operation
                    ),
                    span.clone(),
                );
                if matches!(name.as_str(), "args" | "argv")
                    && span.precision == SpanPrecision::Token
                {
                    diagnostic.message.push_str("; did you mean \"arguments\"?");
                    diagnostic.fixes.push(SuggestedFix::replace(
                        format!("rename `{name}` to `arguments`"),
                        span,
                        "arguments",
                    ));
                }
                diagnostics.push(diagnostic);
            }
            add_call_bindings(call, &mut known_names);
            continue;
        }
        let manifest = match registry.resolve_call(call) {
            Ok(manifest) => manifest,
            Err(_) => {
                let span = find_phrase_span_at(source, line, &call.operation, line_starts)
                    .unwrap_or_else(|| line_starts.span(source, line));
                diagnostics.push(unknown_applet_diagnostic(
                    source,
                    line,
                    call,
                    span,
                    registry,
                    line_starts,
                    &mut applet_suggestions,
                ));
                add_call_bindings(call, &mut known_names);
                continue;
            }
        };
        let empty_types = BTreeMap::new();
        let active_types = if index < top_level_call_count {
            call_type_scopes
                .get(&(call as *const Invocation as usize))
                .map(|scope| &scope.scope.known_types)
                .unwrap_or(&known_types)
        } else {
            &empty_types
        };
        validate_call(
            source,
            line,
            call,
            manifest,
            active_types,
            line_starts,
            diagnostics,
        );
        if index < top_level_call_count {
            if call_type_scopes
                .get(&(call as *const Invocation as usize))
                .is_some_and(|scope| scope.inside_loop)
            {
                add_call_bindings(call, &mut known_names);
                continue;
            }
            if let Some(binding) = &call.binding {
                if let Some(kind) = polymorphic_outputs
                    .get(binding)
                    .copied()
                    .or_else(|| manifest_output_type(manifest))
                {
                    record_binding_type(&mut known_types, &mut ambiguous_types, binding, kind);
                }
            }
            top_level_types.clone_from(&known_types);
        }
        add_call_bindings(call, &mut known_names);
    }
    // Aliases can name typed results learned while walking calls. Resolve those
    // types before checking their later uses (diagnostics are deduplicated below).
    for step in &program.steps {
        if loop_scoped_lines.contains(&step.line) {
            continue;
        }
        if let StepKind::BindValue { source, binding } = &step.kind {
            if let Some(kind) = known_value_type(source, &top_level_types) {
                record_binding_type(&mut top_level_types, &mut ambiguous_types, binding, kind);
            }
        }
    }
    for (line, call) in calls.iter().take(top_level_call_count).copied() {
        if call.direct {
            continue;
        }
        if let Ok(manifest) = registry.resolve_call(call) {
            validate_call(
                source,
                line,
                call,
                manifest,
                call_type_scopes
                    .get(&(call as *const Invocation as usize))
                    .map(|scope| &scope.scope.known_types)
                    .unwrap_or(&top_level_types),
                line_starts,
                diagnostics,
            );
        }
    }
    collect_condition_type_mismatches(
        source,
        &program.steps,
        &top_level_types,
        line_starts,
        diagnostics,
    );
    collect_closed_set_literal_lints(
        source,
        &program.inputs,
        &program.steps,
        registry,
        line_starts,
        diagnostics,
    );
    for definition in program.definitions.values() {
        collect_closed_set_literal_lints(
            source,
            &definition.inputs,
            &definition.steps,
            registry,
            line_starts,
            diagnostics,
        );
    }
    let mut step_names = program
        .inputs
        .iter()
        .map(|input| input.name.clone())
        .collect::<BTreeSet<_>>();
    step_names.extend(declared_input_names(source));
    step_names.extend(listener_trigger_binding(program));
    collect_non_call_bindings(&program.steps, &mut step_names);
    for definition in program.definitions.values() {
        step_names.extend(definition.inputs.iter().map(|input| input.name.clone()));
        collect_non_call_bindings(&definition.steps, &mut step_names);
    }
    collect_step_value_references(
        source,
        &program.steps,
        &mut step_names,
        line_starts,
        diagnostics,
    );
    for definition in program.definitions.values() {
        let mut definition_names = definition
            .inputs
            .iter()
            .map(|input| input.name.clone())
            .collect::<BTreeSet<_>>();
        definition_names.extend(declared_input_names(source));
        collect_step_value_references(
            source,
            &definition.steps,
            &mut definition_names,
            line_starts,
            diagnostics,
        );
    }
    collect_step_type_mismatches(
        source,
        &program.steps,
        &top_level_types,
        line_starts,
        diagnostics,
    );
}

fn collect_secret_argument_diagnostics(
    source: &str,
    program: &Program,
    registry: &Registry,
    line_starts: &LineStarts,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let scopes = std::iter::once((&program.inputs, program.steps.as_slice())).chain(
        program
            .definitions
            .values()
            .map(|definition| (&definition.inputs, definition.steps.as_slice())),
    );
    for (inputs, steps) in scopes {
        let mut secrets = inputs
            .iter()
            .filter(|input| crate::ast::is_sensitive(input))
            .map(|input| input.name.clone())
            .collect::<BTreeSet<_>>();
        let mut pipeline_secret = false;
        let mut pending_environment_secret = false;
        let mut workflow_environment_secret = false;
        let mut workflow_environment_scopes = Vec::new();
        for step in steps {
            match &step.kind {
                StepKind::Invoke { call, connection } => {
                    check_secret_call(
                        source,
                        call,
                        step.line,
                        registry,
                        &secrets,
                        line_starts,
                        diagnostics,
                    );
                    let consumes_secret_pipeline =
                        *connection != Connection::Start && pipeline_secret;
                    let declared_secret_environment =
                        call_has_declared_secret_environment(registry, call);
                    let sensitive_output = call.marks_sensitive_output()
                        || consumes_secret_pipeline
                        || pending_environment_secret
                        || workflow_environment_secret
                        || declared_secret_environment;
                    if sensitive_output {
                        pipeline_secret = true;
                        if let Some(name) = &call.binding {
                            secrets.insert(name.clone());
                        }
                        secrets.extend(call.result_binding.clone());
                    } else if *connection == Connection::Start {
                        pipeline_secret = false;
                    }
                    pending_environment_secret = false;
                }
                StepKind::CallProgram {
                    call, connection, ..
                } => {
                    workflow_environment_scopes.push(workflow_environment_secret);
                    let consumes_secret_pipeline =
                        *connection != Connection::Start && pipeline_secret;
                    if call.marks_sensitive_output()
                        || consumes_secret_pipeline
                        || pending_environment_secret
                        || workflow_environment_secret
                    {
                        pipeline_secret = true;
                        secrets.extend(call.binding.clone());
                        secrets.extend(call.result_binding.clone());
                    } else if *connection == Connection::Start {
                        pipeline_secret = false;
                    }
                    pending_environment_secret = false;
                }
                StepKind::EndCall => {
                    workflow_environment_secret =
                        workflow_environment_scopes.pop().unwrap_or(false);
                }
                StepKind::TaskGroup {
                    tasks,
                    binding,
                    each,
                    ..
                } => {
                    let mut sensitive_task =
                        workflow_environment_secret || pending_environment_secret;
                    let sensitive_items = each.as_ref().is_some_and(|each| {
                        first_secret_reference(&each.values, &secrets).is_some()
                    });
                    if sensitive_items {
                        if let Some(each) = each {
                            secrets.insert(each.binding.clone());
                        }
                    }
                    for call in tasks {
                        check_secret_call(
                            source,
                            call,
                            step.line,
                            registry,
                            &secrets,
                            line_starts,
                            diagnostics,
                        );
                        let declared_secret_environment =
                            call_has_declared_secret_environment(registry, call);
                        if call.marks_sensitive_output() || declared_secret_environment {
                            sensitive_task = true;
                            if let Some(name) = &call.binding {
                                secrets.insert(name.clone());
                            }
                        }
                    }
                    if sensitive_task || sensitive_items {
                        secrets.insert(binding.clone());
                        pipeline_secret = true;
                    } else {
                        pipeline_secret = false;
                    }
                }
                StepKind::SpawnJob { stages, .. } => {
                    for stage in stages {
                        check_secret_call(
                            source,
                            &stage.call,
                            stage.line,
                            registry,
                            &secrets,
                            line_starts,
                            diagnostics,
                        );
                    }
                }
                StepKind::IfCommand { call, .. }
                | StepKind::Loop {
                    kind: crate::ast::LoopKind::WhileCommand { call, .. },
                    ..
                } => check_secret_call(
                    source,
                    call,
                    step.line,
                    registry,
                    &secrets,
                    line_starts,
                    diagnostics,
                ),
                StepKind::TakeJson {
                    source: value,
                    binding,
                    ..
                }
                | StepKind::TakeJsonDynamic {
                    source: value,
                    binding,
                    ..
                } => {
                    if first_secret_reference(value, &secrets).is_some() {
                        secrets.insert(binding.clone());
                    }
                }
                StepKind::UseValue { source: value } | StepKind::EncodeJson { source: value } => {
                    pipeline_secret = first_secret_reference(value, &secrets).is_some();
                }
                StepKind::BindValue {
                    source: value,
                    binding,
                } => {
                    let secret_source = first_secret_reference(value, &secrets).is_some();
                    if secret_source {
                        secrets.insert(binding.clone());
                    }
                    pipeline_secret = secret_source;
                }
                StepKind::Read { .. } | StepKind::ReadStdin { .. } => {
                    pipeline_secret = false;
                }
                StepKind::UseBytes { binding } => {
                    pipeline_secret = secrets.contains(binding);
                }
                StepKind::Environment {
                    set,
                    workflow_scope,
                    ..
                } => {
                    let environment_secret = set
                        .values()
                        .any(|value| first_secret_reference(value, &secrets).is_some());
                    if *workflow_scope {
                        workflow_environment_secret |= environment_secret;
                    } else {
                        pending_environment_secret = environment_secret;
                    }
                }
                StepKind::CaptureBytes { binding } => {
                    if pipeline_secret {
                        secrets.insert(binding.clone());
                    }
                }
                StepKind::ReadCallInput { binding } => {
                    if pipeline_secret {
                        if let Some(binding) = binding {
                            secrets.insert(binding.clone());
                        }
                    }
                }
                StepKind::ParseJson { binding } => {
                    if pipeline_secret {
                        secrets.insert(binding.clone());
                    }
                }
                StepKind::Loop {
                    kind: crate::ast::LoopKind::ForEach { binding, values },
                    ..
                } => {
                    if first_secret_reference(values, &secrets).is_some() {
                        secrets.insert(binding.clone());
                    }
                }
                StepKind::Catch { binding, .. } if !secrets.is_empty() || pipeline_secret => {
                    secrets.insert(binding.clone());
                }
                _ => {}
            }
        }
    }
}

fn call_has_declared_secret_environment(registry: &Registry, call: &Invocation) -> bool {
    !call.direct
        && registry.resolve_call(call).is_ok_and(|manifest| {
            crate::security::applet_has_declared_secret_environment(registry, &manifest.name)
        })
}

fn call_exposes_parameters_in_argv(registry: &Registry, call: &Invocation) -> bool {
    if call.direct {
        return true;
    }
    registry
        .resolve_call(call)
        .is_ok_and(|manifest| manifest.execution_backend() == AppletBackend::Command)
}

fn first_secret_reference(value: &Value, secrets: &BTreeSet<String>) -> Option<String> {
    match value {
        Value::Reference(name) if secrets.contains(name) => Some(name.clone()),
        Value::List(values) => values
            .iter()
            .find_map(|item| first_secret_reference(item, secrets)),
        Value::Record(values) => values
            .values()
            .find_map(|item| first_secret_reference(item, secrets)),
        _ => None,
    }
}

fn check_secret_call(
    source: &str,
    call: &Invocation,
    line: usize,
    registry: &Registry,
    secrets: &BTreeSet<String>,
    line_starts: &LineStarts,
    diagnostics: &mut Vec<Diagnostic>,
) {
    if secrets.is_empty() || !call_exposes_parameters_in_argv(registry, call) {
        return;
    }
    for (parameter, value) in &call.parameters {
        if let Some(secret_name) = first_secret_reference(value, secrets) {
            diagnostics.push(Diagnostic::error(
                "check.secret_in_argument",
                format!(
                    "secret binding {secret_name:?} cannot be passed as a command argument ({parameter}) because argv is visible in process listings; pass it via stdin (`use value {secret_name}` then the command) or `and environment`"
                ),
                secret_argument_span_at(source, line, parameter, &secret_name, line_starts),
            ));
        }
    }
}

fn secret_argument_span_at(
    source: &str,
    line: usize,
    parameter: &str,
    secret_name: &str,
    line_starts: &LineStarts,
) -> SourceSpan {
    let words = line_words_from_start(source, line_starts.start(line));
    if let Some(parameter_index) = find_parameter_index(&words, parameter) {
        if let Some(token) = words[parameter_index + 1..]
            .iter()
            .take_while(|word| word.3 || word.0 != "as")
            .find(|word| !word.3 && word.0 == secret_name)
        {
            return line_starts.span_at(source, token.1, token.2, SpanPrecision::Token);
        }
    }
    parameter_value_span_at(source, line, parameter, line_starts)
        .unwrap_or_else(|| line_starts.span(source, line))
}

fn collect_job_reference_diagnostics(
    source: &str,
    steps: &[Step],
    line_starts: &LineStarts,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let mut jobs = BTreeSet::new();
    for step in steps {
        let (reference, consume) = match &step.kind {
            StepKind::SpawnJob { name, .. } => {
                if !jobs.insert(name.as_str()) {
                    let span = line_words_from_start(source, line_starts.start(step.line))
                        .into_iter()
                        .find(|word| !word.3 && word.0 == name.as_str())
                        .map(|word| {
                            line_starts.span_at(source, word.1, word.2, SpanPrecision::Token)
                        })
                        .unwrap_or_else(|| line_starts.span(source, step.line));
                    diagnostics.push(Diagnostic::error(
                        "check.duplicate_name",
                        format!("job name {name:?} is spawned more than once"),
                        span,
                    ));
                }
                (None, false)
            }
            StepKind::AwaitJob { name, .. } | StepKind::CancelJob { name } => {
                (Some(name.as_str()), true)
            }
            StepKind::InspectJob { name, .. } => (Some(name.as_str()), false),
            _ => (None, false),
        };
        let Some(name) = reference else { continue };
        let known = if consume {
            jobs.remove(name)
        } else {
            jobs.contains(name)
        };
        if known {
            continue;
        }
        let span = line_words_from_start(source, line_starts.start(step.line))
            .into_iter()
            .find(|word| !word.3 && word.0 == name)
            .map(|word| line_starts.span_at(source, word.1, word.2, SpanPrecision::Token))
            .unwrap_or_else(|| line_starts.span(source, step.line));
        diagnostics.push(Diagnostic::error(
            "check.scope",
            format!("job {name:?} must name a currently running job created by a prior spawn"),
            span,
        ));
    }
}

fn collect_duplicate_call_bindings(
    source: &str,
    steps: &[Step],
    line_starts: &LineStarts,
    diagnostics: &mut Vec<Diagnostic>,
) {
    fn record_call_bindings(
        source: &str,
        call: &Invocation,
        line: usize,
        line_starts: &LineStarts,
        seen: &mut BTreeSet<String>,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        for name in call
            .binding
            .iter()
            .chain(call.status_binding.iter())
            .chain(call.result_binding.iter())
        {
            if seen.insert(name.clone()) {
                continue;
            }
            let words = line_words_from_start(source, line_starts.start(line));
            let span = words
                .windows(2)
                .find(|pair| !pair[1].3 && pair[0].0 == "as" && pair[1].0 == name.as_str())
                .map(|pair| line_starts.span_at(source, pair[1].1, pair[1].2, SpanPrecision::Token))
                .unwrap_or_else(|| line_starts.span(source, line));
            diagnostics.push(Diagnostic::error(
                "check.duplicate_name",
                format!("result name {name:?} is bound more than once"),
                span,
            ));
        }
    }

    fn visit(
        source: &str,
        steps: &[Step],
        line_starts: &LineStarts,
        seen: &mut BTreeSet<String>,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        let mut index = 0;
        while index < steps.len() {
            let step = &steps[index];
            match &step.kind {
                StepKind::Invoke { call, .. } => {
                    record_call_bindings(source, call, step.line, line_starts, seen, diagnostics)
                }
                StepKind::CallProgram { call, end, .. } => {
                    // Call-site result names belong to the caller. The expanded body has
                    // a fresh local binding scope, just like runtime/calls.rs restores the
                    // caller's values at EndCall.
                    record_call_bindings(source, call, step.line, line_starts, seen, diagnostics);
                    let finish = index.saturating_add(*end).min(steps.len());
                    if finish > index + 1 {
                        let body_end = if matches!(steps[finish - 1].kind, StepKind::EndCall) {
                            finish - 1
                        } else {
                            finish
                        };
                        let mut local_names = BTreeSet::new();
                        visit(
                            source,
                            &steps[index + 1..body_end],
                            line_starts,
                            &mut local_names,
                            diagnostics,
                        );
                    }
                    index = finish.max(index + 1);
                    continue;
                }
                StepKind::Loop { end, .. } => {
                    // Runtime removes body-local names when a loop exits. Bindings in
                    // separate loops therefore do not share a duplicate-name scope.
                    let finish = index.saturating_add(*end).min(steps.len());
                    if finish > index + 1 {
                        let body_end = if matches!(steps[finish - 1].kind, StepKind::EndLoop { .. })
                        {
                            finish - 1
                        } else {
                            finish
                        };
                        let mut local_names = BTreeSet::new();
                        visit(
                            source,
                            &steps[index + 1..body_end],
                            line_starts,
                            &mut local_names,
                            diagnostics,
                        );
                    }
                    index = finish.max(index + 1);
                    continue;
                }
                StepKind::If { otherwise, end, .. }
                | StepKind::IfCommand { otherwise, end, .. } => {
                    let finish = index.saturating_add(*end).min(steps.len());
                    if finish > index + 1 {
                        let has_else = *otherwise < *end;
                        // `otherwise` is the offset to the first else-body step;
                        // the marker immediately before it is part of neither arm.
                        let then_finish = if has_else {
                            index + otherwise.saturating_sub(1)
                        } else {
                            finish - 1
                        };
                        let else_start = if has_else { index + *otherwise } else { finish };
                        let mut then_names = seen.clone();
                        if index + 1 < then_finish {
                            visit(
                                source,
                                &steps[index + 1..then_finish],
                                line_starts,
                                &mut then_names,
                                diagnostics,
                            );
                        }
                        let mut else_names = seen.clone();
                        if has_else && else_start < finish - 1 {
                            visit(
                                source,
                                &steps[else_start..finish - 1],
                                line_starts,
                                &mut else_names,
                                diagnostics,
                            );
                        }
                        // Branches are mutually exclusive, so equal names across branches
                        // are one binding at the join point. Keep names from both arms to
                        // catch later rebindings after the conditional.
                        seen.extend(then_names);
                        seen.extend(else_names);
                    }
                    index = finish.max(index + 1);
                    continue;
                }
                StepKind::TaskGroup { tasks, .. } => {
                    for call in tasks {
                        record_call_bindings(
                            source,
                            call,
                            step.line,
                            line_starts,
                            seen,
                            diagnostics,
                        );
                    }
                }
                StepKind::SpawnJob { stages, .. } => {
                    for stage in stages {
                        record_call_bindings(
                            source,
                            &stage.call,
                            stage.line,
                            line_starts,
                            seen,
                            diagnostics,
                        );
                    }
                }
                _ => {}
            }
            index += 1;
        }
    }

    visit(
        source,
        steps,
        line_starts,
        &mut BTreeSet::new(),
        diagnostics,
    );
}

fn collect_program_input_diagnostics(
    source: &str,
    steps: &[Step],
    line_starts: &LineStarts,
    diagnostics: &mut Vec<Diagnostic>,
) {
    for step in steps {
        let StepKind::CallProgram { call, inputs, .. } = &step.kind else {
            continue;
        };
        for name in call.parameters.keys() {
            if inputs.iter().any(|input| input.name == *name) {
                continue;
            }
            let span = find_parameter_span_at(source, step.line, name, line_starts)
                .unwrap_or_else(|| line_starts.span(source, step.line));
            let mut diagnostic = Diagnostic::error(
                "check.program.input.unknown",
                format!("program {:?} has no input {name:?}", call.operation),
                span.clone(),
            );
            if let Some(suggestion) = suggest::closest(
                name,
                inputs
                    .iter()
                    .map(|input| input.name.as_str())
                    .filter(|candidate| !call.parameters.contains_key(*candidate)),
            ) {
                diagnostic
                    .message
                    .push_str(&format!("; did you mean {suggestion:?}?"));
                if span.precision == SpanPrecision::Token {
                    diagnostic.fixes.push(SuggestedFix::replace(
                        format!("rename input {name:?} to {suggestion:?}"),
                        span,
                        suggestion,
                    ));
                }
            }
            diagnostics.push(diagnostic);
        }
        for input in inputs {
            if call.parameters.contains_key(&input.name) || input.default.is_some() {
                continue;
            }
            let span = find_phrase_span_at(source, step.line, &call.operation, line_starts)
                .unwrap_or_else(|| line_starts.span(source, step.line));
            let mut diagnostic = Diagnostic::error(
                "check.program.input.required",
                format!(
                    "program {:?} requires input {:?}",
                    call.operation, input.name
                ),
                span,
            );
            if let Some(edit) = missing_program_input_edit(
                source,
                step.line,
                &input.name,
                input.kind,
                input.choices.as_deref(),
                !call.parameters.is_empty(),
            ) {
                diagnostic.fixes.push(SuggestedFix {
                    message: format!("supply required input {:?}", input.name),
                    edits: vec![edit],
                });
            }
            diagnostics.push(diagnostic);
        }
    }
}

fn missing_program_input_edit(
    source: &str,
    line: usize,
    name: &str,
    kind: crate::ast::InputType,
    choices: Option<&[String]>,
    already_has_inputs: bool,
) -> Option<TextEdit> {
    let starts = LineStarts::new(source);
    let line_start = starts.start(line);
    let line_end = starts.ends.get(line.saturating_sub(1)).copied()?;
    let raw = source.get(line_start..line_end)?;
    let statement = parser::logical_lines(source)
        .ok()?
        .into_iter()
        .find(|statement| statement.number == line)?;
    let bom = if line == 1 && raw.starts_with('\u{feff}') {
        '\u{feff}'.len_utf8()
    } else {
        0
    };
    let physical = parser::strip_comment(raw.get(bom..)?).trim_start_matches(' ');
    if physical != statement.text {
        return None;
    }
    let layout = parser::repair_invocation_layout(&statement.text).ok()?;
    let offset = line_start + bom + statement.indent + layout.parameter_insert;
    let placeholder = match kind {
        crate::ast::InputType::Never => return None,
        crate::ast::InputType::Text
        | crate::ast::InputType::Path
        | crate::ast::InputType::File
        | crate::ast::InputType::Directory => match choices {
            Some([first, ..]) => serde_json::to_string(first).ok()?,
            Some([]) => return None,
            None => "\"\"".to_owned(),
        },
        crate::ast::InputType::Integer => "0".to_owned(),
        crate::ast::InputType::UnsignedInteger => "0".to_owned(),
        crate::ast::InputType::Usize => "0".to_owned(),
        crate::ast::InputType::Boolean => "false".to_owned(),
        crate::ast::InputType::TextList
        | crate::ast::InputType::IntegerList
        | crate::ast::InputType::UnsignedIntegerList
        | crate::ast::InputType::UsizeList
        | crate::ast::InputType::JsonList => "[]".to_owned(),
        crate::ast::InputType::Json => "null".to_owned(),
        crate::ast::InputType::Bytes => return None,
    };
    let join = if already_has_inputs {
        " and "
    } else {
        " with "
    };
    let replacement = format!("{join}{name} {placeholder}");
    let span = starts.span_at(source, offset, offset, SpanPrecision::Token);
    Some(TextEdit { span, replacement })
}

/// The name a `whenever ... as <name>` listener binds for each source record. The
/// handler body reads it, so the undefined-result check must know it.
fn listener_trigger_binding(program: &Program) -> Option<String> {
    match program.trigger.as_ref() {
        Some(crate::ast::Trigger::Listen { binding, .. }) => Some(binding.clone()),
        _ => None,
    }
}

fn collect_non_call_bindings(steps: &[Step], known_names: &mut BTreeSet<String>) {
    for step in steps {
        match &step.kind {
            StepKind::Loop {
                kind: crate::ast::LoopKind::ForEach { binding, .. },
                ..
            }
            | StepKind::Catch { binding, .. }
            | StepKind::TempScope { binding, .. }
            | StepKind::ParseJson { binding }
            | StepKind::BindValue { binding, .. }
            | StepKind::TakeJson { binding, .. }
            | StepKind::TakeJsonDynamic { binding, .. }
            | StepKind::CaptureBytes { binding } => {
                known_names.insert(binding.clone());
            }
            StepKind::Read { binding, .. }
            | StepKind::ReadStdin { binding }
            | StepKind::ReadCallInput { binding } => {
                known_names.extend(binding.iter().cloned());
            }
            StepKind::TaskGroup { binding, each, .. } => {
                known_names.insert(binding.clone());
                known_names.extend(each.iter().map(|task| task.binding.clone()));
            }
            StepKind::InspectJob { binding, .. } => {
                known_names.insert(binding.clone());
            }
            StepKind::CallProgram { call, .. } => add_call_bindings(call, known_names),
            StepKind::AwaitJob {
                status_binding,
                result_binding,
                ..
            } => {
                known_names.extend(status_binding.iter().cloned());
                known_names.extend(result_binding.iter().cloned());
            }
            _ => {}
        }
    }
}

fn declared_input_names(source: &str) -> BTreeSet<String> {
    parser::logical_lines(source)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|statement| {
            let tokens = parser::tokenize(&statement.text).ok()?;
            match tokens.as_slice() {
                [Token::Word("accept"), Token::Word(name), ..] => Some((*name).to_owned()),
                _ => None,
            }
        })
        .collect()
}

fn collect_step_type_mismatches(
    source: &str,
    steps: &[Step],
    known_types: &BTreeMap<String, OutputType>,
    line_starts: &LineStarts,
    diagnostics: &mut Vec<Diagnostic>,
) {
    for step in steps {
        let expected_values = match &step.kind {
            StepKind::UseValue { source } => vec![(source, &[OutputType::Text][..], "text input")],
            StepKind::Environment { set, .. } => set
                .values()
                .map(|value| (value, &[OutputType::Text][..], "environment text"))
                .collect(),
            StepKind::Loop { kind, .. } => match kind {
                crate::ast::LoopKind::Repeat { count } => {
                    vec![(count, &[OutputType::Integer][..], "integer repeat count")]
                }
                crate::ast::LoopKind::ForEach { values, .. } => {
                    vec![(
                        values,
                        &[OutputType::List, OutputType::Json][..],
                        "list iteration values",
                    )]
                }
                _ => Vec::new(),
            },
            StepKind::UseFolder { path }
            | StepKind::Read { path, .. }
            | StepKind::Save { path, .. }
            | StepKind::Append { path } => vec![(
                path,
                &[OutputType::Text, OutputType::Path][..],
                "text or path value",
            )],
            StepKind::TakeJsonDynamic { pointer, .. } => {
                vec![(pointer, &[OutputType::Text][..], "text JSON pointer")]
            }
            _ => Vec::new(),
        };
        for (value, expected, context) in expected_values {
            let Some(actual) = known_value_type(value, known_types) else {
                continue;
            };
            if expected.contains(&actual) {
                continue;
            }
            let Value::Reference(name) = value else {
                continue;
            };
            let span = line_words_from_start(source, line_starts.start(step.line))
                .into_iter()
                .find(|word| !word.3 && word.0 == *name)
                .map(|word| line_starts.span_at(source, word.1, word.2, SpanPrecision::Token));
            if let Some(span) = span {
                diagnostics.push(Diagnostic::error(
                    "check.type_mismatch",
                    format!(
                        "{name:?} has type {}; {context} has an incompatible type",
                        output_type_name(actual)
                    ),
                    span,
                ));
            }
        }
    }
}

fn collect_step_value_references(
    source: &str,
    steps: &[Step],
    known_names: &mut BTreeSet<String>,
    line_starts: &LineStarts,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let mut program_input_scopes = Vec::<(usize, Vec<String>)>::new();
    for (index, step) in steps.iter().enumerate() {
        while program_input_scopes
            .last()
            .is_some_and(|(end, _)| index >= *end)
        {
            if let Some((_, names)) = program_input_scopes.pop() {
                for name in names {
                    known_names.remove(&name);
                }
            }
        }
        if let StepKind::CallProgram { inputs, end, .. } = &step.kind {
            let mut names_to_remove = Vec::new();
            for input in inputs {
                if known_names.insert(input.name.clone()) {
                    names_to_remove.push(input.name.clone());
                }
            }
            program_input_scopes.push((index.saturating_add(*end), names_to_remove));
        }
        let mut values = Vec::new();
        match &step.kind {
            StepKind::If { condition, .. } => {
                values.extend([&condition.left, &condition.right]);
            }
            StepKind::Loop { kind, .. } => match kind {
                crate::ast::LoopKind::Repeat { count } => values.push(count),
                crate::ast::LoopKind::ForEach { values: list, .. } => values.push(list),
                crate::ast::LoopKind::While { condition } => {
                    values.extend([&condition.left, &condition.right]);
                }
                crate::ast::LoopKind::WhileCommand { .. } => {}
            },
            StepKind::Exit { status } => values.push(status),
            StepKind::Fail { message, status } => {
                values.push(message);
                values.extend(status.iter());
            }
            StepKind::UseFolder { path } | StepKind::Read { path, .. } => values.push(path),
            StepKind::UseValue { source }
            | StepKind::BindValue { source, .. }
            | StepKind::EncodeJson { source } => values.push(source),
            StepKind::TakeJson { source, .. } => values.push(source),
            StepKind::TakeJsonDynamic {
                pointer, source, ..
            } => {
                values.extend([pointer, source]);
            }
            StepKind::Save { path, .. } | StepKind::Append { path } => values.push(path),
            StepKind::Environment { set, .. } => values.extend(set.values()),
            _ => {}
        }
        for value in values {
            collect_undefined_references(
                source,
                step.line,
                value,
                known_names,
                line_starts,
                diagnostics,
            );
        }
        for (name, _) in step_introductions(&step.kind) {
            known_names.insert(name.to_owned());
        }
    }
}

/// A name a program text introduces: the name, the 1-based line that introduces
/// it, and the kind of introduction (`result`, `input`, `loop variable`, `error`,
/// `scope`, `task`, `job` or `status`). Callers that only need names use the
/// same rows as the validator's flat name set.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) struct BindingIntroduction {
    pub(crate) name: String,
    pub(crate) line: usize,
    pub(crate) kind: &'static str,
}

/// Every name the program text introduces, as the validator sees them: declared
/// inputs of the main program and of each reusable program, and every binding
/// form of each statement. The statements are walked by the same traversal as
/// the undefined-result check.
#[allow(dead_code)]
pub(crate) fn binding_introductions(program: &Program) -> Vec<BindingIntroduction> {
    let inputs = program
        .inputs
        .iter()
        .chain(
            program
                .definitions
                .values()
                .flat_map(|definition| definition.inputs.iter()),
        )
        .map(|input| BindingIntroduction {
            name: input.name.clone(),
            line: input.line,
            kind: "input",
        });
    let steps = program.steps.iter().chain(
        program
            .definitions
            .values()
            .flat_map(|definition| definition.steps.iter()),
    );
    let statements = steps.flat_map(|step| {
        step_introductions(&step.kind)
            .into_iter()
            .map(move |(name, kind)| BindingIntroduction {
                name: name.to_owned(),
                line: step.line,
                kind,
            })
    });
    inputs.chain(statements).collect()
}

/// The names one statement introduces, with the kind of each introduction. This
/// is the single list of introducing forms: the validator's flat name set and
/// the language server's binding lookup both read it.
fn step_introductions(kind: &StepKind) -> Vec<(&str, &'static str)> {
    let mut names = Vec::new();
    match kind {
        StepKind::Invoke { call, .. } | StepKind::CallProgram { call, .. } => {
            push_call_introductions(call, &mut names);
        }
        StepKind::TaskGroup {
            binding,
            tasks,
            each,
            ..
        } => {
            names.push((binding.as_str(), "task"));
            if let Some(each) = each {
                names.push((each.binding.as_str(), "loop variable"));
            }
            for call in tasks {
                push_call_introductions(call, &mut names);
            }
        }
        StepKind::SpawnJob { name, stages } => {
            names.push((name.as_str(), "job"));
            for stage in stages {
                push_call_introductions(&stage.call, &mut names);
            }
        }
        StepKind::InspectJob { binding, .. } => names.push((binding.as_str(), "job")),
        StepKind::AwaitJob {
            status_binding,
            result_binding,
            ..
        } => {
            names.extend(status_binding.iter().map(|name| (name.as_str(), "status")));
            names.extend(result_binding.iter().map(|name| (name.as_str(), "result")));
        }
        StepKind::Catch { binding, .. } => names.push((binding.as_str(), "error")),
        StepKind::TempScope { binding, .. } => names.push((binding.as_str(), "scope")),
        StepKind::CaptureBytes { binding }
        | StepKind::ParseJson { binding }
        | StepKind::BindValue { binding, .. }
        | StepKind::TakeJson { binding, .. }
        | StepKind::TakeJsonDynamic { binding, .. } => {
            names.push((binding.as_str(), "result"));
        }
        StepKind::Read { binding, .. }
        | StepKind::ReadStdin { binding }
        | StepKind::ReadCallInput { binding } => {
            names.extend(binding.iter().map(|name| (name.as_str(), "result")));
        }
        StepKind::Loop {
            kind: crate::ast::LoopKind::ForEach { binding, .. },
            ..
        } => names.push((binding.as_str(), "loop variable")),
        _ => {}
    }
    names
}

fn push_call_introductions<'a>(call: &'a Invocation, names: &mut Vec<(&'a str, &'static str)>) {
    names.extend(call.binding.iter().map(|name| (name.as_str(), "result")));
    names.extend(
        call.status_binding
            .iter()
            .map(|name| (name.as_str(), "status")),
    );
    names.extend(
        call.result_binding
            .iter()
            .map(|name| (name.as_str(), "result")),
    );
}

fn record_binding_type(
    known_types: &mut BTreeMap<String, OutputType>,
    ambiguous_types: &mut BTreeSet<String>,
    name: &str,
    kind: OutputType,
) {
    if ambiguous_types.contains(name) {
        return;
    }
    match known_types.get(name) {
        Some(previous) if *previous != kind => {
            known_types.remove(name);
            ambiguous_types.insert(name.to_owned());
        }
        _ => {
            known_types.insert(name.to_owned(), kind);
        }
    }
}

fn collect_condition_type_mismatches(
    source: &str,
    steps: &[Step],
    known_types: &BTreeMap<String, OutputType>,
    line_starts: &LineStarts,
    diagnostics: &mut Vec<Diagnostic>,
) {
    for step in steps {
        let condition = match &step.kind {
            StepKind::If { condition, .. } => Some(condition),
            StepKind::Loop {
                kind: crate::ast::LoopKind::While { condition },
                ..
            } => Some(condition),
            _ => None,
        };
        if let Some(condition) = condition {
            let left = known_value_type(&condition.left, known_types);
            let right = known_value_type(&condition.right, known_types);
            if let (Some(left), Some(right)) = (left, right) {
                if !compatible_value_types(left, right) {
                    let reference = match (&condition.left, &condition.right) {
                        (Value::Reference(name), _) => Some(name.as_str()),
                        (_, Value::Reference(name)) => Some(name.as_str()),
                        _ => None,
                    };
                    if let Some(name) = reference {
                        if let Some(word) =
                            line_words_from_start(source, line_starts.start(step.line))
                                .into_iter()
                                .find(|word| !word.3 && word.0 == name)
                        {
                            diagnostics.push(Diagnostic::error(
                                "check.type_mismatch",
                                format!(
                                    "condition compares {} with {}; values must have the same type",
                                    output_type_name(left),
                                    output_type_name(right)
                                ),
                                line_starts.span_at(source, word.1, word.2, SpanPrecision::Token),
                            ));
                        }
                    }
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ClosedSet {
    Text(Vec<String>),
    Bool,
}

impl ClosedSet {
    fn value_count(&self) -> usize {
        match self {
            Self::Text(values) => values.len(),
            Self::Bool => 2,
        }
    }

    fn contains_key(&self, key: &str) -> bool {
        match self {
            Self::Text(values) => values.iter().any(|value| value == key),
            Self::Bool => matches!(key, "true" | "false"),
        }
    }

    fn formatted_list(&self) -> String {
        match self {
            Self::Text(values) => values
                .iter()
                .map(|value| format!("{value:?}"))
                .collect::<Vec<_>>()
                .join(", "),
            Self::Bool => "true, false".into(),
        }
    }
}

#[derive(Debug, Clone, Default)]
struct ClosedJsonSchema {
    fields: BTreeMap<String, ClosedSet>,
}

#[derive(Debug, Clone, Default)]
struct ClosedSetState {
    bindings: BTreeMap<String, ClosedSet>,
    parsed_schemas: BTreeMap<String, ClosedJsonSchema>,
    covered: BTreeMap<String, BTreeSet<String>>,
    pipeline_schema: Option<ClosedJsonSchema>,
}

impl ClosedSetState {
    fn seed_inputs(&mut self, inputs: &[InputDeclaration]) {
        for input in inputs {
            if let Some(choices) = &input.choices {
                let unique = unique_closed_values(choices.iter().cloned());
                if !unique.is_empty() {
                    self.bindings
                        .insert(input.name.clone(), ClosedSet::Text(unique));
                }
            }
        }
    }

    fn invalidate(&mut self, name: &str) {
        self.bindings.remove(name);
        self.parsed_schemas.remove(name);
        self.covered.remove(name);
    }

    fn invalidate_step_bindings(&mut self, kind: &StepKind) {
        for name in step_bound_names(kind) {
            self.invalidate(name);
        }
        match kind {
            StepKind::TempScope { binding, .. } | StepKind::InspectJob { binding, .. } => {
                self.invalidate(binding);
            }
            StepKind::TaskGroup { binding, .. } => {
                self.invalidate(binding);
            }
            StepKind::AwaitJob {
                status_binding,
                result_binding,
                ..
            } => {
                if let Some(name) = status_binding {
                    self.invalidate(name);
                }
                if let Some(name) = result_binding {
                    self.invalidate(name);
                }
            }
            _ => {}
        }
    }
}

fn unique_closed_values(values: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut unique = Vec::new();
    for value in values {
        if seen.insert(value.clone()) {
            unique.push(value);
        }
    }
    unique
}

fn json_pointer_escape(segment: &str) -> String {
    segment.replace('~', "~0").replace('/', "~1")
}

fn canonical_json_pointer(pointer: &str) -> Option<String> {
    let segments = crate::contracts::json_pointer_segments(pointer).ok()?;
    if segments.is_empty() {
        return Some(String::new());
    }
    let mut canonical = String::new();
    for segment in segments {
        canonical.push('/');
        canonical.push_str(&json_pointer_escape(&segment));
    }
    Some(canonical)
}

fn collect_schema_closed_sets(
    pointer: &str,
    schema: &ValueSchema,
    fields: &mut BTreeMap<String, ClosedSet>,
) {
    match schema.kind {
        OutputType::Text => {
            if let Some(values) = &schema.enum_values {
                let unique = unique_closed_values(values.iter().cloned());
                if !unique.is_empty() {
                    fields.insert(pointer.to_owned(), ClosedSet::Text(unique));
                }
            }
        }
        OutputType::Record => {
            for (name, field_schema) in &schema.fields {
                let child_pointer = format!("{pointer}/{}", json_pointer_escape(name));
                collect_schema_closed_sets(&child_pointer, field_schema, fields);
            }
        }
        _ => {}
    }
}

fn literal_closed_values_from_param(value: Option<&Value>) -> Option<Vec<String>> {
    let raw = match value? {
        Value::List(items) => items
            .iter()
            .map(|item| match item {
                Value::String(text) => Some(text.clone()),
                _ => None,
            })
            .collect::<Option<Vec<String>>>()?,
        Value::Record(entries) => entries.keys().cloned().collect(),
        _ => return None,
    };
    let unique = unique_closed_values(raw);
    (!unique.is_empty()).then_some(unique)
}

fn closed_schema_for_call(call: &Invocation, registry: &Registry) -> ClosedJsonSchema {
    let mut fields = BTreeMap::new();
    if let Ok(manifest) = registry.resolve_call(call) {
        if let Some(contract) = manifest.execution_contract() {
            if let Some(output) = contract.output.as_ref() {
                if let Some(envelope) = contract.result_envelope_schema() {
                    collect_schema_closed_sets("", &envelope, &mut fields);
                } else if output.encoding == crate::contracts::OutputEncoding::Json {
                    collect_schema_closed_sets("", &output.value_schema(), &mut fields);
                }
                for (field, parameter) in &output.enum_from_parameter {
                    if let Some(values) =
                        literal_closed_values_from_param(call.parameters.get(parameter.as_str()))
                    {
                        fields.insert(
                            format!("/{}", json_pointer_escape(field)),
                            ClosedSet::Text(values),
                        );
                    }
                }
            }
        }
    }
    match call.operation.as_str() {
        "jev.classify" => {
            if !fields.contains_key("/label") {
                if let Some(values) =
                    literal_closed_values_from_param(call.parameters.get("labels")).or_else(|| {
                        literal_closed_values_from_param(call.parameters.get("criteria"))
                    })
                {
                    fields.insert("/label".into(), ClosedSet::Text(values));
                }
            }
        }
        "jev.score" => {
            if !fields.contains_key("/level") {
                if let Some(values) =
                    literal_closed_values_from_param(call.parameters.get("levels"))
                {
                    fields.insert("/level".into(), ClosedSet::Text(values));
                }
            }
        }
        "jev.judge" => {
            fields.entry("/decision".into()).or_insert(ClosedSet::Bool);
        }
        _ => {}
    }
    ClosedJsonSchema { fields }
}

/// Closest unique candidate within a third of `name`'s length (at least one edit).
/// Returns `None` when two distinct candidates tie for the minimum distance so
/// machine-applicable typo fixes are only offered when unambiguous.
fn unambiguous_closest<'a>(
    name: &str,
    candidates: impl IntoIterator<Item = &'a str>,
) -> Option<&'a str> {
    let limit = (name.chars().count() / 3).max(1);
    let mut best: Option<(usize, &'a str)> = None;
    let mut tied = false;
    let mut seen = BTreeSet::new();
    for candidate in candidates {
        if candidate == name || !seen.insert(candidate) {
            continue;
        }
        let distance = suggest::distance(name, candidate);
        if distance > limit {
            continue;
        }
        match best {
            None => {
                best = Some((distance, candidate));
                tied = false;
            }
            Some((best_distance, _)) if distance < best_distance => {
                best = Some((distance, candidate));
                tied = false;
            }
            Some((best_distance, _)) if distance == best_distance => {
                tied = true;
            }
            Some(_) => {}
        }
    }
    (!tied)
        .then(|| best.map(|(_, candidate)| candidate))
        .flatten()
}

enum ClosedComparison<'a> {
    Text {
        name: &'a str,
        literal: &'a str,
        values: &'a [String],
    },
    Bool {
        name: &'a str,
        literal: bool,
    },
}

enum ConditionCheckOutcome {
    Diagnosed,
    ElseUnreachable { name: String, value_label: String },
    Ok,
}

fn match_closed_comparison<'a>(
    condition: &'a crate::ast::Condition,
    bindings: &'a BTreeMap<String, ClosedSet>,
) -> Option<ClosedComparison<'a>> {
    if !matches!(condition.operator, crate::ast::ConditionOperator::Equals) {
        return None;
    }
    match (&condition.left, &condition.right) {
        (Value::Reference(name), Value::String(literal))
        | (Value::String(literal), Value::Reference(name)) => match bindings.get(name)? {
            ClosedSet::Text(values) => Some(ClosedComparison::Text {
                name: name.as_str(),
                literal: literal.as_str(),
                values: values.as_slice(),
            }),
            ClosedSet::Bool => None,
        },
        (Value::Reference(name), Value::Bool(literal))
        | (Value::Bool(literal), Value::Reference(name)) => match bindings.get(name)? {
            ClosedSet::Bool => Some(ClosedComparison::Bool {
                name: name.as_str(),
                literal: *literal,
            }),
            ClosedSet::Text(_) => None,
        },
        _ => None,
    }
}

fn closed_key_for_condition(
    condition: &crate::ast::Condition,
    bindings: &BTreeMap<String, ClosedSet>,
) -> Option<(String, String)> {
    match match_closed_comparison(condition, bindings)? {
        ClosedComparison::Text {
            name,
            literal,
            values,
        } => values
            .iter()
            .any(|value| value == literal)
            .then(|| (name.to_owned(), literal.to_owned())),
        ClosedComparison::Bool { name, literal } => Some((
            name.to_owned(),
            if literal { "true" } else { "false" }.into(),
        )),
    }
}

fn find_literal_token_span(
    source: &str,
    line: usize,
    literal: &str,
    line_starts: &LineStarts,
) -> SourceSpan {
    let encoded = serde_json::to_string(literal).unwrap_or_default();
    let line_start = line_starts.start(line);
    source
        .get(line_start..)
        .and_then(|rest| rest.lines().next())
        .map(parser::strip_comment)
        .and_then(|text| {
            text.find(&encoded)
                .map(|offset| (line_start + offset, encoded.len()))
        })
        .map_or_else(
            || line_starts.span(source, line),
            |(start, length)| {
                line_starts.span_at(source, start, start + length, SpanPrecision::Token)
            },
        )
}

fn check_closed_set_condition(
    source: &str,
    line: usize,
    condition: &crate::ast::Condition,
    state: &ClosedSetState,
    line_starts: &LineStarts,
    diagnostics: &mut Vec<Diagnostic>,
) -> ConditionCheckOutcome {
    let Some(comparison) = match_closed_comparison(condition, &state.bindings) else {
        return ConditionCheckOutcome::Ok;
    };
    match comparison {
        ClosedComparison::Text {
            name,
            literal,
            values,
        } => {
            if !values.iter().any(|value| value == literal) {
                let span = find_literal_token_span(source, line, literal, line_starts);
                let fixes = if span.precision == SpanPrecision::Token {
                    unambiguous_closest(literal, values.iter().map(String::as_str))
                        .map(|candidate| {
                            SuggestedFix::replace(
                                format!("compare with {candidate:?}"),
                                span.clone(),
                                serde_json::to_string(candidate).unwrap_or_default(),
                            )
                        })
                        .into_iter()
                        .collect()
                } else {
                    Vec::new()
                };
                let listed = values
                    .iter()
                    .map(|value| format!("{value:?}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let outcome = if condition.negated {
                    "always matches"
                } else {
                    "never matches"
                };
                diagnostics.push(Diagnostic {
                    severity: DiagnosticSeverity::Error,
                    code: "check.literal_not_in_set".into(),
                    message: format!(
                        "{name:?} can only hold [{listed}]; {literal:?} is not one of them, so this comparison {outcome}"
                    ),
                    span,
                    fixes,
                    related: Vec::new(),
                });
                return ConditionCheckOutcome::Diagnosed;
            }
            if state
                .covered
                .get(name)
                .is_some_and(|set| set.contains(literal))
            {
                if !condition.negated {
                    diagnostics.push(Diagnostic {
                        severity: DiagnosticSeverity::Warning,
                        code: "lint.unreachable".into(),
                        message: format!(
                            "{name:?} was already matched against {literal:?} in an earlier branch; this branch is unreachable"
                        ),
                        span: line_starts.span(source, line),
                        fixes: Vec::new(),
                        related: Vec::new(),
                    });
                    return ConditionCheckOutcome::Diagnosed;
                }
                return ConditionCheckOutcome::ElseUnreachable {
                    name: name.to_owned(),
                    value_label: format!("{literal:?}"),
                };
            }
            ConditionCheckOutcome::Ok
        }
        ClosedComparison::Bool { name, literal } => {
            let key = if literal { "true" } else { "false" };
            if state.covered.get(name).is_some_and(|set| set.contains(key)) {
                if !condition.negated {
                    diagnostics.push(Diagnostic {
                        severity: DiagnosticSeverity::Warning,
                        code: "lint.unreachable".into(),
                        message: format!(
                            "{name:?} was already matched against {key} in an earlier branch; this branch is unreachable"
                        ),
                        span: line_starts.span(source, line),
                        fixes: Vec::new(),
                        related: Vec::new(),
                    });
                    return ConditionCheckOutcome::Diagnosed;
                }
                return ConditionCheckOutcome::ElseUnreachable {
                    name: name.to_owned(),
                    value_label: key.to_owned(),
                };
            }
            ConditionCheckOutcome::Ok
        }
    }
}

fn narrow_for_then(condition: &crate::ast::Condition, state: &mut ClosedSetState) {
    if !condition.negated {
        return;
    }
    if let Some((name, key)) = closed_key_for_condition(condition, &state.bindings) {
        state.covered.entry(name).or_default().insert(key);
    }
}

fn narrow_for_else(condition: &crate::ast::Condition, state: &mut ClosedSetState) {
    if condition.negated {
        return;
    }
    if let Some((name, key)) = closed_key_for_condition(condition, &state.bindings) {
        state.covered.entry(name).or_default().insert(key);
    }
}

fn exhausted_binding(state: &ClosedSetState) -> Option<(&str, &ClosedSet)> {
    state.covered.iter().find_map(|(name, handled)| {
        let declared = state.bindings.get(name)?;
        let covered_count = handled
            .iter()
            .filter(|key| declared.contains_key(key))
            .count();
        let total = declared.value_count();
        (total > 0 && covered_count >= total).then_some((name.as_str(), declared))
    })
}

fn step_binds_name(steps: &[Step], target: &str) -> bool {
    steps.iter().any(|step| {
        if step_bound_names(&step.kind).contains(&target) {
            return true;
        }
        match &step.kind {
            StepKind::TempScope { binding, .. }
            | StepKind::InspectJob { binding, .. }
            | StepKind::TaskGroup { binding, .. } => binding == target,
            StepKind::AwaitJob {
                status_binding,
                result_binding,
                ..
            } => {
                status_binding.as_deref() == Some(target)
                    || result_binding.as_deref() == Some(target)
            }
            _ => false,
        }
    })
}

/// Propagate closed string/boolean sets from model operations (`jev.classify`,
/// `jev.score`, `jev.judge`), `accept ... one of [...]` inputs, manifest output
/// `enum` / `enum_from_parameter` schemas, and `BindValue` aliases, then flag
/// impossible comparisons (`check.literal_not_in_set`) with unambiguous
/// closest-match fixes and duplicate/exhausted branches (`lint.unreachable`).
fn collect_closed_set_literal_lints(
    source: &str,
    inputs: &[InputDeclaration],
    steps: &[Step],
    registry: &Registry,
    line_starts: &LineStarts,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let mut state = ClosedSetState::default();
    state.seed_inputs(inputs);
    collect_closed_set_steps(
        source,
        steps,
        registry,
        &mut state,
        line_starts,
        diagnostics,
    );
}

fn collect_closed_set_steps(
    source: &str,
    steps: &[Step],
    registry: &Registry,
    state: &mut ClosedSetState,
    line_starts: &LineStarts,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let mut index = 0;
    while index < steps.len() {
        let step = &steps[index];
        match &step.kind {
            StepKind::If {
                condition,
                otherwise,
                end,
            } => {
                let outcome = check_closed_set_condition(
                    source,
                    step.line,
                    condition,
                    state,
                    line_starts,
                    diagnostics,
                );
                if *end > 1 && index + *end <= steps.len() {
                    let has_else = *otherwise >= 2 && *otherwise < *end;
                    let then_end = if has_else {
                        index + *otherwise - 1
                    } else {
                        index + *end - 1
                    };
                    let mut then_state = state.clone();
                    narrow_for_then(condition, &mut then_state);
                    if index + 1 < then_end {
                        collect_closed_set_steps(
                            source,
                            &steps[index + 1..then_end],
                            registry,
                            &mut then_state,
                            line_starts,
                            diagnostics,
                        );
                    }
                    if has_else {
                        let otherwise_step = &steps[index + *otherwise - 1];
                        let else_start = index + *otherwise;
                        let else_end = index + *end - 1;
                        let mut else_state = state.clone();
                        narrow_for_else(condition, &mut else_state);
                        if let ConditionCheckOutcome::ElseUnreachable { name, value_label } =
                            &outcome
                        {
                            diagnostics.push(Diagnostic {
                                severity: DiagnosticSeverity::Warning,
                                code: "lint.unreachable".into(),
                                message: format!(
                                    "{name:?} was already ruled out for {value_label} in an earlier branch; this otherwise branch is unreachable"
                                ),
                                span: line_starts.span(source, otherwise_step.line),
                                fixes: Vec::new(),
                                related: Vec::new(),
                            });
                        } else if let Some((exhausted_name, declared)) =
                            exhausted_binding(&else_state)
                        {
                            let first_else = steps.get(else_start);
                            let is_otherwise_if = first_else.is_some_and(|first| {
                                matches!(first.kind, StepKind::If { .. })
                                    && first.line == otherwise_step.line
                            });
                            let tests_exhausted_var = first_else.is_some_and(|first| {
                                let StepKind::If {
                                    condition: nested_condition,
                                    ..
                                } = &first.kind
                                else {
                                    return false;
                                };
                                first.line == otherwise_step.line
                                    && match_closed_comparison(
                                        nested_condition,
                                        &else_state.bindings,
                                    )
                                    .is_some_and(|cmp| {
                                        match cmp {
                                            ClosedComparison::Text { name, .. }
                                            | ClosedComparison::Bool { name, .. } => {
                                                name == exhausted_name
                                            }
                                        }
                                    })
                            });
                            if !is_otherwise_if || !tests_exhausted_var {
                                let branch_kind = if is_otherwise_if {
                                    "otherwise if"
                                } else {
                                    "otherwise"
                                };
                                diagnostics.push(Diagnostic {
                                    severity: DiagnosticSeverity::Warning,
                                    code: "lint.unreachable".into(),
                                    message: format!(
                                        "all declared values of {exhausted_name:?} ({}) were already handled in earlier branches; this {branch_kind} branch is unreachable",
                                        declared.formatted_list()
                                    ),
                                    span: line_starts.span(source, otherwise_step.line),
                                    fixes: Vec::new(),
                                    related: Vec::new(),
                                });
                            }
                        }
                        if else_start < else_end {
                            collect_closed_set_steps(
                                source,
                                &steps[else_start..else_end],
                                registry,
                                &mut else_state,
                                line_starts,
                                diagnostics,
                            );
                        }
                    }
                    for body_step in &steps[index + 1..index + *end - 1] {
                        state.invalidate_step_bindings(&body_step.kind);
                    }
                    state.pipeline_schema = None;
                    index += *end;
                } else {
                    index += 1;
                }
            }
            StepKind::IfCommand { otherwise, end, .. } => {
                if *end > 1 && index + *end <= steps.len() {
                    let has_else = *otherwise >= 2 && *otherwise < *end;
                    let then_end = if has_else {
                        index + *otherwise - 1
                    } else {
                        index + *end - 1
                    };
                    let mut then_state = state.clone();
                    if index + 1 < then_end {
                        collect_closed_set_steps(
                            source,
                            &steps[index + 1..then_end],
                            registry,
                            &mut then_state,
                            line_starts,
                            diagnostics,
                        );
                    }
                    if has_else {
                        let else_start = index + *otherwise;
                        let else_end = index + *end - 1;
                        let mut else_state = state.clone();
                        if else_start < else_end {
                            collect_closed_set_steps(
                                source,
                                &steps[else_start..else_end],
                                registry,
                                &mut else_state,
                                line_starts,
                                diagnostics,
                            );
                        }
                    }
                    for body_step in &steps[index + 1..index + *end - 1] {
                        state.invalidate_step_bindings(&body_step.kind);
                    }
                    state.pipeline_schema = None;
                    index += *end;
                } else {
                    index += 1;
                }
            }
            StepKind::Loop { kind, end } => {
                if *end > 1 && index + *end <= steps.len() {
                    let body = &steps[index + 1..index + *end - 1];
                    if let crate::ast::LoopKind::While { condition } = kind {
                        let rebound_in_loop = match_closed_comparison(condition, &state.bindings)
                            .is_some_and(|cmp| {
                                let name = match cmp {
                                    ClosedComparison::Text { name, .. }
                                    | ClosedComparison::Bool { name, .. } => name,
                                };
                                step_binds_name(body, name)
                            });
                        if !rebound_in_loop {
                            check_closed_set_condition(
                                source,
                                step.line,
                                condition,
                                state,
                                line_starts,
                                diagnostics,
                            );
                        }
                    }
                    let mut body_state = state.clone();
                    if let crate::ast::LoopKind::ForEach { binding, .. } = kind {
                        body_state.invalidate(binding);
                    }
                    for body_step in body {
                        for name in step_bound_names(&body_step.kind) {
                            body_state.covered.remove(name);
                        }
                    }
                    collect_closed_set_steps(
                        source,
                        body,
                        registry,
                        &mut body_state,
                        line_starts,
                        diagnostics,
                    );
                    for body_step in body {
                        state.invalidate_step_bindings(&body_step.kind);
                    }
                    state.pipeline_schema = None;
                    index += *end;
                } else {
                    index += 1;
                }
            }
            StepKind::CallProgram { inputs, end, .. } => {
                if *end > 1 && index + *end <= steps.len() {
                    let mut inner_state = ClosedSetState::default();
                    inner_state.seed_inputs(inputs);
                    collect_closed_set_steps(
                        source,
                        &steps[index + 1..index + *end - 1],
                        registry,
                        &mut inner_state,
                        line_starts,
                        diagnostics,
                    );
                    state.invalidate_step_bindings(&step.kind);
                    state.pipeline_schema = None;
                    index += *end;
                } else {
                    state.invalidate_step_bindings(&step.kind);
                    state.pipeline_schema = None;
                    index += 1;
                }
            }
            StepKind::Try {
                catch,
                finally,
                end,
            } => {
                if *end > 1 && index + *end <= steps.len() {
                    let finish = index + *end - 1;
                    let try_end = (*catch)
                        .into_iter()
                        .chain(*finally)
                        .filter(|offset| *offset < *end)
                        .min()
                        .map_or(finish, |offset| index + offset);
                    if index + 1 < try_end {
                        let mut try_state = state.clone();
                        collect_closed_set_steps(
                            source,
                            &steps[index + 1..try_end],
                            registry,
                            &mut try_state,
                            line_starts,
                            diagnostics,
                        );
                    }
                    if let Some(catch_offset) = (*catch).filter(|offset| *offset < *end) {
                        let catch_start = index + catch_offset + 1;
                        let catch_end = (*finally)
                            .filter(|offset| *offset > catch_offset && *offset < *end)
                            .map_or(finish, |offset| index + offset);
                        let mut catch_state = state.clone();
                        if let StepKind::Catch { binding, .. } = &steps[index + catch_offset].kind {
                            catch_state.invalidate(binding);
                        }
                        if catch_start < catch_end {
                            collect_closed_set_steps(
                                source,
                                &steps[catch_start..catch_end],
                                registry,
                                &mut catch_state,
                                line_starts,
                                diagnostics,
                            );
                        }
                    }
                    if let Some(finally_offset) = (*finally).filter(|offset| *offset < *end) {
                        let finally_start = index + finally_offset + 1;
                        if finally_start < finish {
                            let mut finally_state = state.clone();
                            collect_closed_set_steps(
                                source,
                                &steps[finally_start..finish],
                                registry,
                                &mut finally_state,
                                line_starts,
                                diagnostics,
                            );
                        }
                    }
                    for body_step in &steps[index + 1..finish] {
                        state.invalidate_step_bindings(&body_step.kind);
                    }
                    state.pipeline_schema = None;
                    index += *end;
                } else {
                    index += 1;
                }
            }
            StepKind::TempScope { binding, end, .. } => {
                if *end > 1 && index + *end <= steps.len() {
                    let body = &steps[index + 1..index + *end - 1];
                    let mut body_state = state.clone();
                    body_state.invalidate(binding);
                    collect_closed_set_steps(
                        source,
                        body,
                        registry,
                        &mut body_state,
                        line_starts,
                        diagnostics,
                    );
                    for body_step in body {
                        state.invalidate_step_bindings(&body_step.kind);
                    }
                    state.invalidate(binding);
                    state.pipeline_schema = None;
                    index += *end;
                } else {
                    index += 1;
                }
            }
            StepKind::Invoke { call, .. } => {
                let schema = closed_schema_for_call(call, registry);
                state.invalidate_step_bindings(&step.kind);
                if !schema.fields.is_empty() {
                    if let Some(binding) = &call.binding {
                        state.parsed_schemas.insert(binding.clone(), schema.clone());
                    }
                    state.pipeline_schema = Some(schema);
                } else {
                    state.pipeline_schema = None;
                }
                index += 1;
            }
            StepKind::ParseJson { binding } => {
                let taken = state.pipeline_schema.take();
                state.invalidate(binding);
                if let Some(schema) = taken {
                    state.parsed_schemas.insert(binding.clone(), schema);
                }
                index += 1;
            }
            StepKind::TakeJson {
                pointer,
                source: Value::Reference(source_name),
                kind: take_kind,
                binding,
            } => {
                let mut derived_set = None;
                let mut derived_schema = None;
                if let (Some(schema), Some(canonical)) = (
                    state.parsed_schemas.get(source_name),
                    canonical_json_pointer(pointer),
                ) {
                    if let Some(set) = schema.fields.get(&canonical) {
                        derived_set = match (set, take_kind) {
                            (ClosedSet::Text(values), crate::ast::InputType::Text) => {
                                Some(ClosedSet::Text(values.clone()))
                            }
                            (ClosedSet::Bool, crate::ast::InputType::Text) => {
                                Some(ClosedSet::Text(vec!["true".into(), "false".into()]))
                            }
                            (ClosedSet::Bool, crate::ast::InputType::Boolean) => {
                                Some(ClosedSet::Bool)
                            }
                            _ => None,
                        };
                    } else if *take_kind == crate::ast::InputType::Json {
                        let prefix = if canonical.is_empty() {
                            String::new()
                        } else {
                            format!("{canonical}/")
                        };
                        let mut fields = BTreeMap::new();
                        for (field_pointer, field_set) in &schema.fields {
                            if let Some(rest) = field_pointer.strip_prefix(&prefix) {
                                let next_pointer = if canonical.is_empty() {
                                    rest.to_owned()
                                } else {
                                    format!("/{rest}")
                                };
                                fields.insert(next_pointer, field_set.clone());
                            }
                        }
                        if !fields.is_empty() {
                            derived_schema = Some(ClosedJsonSchema { fields });
                        }
                    }
                }
                state.invalidate(binding);
                if let Some(set) = derived_set {
                    state.bindings.insert(binding.clone(), set);
                }
                if let Some(schema) = derived_schema {
                    state.parsed_schemas.insert(binding.clone(), schema);
                }
                index += 1;
            }
            StepKind::BindValue {
                source: value_source,
                binding,
            } => {
                let (copied_set, copied_schema) = match value_source {
                    Value::Reference(source_name) => (
                        state.bindings.get(source_name).cloned(),
                        state.parsed_schemas.get(source_name).cloned(),
                    ),
                    _ => (None, None),
                };
                state.invalidate(binding);
                if let Some(set) = copied_set {
                    state.bindings.insert(binding.clone(), set);
                }
                if let Some(schema) = copied_schema {
                    state.parsed_schemas.insert(binding.clone(), schema);
                }
                state.pipeline_schema = None;
                index += 1;
            }
            StepKind::TakeJsonDynamic { binding, .. } => {
                state.invalidate(binding);
                index += 1;
            }
            StepKind::Otherwise { .. }
            | StepKind::EndIf
            | StepKind::EndLoop { .. }
            | StepKind::EndCall
            | StepKind::Catch { .. }
            | StepKind::Finally
            | StepKind::EndTry
            | StepKind::EndTempScope { .. } => {
                index += 1;
            }
            _ => {
                state.invalidate_step_bindings(&step.kind);
                state.pipeline_schema = None;
                index += 1;
            }
        }
    }
}

fn known_value_type(
    value: &Value,
    known_types: &BTreeMap<String, OutputType>,
) -> Option<OutputType> {
    match value {
        Value::Reference(name) => known_types.get(name).copied(),
        // Native text parameters and runtime text-list bindings cannot carry
        // NUL. Keep NUL-containing strings on the JSON side of the boundary,
        // including when they are first captured into a list binding.
        Value::String(text) if text.contains('\0') => Some(OutputType::Json),
        Value::String(_) => Some(OutputType::Text),
        Value::Integer(_) => Some(OutputType::Integer),
        Value::Number(number) if number.as_i64().is_some() => Some(OutputType::Integer),
        Value::Number(number) if number.as_u64().is_some() => Some(OutputType::UnsignedInteger),
        Value::Number(_) => Some(OutputType::Number),
        Value::Bool(_) => Some(OutputType::Boolean),
        Value::List(_) => Some(OutputType::List),
        Value::Null | Value::Record(_) => Some(OutputType::Json),
    }
}

fn known_list_item_type(
    value: &Value,
    known_types: &BTreeMap<String, OutputType>,
    list_item_types: &BTreeMap<String, OutputType>,
) -> Option<OutputType> {
    match value {
        Value::Reference(name) => list_item_types.get(name).copied().or_else(|| {
            (known_types.get(name) == Some(&OutputType::Json)).then_some(OutputType::Json)
        }),
        Value::List(items) => {
            if items.is_empty() {
                return Some(OutputType::Json);
            }
            let Some(kinds) = items
                .iter()
                .map(|item| known_value_type(item, known_types))
                .collect::<Option<Vec<_>>>()
            else {
                return Some(OutputType::Json);
            };
            let first = kinds[0];
            Some(if kinds.iter().all(|kind| *kind == first) {
                first
            } else {
                OutputType::Json
            })
        }
        _ => None,
    }
}

/// Runtime list outputs retain precise item types for text and integer lists.
/// Other homogeneous JSON arrays remain conservatively JSON.
fn runtime_list_item_type(kind: OutputType) -> OutputType {
    match kind {
        OutputType::Path => OutputType::Text,
        OutputType::Text
        | OutputType::Integer
        | OutputType::UnsignedInteger
        | OutputType::Usize => kind,
        _ => OutputType::Json,
    }
}

/// Match the runtime's scalar type for a JSON-valued applet result.
fn runtime_json_item_type(kind: OutputType) -> OutputType {
    match kind {
        OutputType::Number | OutputType::List | OutputType::Record => OutputType::Json,
        other => other,
    }
}

/// Match `runtime::loops::element_type`: text, integer, and boolean arrays
/// retain scalar precision; mixed, floating-point, and nested arrays are JSON
/// values. Empty literals have no statically usable item type.
fn known_for_each_item_type(
    value: &Value,
    known_types: &BTreeMap<String, OutputType>,
    list_item_types: &BTreeMap<String, OutputType>,
) -> Option<OutputType> {
    let item_kind = |item: &Value| match item {
        Value::String(text) if !text.contains('\0') => OutputType::Text,
        Value::String(_) => OutputType::Json,
        Value::Integer(_) => OutputType::Integer,
        Value::Number(number) if number.as_i64().is_some() => OutputType::Integer,
        Value::Number(number) if number.as_u64().is_some() => OutputType::UnsignedInteger,
        Value::Bool(_) => OutputType::Boolean,
        Value::Reference(name) => match known_types.get(name).copied() {
            Some(OutputType::Text) => OutputType::Text,
            Some(OutputType::Integer) => OutputType::Integer,
            Some(OutputType::UnsignedInteger) => OutputType::UnsignedInteger,
            Some(OutputType::Usize) => OutputType::Usize,
            Some(OutputType::Boolean) => OutputType::Boolean,
            None => OutputType::Text,
            _ => OutputType::Json,
        },
        _ => OutputType::Json,
    };
    match value {
        Value::Reference(name) => list_item_types
            .get(name)
            .copied()
            .map(runtime_list_item_type)
            .or_else(|| {
                (known_types.get(name) == Some(&OutputType::Json)).then_some(OutputType::Json)
            }),
        Value::List(items) if items.is_empty() => None,
        Value::List(items) => {
            let first = item_kind(&items[0]);
            Some(if items.iter().all(|item| item_kind(item) == first) {
                first
            } else {
                OutputType::Json
            })
        }
        _ => None,
    }
}

#[derive(Clone, Default)]
struct InferredTypeScope {
    known_types: BTreeMap<String, OutputType>,
    list_item_types: BTreeMap<String, OutputType>,
}

#[derive(Clone)]
struct CallTypeScope {
    scope: InferredTypeScope,
    inside_loop: bool,
}

/// Infer call-site types while walking the flattened AST with lexical loop
/// scopes. Loop-local bindings and types are discarded after the body.
fn collect_scoped_call_types(
    steps: &[Step],
    registry: &Registry,
    scope: &mut InferredTypeScope,
    calls: &mut HashMap<usize, CallTypeScope>,
    inside_loop: bool,
) {
    let mut index = 0;
    while index < steps.len() {
        let step = &steps[index];
        match &step.kind {
            StepKind::Loop { kind, end } => {
                if let crate::ast::LoopKind::WhileCommand { call, .. } = kind {
                    calls.insert(
                        call as *const Invocation as usize,
                        CallTypeScope {
                            scope: scope.clone(),
                            inside_loop,
                        },
                    );
                }
                let finish = index.saturating_add(*end);
                if finish > index + 1 && finish <= steps.len() {
                    let mut body_scope = scope.clone();
                    if let crate::ast::LoopKind::ForEach { binding, values } = kind {
                        if let Some(kind) = known_for_each_item_type(
                            values,
                            &body_scope.known_types,
                            &body_scope.list_item_types,
                        ) {
                            body_scope.known_types.insert(binding.clone(), kind);
                        } else {
                            body_scope.known_types.remove(binding);
                        }
                        body_scope.list_item_types.remove(binding);
                    }
                    collect_scoped_call_types(
                        &steps[index + 1..finish - 1],
                        registry,
                        &mut body_scope,
                        calls,
                        true,
                    );
                    index = finish;
                    continue;
                }
            }
            StepKind::Invoke { call, .. } => {
                calls.insert(
                    call as *const Invocation as usize,
                    CallTypeScope {
                        scope: scope.clone(),
                        inside_loop,
                    },
                );
                infer_call_output_type(call, registry, scope);
                if let Some(binding) = &call.status_binding {
                    set_scoped_binding_type(scope, binding, OutputType::Integer);
                }
                if let Some(binding) = &call.result_binding {
                    set_scoped_binding_type(scope, binding, OutputType::Json);
                }
            }
            StepKind::IfCommand { call, .. } => {
                calls.insert(
                    call as *const Invocation as usize,
                    CallTypeScope {
                        scope: scope.clone(),
                        inside_loop,
                    },
                );
            }
            StepKind::TaskGroup {
                binding,
                tasks,
                each,
                ..
            } => {
                let mut task_scope = scope.clone();
                let task_inside_loop = each.is_some();
                if let Some(each) = each {
                    if let Some(kind) = known_for_each_item_type(
                        &each.values,
                        &task_scope.known_types,
                        &task_scope.list_item_types,
                    ) {
                        task_scope.known_types.insert(each.binding.clone(), kind);
                    } else {
                        task_scope.known_types.remove(&each.binding);
                    }
                    task_scope.list_item_types.remove(&each.binding);
                }
                for task in tasks {
                    calls.insert(
                        task as *const Invocation as usize,
                        CallTypeScope {
                            scope: task_scope.clone(),
                            inside_loop: inside_loop || task_inside_loop,
                        },
                    );
                    if !task_inside_loop {
                        infer_call_output_type(task, registry, scope);
                    }
                }
                set_scoped_binding_type(scope, binding, OutputType::Json);
            }
            StepKind::BindValue { source, binding } => {
                if let Some(kind) = known_value_type(source, &scope.known_types) {
                    scope.known_types.insert(binding.clone(), kind);
                    if let Value::Reference(name) = source {
                        if let Some(item_kind) = scope.list_item_types.get(name).copied() {
                            scope.list_item_types.insert(binding.clone(), item_kind);
                        }
                    } else if let Some(item_kind) =
                        known_list_item_type(source, &scope.known_types, &scope.list_item_types)
                    {
                        scope.list_item_types.insert(binding.clone(), item_kind);
                    }
                } else {
                    scope.known_types.remove(binding);
                    scope.list_item_types.remove(binding);
                }
            }
            StepKind::Read { binding, .. }
            | StepKind::ReadStdin { binding }
            | StepKind::ReadCallInput { binding } => {
                if let Some(binding) = binding {
                    set_scoped_binding_type(scope, binding, OutputType::Text);
                }
            }
            StepKind::TempScope { binding, .. } => {
                set_scoped_binding_type(scope, binding, OutputType::Text);
            }
            StepKind::ParseJson { binding }
            | StepKind::Catch { binding, .. }
            | StepKind::InspectJob { binding, .. } => {
                set_scoped_binding_type(scope, binding, OutputType::Json);
            }
            StepKind::TakeJson { kind, binding, .. }
            | StepKind::TakeJsonDynamic { kind, binding, .. } => {
                set_scoped_binding_type(scope, binding, output_type_for_input(*kind));
            }
            StepKind::CaptureBytes { binding } => {
                set_scoped_binding_type(scope, binding, OutputType::Bytes);
            }
            StepKind::AwaitJob {
                status_binding,
                result_binding,
                ..
            } => {
                if let Some(binding) = status_binding {
                    set_scoped_binding_type(scope, binding, OutputType::Integer);
                }
                if let Some(binding) = result_binding {
                    set_scoped_binding_type(scope, binding, OutputType::Json);
                }
            }
            StepKind::CallProgram { call, .. } => {
                if let Some(binding) = &call.binding {
                    set_scoped_binding_type(scope, binding, OutputType::Text);
                }
            }
            _ => {}
        }
        index += 1;
    }
}

fn set_scoped_binding_type(scope: &mut InferredTypeScope, binding: &str, kind: OutputType) {
    scope.known_types.insert(binding.to_owned(), kind);
    scope.list_item_types.remove(binding);
}

fn output_type_for_input(kind: crate::ast::InputType) -> OutputType {
    match kind {
        crate::ast::InputType::Never => OutputType::Json,
        crate::ast::InputType::Text
        | crate::ast::InputType::Path
        | crate::ast::InputType::File
        | crate::ast::InputType::Directory => OutputType::Text,
        crate::ast::InputType::Integer => OutputType::Integer,
        crate::ast::InputType::UnsignedInteger => OutputType::UnsignedInteger,
        crate::ast::InputType::Usize => OutputType::Usize,
        crate::ast::InputType::Boolean => OutputType::Boolean,
        crate::ast::InputType::TextList
        | crate::ast::InputType::IntegerList
        | crate::ast::InputType::UnsignedIntegerList
        | crate::ast::InputType::UsizeList
        | crate::ast::InputType::JsonList => OutputType::List,
        crate::ast::InputType::Json => OutputType::Json,
        crate::ast::InputType::Bytes => OutputType::Bytes,
    }
}

fn infer_call_output_type(call: &Invocation, registry: &Registry, scope: &mut InferredTypeScope) {
    let Some(binding) = &call.binding else {
        return;
    };
    let Ok(manifest) = registry.resolve_call(call) else {
        return;
    };
    let output = manifest
        .execution_contract()
        .and_then(|contract| contract.output.as_ref());
    if let Some(output) = output {
        if output.kind == OutputType::List {
            if let Some(items) = output.items.as_deref() {
                scope
                    .list_item_types
                    .insert(binding.clone(), runtime_list_item_type(items.kind));
            } else {
                scope.list_item_types.remove(binding);
            }
        } else {
            scope.list_item_types.remove(binding);
        }
        if let Some(parameter) = output.same_as_parameter.as_deref() {
            if let Some(value) = call.parameters.get(parameter) {
                if let Some(item_kind) =
                    known_list_item_type(value, &scope.known_types, &scope.list_item_types)
                {
                    if output.kind == OutputType::List {
                        scope
                            .list_item_types
                            .insert(binding.clone(), runtime_list_item_type(item_kind));
                    } else {
                        scope
                            .known_types
                            .insert(binding.clone(), runtime_json_item_type(item_kind));
                    }
                }
            }
        }
    }
    if output.is_some() {
        if let Some(kind) = manifest_output_type(manifest) {
            scope.known_types.insert(binding.clone(), kind);
        }
    }
}

fn collect_loop_scoped_lines(steps: &[Step], lines: &mut BTreeSet<usize>) {
    let mut index = 0;
    while index < steps.len() {
        let StepKind::Loop { end, .. } = &steps[index].kind else {
            index += 1;
            continue;
        };
        let finish = index.saturating_add(*end);
        if finish <= index + 1 || finish > steps.len() {
            index += 1;
            continue;
        }
        let body = &steps[index + 1..finish - 1];
        lines.extend(body.iter().map(|step| step.line));
        collect_loop_scoped_lines(body, lines);
        index = finish;
    }
}

fn compatible_value_types(left: OutputType, right: OutputType) -> bool {
    left == right
        || matches!(
            (left, right),
            (
                OutputType::Integer | OutputType::UnsignedInteger | OutputType::Usize,
                OutputType::Number,
            ) | (
                OutputType::Number,
                OutputType::Integer | OutputType::UnsignedInteger | OutputType::Usize,
            )
        )
}

fn add_call_bindings(call: &Invocation, known_names: &mut BTreeSet<String>) {
    known_names.extend(call.binding.iter().cloned());
    known_names.extend(call.status_binding.iter().cloned());
    known_names.extend(call.result_binding.iter().cloned());
}

fn collect_undefined_references(
    source: &str,
    line: usize,
    value: &Value,
    known_names: &BTreeSet<String>,
    line_starts: &LineStarts,
    diagnostics: &mut Vec<Diagnostic>,
) {
    match value {
        Value::Reference(name) if !known_names.contains(name) => {
            let Some(span) = line_words_from_start(source, line_starts.start(line))
                .into_iter()
                .find(|word| !word.3 && word.0 == *name)
                .map(|word| line_starts.span_at(source, word.1, word.2, SpanPrecision::Token))
            else {
                return;
            };
            let diagnostic = if matches!(name.as_str(), "args" | "argv") {
                let mut diagnostic = Diagnostic::error(
                    "parse.foreign.arguments",
                    format!(
                        "`{name}` is not a built-in binding in Execute; declare `accept {name} as list of text from arguments` at the top of the program"
                    ),
                    span.clone(),
                );
                if let Some(insert_offset) = foreign_arguments_insert_offset(source, line) {
                    let declaration = format!("accept {name} as list of text from arguments\n");
                    if let (Some(prefix), Some(suffix)) =
                        (source.get(..insert_offset), source.get(insert_offset..))
                    {
                        let whole = format!("{prefix}{declaration}{suffix}");
                        if parser::parse(&whole).is_ok() {
                            let insert_span = line_starts.span_at(
                                source,
                                insert_offset,
                                insert_offset,
                                SpanPrecision::Token,
                            );
                            diagnostic.fixes.push(SuggestedFix::replace(
                                format!("declare `{name}` with `from arguments`"),
                                insert_span,
                                declaration,
                            ));
                        }
                    }
                }
                diagnostic
            } else {
                let mut diagnostic = Diagnostic::error(
                    "check.undefined_name",
                    format!("undefined result {name:?}"),
                    span.clone(),
                );
                if let Some(suggestion) =
                    suggest::closest(name, known_names.iter().map(String::as_str))
                {
                    diagnostic
                        .message
                        .push_str(&format!("; did you mean {suggestion:?}?"));
                    diagnostic.fixes.push(SuggestedFix::replace(
                        format!("replace {name:?} with {suggestion:?}"),
                        span,
                        suggestion,
                    ));
                }
                diagnostic
            };
            diagnostics.push(diagnostic);
        }
        Value::List(values) => {
            for value in values {
                collect_undefined_references(
                    source,
                    line,
                    value,
                    known_names,
                    line_starts,
                    diagnostics,
                );
            }
        }
        Value::Record(values) => {
            for value in values.values() {
                collect_undefined_references(
                    source,
                    line,
                    value,
                    known_names,
                    line_starts,
                    diagnostics,
                );
            }
        }
        _ => {}
    }
}

/// An unknown applet phrase, with at most one repair. Priority: a misspelled
/// statement keyword, then a near applet name, then quoting the phrase as a direct
/// executable. The quote repair needs a phrase of plain words and nothing else on
/// the line, so its replacement is exact.
fn unknown_applet_diagnostic(
    source: &str,
    line: usize,
    call: &Invocation,
    span: SourceSpan,
    registry: &Registry,
    line_starts: &LineStarts,
    applet_suggestions: &mut BTreeMap<String, Option<String>>,
) -> Diagnostic {
    let phrase = call.operation.as_str();
    let words = phrase.split_whitespace().collect::<Vec<_>>();
    let token = span.precision == SpanPrecision::Token;
    let mut message = format!(
        "unknown applet {phrase:?}; use a declared applet name or quote a direct executable"
    );
    let mut fix = None;

    if let (true, Some(first)) = (words.len() > 1 && token, words.first()) {
        if let Some(keyword) = suggest::keyword_for(first) {
            if source[span.start_byte..].starts_with(first) {
                let first_span = line_starts.span_at(
                    source,
                    span.start_byte,
                    span.start_byte + first.len(),
                    SpanPrecision::Token,
                );
                message = format!(
                    "unknown applet {phrase:?}; did you mean the statement keyword {keyword:?}?"
                );
                fix = Some(SuggestedFix::replace(
                    format!("replace {first:?} with {keyword:?}"),
                    first_span,
                    keyword,
                ));
            }
        }
    }

    if fix.is_none() && token {
        let suggestion = applet_suggestions
            .entry(phrase.to_owned())
            .or_insert_with(|| suggest::closest(phrase, registry.applet_names()).map(str::to_owned))
            .clone();
        if let Some(name) = suggestion {
            message = format!("unknown applet {phrase:?}; did you mean {name:?}?");
            fix = Some(SuggestedFix::replace(
                format!("use applet {name:?}"),
                span.clone(),
                name,
            ));
        }
    }

    if fix.is_none() && token {
        let rest = source[span.end_byte..].split('\n').next().unwrap_or("");
        let is_foreign_assignment_head = matches!(words.first(), Some(&"set" | &"let"))
            && (phrase.contains('=') || words.get(2) == Some(&"to"));
        let plain = source[span.start_byte..span.end_byte] == *phrase
            && !phrase.contains(['"', '\\', '='])
            && !is_foreign_assignment_head
            && parser::strip_comment(rest).trim().is_empty();
        if let (true, Some(executable)) = (plain, words.first()) {
            let mut replacement = format!("\"{executable}\"");
            if words.len() > 1 {
                let arguments = words[1..]
                    .iter()
                    .map(|word| format!("\"{word}\""))
                    .collect::<Vec<_>>()
                    .join(", ");
                replacement.push_str(&format!(" with arguments [{arguments}]"));
            }
            let at_statement_start = source[line_starts.start(line)..span.start_byte]
                .trim()
                .is_empty();
            if at_statement_start {
                replacement = format!("run {replacement}");
            }
            message = format!(
                "unknown applet {phrase:?}; to run it as an executable, quote its name: {replacement}"
            );
            fix = Some(SuggestedFix::replace(
                format!("quote {executable:?} as a direct executable"),
                span.clone(),
                replacement,
            ));
        }
    }

    let mut diagnostic = Diagnostic::error("applet.unknown", message, span);
    diagnostic.fixes.extend(fix);
    diagnostic
}

fn collect_calls<'a>(steps: &'a [Step], calls: &mut Vec<(usize, &'a Invocation)>) {
    for step in steps {
        match &step.kind {
            StepKind::Invoke { call, .. } => calls.push((step.line, call)),
            StepKind::CallProgram { .. } => {}
            StepKind::TaskGroup { tasks, .. } => {
                calls.extend(tasks.iter().map(|call| (step.line, call)));
            }
            StepKind::SpawnJob { stages, .. } => {
                calls.extend(stages.iter().map(|stage| (stage.line, &stage.call)));
            }
            StepKind::IfCommand { call, .. }
            | StepKind::Loop {
                kind: crate::ast::LoopKind::WhileCommand { call, .. },
                ..
            } => calls.push((step.line, call)),
            _ => {}
        }
    }
}

fn collect_file_calls<'a>(steps: &'a [Step], calls: &mut Vec<(usize, &'a Invocation)>) {
    for step in steps {
        match &step.kind {
            StepKind::CallProgram { call, .. } => calls.push((step.line, call)),
            StepKind::TaskGroup { tasks, .. } => {
                calls.extend(tasks.iter().map(|call| (step.line, call)))
            }
            _ => {}
        }
    }
}

fn validate_call(
    source: &str,
    line: usize,
    call: &Invocation,
    manifest: &Manifest,
    known_types: &BTreeMap<String, OutputType>,
    line_starts: &LineStarts,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let description = manifest.contract();
    let properties = description
        .pointer("/parameters_schema/properties")
        .and_then(JsonValue::as_object)
        .cloned()
        .unwrap_or_default();
    let required = description
        .pointer("/parameters_schema/required")
        .and_then(JsonValue::as_array)
        .into_iter()
        .flatten()
        .filter_map(JsonValue::as_str)
        .collect::<BTreeSet<_>>();

    for (name, value) in &call.parameters {
        let Some(schema) = properties.get(name) else {
            let span = find_parameter_span_at(source, line, name, line_starts)
                .unwrap_or_else(|| line_starts.span(source, line));
            let mut diagnostic = Diagnostic::error(
                "applet.parameter.unknown",
                format!("applet {:?} has no parameter {name:?}", manifest.name),
                span.clone(),
            );
            if let Some(suggestion) = suggest::closest(
                name,
                properties
                    .keys()
                    .map(String::as_str)
                    .filter(|candidate| !call.parameters.contains_key(*candidate)),
            ) {
                diagnostic
                    .message
                    .push_str(&format!("; did you mean {suggestion:?}?"));
                if span.precision == SpanPrecision::Token {
                    diagnostic.fixes.push(SuggestedFix::replace(
                        format!("rename parameter {name:?} to {suggestion:?}"),
                        span,
                        suggestion,
                    ));
                }
            }
            diagnostics.push(diagnostic);
            continue;
        };
        if let Value::Reference(reference) = value {
            if let Some(kind) = known_types.get(reference) {
                if !output_type_matches_parameter(*kind, schema) {
                    diagnostics.push(Diagnostic::error(
                        "applet.parameter.type",
                        format!(
                            "parameter {name:?} of applet {:?} expects {}, but result {reference:?} is {}",
                            manifest.name,
                            schema_type(schema),
                            output_type_name(*kind),
                        ),
                        parameter_value_span_at(source, line, name, line_starts)
                            .unwrap_or_else(|| line_starts.span(source, line)),
                    ));
                }
            }
        } else if !value_matches_schema_with_types(value, schema, known_types) {
            diagnostics.push(Diagnostic::error(
                "applet.parameter.type",
                format!(
                    "parameter {name:?} of applet {:?} expects {}, but this value has type {}",
                    manifest.name,
                    schema_type(schema),
                    value_type(value),
                ),
                parameter_value_span_at(source, line, name, line_starts)
                    .unwrap_or_else(|| line_starts.span(source, line)),
            ));
        }
    }

    // Mirror model-helper extraction validation only when the effective argv
    // template selects `extract` and maps a parameter directly after `--schema`.
    // Direct process calls and references remain runtime-validated.
    let schema_parameter = (!call.direct)
        .then(|| manifest.execute_model_extract_schema_parameter())
        .flatten();
    if let Some(schema_parameter) = schema_parameter {
        if let Some(Value::String(schema_text)) = call.parameters.get(schema_parameter) {
            let validation = crate::model_schema::parse_unique_json(schema_text.as_bytes())
                .and_then(|schema| crate::model_schema::validate_schema_definition(&schema));
            if let Err(error) = validation {
                diagnostics.push(Diagnostic::error(
                    "applet.parameter.constraint",
                    format!(
                        "parameter {schema_parameter:?} of applet {:?} contains an invalid llm.extract schema: {error}",
                        manifest.name
                    ),
                    parameter_value_span_at(source, line, schema_parameter, line_starts)
                        .unwrap_or_else(|| line_starts.span(source, line)),
                ));
            }
        }
    }

    validate_json_pointer_literals(source, line, call, manifest, line_starts, diagnostics);

    let dispatches_wait_until = (manifest.execution_backend() == AppletBackend::InProcess
        && manifest.name_for(call) == "wait.until")
        || manifest.execute_applet_operation() == Some("wait.until");
    if dispatches_wait_until
        && matches!(call.parameters.get("probe"), Some(Value::String(probe)) if probe == "tcp_port_open")
    {
        if let Some(Value::String(host)) = call.parameters.get("host") {
            if let Ok(ip) = host.parse::<IpAddr>() {
                if !ip.to_canonical().is_loopback() {
                    diagnostics.push(Diagnostic::error(
                        "applet.parameter.constraint",
                        "parameter \"host\" of applet \"wait.until\" must be a loopback IP address for probe \"tcp_port_open\"",
                        parameter_value_span_at(source, line, "host", line_starts)
                            .unwrap_or_else(|| line_starts.span(source, line)),
                    ));
                }
            }
        }
    }

    let dispatches_time_format = (manifest.execution_backend() == AppletBackend::InProcess
        && manifest.name_for(call) == "time.format")
        || manifest.execute_applet_operation() == Some("time.format");
    if dispatches_time_format {
        if let Some(Value::String(zone)) = call.parameters.get("zone") {
            if !crate::applets::valid_time_zone(zone) {
                diagnostics.push(Diagnostic::error(
                    "applet.parameter.constraint",
                    "parameter \"zone\" of applet \"time.format\" must be \"utc\", \"local\", or a valid signed offset in seconds",
                    parameter_value_span_at(source, line, "zone", line_starts)
                        .unwrap_or_else(|| line_starts.span(source, line)),
                ));
            }
        }
    }

    for name in required {
        if !call.parameters.contains_key(name) {
            diagnostics.push(Diagnostic::error(
                "applet.parameter.required",
                format!("applet {:?} requires parameter {name:?}", manifest.name),
                find_phrase_span_at(source, line, &call.operation, line_starts)
                    .unwrap_or_else(|| line_starts.span(source, line)),
            ));
        }
    }

    validate_static_json_container_selection(
        source,
        line,
        call,
        manifest,
        line_starts,
        diagnostics,
    );
    validate_static_construct_arguments(
        source,
        line,
        call,
        manifest,
        known_types,
        line_starts,
        diagnostics,
    );
}

/// Validate statically known container shapes and argument combinations for
/// `record.make`, `record.set`, `list.make`, and `list.append`. These applets
/// declare `json` parameters so typed bindings can pass through unchanged,
/// while enforcing object/array and exclusivity rules at runtime.
#[allow(clippy::too_many_arguments)]
fn validate_static_construct_arguments(
    source: &str,
    line: usize,
    call: &Invocation,
    manifest: &Manifest,
    known_types: &BTreeMap<String, OutputType>,
    line_starts: &LineStarts,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let operation = if call.direct {
        return;
    } else if manifest.execution_backend() == AppletBackend::InProcess {
        manifest.name_for(call)
    } else if let Some(operation) = manifest.execute_applet_operation() {
        operation
    } else {
        return;
    };

    let check_container = |parameter: &str,
                           want_record: bool,
                           diagnostics: &mut Vec<Diagnostic>| {
        let Some(value) = call.parameters.get(parameter) else {
            return;
        };
        let (expected_label, mismatch_reason) = if let Value::Reference(reference) = value {
            let Some(&kind) = known_types.get(reference) else {
                return;
            };
            let ok = if want_record {
                matches!(kind, OutputType::Record | OutputType::Json)
            } else {
                matches!(kind, OutputType::List | OutputType::Json)
            };
            if ok {
                return;
            }
            (
                if want_record { "an object" } else { "an array" },
                format!("result {reference:?} is {}", output_type_name(kind)),
            )
        } else {
            let ok = if want_record {
                matches!(value, Value::Record(_))
            } else {
                matches!(value, Value::List(_))
            };
            if ok {
                return;
            }
            (
                if want_record { "an object" } else { "an array" },
                format!("this value has type {}", value_type(value)),
            )
        };
        diagnostics.push(Diagnostic::error(
                "applet.parameter.constraint",
                format!(
                    "parameter {parameter:?} of applet {operation:?} must be {expected_label}, but {mismatch_reason}"
                ),
                parameter_value_span_at(source, line, parameter, line_starts)
                    .unwrap_or_else(|| line_starts.span(source, line)),
            ));
    };

    match operation {
        "record.make" => check_container("fields", true, diagnostics),
        "record.set" => check_container("record", true, diagnostics),
        "list.make" => check_container("items", false, diagnostics),
        "list.append" => {
            check_container("list", false, diagnostics);
            check_container("items", false, diagnostics);
            let has_item = call.parameters.contains_key("item");
            let has_items = call.parameters.contains_key("items");
            if has_item && has_items {
                diagnostics.push(Diagnostic::error(
                    "applet.parameter.constraint",
                    format!("applet {operation:?} accepts either \"item\" or \"items\", not both"),
                    find_phrase_span_at(source, line, &call.operation, line_starts)
                        .unwrap_or_else(|| line_starts.span(source, line)),
                ));
            } else if !has_item && !has_items {
                diagnostics.push(Diagnostic::error(
                    "applet.parameter.constraint",
                    format!("applet {operation:?} requires either \"item\" or \"items\""),
                    find_phrase_span_at(source, line, &call.operation, line_starts)
                        .unwrap_or_else(|| line_starts.span(source, line)),
                ));
            }
        }
        _ => {}
    }
}

#[derive(Clone, Default)]
struct TakeSchemaState {
    pipeline_schema: Option<ValueSchema>,
    parsed_schemas: BTreeMap<String, ValueSchema>,
}

impl TakeSchemaState {
    fn invalidate(&mut self, name: &str) {
        self.parsed_schemas.remove(name);
    }

    fn invalidate_step_bindings(&mut self, kind: &StepKind) {
        for name in step_bound_names(kind) {
            self.invalidate(name);
        }
        match kind {
            StepKind::TempScope { binding, .. }
            | StepKind::InspectJob { binding, .. }
            | StepKind::TaskGroup { binding, .. } => {
                self.invalidate(binding);
            }
            StepKind::AwaitJob {
                status_binding,
                result_binding,
                ..
            } => {
                if let Some(name) = status_binding {
                    self.invalidate(name);
                }
                if let Some(name) = result_binding {
                    self.invalidate(name);
                }
            }
            _ => {}
        }
    }
}

/// Check literal `take` pointers and types against declared JSON output schemas.
/// Both direct JSON bindings (`run applet as NAME`) and parsed pipeline values
/// (`then parse json as NAME`) carry their producer's declared output schema,
/// and `use value` / container `take` statements propagate it. Open objects,
/// unconstrained JSON subtrees, unknown producers, and non-literal pointers are
/// not checked.
fn collect_take_schema_diagnostics(
    source: &str,
    steps: &[Step],
    registry: &Registry,
    line_starts: &LineStarts,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let mut state = TakeSchemaState::default();
    collect_take_schema_steps(
        source,
        steps,
        registry,
        &mut state,
        line_starts,
        diagnostics,
    );
}

fn collect_take_schema_steps(
    source: &str,
    steps: &[Step],
    registry: &Registry,
    state: &mut TakeSchemaState,
    line_starts: &LineStarts,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let mut index = 0;
    while index < steps.len() {
        let step = &steps[index];
        match &step.kind {
            StepKind::If { otherwise, end, .. } => {
                if *end > 1 && index + *end <= steps.len() {
                    let has_else = *otherwise >= 2 && *otherwise < *end;
                    let then_end = if has_else {
                        index + *otherwise - 1
                    } else {
                        index + *end - 1
                    };
                    if index + 1 < then_end {
                        let mut then_state = state.clone();
                        collect_take_schema_steps(
                            source,
                            &steps[index + 1..then_end],
                            registry,
                            &mut then_state,
                            line_starts,
                            diagnostics,
                        );
                    }
                    if has_else {
                        let else_start = index + *otherwise;
                        let else_end = index + *end - 1;
                        if else_start < else_end {
                            let mut else_state = state.clone();
                            collect_take_schema_steps(
                                source,
                                &steps[else_start..else_end],
                                registry,
                                &mut else_state,
                                line_starts,
                                diagnostics,
                            );
                        }
                    }
                    for body_step in &steps[index + 1..index + *end - 1] {
                        state.invalidate_step_bindings(&body_step.kind);
                    }
                    state.pipeline_schema = None;
                    index += *end;
                } else {
                    index += 1;
                }
            }
            StepKind::IfCommand { otherwise, end, .. } => {
                if *end > 1 && index + *end <= steps.len() {
                    let has_else = *otherwise >= 2 && *otherwise < *end;
                    let then_end = if has_else {
                        index + *otherwise - 1
                    } else {
                        index + *end - 1
                    };
                    if index + 1 < then_end {
                        let mut then_state = state.clone();
                        collect_take_schema_steps(
                            source,
                            &steps[index + 1..then_end],
                            registry,
                            &mut then_state,
                            line_starts,
                            diagnostics,
                        );
                    }
                    if has_else {
                        let else_start = index + *otherwise;
                        let else_end = index + *end - 1;
                        if else_start < else_end {
                            let mut else_state = state.clone();
                            collect_take_schema_steps(
                                source,
                                &steps[else_start..else_end],
                                registry,
                                &mut else_state,
                                line_starts,
                                diagnostics,
                            );
                        }
                    }
                    for body_step in &steps[index + 1..index + *end - 1] {
                        state.invalidate_step_bindings(&body_step.kind);
                    }
                    state.pipeline_schema = None;
                    index += *end;
                } else {
                    index += 1;
                }
            }
            StepKind::Loop { kind, end } => {
                if *end > 1 && index + *end <= steps.len() {
                    let body = &steps[index + 1..index + *end - 1];
                    let mut body_state = state.clone();
                    if let crate::ast::LoopKind::ForEach { binding, .. } = kind {
                        body_state.invalidate(binding);
                    }
                    for body_step in body {
                        body_state.invalidate_step_bindings(&body_step.kind);
                    }
                    collect_take_schema_steps(
                        source,
                        body,
                        registry,
                        &mut body_state,
                        line_starts,
                        diagnostics,
                    );
                    for body_step in body {
                        state.invalidate_step_bindings(&body_step.kind);
                    }
                    state.pipeline_schema = None;
                    index += *end;
                } else {
                    index += 1;
                }
            }
            StepKind::CallProgram { end, .. } => {
                if *end > 1 && index + *end <= steps.len() {
                    let mut inner_state = TakeSchemaState::default();
                    collect_take_schema_steps(
                        source,
                        &steps[index + 1..index + *end - 1],
                        registry,
                        &mut inner_state,
                        line_starts,
                        diagnostics,
                    );
                    state.invalidate_step_bindings(&step.kind);
                    state.pipeline_schema = None;
                    index += *end;
                } else {
                    state.invalidate_step_bindings(&step.kind);
                    state.pipeline_schema = None;
                    index += 1;
                }
            }
            StepKind::Try {
                catch,
                finally,
                end,
            } => {
                if *end > 1 && index + *end <= steps.len() {
                    let finish = index + *end - 1;
                    let try_end = (*catch)
                        .into_iter()
                        .chain(*finally)
                        .filter(|offset| *offset < *end)
                        .min()
                        .map_or(finish, |offset| index + offset);
                    if index + 1 < try_end {
                        let mut try_state = state.clone();
                        collect_take_schema_steps(
                            source,
                            &steps[index + 1..try_end],
                            registry,
                            &mut try_state,
                            line_starts,
                            diagnostics,
                        );
                    }
                    if let Some(catch_offset) = (*catch).filter(|offset| *offset < *end) {
                        let catch_start = index + catch_offset + 1;
                        let catch_end = (*finally)
                            .filter(|offset| *offset > catch_offset && *offset < *end)
                            .map_or(finish, |offset| index + offset);
                        let mut catch_state = state.clone();
                        if let StepKind::Catch { binding, .. } = &steps[index + catch_offset].kind {
                            catch_state.invalidate(binding);
                        }
                        if catch_start < catch_end {
                            collect_take_schema_steps(
                                source,
                                &steps[catch_start..catch_end],
                                registry,
                                &mut catch_state,
                                line_starts,
                                diagnostics,
                            );
                        }
                    }
                    if let Some(finally_offset) = (*finally).filter(|offset| *offset < *end) {
                        let finally_start = index + finally_offset + 1;
                        if finally_start < finish {
                            let mut finally_state = state.clone();
                            collect_take_schema_steps(
                                source,
                                &steps[finally_start..finish],
                                registry,
                                &mut finally_state,
                                line_starts,
                                diagnostics,
                            );
                        }
                    }
                    for body_step in &steps[index + 1..finish] {
                        state.invalidate_step_bindings(&body_step.kind);
                    }
                    state.pipeline_schema = None;
                    index += *end;
                } else {
                    index += 1;
                }
            }
            StepKind::TempScope { binding, end, .. } => {
                if *end > 1 && index + *end <= steps.len() {
                    let body = &steps[index + 1..index + *end - 1];
                    let mut body_state = state.clone();
                    body_state.invalidate(binding);
                    collect_take_schema_steps(
                        source,
                        body,
                        registry,
                        &mut body_state,
                        line_starts,
                        diagnostics,
                    );
                    for body_step in body {
                        state.invalidate_step_bindings(&body_step.kind);
                    }
                    state.invalidate(binding);
                    state.pipeline_schema = None;
                    index += *end;
                } else {
                    index += 1;
                }
            }
            StepKind::Invoke { call, .. } => {
                let schema = registry
                    .resolve_call(call)
                    .ok()
                    .and_then(json_output_schema);
                state.invalidate_step_bindings(&step.kind);
                if let (Some(binding), Some(schema)) = (&call.binding, &schema) {
                    state.parsed_schemas.insert(binding.clone(), schema.clone());
                }
                state.pipeline_schema = schema;
                index += 1;
            }
            StepKind::ParseJson { binding } => {
                let taken = state.pipeline_schema.take();
                state.invalidate(binding);
                if let Some(schema) = taken {
                    state.parsed_schemas.insert(binding.clone(), schema);
                }
                index += 1;
            }
            StepKind::TakeJson {
                pointer,
                source: Value::Reference(name),
                kind: take_kind,
                binding,
            } => {
                let mut derived_schema = None;
                if let Some(schema) = state.parsed_schemas.get(name) {
                    check_take_pointer_schema(
                        source,
                        step.line,
                        pointer,
                        *take_kind,
                        name,
                        schema,
                        line_starts,
                        diagnostics,
                    );
                    if take_kind_is_container(*take_kind) {
                        derived_schema =
                            crate::contracts::resolve_schema_at_pointer(schema, pointer)
                                .ok()
                                .flatten()
                                .filter(|sub| sub.kind != OutputType::Json);
                    }
                }
                state.invalidate(binding);
                if let Some(sub) = derived_schema {
                    state.parsed_schemas.insert(binding.clone(), sub);
                }
                index += 1;
            }
            StepKind::BindValue {
                source: value_source,
                binding,
            } => {
                let copied = match value_source {
                    Value::Reference(source_name) => state.parsed_schemas.get(source_name).cloned(),
                    _ => None,
                };
                state.invalidate(binding);
                if let Some(schema) = copied {
                    state.parsed_schemas.insert(binding.clone(), schema);
                }
                state.pipeline_schema = None;
                index += 1;
            }
            StepKind::TakeJsonDynamic { binding, .. } => {
                state.invalidate(binding);
                index += 1;
            }
            StepKind::Otherwise { .. }
            | StepKind::EndIf
            | StepKind::EndLoop { .. }
            | StepKind::EndCall
            | StepKind::Catch { .. }
            | StepKind::Finally
            | StepKind::EndTry
            | StepKind::EndTempScope { .. } => {
                index += 1;
            }
            _ => {
                state.invalidate_step_bindings(&step.kind);
                state.pipeline_schema = None;
                index += 1;
            }
        }
    }
}

/// The JSON-encoded output schema of a resolved applet, as seen by `parse json`
/// or a direct binding.
fn json_output_schema(manifest: &Manifest) -> Option<ValueSchema> {
    let contract = manifest.execution_contract()?;
    let output = contract.output.as_ref()?;
    if output.encoding != crate::contracts::OutputEncoding::Json {
        return None;
    }
    Some(
        contract
            .result_envelope_schema()
            .unwrap_or_else(|| output.value_schema()),
    )
}

/// Names a statement binds. Only the forms that can rebind a parsed value are listed;
/// others cannot shadow it.
fn step_bound_names(kind: &StepKind) -> Vec<&str> {
    match kind {
        StepKind::Invoke { call, .. } | StepKind::CallProgram { call, .. } => call
            .binding
            .iter()
            .chain(call.status_binding.iter())
            .chain(call.result_binding.iter())
            .map(String::as_str)
            .collect(),
        StepKind::ParseJson { binding }
        | StepKind::TakeJson { binding, .. }
        | StepKind::TakeJsonDynamic { binding, .. }
        | StepKind::BindValue { binding, .. }
        | StepKind::CaptureBytes { binding }
        | StepKind::Catch { binding, .. } => vec![binding.as_str()],
        StepKind::Read { binding, .. }
        | StepKind::ReadStdin { binding }
        | StepKind::ReadCallInput { binding } => binding.iter().map(String::as_str).collect(),
        StepKind::Loop {
            kind: crate::ast::LoopKind::ForEach { binding, .. },
            ..
        } => vec![binding.as_str()],
        _ => Vec::new(),
    }
}

/// Return the closest declared record field(s) to `segment` within the same
/// length-relative edit-distance bound as `suggest::closest`, preserving ties
/// so callers only emit a machine-applicable fix when the match is unambiguous.
fn closest_field_candidates<'a>(segment: &str, declared_fields: &'a [String]) -> Vec<&'a str> {
    let limit = (segment.chars().count() / 3).max(1);
    let mut best_distance = limit + 1;
    let mut best = Vec::new();
    for candidate in declared_fields {
        if candidate == segment {
            continue;
        }
        let distance = suggest::distance(segment, candidate);
        if distance > limit {
            continue;
        }
        if distance < best_distance {
            best_distance = distance;
            best.clear();
            best.push(candidate.as_str());
        } else if distance == best_distance {
            best.push(candidate.as_str());
        }
    }
    best.sort_unstable();
    best
}

/// Walk a literal JSON pointer through the declared schema using
/// [`crate::contracts::resolve_schema_at_pointer`]. Undeclared fields on closed
/// records, invalid list indices, and scalar traversals emit
/// `check.pointer.unknown` (with a machine-applicable fix only when there is a
/// single unambiguous closest field). Declared targets must satisfy the `take`
/// type, including list item types. Unconstrained JSON subtrees are left
/// unchecked.
#[allow(clippy::too_many_arguments)]
fn check_take_pointer_schema(
    source: &str,
    line: usize,
    pointer: &str,
    take_kind: crate::ast::InputType,
    producer: &str,
    root: &ValueSchema,
    line_starts: &LineStarts,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let raw_parts = pointer.split('/').collect::<Vec<_>>();
    let token_span = find_quoted_literal_span_at(source, line, pointer, line_starts);
    let diag_span = token_span
        .clone()
        .unwrap_or_else(|| line_starts.span(source, line));

    let current = match crate::contracts::resolve_schema_at_pointer(root, pointer) {
        Ok(Some(schema)) => schema,
        Ok(None) => return,
        Err(error) => {
            use crate::contracts::PointerSchemaError;
            match error {
                PointerSchemaError::InvalidPointer(_) | PointerSchemaError::MissingListItems => {
                    return;
                }
                PointerSchemaError::UnknownField {
                    segment_index,
                    segment,
                    declared_fields,
                } => {
                    let candidates = closest_field_candidates(&segment, &declared_fields);
                    let mut fixes = Vec::new();
                    let hint = match candidates.as_slice() {
                        [candidate] => {
                            if let Some(edit_span) = token_span {
                                let escaped = json_pointer_escape(candidate);
                                let mut parts = raw_parts
                                    .iter()
                                    .map(|part| (*part).to_owned())
                                    .collect::<Vec<_>>();
                                if let Some(part) = parts.get_mut(segment_index + 1) {
                                    *part = escaped;
                                }
                                fixes.push(SuggestedFix::replace(
                                    format!("use the declared field {candidate:?}"),
                                    edit_span,
                                    format!("\"{}\"", parts.join("/")),
                                ));
                            }
                            format!("; did you mean {candidate:?}?")
                        }
                        [] => String::new(),
                        many => {
                            let listed = many
                                .iter()
                                .map(|candidate| format!("{candidate:?}"))
                                .collect::<Vec<_>>()
                                .join(", ");
                            format!(" (closest declared fields: {listed})")
                        }
                    };
                    diagnostics.push(Diagnostic {
                        severity: DiagnosticSeverity::Error,
                        code: "check.pointer.unknown".into(),
                        message: format!(
                            "take {pointer:?} from {producer:?} names field {segment:?}, which the producer's declared output does not have{hint}"
                        ),
                        span: diag_span,
                        fixes,
                        related: Vec::new(),
                    });
                }
                PointerSchemaError::InvalidListIndex { segment, .. } => {
                    diagnostics.push(Diagnostic {
                        severity: DiagnosticSeverity::Error,
                        code: "check.pointer.unknown".into(),
                        message: format!(
                            "take {pointer:?} from {producer:?} uses invalid list index {segment:?}; list segments must be canonical nonnegative integers"
                        ),
                        span: diag_span,
                        fixes: Vec::new(),
                        related: Vec::new(),
                    });
                }
                PointerSchemaError::ListIndexOutOfRange { segment, .. } => {
                    diagnostics.push(Diagnostic {
                        severity: DiagnosticSeverity::Error,
                        code: "check.pointer.unknown".into(),
                        message: format!(
                            "take {pointer:?} from {producer:?} uses list index {segment:?}, which is out of range"
                        ),
                        span: diag_span,
                        fixes: Vec::new(),
                        related: Vec::new(),
                    });
                }
                PointerSchemaError::TraverseScalar { segment, kind, .. } => {
                    diagnostics.push(Diagnostic {
                        severity: DiagnosticSeverity::Error,
                        code: "check.pointer.unknown".into(),
                        message: format!(
                            "take {pointer:?} from {producer:?} traverses segment {segment:?} through declared {} value",
                            output_type_name(kind)
                        ),
                        span: diag_span,
                        fixes: Vec::new(),
                        related: Vec::new(),
                    });
                }
            }
            return;
        }
    };

    if current.kind == OutputType::Json || take_type_compatible(take_kind, &current) {
        return;
    }
    diagnostics.push(Diagnostic {
        severity: DiagnosticSeverity::Error,
        code: "check.type_mismatch".into(),
        message: format!(
            "take {} at {pointer:?} from {producer:?} conflicts with the producer's declared {} type",
            take_input_type_name(take_kind),
            describe_schema_type(&current)
        ),
        span: diag_span,
        fixes: Vec::new(),
        related: Vec::new(),
    });
}

fn take_kind_is_container(take_kind: crate::ast::InputType) -> bool {
    matches!(
        take_kind,
        crate::ast::InputType::Json
            | crate::ast::InputType::TextList
            | crate::ast::InputType::IntegerList
            | crate::ast::InputType::UnsignedIntegerList
            | crate::ast::InputType::UsizeList
            | crate::ast::InputType::JsonList
    )
}

fn take_type_compatible(take_kind: crate::ast::InputType, schema: &ValueSchema) -> bool {
    use crate::ast::InputType;
    match take_kind {
        InputType::Never | InputType::Bytes | InputType::Json => true,
        InputType::Text | InputType::Path | InputType::File | InputType::Directory => {
            matches!(schema.kind, OutputType::Text | OutputType::Path)
        }
        InputType::Boolean => schema.kind == OutputType::Boolean,
        InputType::Integer | InputType::UnsignedInteger | InputType::Usize => {
            is_numeric_output_type(schema.kind)
        }
        InputType::JsonList => schema.kind == OutputType::List,
        InputType::TextList => {
            schema.kind == OutputType::List
                && schema.items.as_deref().is_none_or(|item| {
                    matches!(
                        item.kind,
                        OutputType::Text | OutputType::Path | OutputType::Json
                    )
                })
        }
        InputType::IntegerList | InputType::UnsignedIntegerList | InputType::UsizeList => {
            schema.kind == OutputType::List
                && schema.items.as_deref().is_none_or(|item| {
                    is_numeric_output_type(item.kind) || item.kind == OutputType::Json
                })
        }
    }
}

fn take_input_type_name(kind: crate::ast::InputType) -> &'static str {
    use crate::ast::InputType;
    match kind {
        InputType::Never => "never",
        InputType::Text => "text",
        InputType::Path => "path",
        InputType::File => "file",
        InputType::Directory => "directory",
        InputType::Integer => "integer",
        InputType::UnsignedInteger => "unsigned integer",
        InputType::Usize => "usize",
        InputType::Boolean => "boolean",
        InputType::TextList => "list of text",
        InputType::IntegerList => "list of integer",
        InputType::UnsignedIntegerList => "list of unsigned integer",
        InputType::UsizeList => "list of usize",
        InputType::JsonList => "list of json",
        InputType::Json => "json",
        InputType::Bytes => "bytes",
    }
}

fn describe_schema_type(schema: &ValueSchema) -> String {
    if schema.kind == OutputType::List {
        if let Some(item) = schema.items.as_deref() {
            return format!("list of {}", describe_schema_type(item));
        }
    }
    output_type_name(schema.kind).to_owned()
}

fn is_numeric_output_type(kind: OutputType) -> bool {
    matches!(
        kind,
        OutputType::Integer | OutputType::UnsignedInteger | OutputType::Usize | OutputType::Number
    )
}

/// Check the selected JSON container only when both the operation dispatch and
/// the selected value are statically known. Keep this tied to the effective
/// runtime dispatch so unrelated or custom manifests do not inherit constraints
/// merely from their display name.
fn validate_static_json_container_selection(
    source: &str,
    line: usize,
    call: &Invocation,
    manifest: &Manifest,
    line_starts: &LineStarts,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let operation = if manifest.execution_backend() == AppletBackend::InProcess {
        manifest.name_for(call)
    } else if let Some(operation) = manifest.execute_applet_operation() {
        operation
    } else {
        return;
    };
    let (container, expected) = match operation {
        "json.keys" | "json.entries" | "json.values" => ("object", "an object"),
        "json.first" | "json.last" | "json.filter" => ("array", "an array"),
        _ => return,
    };

    let Some(document) = call.parameters.get("document") else {
        // An omitted document (for example stdin) is dynamic.
        return;
    };
    if matches!(document, Value::Reference(_)) {
        // References may resolve to any JSON value at runtime.
        return;
    }
    let pointer = match call.parameters.get("pointer") {
        None => "",
        Some(Value::String(pointer)) => pointer.as_str(),
        // Dynamic pointers cannot select a statically known value.
        Some(_) => return,
    };
    let Some(selected) = static_json_pointer_selection(document, pointer) else {
        // Missing or invalid selections retain their established runtime
        // diagnostics; this check is specifically about known container shape.
        return;
    };
    if matches!(selected, Value::Reference(_)) {
        return;
    }
    let matches = match container {
        "object" => matches!(selected, Value::Record(_)),
        "array" => matches!(selected, Value::List(_)),
        _ => true,
    };
    if !matches {
        diagnostics.push(Diagnostic::error(
            "applet.parameter.constraint",
            format!(
                "applet {:?} operation {operation:?} requires the selected JSON value to be {expected}",
                manifest.name
            ),
            parameter_value_span_at(source, line, "document", line_starts)
                .unwrap_or_else(|| line_starts.span(source, line)),
        ));
    }
}

fn static_json_pointer_selection<'a>(document: &'a Value, pointer: &str) -> Option<&'a Value> {
    if pointer.len() > crate::contracts::JSON_POINTER_MAX_BYTES {
        return None;
    }
    let segments = crate::contracts::json_pointer_segments(pointer).ok()?;
    if segments.len() > crate::contracts::JSON_POINTER_MAX_SEGMENTS {
        return None;
    }
    let mut selected = document;
    for segment in segments {
        selected = match selected {
            Value::Record(fields) => fields.get(&segment)?,
            Value::List(items) => {
                if segment.is_empty()
                    || (segment.len() > 1 && segment.starts_with('0'))
                    || !segment.bytes().all(|byte| byte.is_ascii_digit())
                {
                    return None;
                }
                items.get(segment.parse::<usize>().ok()?)?
            }
            _ => return None,
        };
    }
    Some(selected)
}

/// Validate statically known pointers for applets that use the shared JSON
/// Pointer parser. References remain runtime-validated because their text is
/// not available during static checking.
fn validate_json_pointer_literals(
    source: &str,
    line: usize,
    call: &Invocation,
    manifest: &Manifest,
    line_starts: &LineStarts,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let operation = if call.direct {
        None
    } else {
        manifest.execute_applet_operation().or_else(|| {
            (manifest.execution_backend() == AppletBackend::InProcess)
                .then_some(manifest.name_for(call))
        })
    };
    let Some(operation) = operation else {
        return;
    };
    let (fields, where_pointer) = match operation {
        "json.get" => (&["pointer", "pointers"][..], false),
        "json.set" | "json.length" | "json.first" | "json.last" | "json.keys" | "json.entries"
        | "json.values" | "json.group_by" | "json.unique_by" | "json.sort_by" => {
            (&["pointer"][..], false)
        }
        "json.map" => (&["pointer", "select"][..], false),
        "json.filter" => (&["pointer"][..], true),
        "json.has" | "json.delete" => (&["path"][..], false),
        _ => return,
    };

    let mut invalid = Vec::new();
    for &name in fields {
        if let Some(value) = call.parameters.get(name) {
            collect_invalid_pointers(name, value, &mut invalid);
        }
    }
    if fields.contains(&"pointers") {
        if let Some(Value::List(pointers)) = call.parameters.get("pointers") {
            for value in pointers {
                collect_invalid_pointers("pointers", value, &mut invalid);
            }
        }
    }
    if where_pointer {
        if let Some(Value::List(predicates)) = call.parameters.get("where") {
            for predicate in predicates {
                if let Value::Record(fields) = predicate {
                    if let Some(value) = fields.get("pointer") {
                        collect_invalid_pointers("where", value, &mut invalid);
                    }
                }
            }
        }
    }

    for (parameter, pointer, reason) in invalid {
        let message = format!(
            "parameter {parameter:?} of applet {operation:?} contains invalid JSON Pointer \
             {pointer:?}: {reason}"
        );
        diagnostics.push(Diagnostic::error(
            "applet.parameter.constraint",
            message,
            parameter_value_span_at(source, line, &parameter, line_starts)
                .unwrap_or_else(|| line_starts.span(source, line)),
        ));
    }
}

fn collect_invalid_pointers(
    parameter: &str,
    value: &Value,
    invalid: &mut Vec<(String, String, String)>,
) {
    if let Value::String(pointer) = value {
        if let Err(reason) = crate::applets::validate_json_pointer(pointer) {
            invalid.push((parameter.to_owned(), pointer.clone(), reason));
        }
    }
}

#[cfg(test)]
fn value_matches_schema(value: &Value, schema: &JsonValue) -> bool {
    value_matches_schema_with_types(value, schema, &BTreeMap::new())
}

fn value_matches_schema_with_types(
    value: &Value,
    schema: &JsonValue,
    known_types: &BTreeMap<String, OutputType>,
) -> bool {
    if let Some(variants) = schema.get("anyOf").and_then(JsonValue::as_array) {
        return variants
            .iter()
            .any(|variant| value_matches_schema_with_types(value, variant, known_types));
    }
    if let Some(variants) = schema.get("oneOf").and_then(JsonValue::as_array) {
        return variants
            .iter()
            .filter(|variant| value_matches_schema_with_types(value, variant, known_types))
            .count()
            == 1;
    }
    if let Some(kinds) = schema.get("type").and_then(JsonValue::as_array) {
        return kinds.iter().filter_map(JsonValue::as_str).any(|kind| {
            let mut variant = schema.clone();
            variant["type"] = JsonValue::String(kind.to_owned());
            value_matches_schema_with_types(value, &variant, known_types)
        });
    }
    if let Value::Reference(name) = value {
        return known_types
            .get(name)
            .is_none_or(|kind| output_type_matches_parameter(*kind, schema));
    }
    let kind = schema.get("type").and_then(JsonValue::as_str).unwrap_or("");
    let matches_kind = match (kind, value) {
        ("string", Value::String(_)) => true,
        ("integer", _) => value_integer(value).is_some_and(|number| {
            let bound = |name| {
                schema.get(name).and_then(|value| {
                    value
                        .as_i64()
                        .map(i128::from)
                        .or_else(|| value.as_u64().map(i128::from))
                })
            };
            bound("minimum").is_none_or(|minimum| number >= minimum)
                && bound("maximum").is_none_or(|maximum| number <= maximum)
        }),
        ("number", Value::Integer(_) | Value::Number(_)) => true,
        ("boolean", Value::Bool(_)) => true,
        ("array", Value::List(values)) => schema.get("items").is_none_or(|item_schema| {
            values
                .iter()
                .all(|item| value_matches_schema_with_types(item, item_schema, known_types))
        }),
        ("object", Value::Record(values)) => {
            let fields = schema.get("properties").and_then(JsonValue::as_object);
            values.iter().all(|(name, value)| {
                if let Some(field_schema) = fields.and_then(|fields| fields.get(name)) {
                    value_matches_schema_with_types(value, field_schema, known_types)
                } else {
                    match schema.get("additionalProperties") {
                        Some(JsonValue::Bool(false)) => false,
                        Some(JsonValue::Bool(true)) | None => true,
                        Some(additional_schema) => {
                            value_matches_schema_with_types(value, additional_schema, known_types)
                        }
                    }
                }
            })
        }
        ("null", Value::Null) => true,
        ("", _) => true,
        _ => false,
    };
    if !matches_kind {
        return false;
    }
    if let Value::Record(values) = value {
        if let Some(required) = schema.get("required").and_then(JsonValue::as_array) {
            if required
                .iter()
                .filter_map(JsonValue::as_str)
                .any(|name| !values.contains_key(name))
            {
                return false;
            }
        }
    }
    true
}

fn manifest_output_type(manifest: &Manifest) -> Option<OutputType> {
    let contract = manifest.contract();
    match contract.pointer("/io/output_schema/type")?.as_str()? {
        "bytes" => Some(OutputType::Bytes),
        "text" => Some(OutputType::Text),
        "path" => Some(OutputType::Path),
        "integer" => Some(OutputType::Integer),
        "unsigned_integer" => Some(OutputType::UnsignedInteger),
        "usize" => Some(OutputType::Usize),
        "number" => Some(OutputType::Number),
        "boolean" => Some(OutputType::Boolean),
        "json" => Some(OutputType::Json),
        "object" | "record" => Some(OutputType::Record),
        "array" | "list" => Some(OutputType::List),
        _ => None,
    }
}

fn output_type_matches_parameter(kind: OutputType, schema: &JsonValue) -> bool {
    let Some(types) = schema.get("type") else {
        return true;
    };
    let accepts = |name: &str| match types {
        JsonValue::String(expected) => expected == name,
        JsonValue::Array(expected) => expected.iter().any(|value| value.as_str() == Some(name)),
        _ => true,
    };
    match kind {
        OutputType::Bytes => accepts("bytes"),
        OutputType::Text | OutputType::Path => accepts("string"),
        OutputType::Integer if accepts("integer") => {
            integer_domain_fits(kind, schema)
                || signed_integer_reference_may_fit_nonnegative_schema(schema)
        }
        OutputType::UnsignedInteger if accepts("integer") => integer_domain_fits(kind, schema),
        OutputType::Usize if accepts("integer") => integer_domain_fits(kind, schema),
        OutputType::Integer | OutputType::UnsignedInteger | OutputType::Usize => accepts("number"),
        OutputType::Number => accepts("number"),
        OutputType::Boolean => accepts("boolean"),
        OutputType::Record => accepts("object"),
        OutputType::List => accepts("array"),
        OutputType::Json => true,
    }
}

fn integer_domain_fits(kind: OutputType, schema: &JsonValue) -> bool {
    let bound = |name: &str, fallback: i128| {
        schema
            .get(name)
            .and_then(|value| {
                value
                    .as_i64()
                    .map(i128::from)
                    .or_else(|| value.as_u64().map(i128::from))
            })
            .unwrap_or(fallback)
    };
    let (minimum, maximum) = match kind {
        OutputType::Integer => (i64::MIN as i128, i64::MAX as i128),
        OutputType::UnsignedInteger => (0, u64::MAX as i128),
        OutputType::Usize => (0, usize::MAX as i128),
        _ => return false,
    };
    bound("minimum", i64::MIN as i128) <= minimum && bound("maximum", u64::MAX as i128) >= maximum
}

fn signed_integer_reference_may_fit_nonnegative_schema(schema: &JsonValue) -> bool {
    let bound = |name: &str, fallback: i128| {
        schema
            .get(name)
            .and_then(|value| {
                value
                    .as_i64()
                    .map(i128::from)
                    .or_else(|| value.as_u64().map(i128::from))
            })
            .unwrap_or(fallback)
    };
    let minimum = bound("minimum", i64::MIN as i128);
    let maximum = bound("maximum", u64::MAX as i128);
    minimum >= 0 && maximum >= minimum
}

fn value_type(value: &Value) -> &'static str {
    match value {
        Value::String(_) => "text",
        Value::Integer(_) => "integer",
        Value::Number(number) if number.as_i64().is_some() || number.as_u64().is_some() => {
            "integer"
        }
        Value::Bool(_) => "boolean",
        Value::List(_) => "list",
        Value::Record(_) => "record",
        Value::Null => "null",
        Value::Number(_) => "number",
        Value::Reference(_) => "reference",
    }
}

fn value_integer(value: &Value) -> Option<i128> {
    match value {
        Value::Integer(number) => Some(i128::from(*number)),
        Value::Number(number) => number
            .as_i64()
            .map(i128::from)
            .or_else(|| number.as_u64().map(i128::from)),
        _ => None,
    }
}

fn schema_type(schema: &JsonValue) -> String {
    if let Some(kinds) = schema.get("type").and_then(JsonValue::as_array) {
        return kinds
            .iter()
            .filter_map(JsonValue::as_str)
            .collect::<Vec<_>>()
            .join(" or ");
    }
    if let Some(variants) = schema
        .get("anyOf")
        .or_else(|| schema.get("oneOf"))
        .and_then(JsonValue::as_array)
    {
        let descriptions = variants.iter().map(schema_type).collect::<Vec<_>>();
        return descriptions.join(" or ");
    }
    schema
        .get("type")
        .and_then(JsonValue::as_str)
        .unwrap_or("any")
        .to_owned()
}

fn collect_pipeline_diagnostics(
    source: &str,
    program: &Program,
    registry: &Registry,
    line_starts: &LineStarts,
    diagnostics: &mut Vec<Diagnostic>,
) {
    collect_pipeline_step_pairs(source, &program.steps, registry, line_starts, diagnostics);
    for definition in program.definitions.values() {
        collect_pipeline_step_pairs(
            source,
            &definition.steps,
            registry,
            line_starts,
            diagnostics,
        );
    }
}

fn collect_pipeline_step_pairs(
    source: &str,
    steps: &[Step],
    registry: &Registry,
    line_starts: &LineStarts,
    diagnostics: &mut Vec<Diagnostic>,
) {
    for pair in steps.windows(2) {
        let (
            StepKind::Invoke { call: producer, .. },
            StepKind::Invoke {
                call: consumer,
                connection,
            },
        ) = (&pair[0].kind, &pair[1].kind)
        else {
            continue;
        };
        if !matches!(connection, Connection::Pipe | Connection::Then) {
            continue;
        }
        if producer.direct || consumer.direct {
            continue;
        }
        let (Ok(producer_manifest), Ok(consumer_manifest)) = (
            registry.resolve_call(producer),
            registry.resolve_call(consumer),
        ) else {
            continue;
        };
        let Some(producer_contract) = producer_manifest.execution_contract() else {
            continue;
        };
        let Some(input) = consumer_manifest
            .ports()
            .and_then(|ports| ports.inputs.get("stdin"))
        else {
            continue;
        };
        if *connection == Connection::Then {
            // A then edge passes bytes or in-process values, so only the declared
            // schema is compared here; native framing is checked for pipe edges.
            let (compatible, mismatch_reasons) =
                if let Some(envelope) = producer_contract.result_envelope_schema() {
                    if input.schema.kind == OutputType::Bytes
                        || envelope.is_assignable_to(&input.schema)
                    {
                        (true, Vec::new())
                    } else {
                        (
                            false,
                            schema_mismatch_reasons(&envelope, &input.schema, "output", "stdin"),
                        )
                    }
                } else if producer_contract.then_edge_accepts(&input.schema) {
                    (true, Vec::new())
                } else {
                    let reasons = producer_contract
                        .output
                        .as_ref()
                        .map(|output| {
                            schema_mismatch_reasons(
                                &output.value_schema(),
                                &input.schema,
                                "output",
                                "stdin",
                            )
                        })
                        .unwrap_or_default();
                    (false, reasons)
                };
            if compatible {
                continue;
            }
            let message = if mismatch_reasons.is_empty() {
                format!(
                    "then connects {:?} output to {:?} stdin, but the declared output schema does not fit the typed stdin input",
                    producer_manifest.name,
                    consumer_manifest.name,
                )
            } else {
                format!(
                    "then connects {:?} output to {:?} stdin, but the declared output schema does not fit the typed stdin input: {}",
                    producer_manifest.name,
                    consumer_manifest.name,
                    mismatch_reasons.join("; "),
                )
            };
            diagnostics.push(Diagnostic::error(
                "applet.pipeline.incompatible",
                message,
                line_starts.span(source, pair[1].line),
            ));
            continue;
        }
        let reasons = producer_manifest.native_pipe_compatibility_issues(consumer_manifest);
        if reasons.is_empty() {
            continue;
        }
        diagnostics.push(Diagnostic::error(
            "applet.pipeline.incompatible",
            format!(
                "pipeline connects {:?} stdout to {:?} stdin, but their declared schemas or encodings differ: {}",
                producer_manifest.name,
                consumer_manifest.name,
                reasons.join("; "),
            ),
            line_starts.span(source, pair[1].line),
        ));
    }
}

/// Explain why values from a declared output cannot flow into an input schema
/// without an explicit conversion. This compares semantic values only; native
/// pipe callers must also compare the producer and consumer wire encodings.
pub fn schema_mismatch_reasons(
    output: &ValueSchema,
    input: &ValueSchema,
    output_name: &str,
    input_name: &str,
) -> Vec<String> {
    let mut reasons = Vec::new();
    compare_schema(
        output,
        input,
        &format!("{output_name} → {input_name}"),
        &mut reasons,
    );
    reasons
}

/// Whether values described by `output` can be supplied to `input` without
/// conversion. This does not compare byte framing or output encodings. A
/// nonnullable producer safely satisfies a nullable input; a nullable producer
/// cannot satisfy an input that rejects null.
pub fn schemas_compatible(output: &ValueSchema, input: &ValueSchema) -> bool {
    schema_mismatch_reasons(output, input, "output", "input").is_empty()
}

fn compare_schema(
    output: &ValueSchema,
    input: &ValueSchema,
    path: &str,
    reasons: &mut Vec<String>,
) {
    let reason_count = reasons.len();
    if output.kind != input.kind {
        if !output.is_assignable_to(input) {
            reasons.push(format!(
                "{path} is {}, expected {}",
                output_type_name(output.kind),
                output_type_name(input.kind)
            ));
        }
        return;
    }
    // `Json` always admits JSON null; nullable adds meaning only to the typed
    // JSON value schemas. This follows ValueSchema::validate_value exactly.
    let output_may_be_null = output.nullable || output.kind == OutputType::Json;
    let input_accepts_null = input.nullable || input.kind == OutputType::Json;
    if output_may_be_null && !input_accepts_null {
        reasons.push(format!(
            "{path} may be null, but the input does not accept null"
        ));
    }
    if output.kind == OutputType::Text
        && !enum_constraint_assignable(output.enum_values.as_deref(), input.enum_values.as_deref())
    {
        reasons.push(format!(
            "{path} does not guarantee one of the input's allowed enum values"
        ));
    }
    if output.kind == OutputType::Text
        && !string_pattern_assignable(output.pattern, output.enum_values.as_deref(), input.pattern)
    {
        reasons.push(format!(
            "{path} does not guarantee the input's required string pattern"
        ));
    }
    if output.kind == OutputType::Text {
        if input.nonempty && !text_schema_guarantees_nonempty(output) {
            reasons.push(format!(
                "{path} may be empty, whitespace-only, or contain NUL, but the input requires nonempty text"
            ));
        }
        if input.single_line && !text_schema_guarantees_single_line(output) {
            reasons.push(format!(
                "{path} may contain a carriage return or line feed, but the input requires single-line text"
            ));
        }
    }
    match output.kind {
        OutputType::List => match (&output.items, &input.items) {
            (Some(output_items), Some(input_items)) => {
                compare_schema(output_items, input_items, &format!("{path}[]"), reasons)
            }
            (None, Some(_)) => reasons.push(format!("{path} has no declared item schema")),
            (Some(_), None) => {
                reasons.push(format!("{path} declares items but the input does not"))
            }
            (None, None) => {}
        },
        OutputType::Record => {
            for (name, output_field) in &output.fields {
                match input
                    .fields
                    .get(name)
                    .or(input.additional_properties.as_deref())
                {
                    Some(input_field) => compare_schema(
                        output_field,
                        input_field,
                        &format!("{path}.{name}"),
                        reasons,
                    ),
                    None => reasons.push(format!("{path} has extra output field {name:?}")),
                }
            }
            if let Some(output_additional) = output.additional_properties.as_deref() {
                for (name, input_field) in &input.fields {
                    if !output.fields.contains_key(name) {
                        compare_schema(
                            output_additional,
                            input_field,
                            &format!("{path}.{name}"),
                            reasons,
                        );
                    }
                }
                match input.additional_properties.as_deref() {
                    Some(input_additional) => compare_schema(
                        output_additional,
                        input_additional,
                        &format!("{path}.*"),
                        reasons,
                    ),
                    None => reasons.push(format!(
                        "{path} allows additional output fields, but the input record is closed"
                    )),
                }
            }
            let output_required = output.required.iter().collect::<BTreeSet<_>>();
            for name in &input.required {
                if !output_required.contains(name) {
                    reasons.push(format!(
                        "{path} does not guarantee required input field {name:?}"
                    ));
                }
            }
        }
        _ => {}
    }
    // Keep the detailed explanations above, while making this function's
    // compatibility decision authoritative with the same directional schema
    // relation used by manifests and graph planning. This catches constraints
    // such as numeric minima, JSON scalar-only, and record property-count
    // bounds that do not have a specialized diagnostic yet.
    if reasons.len() == reason_count && !output.is_assignable_to(input) {
        reasons.push(format!(
            "{path} does not guarantee all constraints required by the input schema"
        ));
    }
}

fn output_type_name(kind: OutputType) -> &'static str {
    match kind {
        OutputType::Bytes => "bytes",
        OutputType::Text => "text",
        OutputType::Path => "path",
        OutputType::Integer => "integer",
        OutputType::UnsignedInteger => "unsigned integer",
        OutputType::Usize => "usize",
        OutputType::Number => "number",
        OutputType::Boolean => "boolean",
        OutputType::Json => "json",
        OutputType::Record => "record",
        OutputType::List => "list",
    }
}

fn enum_constraint_assignable(output: Option<&[String]>, input: Option<&[String]>) -> bool {
    match (output, input) {
        (_, None) => true,
        (Some(output), Some(input)) => output.iter().all(|value| input.contains(value)),
        (None, Some(_)) => false,
    }
}

fn string_pattern_assignable(
    output: Option<StringPattern>,
    output_enum: Option<&[String]>,
    input: Option<StringPattern>,
) -> bool {
    match input {
        None => true,
        Some(input) if output == Some(input) => true,
        Some(input) => {
            output_enum.is_some_and(|values| values.iter().all(|value| input.matches(value)))
        }
    }
}

fn find_quoted_literal_span_at(
    source: &str,
    line: usize,
    value: &str,
    line_starts: &LineStarts,
) -> Option<SourceSpan> {
    let words = line_words_from_start(source, line_starts.start(line));
    words.into_iter().find_map(|(text, start, end, quoted)| {
        if quoted && serde_json::from_str::<String>(&text).ok().as_deref() == Some(value) {
            Some(line_starts.span_at(source, start, end, SpanPrecision::Token))
        } else {
            None
        }
    })
}

fn find_phrase_span_at(
    source: &str,
    line: usize,
    phrase: &str,
    line_starts: &LineStarts,
) -> Option<SourceSpan> {
    let expected = phrase.split_whitespace().collect::<Vec<_>>();
    if expected.is_empty() {
        return None;
    }
    let words = line_words_from_start(source, line_starts.start(line));
    words.windows(expected.len()).find_map(|window| {
        if window
            .iter()
            .zip(&expected)
            .all(|(word, expected)| !word.3 && word.0 == *expected)
        {
            Some(line_starts.span_at(source, window[0].1, window.last()?.2, SpanPrecision::Token))
        } else {
            None
        }
    })
}

fn line_words_from_start(source: &str, start: usize) -> Vec<(String, usize, usize, bool)> {
    let end = source[start..]
        .find('\n')
        .map_or(source.len(), |offset| start + offset);
    let raw = source.get(start..end).unwrap_or("");
    let line_text = raw.strip_suffix('\r').unwrap_or(raw);
    let content = parser::strip_comment(line_text);
    let mut words = Vec::new();
    let mut index = 0;
    let bytes = content.as_bytes();
    while index < bytes.len() {
        if matches!(
            bytes[index],
            b' ' | b'\t' | b'\r' | b'[' | b']' | b'{' | b'}' | b':' | b','
        ) {
            index += 1;
            continue;
        }
        let token_start = index;
        let quoted = bytes[index] == b'"';
        if quoted {
            index += 1;
            let mut escaped = false;
            while index < bytes.len() {
                let byte = bytes[index];
                index += 1;
                if escaped {
                    escaped = false;
                } else if byte == b'\\' {
                    escaped = true;
                } else if byte == b'"' {
                    break;
                }
            }
        } else {
            while index < bytes.len()
                && !matches!(
                    bytes[index],
                    b' ' | b'\t' | b'\r' | b'[' | b']' | b'{' | b'}' | b':' | b',' | b'"'
                )
            {
                index += 1;
            }
        }
        words.push((
            content[token_start..index].to_owned(),
            start + token_start,
            start + index,
            quoted,
        ));
    }
    words
}

fn parameter_value_span_at(
    source: &str,
    line: usize,
    name: &str,
    line_starts: &LineStarts,
) -> Option<SourceSpan> {
    let words = line_words_from_start(source, line_starts.start(line));
    let parameter_index = find_parameter_index(&words, name)?;
    let value = words.get(parameter_index + 1)?;
    Some(line_starts.span_at(source, value.1, value.2, SpanPrecision::Token))
}

fn find_parameter_span_at(
    source: &str,
    line: usize,
    name: &str,
    line_starts: &LineStarts,
) -> Option<SourceSpan> {
    let words = line_words_from_start(source, line_starts.start(line));
    let index = find_parameter_index(&words, name)?;
    let token = &words[index];
    Some(line_starts.span_at(source, token.1, token.2, SpanPrecision::Token))
}

fn find_parameter_index(words: &[(String, usize, usize, bool)], name: &str) -> Option<usize> {
    let mut index = words.iter().position(|word| !word.3 && word.0 == "with")? + 1;
    while index < words.len() {
        let (candidate, _, _, quoted) = &words[index];
        if !quoted && candidate == name {
            return Some(index);
        }
        if *quoted || candidate == "and" || candidate == "cache" {
            return None;
        }
        index += 1;
        while index < words.len() && (words[index].3 || words[index].0 != "and") {
            index += 1;
        }
        if index < words.len() && words[index].0 == "and" {
            index += 1;
            if words.get(index).is_some_and(|word| word.0 == "cache") {
                return None;
            }
        }
    }
    None
}

/// Why a machine-applicable fix was not applied by `apply_machine_fixes`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixSkipReason {
    /// An edit has a span outside the source or not on UTF-8 character boundaries.
    InvalidSpan,
    /// An edit overlaps an edit that was already applied (or another edit of the same fix).
    Overlap,
    /// Applying the fix would make a text that parses stop parsing.
    ParseWorse,
}

/// Result of applying machine-applicable fixes to one source text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedFixes {
    /// The source with every accepted fix applied; equal to the input when none applied.
    pub text: String,
    /// Indexes into the diagnostics slice whose first fix was applied, in application order.
    pub applied: Vec<usize>,
    /// Indexes of diagnostics whose first fix was not applied, with the reason.
    pub skipped: Vec<(usize, FixSkipReason)>,
}

/// Keys that the published check schema (`docs/check-result.schema.json`) marks as
/// required, per object kind. The compact form keeps them even when their value is
/// null, false or empty.
const CHECK_RESULT_REQUIRED: &[&str] = &[
    "protocol",
    "validation",
    "ok",
    "path",
    "path_bytes",
    "diagnostics",
];
const DIAGNOSTIC_REQUIRED: &[&str] = &["severity", "code", "message"];
const SPAN_REQUIRED: &[&str] = &[
    "start_byte",
    "end_byte",
    "line",
    "column",
    "end_line",
    "end_column",
    "precision",
];
const FIX_REQUIRED: &[&str] = &["message", "edits"];
const EDIT_REQUIRED: &[&str] = &["replacement"];
const RELATED_REQUIRED: &[&str] = &["message", "span"];

/// Renders a check result, the object `check --json` writes, as one line of compact JSON.
///
/// The compact form carries the same information as the full form. It omits:
/// - every key whose value is null, false, an empty array or an empty object, except the
///   keys the schema requires (so `"ok": false` and `"diagnostics": []` stay);
/// - a `path_bytes` array whose bytes are valid UTF-8 and equal the sibling `path`
///   string, so the path is written once; a path that is not UTF-8 keeps its array;
/// - the `span` of an edit that equals the span of its diagnostic.
///
/// The protocol id stays `execute.check/1`, as `inspect --json=compact` keeps its id.
/// The schema requires `path_bytes` and an edit's `span`, so this form does not validate
/// against `docs/check-result.schema.json` as it stands.
pub fn render_check_compact(result: &JsonValue) -> String {
    let compact = match result.as_object() {
        Some(object) => {
            let mut compact = compact_object(object, CHECK_RESULT_REQUIRED);
            compact_list(object, &mut compact, "diagnostics", compact_diagnostic);
            JsonValue::Object(compact)
        }
        None => result.clone(),
    };
    serde_json::to_string(&compact).unwrap_or_default()
}

fn compact_object(
    object: &serde_json::Map<String, JsonValue>,
    required: &[&str],
) -> serde_json::Map<String, JsonValue> {
    let path_bytes_is_redundant = path_bytes_matches_path(object);
    object
        .iter()
        .filter(|(key, value)| {
            let redundant = key.as_str() == "path_bytes" && path_bytes_is_redundant;
            let kept = required.contains(&key.as_str()) || !is_default_value(value);
            !redundant && kept
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

/// Replaces the items of an array key that the compact object kept.
fn compact_list(
    object: &serde_json::Map<String, JsonValue>,
    compact: &mut serde_json::Map<String, JsonValue>,
    key: &str,
    item: impl Fn(&JsonValue) -> JsonValue,
) {
    if !compact.contains_key(key) {
        return;
    }
    if let Some(JsonValue::Array(items)) = object.get(key) {
        compact.insert(
            key.to_owned(),
            JsonValue::Array(items.iter().map(item).collect()),
        );
    }
}

fn compact_diagnostic(diagnostic: &JsonValue) -> JsonValue {
    let Some(object) = diagnostic.as_object() else {
        return diagnostic.clone();
    };
    let mut compact = compact_object(object, DIAGNOSTIC_REQUIRED);
    let span = object.get("span");
    if let Some(span) = span {
        compact.insert("span".to_owned(), compact_span(span));
    }
    compact_list(object, &mut compact, "fixes", |fix| compact_fix(fix, span));
    compact_list(object, &mut compact, "related", compact_related);
    JsonValue::Object(compact)
}

fn compact_related(related: &JsonValue) -> JsonValue {
    let Some(object) = related.as_object() else {
        return related.clone();
    };
    let mut compact = compact_object(object, RELATED_REQUIRED);
    if let Some(span) = object.get("span") {
        compact.insert("span".to_owned(), compact_span(span));
    }
    JsonValue::Object(compact)
}

fn compact_span(span: &JsonValue) -> JsonValue {
    match span.as_object() {
        Some(object) => JsonValue::Object(compact_object(object, SPAN_REQUIRED)),
        None => span.clone(),
    }
}

fn compact_fix(fix: &JsonValue, diagnostic_span: Option<&JsonValue>) -> JsonValue {
    let Some(object) = fix.as_object() else {
        return fix.clone();
    };
    let mut compact = compact_object(object, FIX_REQUIRED);
    compact_list(object, &mut compact, "edits", |edit| {
        compact_edit(edit, diagnostic_span)
    });
    JsonValue::Object(compact)
}

fn compact_edit(edit: &JsonValue, diagnostic_span: Option<&JsonValue>) -> JsonValue {
    let Some(object) = edit.as_object() else {
        return edit.clone();
    };
    let mut compact = compact_object(object, EDIT_REQUIRED);
    if let Some(edit_span) = object.get("span") {
        if Some(edit_span) == diagnostic_span {
            compact.remove("span");
        } else {
            compact.insert("span".to_owned(), compact_span(edit_span));
        }
    }
    JsonValue::Object(compact)
}

/// Whether `path_bytes` is valid UTF-8 and equal to the object's `path` string.
fn path_bytes_matches_path(object: &serde_json::Map<String, JsonValue>) -> bool {
    let (Some(JsonValue::String(path)), Some(JsonValue::Array(bytes))) =
        (object.get("path"), object.get("path_bytes"))
    else {
        return false;
    };
    let Some(raw) = bytes
        .iter()
        .map(|byte| byte.as_u64().and_then(|byte| u8::try_from(byte).ok()))
        .collect::<Option<Vec<u8>>>()
    else {
        return false;
    };
    std::str::from_utf8(&raw).is_ok_and(|text| text == path.as_str())
}

fn is_default_value(value: &JsonValue) -> bool {
    match value {
        JsonValue::Null => true,
        JsonValue::Bool(flag) => !flag,
        JsonValue::Array(items) => items.is_empty(),
        JsonValue::Object(fields) => fields.is_empty(),
        JsonValue::String(_) | JsonValue::Number(_) => false,
    }
}

/// Apply the first (most likely) machine-applicable fix of each diagnostic to `source`.
///
/// Diagnostics are visited in source order, so an earlier fix wins a conflict. A fix is
/// skipped when any of its edits overlaps an edit already accepted, when its spans are
/// invalid, or when the text would stop parsing although the text before it parsed.
/// Only the text inside accepted edit spans changes. On CRLF text, newlines that a
/// replacement introduces become CRLF too. This is a single pass: the caller re-checks.
pub fn apply_machine_fixes(source: &str, diagnostics: &[Diagnostic]) -> AppliedFixes {
    let crlf = source.contains("\r\n");
    let mut candidates: Vec<(usize, &SuggestedFix)> = diagnostics
        .iter()
        .enumerate()
        .filter_map(|(index, diagnostic)| diagnostic.fixes.first().map(|fix| (index, fix)))
        .collect();
    candidates.sort_by_key(|(index, fix)| {
        let first = fix
            .edits
            .iter()
            .map(|edit| edit.span.start_byte)
            .min()
            .unwrap_or(usize::MAX);
        (first, *index)
    });

    let mut current = source.to_owned();
    let mut accepted: Vec<(usize, usize, String)> = Vec::new();
    let mut applied = Vec::new();
    let mut skipped = Vec::new();
    for (index, fix) in candidates {
        let mut edits: Vec<(usize, usize, String)> = Vec::with_capacity(fix.edits.len());
        let mut reason = None;
        for edit in &fix.edits {
            let (start, end) = (edit.span.start_byte, edit.span.end_byte);
            // `get` rejects reversed, out-of-range and mid-character spans alike.
            if source.get(start..end).is_none() {
                reason = Some(FixSkipReason::InvalidSpan);
                break;
            }
            let replacement = if crlf {
                crlf_newlines(&edit.replacement)
            } else {
                edit.replacement.clone()
            };
            edits.push((start, end, replacement));
        }
        if reason.is_none() {
            let overlaps_fix = edits.iter().enumerate().any(|(position, (start, end, _))| {
                edits[position + 1..]
                    .iter()
                    .any(|(other_start, other_end, _)| {
                        edits_overlap((*start, *end), (*other_start, *other_end))
                    })
            });
            let overlaps_applied = edits.iter().any(|(start, end, _)| {
                accepted.iter().any(|(other_start, other_end, _)| {
                    edits_overlap((*start, *end), (*other_start, *other_end))
                })
            });
            if overlaps_fix || overlaps_applied {
                reason = Some(FixSkipReason::Overlap);
            }
        }
        if reason.is_none() {
            let mut combined = accepted.clone();
            combined.extend(edits.iter().cloned());
            let candidate = splice(source, &combined);
            if parses(&candidate) || !parses(&current) {
                accepted = combined;
                current = candidate;
                applied.push(index);
            } else {
                reason = Some(FixSkipReason::ParseWorse);
            }
        }
        if let Some(reason) = reason {
            skipped.push((index, reason));
        }
    }
    AppliedFixes {
        text: current,
        applied,
        skipped,
    }
}

/// Whether two edit ranges conflict. Two insertions conflict only at the same point.
fn edits_overlap(first: (usize, usize), second: (usize, usize)) -> bool {
    if first.0 == first.1 && second.0 == second.1 {
        return first.0 == second.0;
    }
    first.0 < second.1 && second.0 < first.1
}

/// Splice non-overlapping edits into `source`. The caller has validated the spans.
fn splice(source: &str, edits: &[(usize, usize, String)]) -> String {
    let mut ordered: Vec<&(usize, usize, String)> = edits.iter().collect();
    ordered.sort_by_key(|(start, end, _)| (*start, *end));
    let mut output = String::with_capacity(source.len());
    let mut position = 0;
    for (start, end, replacement) in ordered {
        output.push_str(&source[position..*start]);
        output.push_str(replacement);
        position = *end;
    }
    output.push_str(&source[position..]);
    output
}

/// Make every newline in `replacement` a CRLF pair, keeping existing CRLF pairs as they are.
fn crlf_newlines(replacement: &str) -> String {
    let mut output = String::with_capacity(replacement.len());
    let mut previous = '\0';
    for character in replacement.chars() {
        if character == '\n' && previous != '\r' {
            output.push('\r');
        }
        output.push(character);
        previous = character;
    }
    output
}

fn parses(source: &str) -> bool {
    parser::parse(source).is_ok()
}

/// Options controlling selective and effect-gated machine fix application.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FixOptions {
    /// Allow fixes that touch effectful or mutating steps (`--fix=effects`).
    pub allow_effects: bool,
    /// When non-empty, apply only fixes attached to diagnostics whose code is listed (`--only`).
    pub only_codes: BTreeSet<String>,
}

/// Record of one machine fix applied during `check --fix`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppliedFixRecord {
    pub code: String,
    pub message: String,
    pub line: usize,
    pub edits: Vec<TextEdit>,
}

/// Why a candidate fix was not applied by [`apply_machine_fixes_with_options`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MachineFixSkipReason {
    /// An edit has a span outside the source or not on UTF-8 character boundaries.
    InvalidSpan,
    /// An edit overlaps an edit that was already applied (or another edit of the same fix).
    Overlap,
    /// Applying the fix would make a text that parses stop parsing.
    ParseWorse,
    /// The diagnostic code was excluded by `--only`.
    Filtered,
    /// The fix touches an effectful or mutating step and `--fix=effects` was not supplied.
    EffectfulStep,
}

/// Result of applying machine-applicable fixes under [`FixOptions`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineFixResult {
    /// The source with every accepted fix applied; equal to the input when none applied.
    pub text: String,
    /// Indexes into the diagnostics slice whose first fix was applied, in application order.
    pub applied: Vec<usize>,
    /// Indexes of diagnostics whose first fix was skipped or refused, with the reason.
    pub skipped: Vec<(usize, MachineFixSkipReason)>,
}

/// Returns `true` when any step on the source lines touched by `fix` is effectful or mutating.
pub fn fix_touches_effectful_step(source: &str, fix: &SuggestedFix, registry: &Registry) -> bool {
    let line_starts = LineStarts::new(source);
    let mut touched_lines = BTreeSet::new();
    for edit in &fix.edits {
        let (start, end) = (edit.span.start_byte, edit.span.end_byte);
        if source.get(start..end).is_none() {
            continue;
        }
        let start_line = line_starts.position(source, start).0;
        let last_byte = if end > start {
            source[start..end]
                .char_indices()
                .next_back()
                .map_or(start, |(relative, _)| start + relative)
        } else {
            start
        };
        let end_line = line_starts.position(source, last_byte).0;
        for line in start_line..=end_line {
            touched_lines.insert(line);
        }
    }
    if touched_lines.is_empty() {
        return false;
    }
    if let Ok(program) = parser::parse(source) {
        let check_steps = |steps: &[Step]| {
            steps.iter().any(|step| {
                touched_lines.contains(&step.line) && step_is_effectful(&step.kind, registry)
            })
        };
        if check_steps(&program.steps)
            || program
                .definitions
                .values()
                .any(|definition| check_steps(&definition.steps))
        {
            return true;
        }
    }
    touched_lines.into_iter().any(|line| {
        let words = line_words_from_start(source, line_starts.start(line));
        let unquoted: Vec<&str> = words
            .iter()
            .filter(|(_, _, _, quoted)| !*quoted)
            .map(|(text, _, _, _)| text.as_str())
            .collect();
        matches!(
            unquoted.as_slice(),
            ["then", "save" | "append", ..]
                | ["launch", "detached", ..]
                | ["hand", "over", ..]
                | ["spawn", ..]
                | ["cancel", ..]
                | ["use", "environment", ..]
        ) || unquoted.windows(3).any(|window| {
            matches!(
                window,
                ["and", "stderr", "to"] | ["and", "stderr", "appended"]
            )
        })
    })
}

fn step_is_effectful(kind: &StepKind, registry: &Registry) -> bool {
    match kind {
        StepKind::Save { .. }
        | StepKind::Append { .. }
        | StepKind::HandOver
        | StepKind::LaunchDetached { .. }
        | StepKind::Environment { .. }
        | StepKind::SpawnJob { .. }
        | StepKind::CancelJob { .. } => true,
        StepKind::Redirect { target, .. } => matches!(
            target,
            crate::ast::RedirectTarget::StderrFile | crate::ast::RedirectTarget::StderrAppend
        ),
        StepKind::Invoke { call, .. } | StepKind::CallProgram { call, .. } => {
            invocation_is_effectful(call, registry)
        }
        StepKind::IfCommand { call, .. } => invocation_is_effectful(call, registry),
        StepKind::Loop {
            kind: crate::ast::LoopKind::WhileCommand { call, .. },
            ..
        } => invocation_is_effectful(call, registry),
        StepKind::TaskGroup { tasks, .. } => tasks
            .iter()
            .any(|call| invocation_is_effectful(call, registry)),
        _ => false,
    }
}

fn invocation_is_effectful(call: &Invocation, registry: &Registry) -> bool {
    if call.direct {
        return false;
    }
    let Ok(manifest) = registry.resolve_call(call) else {
        return false;
    };
    let Some(contract) = manifest.execution_contract() else {
        return false;
    };
    !crate::contracts::effects_are_read_only(&contract.effects)
}

/// Apply the first (most likely) machine-applicable fix of each diagnostic to `source`,
/// enforcing optional diagnostic code filtering and effect-safety gating.
pub fn apply_machine_fixes_with_options(
    source: &str,
    diagnostics: &[Diagnostic],
    registry: &Registry,
    options: &FixOptions,
) -> MachineFixResult {
    let crlf = source.contains("\r\n");
    let mut candidates: Vec<(usize, &SuggestedFix)> = Vec::new();
    let mut skipped = Vec::new();
    for (index, diagnostic) in diagnostics.iter().enumerate() {
        let Some(fix) = diagnostic.fixes.first() else {
            continue;
        };
        if !options.only_codes.is_empty() && !options.only_codes.contains(&diagnostic.code) {
            skipped.push((index, MachineFixSkipReason::Filtered));
            continue;
        }
        if !options.allow_effects && fix_touches_effectful_step(source, fix, registry) {
            skipped.push((index, MachineFixSkipReason::EffectfulStep));
            continue;
        }
        candidates.push((index, fix));
    }
    candidates.sort_by_key(|(index, fix)| {
        let first = fix
            .edits
            .iter()
            .map(|edit| edit.span.start_byte)
            .min()
            .unwrap_or(usize::MAX);
        (first, *index)
    });

    let mut current = source.to_owned();
    let mut accepted: Vec<(usize, usize, String)> = Vec::new();
    let mut applied = Vec::new();
    for (index, fix) in candidates {
        let mut edits: Vec<(usize, usize, String)> = Vec::with_capacity(fix.edits.len());
        let mut reason = None;
        for edit in &fix.edits {
            let (start, end) = (edit.span.start_byte, edit.span.end_byte);
            if source.get(start..end).is_none() {
                reason = Some(MachineFixSkipReason::InvalidSpan);
                break;
            }
            let replacement = if crlf {
                crlf_newlines(&edit.replacement)
            } else {
                edit.replacement.clone()
            };
            edits.push((start, end, replacement));
        }
        if reason.is_none() {
            let overlaps_fix = edits.iter().enumerate().any(|(position, (start, end, _))| {
                edits[position + 1..]
                    .iter()
                    .any(|(other_start, other_end, _)| {
                        edits_overlap((*start, *end), (*other_start, *other_end))
                    })
            });
            let overlaps_applied = edits.iter().any(|(start, end, _)| {
                accepted.iter().any(|(other_start, other_end, _)| {
                    edits_overlap((*start, *end), (*other_start, *other_end))
                })
            });
            if overlaps_fix || overlaps_applied {
                reason = Some(MachineFixSkipReason::Overlap);
            }
        }
        if reason.is_none() {
            let mut combined = accepted.clone();
            combined.extend(edits.iter().cloned());
            let candidate = splice(source, &combined);
            if parses(&candidate) || !parses(&current) {
                accepted = combined;
                current = candidate;
                applied.push(index);
            } else {
                reason = Some(MachineFixSkipReason::ParseWorse);
            }
        }
        if let Some(reason) = reason {
            skipped.push((index, reason));
        }
    }
    skipped.sort_by_key(|(index, _)| *index);
    MachineFixResult {
        text: current,
        applied,
        skipped,
    }
}

/// Render a unified diff between `original` and `modified` using `label` for the
/// `---`/`+++` headers. Returns an empty string when the two texts are identical.
pub fn unified_diff(label: &str, original: &str, modified: &str) -> String {
    if original == modified {
        return String::new();
    }
    let old_lines: Vec<&str> = original.split_inclusive('\n').collect();
    let new_lines: Vec<&str> = modified.split_inclusive('\n').collect();
    let mut prefix = 0;
    while prefix < old_lines.len()
        && prefix < new_lines.len()
        && old_lines[prefix] == new_lines[prefix]
    {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < old_lines.len() - prefix
        && suffix < new_lines.len() - prefix
        && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }
    let old_mid = &old_lines[prefix..old_lines.len() - suffix];
    let new_mid = &new_lines[prefix..new_lines.len() - suffix];
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Op {
        Equal(usize, usize),
        Delete(usize),
        Insert(usize),
    }
    let mut ops = Vec::with_capacity(old_lines.len() + new_lines.len());
    for i in 0..prefix {
        ops.push(Op::Equal(i, i));
    }
    if old_mid.len().saturating_mul(new_mid.len()) <= 250_000 {
        let m = old_mid.len();
        let n = new_mid.len();
        let width = n + 1;
        let mut lcs = vec![0usize; (m + 1) * width];
        for i in (0..m).rev() {
            for j in (0..n).rev() {
                lcs[i * width + j] = if old_mid[i] == new_mid[j] {
                    lcs[(i + 1) * width + (j + 1)] + 1
                } else {
                    lcs[(i + 1) * width + j].max(lcs[i * width + (j + 1)])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < m && j < n {
            if old_mid[i] == new_mid[j] {
                ops.push(Op::Equal(prefix + i, prefix + j));
                i += 1;
                j += 1;
            } else if lcs[(i + 1) * width + j] >= lcs[i * width + (j + 1)] {
                ops.push(Op::Delete(prefix + i));
                i += 1;
            } else {
                ops.push(Op::Insert(prefix + j));
                j += 1;
            }
        }
        while i < m {
            ops.push(Op::Delete(prefix + i));
            i += 1;
        }
        while j < n {
            ops.push(Op::Insert(prefix + j));
            j += 1;
        }
    } else {
        for i in 0..old_mid.len() {
            ops.push(Op::Delete(prefix + i));
        }
        for j in 0..new_mid.len() {
            ops.push(Op::Insert(prefix + j));
        }
    }
    let old_tail = old_lines.len() - suffix;
    let new_tail = new_lines.len() - suffix;
    for k in 0..suffix {
        ops.push(Op::Equal(old_tail + k, new_tail + k));
    }
    const CONTEXT: usize = 3;
    let change_indices: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter_map(|(idx, op)| (!matches!(op, Op::Equal(_, _))).then_some(idx))
        .collect();
    if change_indices.is_empty() {
        return String::new();
    }
    let mut hunks: Vec<(usize, usize)> = Vec::new();
    let mut start = change_indices[0].saturating_sub(CONTEXT);
    let mut end = (change_indices[0] + CONTEXT + 1).min(ops.len());
    for &idx in &change_indices[1..] {
        let next_start = idx.saturating_sub(CONTEXT);
        let next_end = (idx + CONTEXT + 1).min(ops.len());
        if next_start <= end {
            end = next_end;
        } else {
            hunks.push((start, end));
            start = next_start;
            end = next_end;
        }
    }
    hunks.push((start, end));

    let mut out = String::new();
    out.push_str(&format!("--- a/{label}\n+++ b/{label}\n"));
    let push_line = |out: &mut String, prefix_char: char, line: &str| {
        out.push(prefix_char);
        out.push_str(line);
        if !line.ends_with('\n') {
            out.push_str("\n\\ No newline at end of file\n");
        }
    };
    let mut old_pos = 0usize;
    let mut new_pos = 0usize;
    let mut op_cursor = 0usize;
    for (hunk_start, hunk_end) in hunks {
        while op_cursor < hunk_start {
            match ops[op_cursor] {
                Op::Equal(_, _) => {
                    old_pos += 1;
                    new_pos += 1;
                }
                Op::Delete(_) => old_pos += 1,
                Op::Insert(_) => new_pos += 1,
            }
            op_cursor += 1;
        }
        let slice = &ops[hunk_start..hunk_end];
        let old_count = slice
            .iter()
            .filter(|op| matches!(op, Op::Equal(_, _) | Op::Delete(_)))
            .count();
        let new_count = slice
            .iter()
            .filter(|op| matches!(op, Op::Equal(_, _) | Op::Insert(_)))
            .count();
        let old_start = if old_count == 0 { old_pos } else { old_pos + 1 };
        let new_start = if new_count == 0 { new_pos } else { new_pos + 1 };
        out.push_str(&format!(
            "@@ -{old_start},{old_count} +{new_start},{new_count} @@\n"
        ));
        for op in slice {
            match *op {
                Op::Equal(o, _) => push_line(&mut out, ' ', old_lines[o]),
                Op::Delete(o) => push_line(&mut out, '-', old_lines[o]),
                Op::Insert(n) => push_line(&mut out, '+', new_lines[n]),
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contracts::{OutputType, ValueSchema};
    use serde_json::json;
    use std::collections::BTreeMap;

    #[test]
    fn static_json_pointer_selection_observes_runtime_segment_limit() {
        let mut document = Value::Null;
        for _ in 0..crate::contracts::JSON_POINTER_MAX_SEGMENTS {
            document = Value::Record(BTreeMap::from([("a".to_owned(), document)]));
        }
        let at_limit = "/a".repeat(crate::contracts::JSON_POINTER_MAX_SEGMENTS);
        assert!(matches!(
            static_json_pointer_selection(&document, &at_limit),
            Some(Value::Null)
        ));

        let over_limit = format!("{at_limit}/a");
        assert!(static_json_pointer_selection(&document, &over_limit).is_none());
    }

    #[test]
    fn inferred_integer_domains_must_fit_parameter_bounds() {
        let signed = json!({"type":"integer","minimum":i64::MIN,"maximum":i64::MAX});
        let unsigned = json!({"type":"integer","minimum":0,"maximum":u64::MAX});
        let usize_schema = json!({"type":"integer","minimum":0,"maximum":usize::MAX as u64});
        assert!(output_type_matches_parameter(OutputType::Integer, &signed));
        assert!(!output_type_matches_parameter(
            OutputType::UnsignedInteger,
            &signed
        ));
        assert!(output_type_matches_parameter(
            OutputType::Integer,
            &unsigned
        ));
        assert!(output_type_matches_parameter(
            OutputType::UnsignedInteger,
            &unsigned
        ));
        assert!(output_type_matches_parameter(
            OutputType::Integer,
            &usize_schema
        ));
        assert_eq!(
            output_type_matches_parameter(OutputType::UnsignedInteger, &usize_schema),
            usize::MAX as u128 >= u64::MAX as u128
        );
    }

    #[cfg(windows)]
    #[test]
    fn resolution_suggestions_skip_batch_files_and_match_exe_stems() {
        assert_eq!(
            executable_candidate_name(std::ffi::OsStr::new("tool.bat")),
            None
        );
        assert_eq!(
            executable_candidate_name(std::ffi::OsStr::new("tool.cmd")),
            None
        );
        assert_eq!(
            executable_candidate_name(std::ffi::OsStr::new("printf.exe")),
            Some("printf".into())
        );
    }

    #[test]
    fn independent_line_errors_have_stable_line_spans() {
        let source = "run\nread file\n";
        let diagnostics = analyze_source(source, &Registry::default());
        assert!(diagnostics.len() >= 2, "{diagnostics:#?}");
        assert_eq!(diagnostics[0].span.start_byte, 0);
        assert_eq!(diagnostics[0].span.line, 1);
        assert_eq!(diagnostics[0].span.precision, SpanPrecision::Line);
        assert_eq!(diagnostics[1].span.line, 2);
    }

    #[test]
    fn logical_statements_labels_suffixes_and_raw_blocks_validate() {
        let sources = [
            "fetch: run \"printf\" with arguments [\"hello\\n\"]\n",
            "run \"printf\" with arguments [\n  \"%s %s\\n\",\n  \"a\",\n  \"b\"\n]\n",
            "use value \"\"\"\nsay \"hi\" # not a comment\n  indented [\n\"\"\"\nthen cat\n",
            "run \"ls\" with arguments [\"-v\"] and stderr to \"e.log\"\n",
            "run \"env\" and environment {\"A\": \"1\"}\n",
        ];
        for source in sources {
            let errors = analyze_source(source, &Registry::default())
                .into_iter()
                .filter(|diagnostic| diagnostic.code.starts_with("parse."))
                .collect::<Vec<_>>();
            assert!(errors.is_empty(), "{source:?}: {errors:#?}");
        }
    }

    #[test]
    fn stray_word_does_not_choose_a_published_parse_code() {
        let diagnostics = analyze_source("run \"printf\" tabs\n", &Registry::default());
        assert!(diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "parse.syntax"));
    }

    #[test]
    fn invisible_format_controls_are_reported_with_token_spans() {
        let source = "run \"printf\" with arguments [\"x\u{202e}y\"]\n";
        let diagnostic = analyze_source(source, &Registry::default())
            .into_iter()
            .find(|diagnostic| diagnostic.code == "source.invisible_format")
            .expect("format control is diagnosed");
        assert_eq!(diagnostic.span.precision, SpanPrecision::Token);
        assert_eq!(
            &source[diagnostic.span.start_byte..diagnostic.span.end_byte],
            "\u{202e}"
        );
    }

    #[test]
    fn schema_mismatches_explain_nested_types() {
        let output = ValueSchema {
            min_items: None,
            scalar_only: false,
            additional_properties: None,
            min_properties: None,
            max_properties: None,
            nonempty: false,
            kind: OutputType::Record,
            nullable: false,
            items: None,
            fields: BTreeMap::from([(
                "count".into(),
                ValueSchema {
                    min_items: None,
                    scalar_only: false,
                    additional_properties: None,
                    min_properties: None,
                    max_properties: None,
                    nonempty: false,
                    kind: OutputType::Text,
                    nullable: false,
                    items: None,
                    fields: BTreeMap::new(),
                    required: vec![],
                    enum_values: None,
                    single_line: false,
                    minimum: None,
                    pattern: None,
                },
            )]),
            required: vec!["count".into()],
            enum_values: None,
            single_line: false,
            minimum: None,
            pattern: None,
        };
        let input = ValueSchema {
            min_items: None,
            scalar_only: false,
            additional_properties: None,
            min_properties: None,
            max_properties: None,
            nonempty: false,
            kind: OutputType::Record,
            nullable: false,
            items: None,
            fields: BTreeMap::from([(
                "count".into(),
                ValueSchema {
                    min_items: None,
                    scalar_only: false,
                    additional_properties: None,
                    min_properties: None,
                    max_properties: None,
                    nonempty: false,
                    kind: OutputType::Integer,
                    nullable: false,
                    items: None,
                    fields: BTreeMap::new(),
                    required: vec![],
                    enum_values: None,
                    single_line: false,
                    minimum: None,
                    pattern: None,
                },
            )]),
            required: vec!["count".into()],
            enum_values: None,
            single_line: false,
            minimum: None,
            pattern: None,
        };
        assert_eq!(
            schema_mismatch_reasons(&output, &input, "stdout", "stdin"),
            vec!["stdout → stdin.count is text, expected integer"]
        );
    }

    #[test]
    fn nested_string_patterns_are_directional_compatibility_refinements() {
        let text = |pattern| ValueSchema {
            min_items: None,
            kind: OutputType::Text,
            scalar_only: false,
            additional_properties: None,
            min_properties: None,
            max_properties: None,
            nonempty: false,
            nullable: false,
            items: None,
            fields: BTreeMap::new(),
            required: Vec::new(),
            enum_values: None,
            single_line: false,
            pattern,
            minimum: None,
        };
        let record = |mode| ValueSchema {
            min_items: None,
            kind: OutputType::Record,
            scalar_only: false,
            additional_properties: None,
            min_properties: None,
            max_properties: None,
            nonempty: false,
            nullable: false,
            items: None,
            fields: BTreeMap::from([("mode".into(), mode)]),
            required: vec!["mode".into()],
            enum_values: None,
            single_line: false,
            pattern: None,
            minimum: None,
        };
        let list = |item| ValueSchema {
            min_items: None,
            kind: OutputType::List,
            scalar_only: false,
            additional_properties: None,
            min_properties: None,
            max_properties: None,
            nonempty: false,
            nullable: false,
            items: Some(Box::new(item)),
            fields: BTreeMap::new(),
            required: Vec::new(),
            enum_values: None,
            single_line: false,
            pattern: None,
            minimum: None,
        };

        let unconstrained = list(record(text(None)));
        let octal = list(record(text(Some(StringPattern::OctalMode))));
        let hex = list(record(text(Some(StringPattern::HexColorOptionalHash))));

        assert!(!schemas_compatible(&unconstrained, &octal));
        assert!(schemas_compatible(&octal, &unconstrained));
        assert!(!schemas_compatible(&octal, &hex));
        let octal_enum = list(record(ValueSchema {
            min_items: None,
            kind: OutputType::Text,
            scalar_only: false,
            additional_properties: None,
            min_properties: None,
            max_properties: None,
            nonempty: false,
            nullable: false,
            items: None,
            fields: BTreeMap::new(),
            required: Vec::new(),
            enum_values: Some(vec!["0644".into(), "0755".into()]),
            single_line: false,
            pattern: None,
            minimum: None,
        }));
        assert!(schemas_compatible(&octal_enum, &octal));
        let invalid_octal_enum = list(record(ValueSchema {
            min_items: None,
            kind: OutputType::Text,
            scalar_only: false,
            additional_properties: None,
            min_properties: None,
            max_properties: None,
            nonempty: false,
            nullable: false,
            items: None,
            fields: BTreeMap::new(),
            required: Vec::new(),
            enum_values: Some(vec!["8888".into()]),
            single_line: false,
            pattern: None,
            minimum: None,
        }));
        assert!(!schemas_compatible(&invalid_octal_enum, &octal));
        let broad_to_octal = schema_mismatch_reasons(&unconstrained, &octal, "source", "target");
        assert_eq!(
            broad_to_octal,
            vec!["source → target[].mode does not guarantee the input's required string pattern"]
        );
        assert!(schema_mismatch_reasons(&octal, &unconstrained, "source", "target").is_empty());
        let octal_to_hex = schema_mismatch_reasons(&octal, &hex, "source", "target");
        assert_eq!(
            octal_to_hex,
            vec!["source → target[].mode does not guarantee the input's required string pattern"]
        );
    }

    #[test]
    fn nullable_output_flows_only_to_nullable_or_nonnullable_inputs_safely() {
        let nonnullable = ValueSchema {
            min_items: None,
            scalar_only: false,
            additional_properties: None,
            min_properties: None,
            max_properties: None,
            nonempty: false,
            kind: OutputType::Text,
            nullable: false,
            items: None,
            fields: BTreeMap::new(),
            required: vec![],
            enum_values: None,
            single_line: false,
            minimum: None,
            pattern: None,
        };
        let nullable = ValueSchema {
            min_items: None,
            nullable: true,
            ..nonnullable.clone()
        };
        assert!(schemas_compatible(&nonnullable, &nullable));
        assert!(schemas_compatible(&nonnullable, &nonnullable));
        assert!(!schemas_compatible(&nullable, &nonnullable));
        assert!(
            schema_mismatch_reasons(&nullable, &nonnullable, "source", "target")
                .iter()
                .any(|reason| reason.contains("may be null"))
        );
    }

    #[test]
    fn compatibility_uses_directional_json_subtypes_and_record_width_variance() {
        let text = ValueSchema {
            min_items: None,
            scalar_only: false,
            additional_properties: None,
            min_properties: None,
            max_properties: None,
            nonempty: false,
            kind: OutputType::Text,
            nullable: false,
            items: None,
            fields: BTreeMap::new(),
            required: vec![],
            enum_values: None,
            single_line: false,
            minimum: None,
            pattern: None,
        };
        let json = ValueSchema {
            min_items: None,
            scalar_only: false,
            additional_properties: None,
            min_properties: None,
            max_properties: None,
            nonempty: false,
            kind: OutputType::Json,
            ..text.clone()
        };
        let bytes = ValueSchema {
            min_items: None,
            scalar_only: false,
            additional_properties: None,
            min_properties: None,
            max_properties: None,
            nonempty: false,
            kind: OutputType::Bytes,
            ..text.clone()
        };
        assert!(schemas_compatible(&text, &json));
        assert!(!schemas_compatible(&json, &text));
        assert!(!schemas_compatible(&bytes, &json));

        let text_list = ValueSchema {
            min_items: None,
            scalar_only: false,
            additional_properties: None,
            min_properties: None,
            max_properties: None,
            nonempty: false,
            kind: OutputType::List,
            items: Some(Box::new(text.clone())),
            ..text.clone()
        };
        let json_list = ValueSchema {
            min_items: None,
            items: Some(Box::new(json)),
            ..text_list.clone()
        };
        assert!(schemas_compatible(&text_list, &json_list));
        assert!(!schemas_compatible(&json_list, &text_list));

        let output_record = ValueSchema {
            min_items: None,
            scalar_only: false,
            additional_properties: None,
            min_properties: None,
            max_properties: None,
            nonempty: false,
            kind: OutputType::Record,
            fields: BTreeMap::from([("name".into(), text.clone())]),
            required: vec!["name".into()],
            ..text.clone()
        };
        let input_record = ValueSchema {
            min_items: None,
            fields: BTreeMap::from([
                ("name".into(), text.clone()),
                ("optional".into(), text.clone()),
            ]),
            required: vec![],
            ..output_record.clone()
        };
        assert!(schemas_compatible(&output_record, &input_record));
        assert!(output_record.is_assignable_to(&input_record));
        assert!(schemas_compatible(&output_record, &output_record));

        let input_requires_unproduced = ValueSchema {
            min_items: None,
            required: vec!["optional".into()],
            ..input_record.clone()
        };
        assert!(!output_record.is_assignable_to(&input_requires_unproduced));
        assert!(!schemas_compatible(
            &output_record,
            &input_requires_unproduced
        ));

        let output_with_optional = ValueSchema {
            min_items: None,
            fields: BTreeMap::from([
                ("name".into(), text.clone()),
                ("optional".into(), text.clone()),
            ]),
            required: vec!["name".into()],
            ..output_record.clone()
        };
        assert!(!schemas_compatible(&output_with_optional, &output_record));
        assert!(!output_with_optional.is_assignable_to(&output_record));
    }

    #[test]
    fn diagnostics_compatibility_matches_assignability_for_schema_constraints() {
        let base = |kind| ValueSchema {
            min_items: None,
            kind,
            scalar_only: false,
            additional_properties: None,
            min_properties: None,
            max_properties: None,
            nonempty: false,
            nullable: false,
            items: None,
            fields: BTreeMap::new(),
            required: Vec::new(),
            enum_values: None,
            single_line: false,
            minimum: None,
            pattern: None,
        };
        let list = |items| ValueSchema {
            min_items: None,
            items: Some(Box::new(items)),
            ..base(OutputType::List)
        };
        let record_with = |field| ValueSchema {
            min_items: None,
            fields: BTreeMap::from([("value".into(), field)]),
            required: vec!["value".into()],
            ..base(OutputType::Record)
        };
        let pairs = vec![
            (
                base(OutputType::Integer),
                ValueSchema {
                    min_items: None,
                    minimum: Some(serde_json::json!(10).as_number().unwrap().clone()),
                    ..base(OutputType::Integer)
                },
                false,
            ),
            (
                ValueSchema {
                    min_items: None,
                    minimum: Some(serde_json::json!(10).as_number().unwrap().clone()),
                    ..base(OutputType::Integer)
                },
                ValueSchema {
                    min_items: None,
                    minimum: Some(serde_json::json!(5).as_number().unwrap().clone()),
                    ..base(OutputType::Integer)
                },
                true,
            ),
            (
                base(OutputType::Number),
                ValueSchema {
                    min_items: None,
                    minimum: Some(serde_json::json!(0.5).as_number().unwrap().clone()),
                    ..base(OutputType::Number)
                },
                false,
            ),
            (
                base(OutputType::Text),
                ValueSchema {
                    min_items: None,
                    single_line: true,
                    ..base(OutputType::Text)
                },
                false,
            ),
            (
                ValueSchema {
                    min_items: None,
                    single_line: true,
                    nonempty: true,
                    ..base(OutputType::Text)
                },
                base(OutputType::Text),
                true,
            ),
            (
                base(OutputType::Text),
                ValueSchema {
                    min_items: None,
                    nonempty: true,
                    ..base(OutputType::Text)
                },
                false,
            ),
            (
                ValueSchema {
                    min_items: None,
                    enum_values: Some(vec!["ready".into()]),
                    ..base(OutputType::Text)
                },
                ValueSchema {
                    min_items: None,
                    nonempty: true,
                    ..base(OutputType::Text)
                },
                true,
            ),
            (
                ValueSchema {
                    min_items: None,
                    enum_values: Some(vec![" ".into()]),
                    ..base(OutputType::Text)
                },
                ValueSchema {
                    min_items: None,
                    nonempty: true,
                    ..base(OutputType::Text)
                },
                false,
            ),
            (
                ValueSchema {
                    min_items: None,
                    enum_values: Some(vec!["ready".into()]),
                    ..base(OutputType::Text)
                },
                ValueSchema {
                    min_items: None,
                    single_line: true,
                    ..base(OutputType::Text)
                },
                true,
            ),
            (
                ValueSchema {
                    min_items: None,
                    enum_values: Some(vec!["two\nlines".into()]),
                    ..base(OutputType::Text)
                },
                ValueSchema {
                    min_items: None,
                    single_line: true,
                    ..base(OutputType::Text)
                },
                false,
            ),
            (
                ValueSchema {
                    min_items: None,
                    pattern: Some(StringPattern::OctalMode),
                    ..base(OutputType::Text)
                },
                ValueSchema {
                    min_items: None,
                    nonempty: true,
                    single_line: true,
                    ..base(OutputType::Text)
                },
                true,
            ),
            (
                ValueSchema {
                    min_items: None,
                    pattern: Some(StringPattern::HexColorOptionalHash),
                    ..base(OutputType::Text)
                },
                ValueSchema {
                    min_items: None,
                    nonempty: true,
                    single_line: true,
                    ..base(OutputType::Text)
                },
                true,
            ),
            (
                ValueSchema {
                    min_items: None,
                    additional_properties: Some(Box::new(base(OutputType::Text))),
                    ..base(OutputType::Record)
                },
                base(OutputType::Record),
                false,
            ),
            (
                ValueSchema {
                    min_items: None,
                    additional_properties: Some(Box::new(base(OutputType::Text))),
                    ..base(OutputType::Record)
                },
                ValueSchema {
                    min_items: None,
                    additional_properties: Some(Box::new(base(OutputType::Text))),
                    ..base(OutputType::Record)
                },
                true,
            ),
            (
                base(OutputType::Record),
                ValueSchema {
                    min_items: None,
                    additional_properties: Some(Box::new(base(OutputType::Text))),
                    ..base(OutputType::Record)
                },
                true,
            ),
            (
                ValueSchema {
                    min_items: None,
                    min_properties: Some(1),
                    fields: BTreeMap::from([("value".into(), base(OutputType::Text))]),
                    ..base(OutputType::Record)
                },
                ValueSchema {
                    min_items: None,
                    max_properties: Some(0),
                    fields: BTreeMap::from([("value".into(), base(OutputType::Text))]),
                    ..base(OutputType::Record)
                },
                false,
            ),
            (
                list(record_with(base(OutputType::Integer))),
                list(record_with(ValueSchema {
                    min_items: None,
                    minimum: Some(serde_json::json!(1).as_number().unwrap().clone()),
                    ..base(OutputType::Integer)
                })),
                false,
            ),
            (
                list(record_with(ValueSchema {
                    min_items: None,
                    nonempty: false,
                    ..base(OutputType::Text)
                })),
                list(record_with(ValueSchema {
                    min_items: None,
                    nonempty: true,
                    ..base(OutputType::Text)
                })),
                false,
            ),
            (
                list(record_with(ValueSchema {
                    min_items: None,
                    pattern: Some(StringPattern::OctalMode),
                    ..base(OutputType::Text)
                })),
                list(record_with(ValueSchema {
                    min_items: None,
                    nonempty: true,
                    single_line: true,
                    ..base(OutputType::Text)
                })),
                true,
            ),
            (
                list(record_with(ValueSchema {
                    min_items: None,
                    enum_values: Some(vec!["ready".into()]),
                    ..base(OutputType::Text)
                })),
                list(record_with(ValueSchema {
                    min_items: None,
                    nonempty: true,
                    ..base(OutputType::Text)
                })),
                true,
            ),
            (
                list(record_with(ValueSchema {
                    min_items: None,
                    enum_values: Some(vec!["".into(), "ready".into()]),
                    ..base(OutputType::Text)
                })),
                list(record_with(ValueSchema {
                    min_items: None,
                    nonempty: true,
                    ..base(OutputType::Text)
                })),
                false,
            ),
        ];

        for (output, input, expected) in pairs {
            assert_eq!(output.is_assignable_to(&input), expected);
            assert_eq!(schemas_compatible(&output, &input), expected);
            let reasons = schema_mismatch_reasons(&output, &input, "source", "target");
            assert_eq!(reasons.is_empty(), expected, "{output:#?} → {input:#?}");
        }
    }

    #[test]
    fn numeric_and_enum_schemas_are_directional_refinements() {
        let schema = |kind, enum_values| ValueSchema {
            min_items: None,
            scalar_only: false,
            additional_properties: None,
            min_properties: None,
            max_properties: None,
            nonempty: false,
            kind,
            nullable: false,
            items: None,
            fields: BTreeMap::new(),
            required: Vec::new(),
            enum_values,
            single_line: false,
            minimum: None,
            pattern: None,
        };
        let integer = schema(OutputType::Integer, None);
        let number = schema(OutputType::Number, None);
        let json = schema(OutputType::Json, None);
        assert!(schemas_compatible(&integer, &number));
        assert!(!schemas_compatible(&number, &integer));
        assert!(schemas_compatible(&number, &json));
        assert!(schemas_compatible(&integer, &json));
        assert!(!schemas_compatible(&json, &number));

        let unrestricted = schema(OutputType::Text, None);
        let choices = schema(OutputType::Text, Some(vec!["red".into(), "blue".into()]));
        let subset = schema(OutputType::Text, Some(vec!["red".into()]));
        assert!(!schemas_compatible(&unrestricted, &choices));
        assert!(schemas_compatible(&choices, &unrestricted));
        assert!(schemas_compatible(&subset, &choices));
        assert!(!schemas_compatible(&choices, &subset));
    }

    #[test]
    fn parameter_type_checks_honor_nullable_and_any_of_schemas() {
        let nullable_text = json!({ "type": ["string", "null"] });
        assert!(value_matches_schema(
            &Value::String("value".into()),
            &nullable_text
        ));
        assert!(value_matches_schema(&Value::Null, &nullable_text));
        assert!(!value_matches_schema(&Value::Integer(4), &nullable_text));

        let union = json!({ "anyOf": [
            { "type": "integer" },
            { "type": "boolean" }
        ] });
        assert!(value_matches_schema(&Value::Bool(false), &union));
        assert!(!value_matches_schema(
            &Value::String("false".into()),
            &union
        ));
        assert_eq!(schema_type(&union), "integer or boolean");
    }

    #[test]
    fn parameter_type_checks_honor_additional_properties() {
        let schema = json!({
            "type": "object",
            "properties": {"known": {"type": "string"}},
            "additionalProperties": {"type": "integer"}
        });
        let allowed = Value::Record(BTreeMap::from([
            ("known".into(), Value::String("value".into())),
            ("dynamic".into(), Value::Integer(7)),
        ]));
        assert!(value_matches_schema(&allowed, &schema));

        let invalid_additional = Value::Record(BTreeMap::from([(
            "dynamic".into(),
            Value::String("wrong type".into()),
        )]));
        assert!(!value_matches_schema(&invalid_additional, &schema));

        let closed = json!({
            "type": "object",
            "properties": {"known": {"type": "string"}},
            "additionalProperties": false
        });
        assert!(!value_matches_schema(&allowed, &closed));

        let scalar_object = json!({
            "type": "object",
            "properties": {},
            "additionalProperties": {"anyOf": [
                {"type": "string"},
                {"type": "integer"},
                {"type": "number"},
                {"type": "boolean"}
            ]}
        });
        let values = Value::Record(BTreeMap::from([(
            "json".into(),
            Value::Reference("dashboard".into()),
        )]));
        let known_types = BTreeMap::from([("dashboard".into(), OutputType::Text)]);
        assert!(value_matches_schema_with_types(
            &values,
            &scalar_object,
            &known_types
        ));
        let mismatched_types = BTreeMap::from([("dashboard".into(), OutputType::Record)]);
        assert!(!value_matches_schema_with_types(
            &values,
            &scalar_object,
            &mismatched_types
        ));

        let nested_array = json!({
            "type": "object",
            "properties": {
                "items": {"type": "array", "items": {"type": "string"}}
            },
            "additionalProperties": false
        });
        let text_items = Value::Record(BTreeMap::from([(
            "items".into(),
            Value::List(vec![Value::Reference("text".into())]),
        )]));
        assert!(value_matches_schema_with_types(
            &text_items,
            &nested_array,
            &BTreeMap::from([("text".into(), OutputType::Text)])
        ));
        assert!(!value_matches_schema_with_types(
            &text_items,
            &nested_array,
            &BTreeMap::from([("text".into(), OutputType::Integer)])
        ));
        assert!(value_matches_schema_with_types(
            &text_items,
            &nested_array,
            &BTreeMap::new()
        ));
    }

    #[test]
    fn wait_tcp_constraint_follows_effective_runtime_dispatch() {
        let source = "run wait.until with probe \"tcp_port_open\" and host \"8.8.8.8\" and port 443 and timeout_ms 0\n";
        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");
        let bundled =
            Registry::load_default(&manifest_dir, crate::manifest::ManifestCheck::Full).unwrap();
        assert!(analyze_source(source, &bundled)
            .iter()
            .any(|diagnostic| diagnostic.code == "applet.parameter.constraint"));

        let custom_command = json!({
            "name": "wait.until",
            "binary": "custom-wait",
            "parameters": {
                "probe": { "type": "string" },
                "host": { "type": "string" },
                "port": { "type": "integer" },
                "timeout_ms": { "type": "integer" }
            },
            "arguments": [{ "literal": "custom-operation" }]
        })
        .to_string();
        let custom = Registry::from_sources(std::slice::from_ref(&custom_command)).unwrap();
        assert!(!analyze_source(source, &custom)
            .iter()
            .any(|diagnostic| diagnostic.code == "applet.parameter.constraint"));

        let scope_origin = tempfile::tempdir().unwrap();
        let scoped = bundled
            .with_scoped_manifest_sources(&[custom_command], scope_origin.path())
            .unwrap();
        assert!(!analyze_source(source, &scoped)
            .iter()
            .any(|diagnostic| diagnostic.code == "applet.parameter.constraint"));

        // Command manifests can route through the generic helper too. Only a
        // fixed operation literal establishes that it dispatches to wait.until.
        let helper_manifest = json!({
            "name": "fixture.waiter",
            "binary": "@execute-applet",
            "parameters": {
                "probe": { "type": "string" },
                "host": { "type": "string" },
                "port": { "type": "integer" },
                "timeout_ms": { "type": "integer" }
            },
            "arguments": [
                { "literal": "wait.until" },
                { "literal": "--args" },
                { "json_arguments": true }
            ]
        })
        .to_string();
        let helper = Registry::from_sources(&[helper_manifest]).unwrap();
        let helper_source = source.replace("wait.until", "fixture.waiter");
        assert!(analyze_source(&helper_source, &helper)
            .iter()
            .any(|diagnostic| diagnostic.code == "applet.parameter.constraint"));

        let dynamic_helper_manifest = json!({
            "name": "fixture.dynamic_waiter",
            "binary": "@execute-applet",
            "parameters": {
                "operation": { "type": "string", "required": true },
                "probe": { "type": "string" },
                "host": { "type": "string" },
                "port": { "type": "integer" },
                "timeout_ms": { "type": "integer" }
            },
            "arguments": [
                { "parameter": "operation" },
                { "literal": "--args" },
                { "json_arguments": true }
            ]
        })
        .to_string();
        let dynamic_helper = Registry::from_sources(&[dynamic_helper_manifest]).unwrap();
        let dynamic_source = source
            .replace("wait.until", "fixture.dynamic_waiter")
            .replace("with probe", "with operation \"wait.until\" and probe");
        assert!(!analyze_source(&dynamic_source, &dynamic_helper)
            .iter()
            .any(|diagnostic| diagnostic.code == "applet.parameter.constraint"));
    }

    #[test]
    fn json_applet_pointer_literals_match_runtime_syntax_and_defer_references() {
        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");
        let registry =
            Registry::load_default(&manifest_dir, crate::manifest::ManifestCheck::Full).unwrap();

        for pointer in ["not-a-pointer", "/~2", "/trailing~"] {
            let source = format!(
                "run json.keys with document {{\"a\":1}} and pointer {pointer:?} as result\n"
            );
            let diagnostics = analyze_source(&source, &registry);
            assert!(
                diagnostics
                    .iter()
                    .any(|diagnostic| diagnostic.code == "applet.parameter.constraint"),
                "malformed pointer {pointer:?} was accepted: {diagnostics:#?}"
            );
        }

        for source in [
            "run json.get with document {} and pointers [\"/~2\"] as result\n",
            "run json.map with document [] and select \"/~2\" as result\n",
            "run json.filter with document [] and where [{\"pointer\":\"/~2\",\"exists\":true}] as result\n",
            "run json.has with document {} and path \"/~2\" as result\n",
            "run json.delete with document {} and path \"/~2\" as result\n",
        ] {
            let diagnostics = analyze_source(source, &registry);
            assert!(
                diagnostics
                    .iter()
                    .any(|diagnostic| diagnostic.code == "applet.parameter.constraint"),
                "the dispatched JSON operation accepted an invalid pointer: {source:?} {diagnostics:#?}"
            );
        }

        for pointer in ["", "/a", "/~0", "/~1", "/a~0b~1c"] {
            let source = format!(
                "run json.keys with document {{\"a\":{{}}}} and pointer {pointer:?} as result\n"
            );
            let diagnostics = analyze_source(&source, &registry);
            assert!(
                !diagnostics
                    .iter()
                    .any(|diagnostic| diagnostic.code == "applet.parameter.constraint"),
                "valid pointer {pointer:?} was rejected: {diagnostics:#?}"
            );
        }

        let maximum_bytes = format!("/{}", "a".repeat(4095));
        let overlong = format!("/{}", "a".repeat(4096));
        for (pointer, valid) in [(&maximum_bytes, true), (&overlong, false)] {
            let source =
                format!("run json.keys with document {{}} and pointer {pointer:?} as result\n");
            let diagnostics = analyze_source(&source, &registry);
            assert_eq!(
                !diagnostics
                    .iter()
                    .any(|diagnostic| diagnostic.code == "applet.parameter.constraint"),
                valid,
                "incorrect byte-limit result for pointer of {} bytes: {diagnostics:#?}",
                pointer.len()
            );
        }

        let maximum_segments = "/".repeat(256);
        let over_segments = "/".repeat(257);
        for (pointer, valid) in [(&maximum_segments, true), (&over_segments, false)] {
            let source =
                format!("run json.keys with document {{}} and pointer {pointer:?} as result\n");
            let diagnostics = analyze_source(&source, &registry);
            assert_eq!(
                !diagnostics
                    .iter()
                    .any(|diagnostic| diagnostic.code == "applet.parameter.constraint"),
                valid,
                "incorrect segment-limit result for pointer with {} slashes: {diagnostics:#?}",
                pointer.len()
            );
        }

        let dynamic =
            "accept pointer as text\nrun json.keys with document {\"a\":1} and pointer pointer as result\n";
        let diagnostics = analyze_source(dynamic, &registry);
        assert!(
            !diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "applet.parameter.constraint"),
            "dynamic pointer was validated before its value was known: {diagnostics:#?}"
        );

        let custom_command = json!({
            "name": "json.keys",
            "binary": "custom-json-keys",
            "parameters": {
                "document": { "type": "json", "required": true },
                "pointer": { "type": "string", "required": true }
            },
            "arguments": [{ "parameter": "pointer" }]
        })
        .to_string();
        let custom = Registry::from_sources(std::slice::from_ref(&custom_command)).unwrap();
        let malformed =
            "run json.keys with document {\"a\":1} and pointer \"not-a-pointer\" as result\n";
        assert!(
            !analyze_source(malformed, &custom)
                .iter()
                .any(|diagnostic| diagnostic.code == "applet.parameter.constraint"),
            "a same-name custom command was treated as the in-process json.keys applet"
        );

        let scope_origin = tempfile::tempdir().unwrap();
        let scoped = registry
            .with_scoped_manifest_sources(&[custom_command], scope_origin.path())
            .unwrap();
        assert!(
            !analyze_source(malformed, &scoped)
                .iter()
                .any(|diagnostic| diagnostic.code == "applet.parameter.constraint"),
            "a same-name scoped custom command was treated as the in-process json.keys applet"
        );

        let helper = json!({
            "name": "fixture.json_keys",
            "binary": "@execute-applet",
            "parameters": {
                "document": { "type": "json", "required": true },
                "pointer": { "type": "string" },
                "path": { "type": "string" }
            },
            "arguments": [
                { "literal": "json.keys" },
                { "literal": "--args" },
                { "json_arguments": true }
            ]
        })
        .to_string();
        let helper = Registry::from_sources(&[helper]).unwrap();
        let helper_source = malformed.replace("json.keys", "fixture.json_keys");
        assert!(
            analyze_source(&helper_source, &helper)
                .iter()
                .any(|diagnostic| diagnostic.code == "applet.parameter.constraint"),
            "a fixed helper dispatch to json.keys was not pointer-checked"
        );
        let ignored_path =
            "run fixture.json_keys with document {} and pointer \"\" and path \"/~2\" as result\n";
        assert!(
            !analyze_source(ignored_path, &helper)
                .iter()
                .any(|diagnostic| diagnostic.code == "applet.parameter.constraint"),
            "json.keys validated a path parameter that its runtime implementation ignores"
        );
    }

    #[test]
    fn llm_extract_literal_schemas_use_the_runtime_parser_and_validator() {
        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");
        let registry =
            Registry::load_default(&manifest_dir, crate::manifest::ManifestCheck::Full).unwrap();
        let source_for = |schema: &str| {
            format!(
                "run llm.extract with model \"gpt-6-luna\" and instruction \"x\" and schema {} as raw\n",
                serde_json::to_string(schema).unwrap()
            )
        };

        for schema in [
            "{}",
            "{",
            r#"{"type":"object","type":"object","properties":{},"required":[],"additionalProperties":false}"#,
            r#"{"type":"object","properties":{},"required":[],"additionalProperties":false,"pattern":".*"}"#,
        ] {
            let diagnostics = analyze_source(&source_for(schema), &registry);
            let diagnostic = diagnostics
                .iter()
                .find(|diagnostic| diagnostic.code == "applet.parameter.constraint")
                .unwrap_or_else(|| {
                    panic!("invalid extraction schema {schema:?} was accepted: {diagnostics:#?}")
                });
            assert!(
                diagnostic.message.contains("schema") && diagnostic.message.contains("invalid"),
                "schema diagnostic should identify the invalid schema: {diagnostic:#?}"
            );
        }

        let supported =
            r#"{"type":"object","properties":{},"required":[],"additionalProperties":false}"#;
        assert!(analyze_source(&source_for(supported), &registry)
            .iter()
            .all(|diagnostic| diagnostic.code != "applet.parameter.constraint"));

        let dynamic = "use value \"{}\" as schema\nrun llm.extract with model \"gpt-6-luna\" and instruction \"x\" and schema schema as raw\n";
        assert!(analyze_source(dynamic, &registry)
            .iter()
            .all(|diagnostic| diagnostic.code != "applet.parameter.constraint"));
    }

    #[test]
    fn llm_extract_schema_validation_follows_effective_dispatch_and_mapping() {
        let manifest_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("manifests")
            .join("llm.extract.json");
        let original_manifest: JsonValue =
            serde_json::from_slice(&std::fs::read(manifest_path).unwrap()).unwrap();

        // A same-name manifest using a different executable is not the model
        // helper, even if its parameter happens to be called `schema`.
        let mut custom_manifest = original_manifest.clone();
        custom_manifest["binary"] = JsonValue::String("custom-model-helper".into());
        let custom_registry = Registry::from_sources(&[custom_manifest.to_string()]).unwrap();
        let source = "run llm.extract with model \"gpt-6-luna\" and instruction \"x\" and schema \"{}\" as raw\n";
        assert!(analyze_source(source, &custom_registry)
            .iter()
            .all(|diagnostic| diagnostic.code != "applet.parameter.constraint"));

        // Preserve the name and helper binary but change the selected helper
        // operation. The `schema` parameter is no longer an extraction schema.
        let mut altered_operation = original_manifest.clone();
        altered_operation["arguments"][0]["literal"] = JsonValue::String("ask".into());
        let altered_registry = Registry::from_sources(&[altered_operation.to_string()]).unwrap();
        assert!(analyze_source(source, &altered_registry)
            .iter()
            .all(|diagnostic| diagnostic.code != "applet.parameter.constraint"));

        // Likewise, a same-name `extract` manifest that passes the parameter
        // under a different flag does not send it as `--schema`.
        let mut altered_mapping = original_manifest.clone();
        altered_mapping["arguments"][7]["literal"] = JsonValue::String("--fixture".into());
        let altered_mapping_registry =
            Registry::from_sources(&[altered_mapping.to_string()]).unwrap();
        assert!(analyze_source(source, &altered_mapping_registry)
            .iter()
            .all(|diagnostic| diagnostic.code != "applet.parameter.constraint"));

        // Option values are consumed as argv tokens even when their text looks
        // like another option. Here `--schema` is the literal value for
        // `--model`, so the following schema parameter is positional and never
        // reaches schema parsing.
        let mut consumed_option = original_manifest.clone();
        consumed_option["arguments"] = json!([
            {"literal":"extract"},
            {"literal":"--model"},
            {"literal":"--schema"},
            {"parameter":"schema"},
            {"literal":"--instruction"},
            {"parameter":"instruction"}
        ]);
        let consumed_option_registry =
            Registry::from_sources(&[consumed_option.to_string()]).unwrap();
        assert!(analyze_source(source, &consumed_option_registry)
            .iter()
            .all(|diagnostic| diagnostic.code != "applet.parameter.constraint"));

        // A bare token is interpreted as a flag and rejected before a later
        // schema option can be reached.
        let mut bare_token = original_manifest.clone();
        bare_token["arguments"] = json!([
            {"literal":"extract"},
            {"literal":"not-an-option"},
            {"literal":"--schema"},
            {"parameter":"schema"}
        ]);
        let bare_token_registry = Registry::from_sources(&[bare_token.to_string()]).unwrap();
        assert!(analyze_source(source, &bare_token_registry)
            .iter()
            .all(|diagnostic| diagnostic.code != "applet.parameter.constraint"));

        // A spread used as an ordinary option's value can emit extra tokens,
        // making the helper fail before it reaches a later schema option.
        let mut spread_value = original_manifest.clone();
        spread_value["parameters"]["models"] =
            json!({"type":"list","items":"string","required":true});
        if let Some(inputs) = spread_value["contract"]["ports"]["inputs"].as_object_mut() {
            inputs.insert(
                "models".into(),
                json!({"schema":{"type":"list","items":{"type":"text"}},"delivery":"single"}),
            );
        }
        spread_value["arguments"] = json!([
            {"literal":"extract"},
            {"literal":"--model"},
            {"spread":"models"},
            {"literal":"--schema"},
            {"parameter":"schema"},
            {"literal":"--instruction"},
            {"parameter":"instruction"}
        ]);
        let spread_registry = Registry::from_sources(&[spread_value.to_string()]).unwrap();
        let spread_source = "run llm.extract with model \"gpt-6-luna\" and models [\"gpt-6-luna\", \"extra\"] and instruction \"x\" and schema \"{\" as raw\n";
        assert!(analyze_source(spread_source, &spread_registry)
            .iter()
            .all(|diagnostic| diagnostic.code != "applet.parameter.constraint"));

        // A differently named alias is still checked when its effective argv
        // template selects `extract` and maps the literal to `--schema`.
        let mut alias = original_manifest.clone();
        alias["name"] = JsonValue::String("fixture.extract_alias".into());
        let alias_registry = Registry::from_sources(&[alias.to_string()]).unwrap();
        let alias_source = source.replace("llm.extract", "fixture.extract_alias");
        assert!(analyze_source(&alias_source, &alias_registry)
            .iter()
            .any(|diagnostic| {
                diagnostic.code == "applet.parameter.constraint"
                    && diagnostic.message.contains("invalid llm.extract schema")
            }));

        let default_manifest_dir =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");
        let default_registry =
            Registry::load_default(&default_manifest_dir, crate::manifest::ManifestCheck::Full)
                .unwrap();
        let direct = "run \"llm.extract\" with model \"gpt-6-luna\" and instruction \"x\" and schema \"{}\" as raw\n";
        assert!(analyze_source(direct, &default_registry)
            .iter()
            .all(|diagnostic| diagnostic.code != "applet.parameter.constraint"));
    }

    #[test]
    fn reports_multiple_applet_parameter_problems_with_token_ranges() {
        let manifest = json!({
            "name": "fixture.reader",
            "binary": "fixture-reader",
            "parameters": { "path": { "type": "string", "required": true } },
            "arguments": [{ "parameter": "path" }]
        });
        let registry = Registry::from_sources(&[manifest.to_string()]).unwrap();
        let source = "run fixture.reader with other \"file.txt\"\nrun fixture.reader\n";
        let diagnostics = analyze_source(source, &registry);
        assert_eq!(diagnostics.len(), 3, "{diagnostics:#?}");
        let unknown = diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code == "applet.parameter.unknown")
            .unwrap();
        assert_eq!(unknown.span.precision, SpanPrecision::Token);
        assert_eq!(
            &source[unknown.span.start_byte..unknown.span.end_byte],
            "other"
        );
        let line_two_required = diagnostics
            .iter()
            .find(|diagnostic| {
                diagnostic.code == "applet.parameter.required" && diagnostic.span.line == 2
            })
            .unwrap();
        assert_eq!(line_two_required.span.line, 2);
    }

    #[test]
    fn loop_local_take_json_types_reach_static_applet_validation() {
        let fixture = json!({
            "name": "fixture.boolean",
            "binary": "fixture-boolean",
            "parameters": {"flag": {"type": "boolean", "required": true}},
            "arguments": [{"parameter": "flag"}]
        });
        let registry = Registry::from_sources(&[fixture.to_string()]).unwrap();
        let source = "for each item in [{\"n\":1}]\n  take integer at \"/n\" from item as n\n  run fixture.boolean with flag n\n";
        let diagnostics = analyze_source(source, &registry);
        assert!(
            diagnostics.iter().any(|diagnostic| {
                diagnostic.code == "applet.parameter.type"
                    && diagnostic.message.contains("result \"n\" is integer")
            }),
            "loop-local typed take was not propagated: {diagnostics:#?}"
        );
    }

    fn classify_output_fixture() -> JsonValue {
        json!({
            "name": "fixture.classify",
            "binary": "fixture-classify",
            "parameters": {"question": {"type": "string", "required": true}},
            "arguments": [{"literal": "classify"}, {"parameter": "question"}],
            "contract": {
                "version": 1,
                "backend": "command",
                "lifecycle": {"kind": "oneshot"},
                "output": {
                    "type": "record",
                    "encoding": "json",
                    "fields": {
                        "label": {"type": "text"},
                        "accepted": {"type": "boolean"},
                        "meta": {"type": "record", "additionalProperties": {"type": "text"}}
                    },
                    "required": ["label", "accepted"]
                },
                "capabilities": ["network.loopback"],
                "effects": ["network.loopback"]
            }
        })
    }

    fn take_schema_diagnostics(source: &str) -> Vec<Diagnostic> {
        let registry = Registry::from_sources(&[classify_output_fixture().to_string()]).unwrap();
        analyze_source(source, &registry)
            .into_iter()
            .filter(|diagnostic| {
                diagnostic.code == "check.pointer.unknown"
                    || diagnostic.code == "check.type_mismatch"
            })
            .collect()
    }

    #[test]
    fn take_pointer_missing_from_declared_output_fails_with_did_you_mean_fix() {
        let source = "run fixture.classify with question \"Which team?\" as raw\nthen parse json as verdict\ntake text at \"/lable\" from verdict as label\n";
        let diagnostics = take_schema_diagnostics(source);
        let unknown = diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code == "check.pointer.unknown")
            .unwrap_or_else(|| panic!("typo pointer was not reported: {diagnostics:#?}"));
        assert_eq!(unknown.span.line, 3);
        assert_eq!(unknown.fixes.len(), 1, "{unknown:#?}");
        assert_eq!(unknown.fixes[0].edits[0].replacement, "\"/label\"");
    }

    #[test]
    fn take_type_contradicting_declared_output_is_a_type_error() {
        let source = "run fixture.classify with question \"Which team?\" as raw\nthen parse json as verdict\ntake integer at \"/label\" from verdict as label\n";
        let diagnostics = take_schema_diagnostics(source);
        assert!(
            diagnostics.iter().any(|diagnostic| {
                diagnostic.code == "check.type_mismatch"
                    && diagnostic.span.line == 3
                    && diagnostic.message.contains("integer")
                    && diagnostic.message.contains("text")
            }),
            "integer take of a text field was not reported: {diagnostics:#?}"
        );
    }

    #[test]
    fn take_matching_or_unconstrained_output_is_not_reported() {
        let source = "run fixture.classify with question \"Which team?\" as raw\nthen parse json as verdict\ntake text at \"/label\" from verdict as label\ntake boolean at \"/accepted\" from verdict as accepted\ntake text at \"/meta/anything\" from verdict as note\n";
        let diagnostics = take_schema_diagnostics(source);
        assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    }

    #[test]
    fn parallel_for_each_template_uses_its_iteration_binding_type() {
        let fixture = json!({
            "name": "fixture.boolean",
            "binary": "fixture-boolean",
            "parameters": {"flag": {"type": "boolean", "required": true}},
            "arguments": [{"parameter": "flag"}]
        });
        let registry = Registry::from_sources(&[fixture.to_string()]).unwrap();
        let source = "parallel for each item in [\"x\"] at most 2 as results\n  run fixture.boolean with flag item\n";
        let diagnostics = analyze_source(source, &registry);
        assert!(
            diagnostics.iter().any(|diagnostic| {
                diagnostic.code == "applet.parameter.type"
                    && diagnostic.message.contains("result \"item\" is text")
            }),
            "parallel loop template skipped its item schema check: {diagnostics:#?}"
        );
    }

    #[test]
    fn empty_parallel_loop_does_not_assume_an_item_type() {
        let fixture = json!({
            "name": "fixture.boolean",
            "binary": "fixture-boolean",
            "parameters": {"flag": {"type": "boolean", "required": true}},
            "arguments": [{"parameter": "flag"}]
        });
        let registry = Registry::from_sources(&[fixture.to_string()]).unwrap();
        let source = "parallel for each item in [] at most 2 as results\n  run fixture.boolean with flag item\n";
        let diagnostics = analyze_source(source, &registry);
        assert!(
            diagnostics
                .iter()
                .all(|diagnostic| diagnostic.code != "applet.parameter.type"),
            "empty loop item should not be narrowed to a type: {diagnostics:#?}"
        );
    }

    #[test]
    fn loop_item_inference_treats_nul_text_as_json_like_runtime() {
        let item = Value::String("text\0with-nul".into());
        let items = Value::List(vec![item]);
        let types = BTreeMap::new();
        assert_eq!(
            known_for_each_item_type(&items, &types, &types),
            Some(OutputType::Json)
        );
    }

    #[test]
    fn empty_list_item_inference_is_unknown_like_runtime() {
        let empty = Value::List(Vec::new());
        let types = BTreeMap::new();
        assert_eq!(
            known_list_item_type(&empty, &types, &types),
            Some(OutputType::Json)
        );
        assert_eq!(known_for_each_item_type(&empty, &types, &types), None);
        assert_eq!(
            known_for_each_item_type(
                &Value::Reference("items".into()),
                &types,
                &BTreeMap::from([("items".into(), OutputType::Json)]),
            ),
            Some(OutputType::Json),
            "declared JSON-list items remain dynamically typed"
        );
    }

    #[test]
    fn nul_list_item_type_matches_inline_bound_and_applet_list_sources() {
        let nul_items = Value::List(vec![Value::String("text\0with-nul".into())]);
        let mut known = BTreeMap::new();
        let mut list_items = BTreeMap::new();

        // A value binding and an applet's same-as-parameter list output both
        // infer their items through known_list_item_type.
        assert_eq!(known_value_type(&nul_items, &known), Some(OutputType::List));
        let item_kind = known_list_item_type(&nul_items, &known, &list_items).unwrap();
        assert_eq!(item_kind, OutputType::Json);
        known.insert("bound".into(), OutputType::List);
        list_items.insert("bound".into(), item_kind);
        assert_eq!(
            known_for_each_item_type(&Value::Reference("bound".into()), &known, &list_items,),
            Some(OutputType::Json)
        );

        let fixture = json!({
            "name": "fixture.boolean",
            "binary": "fixture-boolean",
            "parameters": {"flag": {"type": "boolean", "required": true}},
            "arguments": [{"parameter": "flag"}]
        });
        let list_fixture = json!({
            "name": "fixture.list",
            "binary": "fixture-list",
            "parameters": {"items": {"type": "json", "required": true}},
            "arguments": [{"json_arguments": true}],
            "contract": {
                "version": 1,
                "output": {
                    "type": "list",
                    "encoding": "json",
                    "items": {"type": "json"},
                    "same_as_parameter": "items"
                }
            }
        });
        let registry =
            Registry::from_sources(&[fixture.to_string(), list_fixture.to_string()]).unwrap();
        for source in [
            "parallel for each item in [\"\\u0000\"] at most 2 as results\n  run fixture.boolean with flag item\n",
            "use value [\"\\u0000\"] as bound\nparallel for each item in bound at most 2 as results\n  run fixture.boolean with flag item\n",
            "run fixture.list with items [\"\\u0000\"] as bound\nparallel for each item in bound at most 2 as results\n  run fixture.boolean with flag item\n",
        ] {
            let program = parser::parse(source)
                .unwrap_or_else(|error| panic!("could not parse {source:?}: {error:#}"));
            let mut call_scopes = HashMap::new();
            collect_scoped_call_types(
                &program.steps,
                &registry,
                &mut InferredTypeScope::default(),
                &mut call_scopes,
                false,
            );
            let template = program.steps.iter().find_map(|step| match &step.kind {
                StepKind::TaskGroup {
                    tasks,
                    each: Some(_),
                    ..
                } => tasks.first(),
                _ => None,
            }).unwrap();
            assert_eq!(
                call_scopes
                    .get(&(template as *const Invocation as usize))
                    .and_then(|scope| scope.scope.known_types.get("item")),
                Some(&OutputType::Json),
                "NUL-containing item must stay JSON-typed for {source:?}"
            );
            let diagnostics = analyze_source(source, &registry);
            assert!(
                diagnostics
                    .iter()
                    .all(|diagnostic| diagnostic.code != "applet.parameter.type"),
                "generic JSON loop item should defer schema validation for {source:?}: {diagnostics:#?}"
            );
        }
    }

    #[test]
    fn parameter_rename_fix_is_withheld_when_target_is_already_supplied() {
        let manifest = json!({
            "name": "text.trim_final_lf",
            "binary": "fixture-text",
            "parameters": { "text": { "type": "string", "required": true } },
            "arguments": [{ "parameter": "text" }]
        });
        let registry = Registry::from_sources(&[manifest.to_string()]).unwrap();
        let diagnostics = analyze_source(
            "run text.trim_final_lf with text \"x\" and txet \"y\"\n",
            &registry,
        );
        let unknown = diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code == "applet.parameter.unknown")
            .unwrap();
        assert!(unknown.fixes.is_empty());
        assert_eq!(unknown.span.precision, SpanPrecision::Token);
    }

    #[test]
    fn undefined_result_has_a_token_span_stable_code_and_suggestion() {
        let source = "accept name as text\nrun \"printf\" with arguments [\"%s\", nme]\n";
        let diagnostic = analyze_source(source, &Registry::default())
            .into_iter()
            .find(|diagnostic| diagnostic.code == "check.undefined_name")
            .expect("undefined binding diagnostic");
        assert_eq!(diagnostic.span.precision, SpanPrecision::Token);
        assert_eq!(
            &source[diagnostic.span.start_byte..diagnostic.span.end_byte],
            "nme"
        );
        assert_eq!(diagnostic.fixes[0].edits[0].replacement, "name");
    }

    fn machine_fix_span(start: usize, end: usize) -> SourceSpan {
        SourceSpan {
            start_byte: start,
            end_byte: end,
            line: 1,
            column: 1,
            end_line: 1,
            end_column: 1,
            precision: SpanPrecision::Token,
            path: None,
            path_bytes: None,
        }
    }

    fn machine_fix_diagnostic(fix: SuggestedFix) -> Diagnostic {
        Diagnostic {
            severity: DiagnosticSeverity::Error,
            code: "test.fix".to_owned(),
            message: "test".to_owned(),
            span: machine_fix_span(0, 0),
            fixes: vec![fix],
            related: Vec::new(),
        }
    }

    #[test]
    fn machine_fix_applies_every_first_fix_in_one_pass() {
        let source = "accept name as text\naccept title as text\nrun \"printf\" with arguments [\"%s %s\", nme, ttle]\n";
        let diagnostics = analyze_source(source, &Registry::default());
        let applied = apply_machine_fixes(source, &diagnostics);
        assert_eq!(
            applied.text,
            "accept name as text\naccept title as text\nrun \"printf\" with arguments [\"%s %s\", name, title]\n"
        );
        assert_eq!(applied.applied.len(), 2);
        assert!(applied.skipped.is_empty());
        let after = analyze_source(&applied.text, &Registry::default());
        assert!(after.len() <= diagnostics.len());
        assert!(after
            .iter()
            .all(|diagnostic| diagnostic.code != "check.undefined_name"));
    }

    #[test]
    fn machine_fix_skips_overlapping_and_out_of_range_edits() {
        let source = "accept name as text\n";
        let diagnostics = vec![
            machine_fix_diagnostic(SuggestedFix::replace(
                "first",
                machine_fix_span(7, 11),
                "title",
            )),
            machine_fix_diagnostic(SuggestedFix::replace(
                "overlap",
                machine_fix_span(9, 13),
                "x",
            )),
            machine_fix_diagnostic(SuggestedFix::replace("bad", machine_fix_span(15, 99), "y")),
        ];
        let applied = apply_machine_fixes(source, &diagnostics);
        assert_eq!(applied.text, "accept title as text\n");
        assert_eq!(applied.applied, vec![0]);
        assert_eq!(
            applied.skipped,
            vec![(1, FixSkipReason::Overlap), (2, FixSkipReason::InvalidSpan)]
        );
    }

    #[test]
    fn machine_fix_refuses_an_edit_that_stops_a_parseable_text_parsing() {
        let source = "accept name as text\n";
        assert!(parser::parse(source).is_ok());
        assert!(parser::parse("accept name\n").is_err());
        let diagnostics = vec![machine_fix_diagnostic(SuggestedFix::replace(
            "drop the type",
            machine_fix_span(11, 19),
            "",
        ))];
        let applied = apply_machine_fixes(source, &diagnostics);
        assert_eq!(applied.text, source);
        assert!(applied.applied.is_empty());
        assert_eq!(applied.skipped, vec![(0, FixSkipReason::ParseWorse)]);
    }

    #[test]
    fn machine_fix_keeps_crlf_text_and_writes_crlf_newlines() {
        let source = "accept name as text\r\naccept title as text\r\nrun \"printf\" with arguments [\"%s %s\", nme, ttle]\r\n";
        let diagnostics = analyze_source(source, &Registry::default());
        let applied = apply_machine_fixes(source, &diagnostics);
        assert_eq!(
            applied.text,
            "accept name as text\r\naccept title as text\r\nrun \"printf\" with arguments [\"%s %s\", name, title]\r\n"
        );
        assert_eq!(applied.applied.len(), 2);

        let inserted = vec![machine_fix_diagnostic(SuggestedFix::replace(
            "add a blank line",
            machine_fix_span(19, 19),
            "\n",
        ))];
        let applied = apply_machine_fixes("accept name as text\r\n", &inserted);
        assert_eq!(applied.text, "accept name as text\r\n\r\n");
        assert_eq!(crlf_newlines("a\nb\r\nc"), "a\r\nb\r\nc");
    }

    #[test]
    fn json_set_record_binding_can_be_encoded_as_json() {
        let index = crate::bundled_manifests::index().unwrap();
        let manifest = index
            .body(
                index
                    .entries()
                    .iter()
                    .position(|entry| entry.name() == "json.set")
                    .unwrap(),
            )
            .unwrap();
        let registry = Registry::from_sources(&[manifest.to_owned()]).unwrap();
        let source = concat!(
            "accept name as text\n",
            "accept total as integer\n",
            "run json.set with document {} and pointer \"\" and value ",
            "{\"name\": name, \"count\": total} as summary\n",
            "then encode summary as json\n",
        );
        let diagnostics = analyze_source(source, &registry);
        assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    }

    #[test]
    fn construct_applet_static_checks_follow_effective_dispatch() {
        let index = crate::bundled_manifests::index().unwrap();
        let sources: Vec<String> = ["record.make", "record.set", "list.make", "list.append"]
            .into_iter()
            .map(|name| {
                let pos = index
                    .entries()
                    .iter()
                    .position(|entry| entry.name() == name)
                    .unwrap();
                index.body(pos).unwrap().to_owned()
            })
            .collect();
        let registry = Registry::from_sources(&sources).unwrap();

        let valid = concat!(
            "accept name as text\n",
            "accept items as list of text\n",
            "run record.make with fields {\"name\": name} as rec\n",
            "run record.set with record rec and key \"\" and value null as rec2\n",
            "run list.make with items [] as empty\n",
            "run list.append with list items and item name as extended\n",
            "run list.append with list empty and items extended as merged\n",
            "then encode merged as json\n",
            "then encode rec2 as json\n",
        );
        assert!(analyze_source(valid, &registry).is_empty());

        for bad in [
            "run record.make with fields [1] as r\n",
            "run record.set with record \"x\" and key \"k\" and value 1 as r\n",
            "run list.make with items {} as l\n",
            "run list.append with list {} and item 1 as l\n",
            "run list.append with list [] and items 1 as l\n",
            "run list.append with list [] and item 1 and items [2] as l\n",
            "run list.append with list [] as l\n",
            "accept flag as boolean\nrun record.make with fields flag as r\n",
            "accept flag as boolean\nrun list.make with items flag as l\n",
        ] {
            let diagnostics = analyze_source(bad, &registry);
            assert!(
                diagnostics
                    .iter()
                    .any(|diagnostic| diagnostic.code == "applet.parameter.constraint"),
                "expected applet.parameter.constraint for {bad:?}, got {diagnostics:#?}"
            );
        }

        let helper = json!({
            "name": "fixture.list_maker",
            "binary": "@execute-applet",
            "parameters": { "items": { "type": "json", "required": true } },
            "arguments": [
                { "literal": "list.make" },
                { "literal": "--args" },
                { "json_arguments": true }
            ]
        })
        .to_string();
        let helper_registry = Registry::from_sources(&[helper]).unwrap();
        assert!(analyze_source(
            "run fixture.list_maker with items {} as l\n",
            &helper_registry
        )
        .iter()
        .any(|diagnostic| diagnostic.code == "applet.parameter.constraint"));

        let custom = json!({
            "name": "record.make",
            "binary": "custom-record",
            "parameters": { "fields": { "type": "json", "required": true } },
            "arguments": [{ "literal": "custom" }]
        })
        .to_string();
        let custom_registry = Registry::from_sources(&[custom]).unwrap();
        assert!(
            analyze_source("run record.make with fields [1] as r\n", &custom_registry)
                .iter()
                .all(|diagnostic| diagnostic.code != "applet.parameter.constraint")
        );
    }

    #[test]
    fn known_applet_result_type_is_checked_at_reference_use() {
        let producer = json!({
            "name": "fixture.add",
            "binary": "fixture-add",
            "parameters": {}, "arguments": [],
            "contract": { "version": 1, "output": { "type": "number", "encoding": "json" } }
        });
        let consumer = json!({
            "name": "fixture.text",
            "binary": "fixture-text",
            "parameters": { "text": { "type": "string", "required": true } },
            "arguments": [{ "parameter": "text" }]
        });
        let registry =
            Registry::from_sources(&[producer.to_string(), consumer.to_string()]).unwrap();
        let diagnostics = analyze_source(
            "run fixture.add as total\nrun fixture.text with text total\n",
            &registry,
        );
        assert!(
            diagnostics.iter().any(|diagnostic| {
                diagnostic.code == "applet.parameter.type" && diagnostic.span.line == 2
            }),
            "{diagnostics:#?}"
        );
        let condition = analyze_source(
            "run fixture.add as total\nif total is \"3\"\n  run \"printf\" with arguments [\"three\"]\n",
            &registry,
        );
        assert!(
            condition.iter().any(|diagnostic| {
                diagnostic.code == "check.type_mismatch" && diagnostic.span.line == 2
            }),
            "{condition:#?}"
        );
    }

    #[test]
    fn token_spans_after_astral_text_keep_utf8_offsets_and_scalar_columns() {
        let manifest = json!({
            "name": "fixture.reader",
            "binary": "fixture-reader",
            "parameters": { "path": { "type": "string", "required": true } },
            "arguments": [{ "parameter": "path" }]
        });
        let registry = Registry::from_sources(&[manifest.to_string()]).unwrap();
        let source = "run fixture.reader with note \"🍎\" and path 5";
        let diagnostic = analyze_source(source, &registry)
            .into_iter()
            .find(|diagnostic| diagnostic.code == "applet.parameter.type")
            .expect("static literal type mismatch");
        let byte = source.rfind('5').unwrap();
        assert_eq!(diagnostic.span.precision, SpanPrecision::Token);
        assert_eq!(diagnostic.span.start_byte, byte);
        assert_eq!(diagnostic.span.end_byte, byte + 1);
        assert_eq!(diagnostic.span.column, source[..byte].chars().count() + 1);
        assert_eq!(diagnostic.span.column, byte - 3 + 1);
    }

    #[test]
    fn diagnoses_incompatible_declared_pipeline_contracts() {
        let producer = json!({
            "name": "fixture.producer",
            "binary": "producer",
            "parameters": {}, "arguments": [],
            "contract": { "version": 1, "output": { "type": "text", "encoding": "raw" } }
        });
        let consumer = json!({
            "name": "fixture.consumer",
            "binary": "consumer",
            "accepts_stdin": true,
            "parameters": {}, "arguments": [],
            "contract": { "version": 1, "ports": { "inputs": {
                "stdin": { "schema": { "type": "integer" }, "delivery": "single", "encoding": "json" }
            } } }
        });
        let registry =
            Registry::from_sources(&[producer.to_string(), consumer.to_string()]).unwrap();
        let source = "run fixture.producer\npipe to fixture.consumer\n";
        let diagnostics = analyze_source(source, &registry);
        let mismatch = diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code == "applet.pipeline.incompatible")
            .expect("typed pipeline mismatch");
        assert_eq!(mismatch.span.line, 2);
        assert!(mismatch.message.contains("is text, expected integer"));
    }

    #[test]
    fn diagnoses_pipeline_encoding_mismatch_even_when_types_match() {
        let producer = json!({
            "name": "fixture.producer",
            "binary": "producer",
            "parameters": {}, "arguments": [],
            "contract": { "version": 1, "output": { "type": "text", "encoding": "raw" } }
        });
        let consumer = json!({
            "name": "fixture.consumer",
            "binary": "consumer",
            "accepts_stdin": true,
            "parameters": {}, "arguments": [],
            "contract": { "version": 1, "ports": { "inputs": {
                "stdin": { "schema": { "type": "text" }, "delivery": "single", "encoding": "json" }
            } } }
        });
        let registry =
            Registry::from_sources(&[producer.to_string(), consumer.to_string()]).unwrap();
        let diagnostics = analyze_source(
            "run fixture.producer\npipe to fixture.consumer\n",
            &registry,
        );
        let mismatch = diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code == "applet.pipeline.incompatible")
            .expect("pipeline encoding mismatch");
        assert!(mismatch.message.contains("stdout encoding is Raw"));
        assert!(mismatch.message.contains("expected stdin encoding Json"));
    }

    #[test]
    fn diagnoses_incompatible_pipeline_inside_reusable_program() {
        let producer = json!({
            "name": "fixture.producer",
            "binary": "producer",
            "parameters": {}, "arguments": [],
            "contract": { "version": 1, "output": { "type": "text", "encoding": "raw" } }
        });
        let consumer = json!({
            "name": "fixture.consumer",
            "binary": "consumer",
            "accepts_stdin": true,
            "parameters": {}, "arguments": [],
            "contract": { "version": 1, "ports": { "inputs": {
                "stdin": { "schema": { "type": "integer" }, "delivery": "single", "encoding": "json" }
            } } }
        });
        let registry =
            Registry::from_sources(&[producer.to_string(), consumer.to_string()]).unwrap();
        let source =
            "define a program named convert\n  run fixture.producer\n  pipe to fixture.consumer\n";
        let diagnostics = analyze_source(source, &registry);
        assert!(
            diagnostics.iter().any(|diagnostic| {
                diagnostic.code == "applet.pipeline.incompatible" && diagnostic.span.line == 3
            }),
            "{diagnostics:#?}"
        );
    }

    #[test]
    fn diagnostic_replay_uses_captured_callee_source_after_file_removal() {
        let root = tempfile::tempdir().unwrap();
        let caller = root.path().join("caller.program");
        let callee = root.path().join("callee.program");
        let source = "run program file \"callee.program\"\n";
        std::fs::write(&caller, source).unwrap();
        std::fs::write(
            &callee,
            "accept theme as text\nrun \"printf\" with arguments [them]\n",
        )
        .unwrap();
        let canonical_callee = std::fs::canonicalize(&callee).unwrap();
        let registry = Registry::default();
        let access = crate::program_files::Access {
            registry: &registry,
            cwd: root.path(),
        };
        let (parsed, snapshot) =
            crate::program_files::parse_at_with_snapshot(source, Some(&caller), Some(access), None);
        parsed.unwrap();
        std::fs::remove_file(&callee).unwrap();

        let diagnostics = analyze_source_impl(
            source,
            Some(&caller),
            &registry,
            #[cfg(feature = "lsp")]
            None,
            Some(&snapshot.replay()),
        );
        assert!(
            diagnostics.iter().any(|diagnostic| {
                diagnostic.code == "check.undefined_name"
                    && diagnostic.span.path.as_deref() == canonical_callee.to_str()
                    && diagnostic.span.line == 2
            }),
            "{diagnostics:#?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn diagnostic_replay_keeps_symlinked_root_identity_after_alias_removal() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let actual = root.path().join("actual");
        std::fs::create_dir(&actual).unwrap();
        let caller = actual.join("caller.program");
        let alias = root.path().join("caller-alias.program");
        let callee = actual.join("callee.program");
        let source = "run program file \"callee.program\"\n";
        std::fs::write(&caller, source).unwrap();
        std::fs::write(
            &callee,
            "accept theme as text\nrun \"printf\" with arguments [them]\n",
        )
        .unwrap();
        symlink(&caller, &alias).unwrap();

        let canonical_caller = std::fs::canonicalize(&caller).unwrap();
        let canonical_callee = std::fs::canonicalize(&callee).unwrap();
        let registry = Registry::default();
        let access = crate::program_files::Access {
            registry: &registry,
            cwd: root.path(),
        };
        let (parsed, snapshot) =
            crate::program_files::parse_at_with_snapshot(source, Some(&alias), Some(access), None);
        parsed.unwrap();
        std::fs::remove_file(&alias).unwrap();
        std::fs::remove_file(&callee).unwrap();

        let diagnostics = analyze_source_impl(
            source,
            Some(&alias),
            &registry,
            #[cfg(feature = "lsp")]
            None,
            Some(&snapshot.replay()),
        );
        assert!(
            diagnostics.iter().any(|diagnostic| {
                diagnostic.code == "check.undefined_name"
                    && diagnostic.span.path.as_deref() == canonical_callee.to_str()
                    && diagnostic.span.line == 2
            }),
            "{diagnostics:#?}"
        );
        assert_eq!(snapshot.canonical_root_path(&alias), Some(canonical_caller));
    }

    fn issue_470_registry() -> Registry {
        let reader = json!({
            "name": "fixture.reader",
            "binary": "fixture-reader",
            "parameters": { "path": { "type": "string", "required": true } },
            "arguments": [{ "parameter": "path" }]
        });
        Registry::from_sources(&[reader.to_string()]).unwrap()
    }

    /// Error diagnostics as (code, line) pairs, in the order analysis reports them.
    fn issue_470_errors(diagnostics: &[Diagnostic]) -> Vec<(String, usize)> {
        diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.severity == DiagnosticSeverity::Error)
            .map(|diagnostic| (diagnostic.code.clone(), diagnostic.span.line))
            .collect()
    }

    fn issue_470_pairs(pairs: &[(&str, usize)]) -> Vec<(String, usize)> {
        pairs
            .iter()
            .map(|(code, line)| ((*code).to_owned(), *line))
            .collect()
    }

    #[test]
    fn independent_validator_classes_are_all_reported_in_one_pass() {
        let source = [
            "accept a as text",
            "run text.upperr with text a as x",
            "run fixture.reader with path missing_name as y",
            "run \"true\" as dup",
            "run \"true\" as dup",
            "await j",
        ]
        .join("\n")
            + "\n";
        let diagnostics = analyze_source(&source, &issue_470_registry());
        assert_eq!(
            issue_470_errors(&diagnostics),
            issue_470_pairs(&[
                ("applet.unknown", 2),
                ("check.undefined_name", 3),
                ("check.duplicate_name", 5),
                ("check.scope", 6),
            ]),
            "{diagnostics:#?}"
        );
    }

    #[test]
    fn unknown_applet_alone_is_reported_once() {
        let source = "run text.upperr with text \"a\" as x\n";
        let diagnostics = analyze_source(source, &issue_470_registry());
        assert_eq!(
            issue_470_errors(&diagnostics),
            issue_470_pairs(&[("applet.unknown", 1)]),
            "{diagnostics:#?}"
        );
    }

    #[test]
    fn undefined_name_alone_is_reported_once() {
        let source = "accept a as text\nrun fixture.reader with path missing_name as y\n";
        let diagnostics = analyze_source(source, &issue_470_registry());
        assert_eq!(
            issue_470_errors(&diagnostics),
            issue_470_pairs(&[("check.undefined_name", 2)]),
            "{diagnostics:#?}"
        );
    }

    #[test]
    fn duplicate_binding_alone_is_reported_once() {
        let source = "run \"true\" as dup\nrun \"true\" as dup\n";
        let diagnostics = analyze_source(source, &issue_470_registry());
        assert_eq!(
            issue_470_errors(&diagnostics),
            issue_470_pairs(&[("check.duplicate_name", 2)]),
            "{diagnostics:#?}"
        );
    }

    #[test]
    fn unknown_job_alone_is_reported_once() {
        let source = "await j\n";
        let diagnostics = analyze_source(source, &issue_470_registry());
        assert_eq!(
            issue_470_errors(&diagnostics),
            issue_470_pairs(&[("check.scope", 1)]),
            "{diagnostics:#?}"
        );
    }

    #[test]
    fn unknown_applet_binding_does_not_cascade_into_undefined_names() {
        let source =
            "run text.upperr with text \"a\" as up\nrun fixture.reader with path up as y\n";
        let diagnostics = analyze_source(source, &issue_470_registry());
        assert_eq!(
            issue_470_errors(&diagnostics),
            issue_470_pairs(&[("applet.unknown", 1)]),
            "{diagnostics:#?}"
        );
    }

    #[test]
    fn duplicate_binding_does_not_cascade_into_undefined_names() {
        let source =
            "run \"true\" as dup\nrun \"true\" as dup\nrun fixture.reader with path dup as y\n";
        let diagnostics = analyze_source(source, &issue_470_registry());
        assert_eq!(
            issue_470_errors(&diagnostics),
            issue_470_pairs(&[("check.duplicate_name", 2)]),
            "{diagnostics:#?}"
        );
    }

    fn secret_command_registry() -> Registry {
        Registry::from_sources(&[
            serde_json::json!({
                "name": "fixture.tool",
                "binary": "fixture-tool",
                "accepts_stdin": true,
                "parameters": {
                    "flags": { "type": "list", "items": "string" }
                },
                "arguments": [{ "when_present": "flags", "append": [{ "spread": "flags" }] }],
                "contract": {
                    "version": 1,
                    "backend": "command",
                    "lifecycle": { "kind": "oneshot" },
                    "output": { "type": "text", "encoding": "raw" },
                    "capabilities": ["process.exec"],
                    "effects": []
                }
            })
            .to_string(),
            include_str!("../manifests/core.env_load.json").to_owned(),
            include_str!("../manifests/core.text_format.json").to_owned(),
        ])
        .unwrap()
    }

    #[test]
    fn secret_bindings_in_native_command_arguments_emit_check_diagnostic() {
        let registry = secret_command_registry();
        for (label, source, expected_line, expected_binding) in [
            (
                "secret prompt direct arguments",
                "accept token as text from secret prompt \"Token?\"\nrun \"printf\" with arguments [\"%s\", token]\n",
                2,
                "token",
            ),
            (
                "private env direct arguments",
                "accept token as text from environment \"API_TOKEN\"\nrun \"printf\" with arguments [\"%s\", token]\n",
                2,
                "token",
            ),
            (
                "and keep secret direct arguments",
                "run \"sh\" with arguments [\"-c\", \"cat secret.txt\"] as token and keep secret\nrun \"printf\" with arguments [\"%s\", token]\n",
                2,
                "token",
            ),
            (
                "and keep secret command applet flags",
                "run \"sh\" with arguments [\"-c\", \"cat secret.txt\"] as token and keep secret\nrun fixture.tool with flags [token]\n",
                2,
                "token",
            ),
            (
                "env.load secret true direct arguments",
                "use value \"API_KEY=value\"\nthen env.load with secret true as secrets\nrun \"printf\" with arguments [\"%s\", secrets]\n",
                3,
                "secrets",
            ),
            (
                "env.load secret list direct arguments",
                "use value \"API_KEY=value\"\nthen env.load with secret [\"API_KEY\"] as secrets\nrun \"printf\" with arguments [\"%s\", secrets]\n",
                3,
                "secrets",
            ),
            (
                "pipeline derived secret",
                "accept token as text from secret prompt \"Token?\"\nuse value token\nthen \"cat\" as echoed\nrun \"printf\" with arguments [\"%s\", echoed]\n",
                4,
                "echoed",
            ),
            (
                "environment overlay derived secret",
                "accept token as text from secret prompt \"Token?\"\nrun \"sh\" with arguments [\"-c\", \"cat\"] and environment {\"TOKEN\": token} as echoed\nrun \"printf\" with arguments [\"%s\", echoed]\n",
                3,
                "echoed",
            ),
            (
                "take json derived secret",
                "run \"sh\" with arguments [\"-c\", \"cat secret.json\"] as raw and keep secret\nuse value raw\nthen parse json as parsed\ntake text at \"/token\" from parsed as extracted\nrun \"printf\" with arguments [\"%s\", extracted]\n",
                5,
                "extracted",
            ),
            (
                "foreach derived secret",
                "accept tokens as json from environment \"TOKENS\"\nfor each item in tokens\n  run \"printf\" with arguments [\"%s\", item]\n",
                3,
                "item",
            ),
            (
                "task group aggregate secret",
                "parallel at most 1 as results\n  run fixture.tool as token and keep secret\nrun \"printf\" with arguments [\"%s\", results]\n",
                3,
                "results",
            ),
            (
                "catch binding after secret",
                "accept token as text from secret prompt \"Token?\"\ntry\n  use value token\n  then \"cat\"\ncatch caught\n  run \"printf\" with arguments [\"%s\", caught]\n",
                6,
                "caught",
            ),
            (
                "reusable program body",
                "define a program named send\n  run \"sh\" with arguments [\"-c\", \"cat secret.txt\"] as token and keep secret\n  run \"printf\" with arguments [\"%s\", token]\nrun \"true\"\n",
                3,
                "token",
            ),
            (
                "spawn job stage",
                "accept token as text from secret prompt \"Token?\"\nspawn as worker\n  run \"printf\" with arguments [\"%s\", token]\nawait worker\n",
                3,
                "token",
            ),
            (
                "if run condition",
                "accept token as text from secret prompt \"Token?\"\nif run \"test\" with arguments [\"-n\", token] succeeds\n  run \"true\"\n",
                2,
                "token",
            ),
        ] {
            let diagnostics = analyze_source(source, &registry);
            let diagnostic = diagnostics
                .iter()
                .find(|diagnostic| diagnostic.code == "check.secret_in_argument")
                .unwrap_or_else(|| {
                    panic!("{label}: expected check.secret_in_argument in {diagnostics:#?}")
                });
            assert_eq!(diagnostic.severity, DiagnosticSeverity::Error, "{label}");
            assert_eq!(diagnostic.span.line, expected_line, "{label}");
            assert!(
                diagnostic.message.contains(&format!("secret binding \"{expected_binding}\"")),
                "{label}: {}",
                diagnostic.message
            );
            assert!(
                diagnostic.message.contains("use value")
                    && diagnostic.message.contains("and environment"),
                "{label}: {}",
                diagnostic.message
            );
            assert_eq!(
                &source[diagnostic.span.start_byte..diagnostic.span.end_byte],
                expected_binding,
                "{label}: unexpected span {:?}",
                diagnostic.span
            );
            assert_eq!(diagnostic.span.precision, SpanPrecision::Token, "{label}");
        }
    }

    #[test]
    fn secret_bindings_via_stdin_environment_or_public_sources_are_allowed() {
        let registry = secret_command_registry();
        for (label, source) in [
            (
                "secret via stdin",
                "accept token as text from secret prompt \"Token?\"\nuse value token\nthen \"cat\"\n",
            ),
            (
                "keep secret via stdin",
                "run \"sh\" with arguments [\"-c\", \"cat secret.txt\"] as token and keep secret\nuse value token\nthen \"cat\"\n",
            ),
            (
                "secret via and environment",
                "accept token as text from secret prompt \"Token?\"\nrun \"sh\" with arguments [\"-c\", \"printf '%s' \\\"$TOKEN\\\"\"] and environment {\"TOKEN\": token}\n",
            ),
            (
                "keep secret via and environment",
                "run \"sh\" with arguments [\"-c\", \"cat secret.txt\"] as token and keep secret\nrun \"sh\" with arguments [\"-c\", \"printf '%s' \\\"$TOKEN\\\"\"] and environment {\"TOKEN\": token}\n",
            ),
            (
                "public environment in arguments",
                "accept home as text from public environment \"HOME\"\nrun \"printf\" with arguments [\"%s\", home]\n",
            ),
            (
                "env.load secret false in arguments",
                "use value \"MODE=dev\"\nthen env.load with secret false as config\nrun \"printf\" with arguments [\"%s\", config]\n",
            ),
            (
                "env.load secret empty list in arguments",
                "use value \"MODE=dev\"\nthen env.load with secret [] as config\nrun \"printf\" with arguments [\"%s\", config]\n",
            ),
            (
                "in-process applet parameter",
                "accept token as text from environment \"API_TOKEN\"\nrun text.format with template \"{{v}}\" and values {\"v\": token} and escape \"plain\" as formatted\nuse value formatted\n",
            ),
        ] {
            let diagnostics = analyze_source(source, &registry);
            assert!(
                diagnostics
                    .iter()
                    .all(|diagnostic| diagnostic.code != "check.secret_in_argument"),
                "{label}: unexpected diagnostic in {diagnostics:#?}"
            );
        }
    }

    #[test]
    fn compact_diagnostic_compacts_related_spans() {
        let utf8_path = "/tmp/caller.program";
        let utf8_bytes = utf8_path.as_bytes().to_vec();
        let non_utf8_bytes = vec![b'/', 0xff, b'c'];
        let report = json!({
            "protocol": "execute.check/1",
            "validation": "static",
            "ok": false,
            "path": "/tmp/callee.program",
            "path_bytes": "/tmp/callee.program".as_bytes().to_vec(),
            "diagnostics": [{
                "severity": "error",
                "code": "check.undefined_name",
                "message": "undefined",
                "related": [
                    {
                        "message": "called from utf8",
                        "span": {
                            "start_byte": 0,
                            "end_byte": 4,
                            "line": 1,
                            "column": 1,
                            "end_line": 1,
                            "end_column": 5,
                            "precision": "line",
                            "path": utf8_path,
                            "path_bytes": utf8_bytes
                        }
                    },
                    {
                        "message": "called from raw",
                        "span": {
                            "start_byte": 0,
                            "end_byte": 4,
                            "line": 2,
                            "column": 1,
                            "end_line": 2,
                            "end_column": 5,
                            "precision": "line",
                            "path": "/c",
                            "path_bytes": non_utf8_bytes
                        }
                    }
                ]
            }]
        });
        let compact: JsonValue = serde_json::from_str(&render_check_compact(&report)).unwrap();
        let related = compact["diagnostics"][0]["related"].as_array().unwrap();
        assert_eq!(related[0]["span"]["path"], utf8_path);
        assert!(related[0]["span"].get("path_bytes").is_none());
        assert_eq!(related[1]["span"]["path_bytes"], json!(non_utf8_bytes));
    }

    #[test]
    fn machine_fix_options_filter_codes_and_gate_effects() {
        let writer = json!({
            "name": "fixture.writer",
            "binary": "fixture-writer",
            "parameters": { "path": { "type": "string", "required": true } },
            "arguments": [{ "parameter": "path" }],
            "contract": {
                "version": 1,
                "backend": "command",
                "lifecycle": { "kind": "oneshot" },
                "capabilities": ["filesystem.write"],
                "effects": ["filesystem.write"]
            }
        });
        let reader = json!({
            "name": "fixture.reader",
            "binary": "fixture-reader",
            "parameters": { "path": { "type": "string", "required": true } },
            "arguments": [{ "parameter": "path" }],
            "contract": {
                "version": 1,
                "backend": "command",
                "lifecycle": { "kind": "oneshot" },
                "capabilities": ["filesystem.read"],
                "effects": ["filesystem.read"]
            }
        });
        let registry = Registry::from_sources(&[writer.to_string(), reader.to_string()]).unwrap();
        let source = concat!(
            "accept target as text\n",
            "run fixture.writer with path targe\n",
            "run fixture.reader with path targe\n",
        );
        let diagnostics = analyze_source(source, &registry);
        assert_eq!(
            diagnostics
                .iter()
                .filter(|d| d.code == "check.undefined_name")
                .count(),
            2,
            "{diagnostics:#?}"
        );

        // Default options refuse the mutating writer fix and apply the read-only reader fix.
        let safe = apply_machine_fixes_with_options(
            source,
            &diagnostics,
            &registry,
            &FixOptions::default(),
        );
        assert_eq!(
            safe.text,
            concat!(
                "accept target as text\n",
                "run fixture.writer with path targe\n",
                "run fixture.reader with path target\n",
            )
        );
        assert_eq!(safe.applied.len(), 1);
        assert_eq!(safe.skipped.len(), 1);
        assert_eq!(safe.skipped[0].1, MachineFixSkipReason::EffectfulStep);

        // --fix=effects applies both fixes.
        let effects = apply_machine_fixes_with_options(
            source,
            &diagnostics,
            &registry,
            &FixOptions {
                allow_effects: true,
                only_codes: BTreeSet::new(),
            },
        );
        assert_eq!(
            effects.text,
            concat!(
                "accept target as text\n",
                "run fixture.writer with path target\n",
                "run fixture.reader with path target\n",
            )
        );
        assert_eq!(effects.applied.len(), 2);
        assert!(effects.skipped.is_empty());

        // --only with a non-matching code leaves the file unchanged.
        let filtered = apply_machine_fixes_with_options(
            source,
            &diagnostics,
            &registry,
            &FixOptions {
                allow_effects: true,
                only_codes: BTreeSet::from(["applet.unknown".to_owned()]),
            },
        );
        assert_eq!(filtered.text, source);
        assert!(filtered.applied.is_empty());
        assert_eq!(filtered.skipped.len(), 2);
        assert!(filtered
            .skipped
            .iter()
            .all(|(_, reason)| *reason == MachineFixSkipReason::Filtered));
    }

    #[test]
    fn machine_fix_fallback_gates_save_missing_to_until_effects_allowed() {
        let source = "use value \"hi\"\nthen save \"out.txt\"\n";
        let registry = Registry::default();
        let diagnostics = analyze_source(source, &registry);
        assert!(
            diagnostics
                .iter()
                .any(|d| d.code == "parse.foreign.save_missing_to" && !d.fixes.is_empty()),
            "{diagnostics:#?}"
        );
        let refused = apply_machine_fixes_with_options(
            source,
            &diagnostics,
            &registry,
            &FixOptions::default(),
        );
        assert_eq!(refused.text, source);
        assert!(refused.applied.is_empty());
        assert!(refused
            .skipped
            .iter()
            .any(|(_, reason)| *reason == MachineFixSkipReason::EffectfulStep));

        let allowed = apply_machine_fixes_with_options(
            source,
            &diagnostics,
            &registry,
            &FixOptions {
                allow_effects: true,
                only_codes: BTreeSet::new(),
            },
        );
        assert_eq!(allowed.text, "use value \"hi\"\nthen save to \"out.txt\"\n");
        assert_eq!(allowed.applied.len(), 1);
    }

    #[test]
    fn unified_diff_renders_expected_hunks_and_edge_cases() {
        assert_eq!(unified_diff("a.program", "same\n", "same\n"), "");
        let diff = unified_diff(
            "a1.program",
            "accept greeting as text\nuse value greting\n",
            "accept greeting as text\nuse value greeting\n",
        );
        assert_eq!(
            diff,
            "--- a/a1.program\n+++ b/a1.program\n@@ -1,2 +1,2 @@\n accept greeting as text\n-use value greting\n+use value greeting\n"
        );
        let no_nl = unified_diff("n.program", "a", "b");
        assert!(no_nl.contains("-a\n\\ No newline at end of file\n"));
        assert!(no_nl.contains("+b\n\\ No newline at end of file\n"));
        let multi_old = "l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nl9\nl10\nl11\nl12\n";
        let multi_new = "L1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nl9\nl10\nl11\nL12\n";
        let multi = unified_diff("m.program", multi_old, multi_new);
        assert_eq!(multi.matches("@@ ").count(), 2, "{multi}");
        let insert = unified_diff("i.program", "a\nb\n", "a\ninserted\nb\n");
        assert!(insert.contains("+inserted\n"), "{insert}");
    }
}
