//! `--json-errors`: a structured JSON object as the final stderr line of a
//! failed run.
//!
//! The flag is recognised only before the first `--`. It is removed from the
//! option arguments before parsing, and changes only how the final error is
//! written. Exit statuses are unchanged. After `--`, the same spelling is a
//! literal program argument.
//!
//! Child stderr is forwarded unchanged, in both modes. A failing command's own
//! stderr is written first, as usual. Only Execute's `execute: …` diagnostic
//! line is replaced by the JSON object. Machines should therefore read the
//! final stderr line, not the whole stream. When no child wrote stderr, the
//! object is the only line.
//!
//! Stable codes come from the typed error that caused the failure. Errors
//! without a typed source, such as parse and validation errors, use the
//! catch-all `execute_error` code in category `runtime`. A program that fails
//! static validation keeps its diagnostic: category `static`, the registry code
//! and the span.

use crate::ast::Program;
use crate::diagnostics::{Diagnostic, DiagnosticSeverity};
use crate::manifest::Registry;
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

/// Protocol identifier of the stderr object.
pub const PROTOCOL: &str = "execute.error/1";
/// The global flag, matched as a whole argument.
pub const FLAG: &str = "--json-errors";

/// Stable code for a `--confirm` refusal when the plan fingerprint changed
/// (matches `agent::what_if::CHANGED_CODE`).
pub const CODE_PLAN_CHANGED: &str = "plan.changed";
/// Stable code for an `# execute-policy:` header refusal or violation.
pub const CODE_POLICY_DENIED: &str = "policy.denied";
/// Stable code for an invalid or mismatched `--confirm` / `--confirm-report`.
pub const CODE_CONFIRM_MISMATCH: &str = "confirm.mismatch";
/// Stable code when a checkpoint directory is locked by another process.
pub const CODE_CHECKPOINT_LOCKED: &str = "checkpoint.locked";
/// Stable code when another process holds the `--single-instance` lock file.
pub const CODE_INSTANCE_LOCKED: &str = "instance.locked";

static REQUESTED: AtomicBool = AtomicBool::new(false);

/// Remove every `--json-errors` argument and record the request. The remaining
/// arguments keep their order.
pub fn strip_flag<I>(arguments: I) -> Vec<OsString>
where
    I: IntoIterator<Item = OsString>,
{
    let flag = OsStr::new(FLAG);
    let mut requested = false;
    let kept = arguments
        .into_iter()
        .filter(|argument| {
            if argument.as_os_str() == flag {
                requested = true;
                false
            } else {
                true
            }
        })
        .collect();
    if requested {
        REQUESTED.store(true, Ordering::Relaxed);
    }
    kept
}

/// Whether `--json-errors` was given to this process.
pub fn enabled() -> bool {
    REQUESTED.load(Ordering::Relaxed)
}

/// A gate, policy, confirmation, or lock refusal with a stable code and
/// category.
#[derive(Debug)]
pub struct GateFailure {
    pub code: &'static str,
    pub category: &'static str,
    pub message: String,
}

impl GateFailure {
    pub fn new(code: &'static str, category: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            category,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for GateFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for GateFailure {}

/// The stable `(code, category)` pair for an error chain.
pub fn classify(error: &anyhow::Error) -> (&'static str, &'static str) {
    use crate::runtime::{AppletInvocationError, CommandFailed};
    if let Some(failure) = error.downcast_ref::<GateFailure>() {
        return (failure.code, failure.category);
    }
    if error.downcast_ref::<CommandFailed>().is_some() {
        return ("command_failed", "process");
    }
    if error.downcast_ref::<AppletInvocationError>().is_some() {
        return ("applet_invocation_failed", "applet");
    }
    if error
        .downcast_ref::<crate::applets::AppletError>()
        .is_some()
    {
        return ("applet_failed", "applet");
    }
    if error
        .downcast_ref::<crate::security::PolicyError>()
        .is_some()
    {
        return ("policy_denied", "policy");
    }
    if error.chain().any(|cause| {
        let text = cause.to_string();
        text.contains("checkpoint is already locked")
            || text.contains("checkpoint is locked by a running process")
    }) {
        return (CODE_CHECKPOINT_LOCKED, "execution");
    }
    // RemoteApplicationError has no Display, so anyhow cannot downcast to it.
    // Remote application failures are reported under the generic code.
    if error
        .downcast_ref::<crate::contracts::RemoteError>()
        .is_some()
    {
        return ("remote_failed", "remote");
    }
    #[cfg(feature = "live")]
    if error
        .downcast_ref::<crate::live::auth::AuthError>()
        .is_some()
    {
        return ("auth_failed", "auth");
    }
    if error
        .downcast_ref::<crate::runtime::execution_result::ExecutionFailure>()
        .is_some()
    {
        return ("execution_failed", "execution");
    }
    if error
        .downcast_ref::<crate::runtime::tasks::TaskGroupFailure>()
        .is_some()
    {
        return ("task_failed", "execution");
    }
    ("execute_error", "runtime")
}

/// The first error diagnostic of a program that fails static validation. The
/// object reports its registry code, category `static` and its span.
#[derive(Debug)]
pub struct StaticCheckFailure {
    pub diagnostic: Diagnostic,
}

impl std::fmt::Display for StaticCheckFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "line {}: {}",
            self.diagnostic.span.line, self.diagnostic.message
        )
    }
}

impl std::error::Error for StaticCheckFailure {}

/// Static validation shared by `explain`, `inspect`, `run` and `resume`. The
/// first error diagnostic fails the command before any output or effect.
pub fn static_gate(
    source: &str,
    path: &Path,
    program: &Program,
    registry: &Registry,
) -> anyhow::Result<()> {
    gate(source, path, program, registry, |_| true)
}

/// Static validation for `help`, which loads no manifests. Diagnostics that
/// need the registry or program files (`applet.*`, `check.program*`) are not
/// reported, so a program that only lacks manifests still gets its help.
pub fn static_gate_without_manifests(
    source: &str,
    path: &Path,
    program: &Program,
    registry: &Registry,
) -> anyhow::Result<()> {
    gate(source, path, program, registry, without_manifest_diagnostic)
}

/// Return the first static error diagnostic for source that failed to parse, so
/// callers can report the registry code and span instead of `execute_error`.
pub fn static_parse_failure(
    source: &str,
    path: &Path,
    registry: &Registry,
) -> Option<StaticCheckFailure> {
    first_static_failure(source, path, registry, |_| true)
}

/// Like [`static_parse_failure`], for `help`, which loads no manifests.
pub fn static_parse_failure_without_manifests(
    source: &str,
    path: &Path,
    registry: &Registry,
) -> Option<StaticCheckFailure> {
    first_static_failure(source, path, registry, without_manifest_diagnostic)
}

/// Convert a validator error with a known static diagnostic into
/// [`StaticCheckFailure`], leaving other errors unchanged.
pub fn map_validator_error(source: &str, error: anyhow::Error) -> anyhow::Error {
    match validator_diagnostic(source, &error) {
        Some(diagnostic) => StaticCheckFailure { diagnostic }.into(),
        None => error,
    }
}

fn without_manifest_diagnostic(diagnostic: &Diagnostic) -> bool {
    !(diagnostic.code.starts_with("applet.") || diagnostic.code.starts_with("check.program"))
}

fn first_static_failure(
    source: &str,
    path: &Path,
    registry: &Registry,
    keep: impl Fn(&Diagnostic) -> bool,
) -> Option<StaticCheckFailure> {
    crate::diagnostics::analyze_source_at(source, Some(path), registry)
        .into_iter()
        .find(|diagnostic| diagnostic.severity == DiagnosticSeverity::Error && keep(diagnostic))
        .map(|diagnostic| StaticCheckFailure { diagnostic })
}

fn gate(
    source: &str,
    path: &Path,
    program: &Program,
    registry: &Registry,
    keep: impl Fn(&Diagnostic) -> bool,
) -> anyhow::Result<()> {
    if let Some(failure) = first_static_failure(source, path, registry, keep) {
        return Err(failure.into());
    }
    // The analyzer does not type every program call's result, but the validator
    // does. Its condition and loop type errors are reported as the static errors
    // they are, with the span of their line. Other validation errors keep their
    // own path.
    if let Err(error) = crate::runtime::validate(program, registry) {
        if let Some(diagnostic) = validator_diagnostic(source, &error) {
            return Err(StaticCheckFailure { diagnostic }.into());
        }
    }
    Ok(())
}

fn validator_diagnostic(source: &str, error: &anyhow::Error) -> Option<Diagnostic> {
    if let Some(loop_error) = error.downcast_ref::<crate::runtime::ForEachInputTypeError>() {
        let line = loop_error.line?;
        return Some(Diagnostic {
            severity: DiagnosticSeverity::Error,
            code: "check.type_mismatch".to_owned(),
            message: loop_error.to_string(),
            span: crate::diagnostics::source_line_span(source, line),
            fixes: Vec::new(),
            related: Vec::new(),
        });
    }
    condition_type_error(source, error)
}

/// The `check.type_mismatch` diagnostic for a validator error of the form
/// `line N: condition compares ...`.
fn condition_type_error(source: &str, error: &anyhow::Error) -> Option<Diagnostic> {
    let text = format!("{error:#}");
    let (line, message) = text.strip_prefix("line ")?.split_once(": ")?;
    let line: usize = line.parse().ok()?;
    if !message.starts_with("condition compares ") {
        return None;
    }
    Some(Diagnostic {
        severity: DiagnosticSeverity::Error,
        code: "check.type_mismatch".to_owned(),
        message: message.to_owned(),
        span: crate::diagnostics::source_line_span(source, line),
        fixes: Vec::new(),
        related: Vec::new(),
    })
}

/// Render one stderr object. `interrupted` marks a run stopped by a signal, and
/// `exit_code` is the status the process is about to exit with.
pub fn render(error: &anyhow::Error, interrupted: bool, exit_code: i32) -> String {
    let static_failure = error
        .downcast_ref::<StaticCheckFailure>()
        .filter(|_| !interrupted);
    let (code, category) = match static_failure {
        Some(failure) => (failure.diagnostic.code.clone(), "static"),
        None if interrupted => ("interrupted".to_owned(), "signal"),
        None => {
            let (code, category) = classify(error);
            (code.to_owned(), category)
        }
    };
    let mut object = serde_json::json!({
        "protocol": PROTOCOL,
        "code": code,
        "category": category,
        "message": format!("{error:#}"),
        "exit_code": exit_code,
    });
    if let Some(failure) = static_failure {
        object["span"] =
            serde_json::to_value(&failure.diagnostic.span).unwrap_or(serde_json::Value::Null);
    }
    let mut line = crate::terminal_text::escape_json_for_terminal(&object.to_string());
    line.push('\n');
    line
}

/// Write the stderr object through the runtime's exit-diagnostic writer: this
/// object is rendered at process exit, so no more stderr follows and a
/// trailing held prefix is flushed rather than truncated.
pub fn write_stderr(error: &anyhow::Error, interrupted: bool, exit_code: i32) {
    crate::runtime::write_exit_diagnostic(render(error, interrupted, exit_code).as_bytes());
}

#[cfg(test)]
mod tests {
    #[test]
    fn json_diagnostic_escapes_bidi_and_c1_without_changing_decoded_message() {
        let message = "bad \u{202e}override \u{2066}isolate \u{009b}csi \u{0085}nel";
        let error = anyhow::anyhow!("{message}");
        let rendered = super::render(&error, false, 1);
        for raw in ['\u{202e}', '\u{2066}', '\u{009b}', '\u{0085}'] {
            assert!(!rendered.contains(raw), "raw {raw:?} in JSON: {rendered:?}");
        }
        assert!(rendered.contains(r"\u202e"), "{rendered:?}");
        assert!(rendered.contains(r"\u009b"), "{rendered:?}");
        let parsed: serde_json::Value = serde_json::from_str(rendered.trim_end()).unwrap();
        assert_eq!(parsed["message"].as_str().unwrap(), message);
        assert_eq!(parsed["protocol"], super::PROTOCOL);
    }

    #[test]
    fn gate_failures_report_stable_codes_and_categories() {
        for (code, category) in [
            (super::CODE_PLAN_CHANGED, "policy"),
            (super::CODE_POLICY_DENIED, "policy"),
            (super::CODE_CONFIRM_MISMATCH, "policy"),
            (super::CODE_CHECKPOINT_LOCKED, "execution"),
            (super::CODE_INSTANCE_LOCKED, "execution"),
        ] {
            let error = anyhow::Error::new(super::GateFailure::new(code, category, "refused"));
            let rendered = super::render(&error, false, 1);
            let parsed: serde_json::Value = serde_json::from_str(rendered.trim_end()).unwrap();
            assert_eq!(parsed["protocol"], super::PROTOCOL);
            assert_eq!(parsed["code"], code);
            assert_eq!(parsed["category"], category);
            assert_eq!(parsed["exit_code"], 1);
            assert_eq!(parsed["message"], "refused");
        }
    }

    #[test]
    fn checkpoint_lock_errors_classify_as_checkpoint_locked() {
        for message in [
            "checkpoint is already locked: /tmp/ckpt",
            "checkpoint is locked by a running process; stop it before resolving or repairing",
        ] {
            let error = anyhow::anyhow!("{message}");
            assert_eq!(
                super::classify(&error),
                (super::CODE_CHECKPOINT_LOCKED, "execution")
            );
        }
    }

    #[test]
    fn for_each_input_type_error_maps_to_check_type_mismatch_with_span() {
        let source = "accept items as text\nfor each item in items\n  run \"true\"\n";
        let error = anyhow::Error::new(crate::runtime::ForEachInputTypeError { line: Some(2) });
        let mapped = super::map_validator_error(source, error);
        let rendered = super::render(&mapped, false, 1);
        let parsed: serde_json::Value = serde_json::from_str(rendered.trim_end()).unwrap();
        assert_eq!(parsed["code"], "check.type_mismatch");
        assert_eq!(parsed["category"], "static");
        assert_eq!(parsed["span"]["line"], 2);
    }

    #[test]
    fn static_parse_failure_reports_parse_code_and_span() {
        let source = "then then then\n";
        let registry = crate::manifest::Registry::default();
        let failure =
            super::static_parse_failure(source, std::path::Path::new("bad.program"), &registry)
                .expect("expected parse diagnostic");
        let rendered = super::render(&anyhow::Error::new(failure), false, 1);
        let parsed: serde_json::Value = serde_json::from_str(rendered.trim_end()).unwrap();
        assert_eq!(parsed["category"], "static");
        assert_eq!(parsed["code"], "parse.syntax");
        assert_eq!(parsed["span"]["line"], 1);
    }
}
