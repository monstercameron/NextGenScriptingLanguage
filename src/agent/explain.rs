//! `execute explain FILE --json`: a per-step plan of native effects.
//!
//! The plan is derived from the parsed program and the resolved manifests. It
//! does not run anything. The walk matches every `StepKind` explicitly, with no
//! catch-all arm, so a new step kind fails to compile until it is classified.
//!
//! Three rules keep the plan fail-closed:
//!
//! - Called reusable programs are walked through their definitions, once. The
//!   parser inlines a body between `CallProgram` and `EndCall`; the inlined copy
//!   is skipped, using the call's relative `end` offset. A missing definition or
//!   a cycle is undeclared.
//! - An environment change that can alter which program runs (loader or
//!   interpreter variables, `PATH`, or any runtime-valued entry) marks the next
//!   invocation undeclared.
//! - The working directory is tracked. A write path is normalised against it,
//!   and a path that leaves the program's folder is flagged `escapes_cwd`. After
//!   a runtime folder change, relative write paths are runtime-determined.
//!
//! Effects come only from applet contracts that declare them. A row whose effects
//! cannot be stated has `effects: null` and `undeclared: true`.
//!
//! Paths, `escapes_cwd`, and folder tracking are advisory static analysis. They
//! are not containment guarantees. Enforcement is the capability policy.

use crate::ast::{
    Condition, ConditionOperator, Connection, InputDeclaration, InputSource, Invocation, LoopKind,
    Program, RedirectTarget, ReusableProgram, Step, StepKind, Value,
};
use crate::manifest::{Builtin, Registry};
use crate::privilege::is_privileged_step;
use anyhow::Result;
use serde_json::{json, Value as Json};
use std::collections::{BTreeMap, BTreeSet};

/// Protocol identifier of the `--json` object.
pub const PROTOCOL: &str = "execute.explain/2";
pub const LEGACY_PROTOCOL: &str = "execute.explain/1";

/// Environment names known to be inert: they change locale, time zone, or
/// terminal presentation, not what program runs or what it loads. Anything not
/// listed here, including every loader or interpreter variable, is sensitive.
/// This allowlist is fail-closed by design.
const INERT_NAMES: &[&str] = &[
    "LANG",
    "LANGUAGE",
    "TZ",
    "TERM",
    "COLORTERM",
    "NO_COLOR",
    "CLICOLOR",
    "CLICOLOR_FORCE",
    "COLUMNS",
    "LINES",
];

/// The current working directory, as the walk knows it.
#[derive(Clone, PartialEq, Eq)]
enum Cwd {
    /// Components relative to the program's starting directory.
    Known(Vec<String>),
    /// A runtime value or an absolute folder: relative paths are unknown.
    Unknown,
}

/// Static PATH state for a command. `Unset` must remain distinct from `Set("")`:
/// child lookup treats the two as different environment states.
#[derive(Clone)]
enum PathOverride {
    Set {
        /// The exact value applied to the child and included in the confirmation HMAC.
        path: std::ffi::OsString,
        inferred_printf: bool,
        /// The portion safe to use for public executable resolution. None means
        /// the path depends on a sensitive value and no component is known safe.
        lookup_path: Option<std::ffi::OsString>,
        /// A later component contains sensitive PATH-derived bytes, so a miss in
        /// `lookup_path` cannot establish that the executable is absent.
        has_sensitive_tail: bool,
    },
    Unset,
    Runtime,
}

/// One planned step or invocation.
#[derive(Default)]
struct Row {
    line: usize,
    /// Stable step id (label or derived), set by the step walker.
    id: Option<String>,
    kind: &'static str,
    scope: Option<String>,
    invocation: bool,
    direct: bool,
    applet: Option<String>,
    binary: Option<String>,
    builtin: Option<bool>,
    process: Option<bool>,
    resolved_path: Option<String>,
    resolved_path_inferred: bool,
    argv: Option<Vec<Json>>,
    legacy_argv: Option<Vec<String>>,
    parameters: Option<Json>,
    effects: Option<Vec<String>>,
    capabilities: Option<Vec<String>>,
    /// Effects the applet contract declares irreversible, in declared order.
    /// Empty unless the contract declares one.
    irreversible_effects: Vec<String>,
    /// Effects the applet contract declares reversible, in declared order.
    /// Empty unless the contract declares one.
    reversible_effects: Vec<String>,
    /// Effects the applet contract declares confirmable, in declared order.
    /// Empty unless the contract declares one.
    confirmable_effects: Vec<String>,
    /// Per-effect reversibility metadata for declared effects (compensate applet
    /// or confirm deadline). Empty unless the contract declares one.
    reversibility: BTreeMap<String, crate::contracts::EffectReversibility>,
    writes: Option<bool>,
    network: Option<bool>,
    reads: Option<bool>,
    cwd_change: Option<bool>,
    modifies_next_invocation: bool,
    environment_sensitive: bool,
    environment_tainted: bool,
    environment_path_only: bool,
    /// Private review token for the effective PATH at this process invocation.
    effective_path_hmac_sha256: Option<String>,
    path: Option<String>,
    path_is_runtime: bool,
    escapes_cwd: bool,
    resolved: Option<bool>,
    undeclared: bool,
    /// True when the row invokes a `sudo.*` session-management applet.
    /// Value is one of `"authorize"`, `"revoke"`, `"withhold"`, or `"status"`.
    /// Omitted from JSON when absent so plans without sudo session steps stay
    /// compatible with strict `explain.v1`/`explain.v2` schemas.
    sudo_session: Option<&'static str>,
    /// Action for an `inhibit.*` applet call: `"acquire"`, `"release"`, or `"list"`.
    /// Omitted from JSON when absent so plans without inhibitor steps stay
    /// compatible with strict `explain.v1`/`explain.v2` schemas.
    inhibit: Option<&'static str>,
    /// True when the row invokes an elevated applet helper or requires root elevation.
    /// Omitted from JSON when false so plans without elevated calls stay compatible with
    /// strict `explain.v1`/`explain.v2` schemas.
    elevated: bool,
    /// Redacted audit details for an elevated call (paths, content sha256, mode, owner, group).
    elevated_audit: Option<Json>,
    /// The declared `and retry` policy, shown on the command it applies to.
    retry: Option<Json>,
    /// The declared `and timeout` bound in milliseconds, shown on the
    /// command it applies to. `None` renders as JSON null.
    timeout_ms: Option<u64>,
    /// Optional escalation grace after `timeout_ms` before `SIGKILL`.
    kill_after_ms: Option<u64>,
    /// Optional initial timeout signal name (`TERM`, `INT`, `HUP`, `KILL`).
    timeout_signal: Option<&'static str>,
    program_stdout: Option<&'static str>,
    binding: Option<String>,
    status_binding: Option<String>,
    /// The guard of an `if` or `while` row. Set only in structure mode; see `explain_json_with_structure`.
    condition: Option<Json>,
    /// Nesting depth, 0 at top level. Set only in structure mode.
    depth: Option<usize>,
    /// Id of the enclosing block row. Absent at top level. Set only in structure mode.
    parent: Option<String>,
    /// The source of a `for each` row, or of each `parallel for each` task row.
    iterates: Option<Json>,
    /// The name of the binding the step introduces. Set only in structure mode.
    binds: Option<String>,
    /// Bindings the step's operands reference, in first-use order. Structure mode only.
    reads_bindings: Vec<String>,
    /// Source-spelling label for tree mode and text explain rendering.
    label: Option<String>,
    /// Source-spelling condition string for `if`, `if_command`, `while`, `while_command`.
    condition_text: Option<String>,
    /// Source-spelling loop header/source for loop and `parallel for each` rows.
    loop_source: Option<String>,
    /// Loop count operand for `repeat` rows (reference name or literal, never a supplied value).
    repeat_count: Option<Json>,
    /// Expected outcome for `if_command` and `while_command` (`true` for succeeds, `false` for fails).
    expect_success: Option<bool>,
}

impl Row {
    fn plain(line: usize, kind: &'static str, scope: Option<&str>) -> Self {
        Self {
            line,
            kind,
            scope: scope.map(str::to_owned),
            writes: Some(false),
            network: Some(false),
            reads: Some(false),
            cwd_change: Some(false),
            ..Self::default()
        }
    }

    fn to_json(&self, legacy: bool) -> Json {
        let mut row = json!({
            "id": self.id,
            "line": self.line,
            "kind": self.kind,
            "scope": self.scope,
            "direct": self.direct,
            "applet": self.applet,
            "binary": self.binary,
            "builtin": self.builtin,
            "process": self.process,
            "resolved_path": self.resolved_path,
            "argv": self.argv,
            "parameters": self.parameters,
            "effects": self.effects,
            "capabilities": self.capabilities,
            "writes": self.writes,
            "network": self.network,
            "reads": self.reads,
            "cwd_change": self.cwd_change,
            "modifies_next_invocation": self.modifies_next_invocation,
            "environment_sensitive": self.environment_sensitive,
            "environment_tainted": self.environment_tainted,
            "environment_path_only": self.environment_path_only,
            "path": self.path,
            "path_is_runtime": self.path_is_runtime,
            "escapes_cwd": self.escapes_cwd,
            "resolved": self.resolved,
            "undeclared": self.undeclared,
            "privileged": row_privileged(self),
            "retry": self.retry,
            "timeout_ms": self.timeout_ms,
            "program_stdout": self.program_stdout.unwrap_or("none"),
            "binding": self.binding,
            "status_binding": self.status_binding,
        });
        if legacy {
            row["argv"] = json!(self.legacy_argv);
            row.as_object_mut().unwrap().remove("parameters");
        }
        if let Some(hmac) = &self.effective_path_hmac_sha256 {
            row["effective_path_hmac_sha256"] = json!(hmac);
        }
        if self.resolved_path_inferred {
            row["resolved_path_inferred"] = json!(true);
        }
        if !self.irreversible_effects.is_empty() {
            row["irreversible_effects"] = json!(self.irreversible_effects);
        }
        if !self.reversible_effects.is_empty() {
            row["reversible_effects"] = json!(self.reversible_effects);
        }
        if !self.confirmable_effects.is_empty() {
            row["confirmable_effects"] = json!(self.confirmable_effects);
        }
        if !self.reversibility.is_empty() {
            row["reversibility"] = json!(self.reversibility);
        }
        if let Some(action) = self.sudo_session {
            row["sudo_session"] = json!(action);
        }
        if let Some(action) = self.inhibit {
            row["inhibit"] = json!(action);
        }
        if self.elevated {
            row["elevated"] = json!(true);
        }
        if let Some(audit) = &self.elevated_audit {
            row["elevated_audit"] = audit.clone();
        }
        if let Some(kill_after_ms) = self.kill_after_ms {
            row["kill_after_ms"] = json!(kill_after_ms);
        }
        if let Some(timeout_signal) = self.timeout_signal {
            row["timeout_signal"] = json!(timeout_signal);
        }
        if let Some(condition) = &self.condition {
            row["condition"] = condition.clone();
        }
        if let Some(depth) = self.depth {
            row["depth"] = json!(depth);
        }
        if let Some(parent) = &self.parent {
            row["parent"] = json!(parent);
        }
        if let Some(iterates) = &self.iterates {
            row["iterates"] = iterates.clone();
        }
        if let Some(binds) = &self.binds {
            row["binds"] = json!(binds);
        }
        if !self.reads_bindings.is_empty() {
            row["reads_bindings"] = json!(self.reads_bindings);
        }
        row
    }
}

/// One declared flag or option: the command-line spelling an agent must use, and the
/// input it sets. Positional inputs are not listed here.
fn flag_entry(input: &InputDeclaration) -> Option<Json> {
    let (kind, name, alias, env) = match &input.source {
        Some(InputSource::Flag { name, alias, env }) => ("flag", name, alias, env),
        Some(InputSource::Option { name, alias, env }) => ("option", name, alias, env),
        _ => return None,
    };
    let mut entry = json!({
        "kind": kind,
        "name": name,
        "alias": alias,
        "input": input.name,
        "type": input.kind.to_string(),
        "default": input
            .default
            .as_ref()
            .and_then(|value| crate::structured::to_json(value).ok()),
        "description": input.description,
    });
    if let Some(env) = env {
        entry["env"] = json!(env);
        if input.public {
            entry["public"] = json!(true);
        }
    }
    if kind == "flag" && input.default == Some(Value::Bool(true)) && !name.starts_with("--no-") {
        entry["negated"] = json!(format!("--no-{}", &name[2..]));
    }
    Some(entry)
}

/// Build the explain object for a parsed program. `program_path` is shown as
/// given. The caller validates the program first.
pub fn explain_json(program: &Program, registry: &Registry, program_path: &str) -> Result<Json> {
    explain_json_with_inputs(program, registry, program_path, &BTreeMap::new())
}

/// Describe supplied inputs while keeping sensitive values keyed and private.
pub fn explain_json_with_inputs(
    program: &Program,
    registry: &Registry,
    program_path: &str,
    inputs: &BTreeMap<String, Value>,
) -> Result<Json> {
    explain_json_version(
        program,
        registry,
        program_path,
        inputs,
        false,
        None,
        false,
        false,
    )
}

/// Like `explain_json_with_inputs`, plus the structure of control flow: each
/// `if` row carries a `condition` object. Its operands are `{"ref": NAME}` for a
/// binding or input (never its value), `{"literal": VALUE}` for a literal, and
/// `{"list": [...]}` or `{"record": {...}}` for compound values. `op` is
/// `equals` or `contains`, and `negated` is true for `is not`. `while` rows carry
/// the same `condition`. Every row carries `depth` (0 at top level), and a nested
/// row carries `parent`, the id of its enclosing block. A `for each` row, and each
/// `parallel for each` task row, carries `iterates`: the loop variable and its
/// source (`{"ref": NAME}` or `{"literal_list": LENGTH}`, never a value). A step
/// that introduces a binding carries `binds`, and `reads_bindings` lists the
/// bindings its operands refer to. Absent keys mean the row does not have that
/// property. The published shape has none of these keys.
pub fn explain_json_with_structure(
    program: &Program,
    registry: &Registry,
    program_path: &str,
    inputs: &BTreeMap<String, Value>,
) -> Result<Json> {
    explain_json_version(
        program,
        registry,
        program_path,
        inputs,
        false,
        None,
        true,
        false,
    )
}

/// Like `explain_json_with_structure`, plus a nested `"tree"` array preserving
/// the exact `if`/`otherwise` (including `otherwise if` chains), `if_command`,
/// `for each`, `parallel for each`, `while`, `while_command`, `repeat`,
/// `try`/`catch`/`finally`, `on interrupt`, temporary scope, and called-program
/// hierarchy with source-spelling conditions and loop sources. Default flat
/// `explain --json` does not emit `"tree"`.
pub fn explain_tree(
    program: &Program,
    registry: &Registry,
    program_path: &str,
    inputs: &BTreeMap<String, Value>,
) -> Result<Json> {
    explain_json_version(
        program,
        registry,
        program_path,
        inputs,
        false,
        None,
        true,
        true,
    )
}

/// Render a program's nested control flow, conditions, loops, and branches in
/// Execute's exact source spelling without substituting supplied input values.
pub fn explain_text(
    program: &Program,
    registry: &Registry,
    program_path: &str,
    inputs: &BTreeMap<String, Value>,
) -> Result<String> {
    let plan = explain_tree(program, registry, program_path, inputs)?;
    let mut lines = Vec::new();
    for input in &program.inputs {
        let default = match (&input.default, crate::ast::is_sensitive(input)) {
            (Some(_), true) => "default [redacted]".to_owned(),
            (Some(value), false) => format!("default {}", format_value(value)),
            (None, _) => "required input".to_owned(),
        };
        lines.push(format!(
            "line {}: accept {} as {}; {default}",
            input.line, input.name, input.kind
        ));
    }
    if let Some(tree) = plan.get("tree").and_then(Json::as_array) {
        render_tree_lines(tree, 0, &mut lines);
    }
    Ok(lines
        .iter()
        .map(|line| crate::terminal_text::escape_terminal_field(line))
        .collect::<Vec<_>>()
        .join("\n"))
}

fn render_tree_lines(nodes: &[Json], indent: usize, out: &mut Vec<String>) {
    let pad = "  ".repeat(indent);
    for node in nodes {
        let line = node["line"].as_u64().unwrap_or(0);
        let label = node["label"]
            .as_str()
            .or_else(|| node["kind"].as_str())
            .unwrap_or("step");
        out.push(format!("{pad}line {line}: {label}"));
        if let Some(body) = node.get("body").and_then(Json::as_array) {
            render_tree_lines(body, indent + 1, out);
        }
        if let Some(otherwise) = node.get("otherwise").and_then(Json::as_array) {
            render_otherwise_chain(node, otherwise, indent, out);
        }
        if let Some(catch) = node.get("catch").and_then(Json::as_array) {
            let catch_line = node["catch_line"].as_u64().unwrap_or(line);
            match node["catch_binding"].as_str() {
                Some(binding) => out.push(format!("{pad}line {catch_line}: catch {binding}")),
                None => out.push(format!("{pad}line {catch_line}: catch")),
            }
            render_tree_lines(catch, indent + 1, out);
        }
        if let Some(finally) = node.get("finally").and_then(Json::as_array) {
            let finally_line = node["finally_line"].as_u64().unwrap_or(line);
            out.push(format!("{pad}line {finally_line}: finally"));
            render_tree_lines(finally, indent + 1, out);
        }
    }
}

fn render_otherwise_chain(node: &Json, otherwise: &[Json], indent: usize, out: &mut Vec<String>) {
    let pad = "  ".repeat(indent);
    let otherwise_line = node["otherwise_line"]
        .as_u64()
        .or_else(|| node["line"].as_u64())
        .unwrap_or(0);
    if otherwise.len() == 1
        && matches!(otherwise[0]["kind"].as_str(), Some("if" | "if_command"))
        && otherwise[0]["line"].as_u64() == Some(otherwise_line)
    {
        let nested = &otherwise[0];
        let nested_label = nested["label"]
            .as_str()
            .or_else(|| nested["kind"].as_str())
            .unwrap_or("if");
        out.push(format!(
            "{pad}line {otherwise_line}: otherwise {nested_label}"
        ));
        if let Some(body) = nested.get("body").and_then(Json::as_array) {
            render_tree_lines(body, indent + 1, out);
        }
        if let Some(nested_otherwise) = nested.get("otherwise").and_then(Json::as_array) {
            render_otherwise_chain(nested, nested_otherwise, indent, out);
        }
    } else {
        out.push(format!("{pad}line {otherwise_line}: otherwise"));
        render_tree_lines(otherwise, indent + 1, out);
    }
}

/// Render a value in Execute's source spelling. References stay bare so
/// supplied input values are never substituted or leaked.
pub fn format_value(value: &Value) -> String {
    match value {
        Value::String(text) => serde_json::to_string(text).unwrap_or_else(|_| format!("{text:?}")),
        Value::Integer(number) => number.to_string(),
        Value::Bool(value) => value.to_string(),
        Value::List(items) => format!(
            "[{}]",
            items
                .iter()
                .map(format_value)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Value::Record(fields) => format!(
            "{{{}}}",
            fields
                .iter()
                .map(|(name, value)| format!(
                    "{}: {}",
                    format_value(&Value::String(name.clone())),
                    format_value(value)
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Value::Null => "null".into(),
        Value::Number(number) => number.to_string(),
        Value::Reference(name) => name.clone(),
    }
}

/// Render a condition in Execute's exact source spelling:
/// `is`, `is not`, `contains`, `does not contain`.
pub fn format_condition(condition: &Condition) -> String {
    let op = match (condition.operator, condition.negated) {
        (ConditionOperator::Equals, false) => "is",
        (ConditionOperator::Equals, true) => "is not",
        (ConditionOperator::Contains, false) => "contains",
        (ConditionOperator::Contains, true) => "does not contain",
    };
    format!(
        "{} {op} {}",
        format_value(&condition.left),
        format_value(&condition.right)
    )
}

/// Render a loop header in Execute's source spelling.
pub fn format_loop_kind(kind: &LoopKind) -> String {
    match kind {
        LoopKind::Repeat { count } => format!("repeat {} times", format_value(count)),
        LoopKind::ForEach { binding, values } => {
            format!("for each {binding} in {}", format_value(values))
        }
        LoopKind::While { condition } => format!("while {}", format_condition(condition)),
        LoopKind::WhileCommand {
            call,
            expect_success,
        } => format!(
            "while {} {}",
            format_command_head(call),
            if *expect_success { "succeeds" } else { "fails" }
        ),
    }
}

fn format_command_head(call: &Invocation) -> String {
    if call.direct {
        format!(
            "run {}",
            format_value(&Value::String(call.operation.clone()))
        )
    } else {
        format!("run {}", call.operation)
    }
}

fn format_invocation_label(call: &Invocation) -> String {
    let mut out = format_command_head(call);
    if call.marks_sensitive_output() {
        out.push_str(" [withheld]");
    } else if call.direct {
        if let Some(args) = call.parameters.get("arguments") {
            out.push_str(" with arguments ");
            out.push_str(&format_value(args));
        }
    } else if !call.parameters.is_empty() {
        out.push_str(" with ");
        let parts: Vec<String> = call
            .parameters
            .iter()
            .map(|(name, value)| format!("{name} {}", format_value(value)))
            .collect();
        out.push_str(&parts.join(" and "));
    }
    if let Some(binding) = &call.binding {
        out.push_str(" as ");
        out.push_str(binding);
    }
    if let Some(status) = &call.status_binding {
        out.push_str(" and keep status as ");
        out.push_str(status);
    }
    if let Some(result) = &call.result_binding {
        out.push_str(" and keep result as ");
        out.push_str(result);
    }
    out
}

fn format_step_label(kind: &StepKind, applet_display: Option<&str>) -> String {
    match kind {
        StepKind::TempScope { kind, binding, .. } => {
            let what = match kind {
                crate::ast::TempKind::File => "file",
                crate::ast::TempKind::Directory => "directory",
            };
            format!("with temporary {what} as {binding}")
        }
        StepKind::TaskGroup {
            mode,
            limit,
            binding,
            tasks,
            each,
        } => match each {
            Some(each) => format!(
                "parallel for each {} in {} at most {limit} as {binding}",
                each.binding,
                format_value(&each.values)
            ),
            None => {
                let kind = match mode {
                    crate::ast::TaskGroupMode::Join => "join",
                    crate::ast::TaskGroupMode::Race => "race",
                };
                format!(
                    "parallel {kind} ({} tasks) at most {limit} as {binding}",
                    tasks.len()
                )
            }
        },
        StepKind::SpawnJob { name, stages } => {
            format!(
                "spawn job {} ({} stages)",
                format_value(&Value::String(name.clone())),
                stages.len()
            )
        }
        StepKind::InspectJob { name, binding } => {
            format!(
                "inspect job {} as {binding}",
                format_value(&Value::String(name.clone()))
            )
        }
        StepKind::AwaitJob {
            name,
            status_binding,
            result_binding,
        } => {
            let mut out = format!("await job {}", format_value(&Value::String(name.clone())));
            if let Some(status) = status_binding {
                out.push_str(" and keep status as ");
                out.push_str(status);
            }
            if let Some(result) = result_binding {
                out.push_str(" and keep result as ");
                out.push_str(result);
            }
            out
        }
        StepKind::CancelJob { name } => {
            format!("cancel job {}", format_value(&Value::String(name.clone())))
        }
        StepKind::Loop { kind, .. } => format_loop_kind(kind),
        StepKind::If { condition, .. } => format!("if {}", format_condition(condition)),
        StepKind::IfCommand {
            call,
            expect_success,
            ..
        } => format!(
            "if {} {}",
            format_command_head(call),
            if *expect_success { "succeeds" } else { "fails" }
        ),
        StepKind::CallProgram { call, .. } => {
            let target = applet_display.unwrap_or(&call.operation);
            let mut out = format!("run program {target}");
            if let Some(status) = &call.status_binding {
                out.push_str(" and keep status as ");
                out.push_str(status);
            }
            out
        }
        StepKind::BreakLoop => "break".to_owned(),
        StepKind::ContinueLoop => "continue".to_owned(),
        StepKind::Return => "return".to_owned(),
        StepKind::Exit { status } => format!("exit with status {}", format_value(status)),
        StepKind::Fail { message, status } => {
            let mut out = format!("fail with message {}", format_value(message));
            if let Some(status) = status {
                out.push_str(" and status ");
                out.push_str(&format_value(status));
            }
            out
        }
        StepKind::Try { .. } => "try".to_owned(),
        StepKind::Catch { binding, .. } => format!("catch {binding}"),
        StepKind::Finally => "finally".to_owned(),
        StepKind::Otherwise { .. } => "otherwise".to_owned(),
        StepKind::EndIf => "end if".to_owned(),
        StepKind::EndLoop { .. } => "end loop".to_owned(),
        StepKind::EndTry => "end try".to_owned(),
        StepKind::EndCall => "end call".to_owned(),
        StepKind::EndTempScope { .. } => "end temporary".to_owned(),
        StepKind::OnInterrupt { .. } => "on interrupt".to_owned(),
        StepKind::ReadCallInput { binding } => match binding {
            Some(name) => format!("read call input as {name}"),
            None => "read call input".to_owned(),
        },
        StepKind::UseFolder { path } => format!("use folder {}", format_value(path)),
        StepKind::UseValue { source } => format!("use value {}", format_value(source)),
        StepKind::BindValue { source, binding } => {
            format!("use value {} as {binding}", format_value(source))
        }
        StepKind::CaptureBytes { binding } => format!("capture bytes as {binding}"),
        StepKind::UseBytes { binding } => format!("use bytes {binding}"),
        StepKind::Read { path, binding } => match binding {
            Some(name) => format!("read {} as {name}", format_value(path)),
            None => format!("read {}", format_value(path)),
        },
        StepKind::ReadStdin { binding } => match binding {
            Some(name) => format!("read from stdin as {name}"),
            None => "read from stdin".to_owned(),
        },
        StepKind::ParseJson { binding } => format!("parse json as {binding}"),
        StepKind::TakeJson {
            pointer,
            source,
            kind,
            binding,
        } => format!(
            "take {kind} {} from {} as {binding}",
            format_value(&Value::String(pointer.clone())),
            format_value(source)
        ),
        StepKind::TakeJsonDynamic {
            pointer,
            source,
            kind,
            binding,
        } => format!(
            "take {kind} {} from {} as {binding}",
            format_value(pointer),
            format_value(source)
        ),
        StepKind::EncodeJson { source } => format!("encode {} as json", format_value(source)),
        StepKind::Invoke { call, .. } => format_invocation_label(call),
        StepKind::Save { path, .. } => format!("save to {}", format_value(path)),
        StepKind::Append { path } => format!("append to {}", format_value(path)),
        StepKind::Environment {
            set,
            unset,
            workflow_scope,
        } => {
            let mut parts = Vec::new();
            if !set.is_empty() {
                let names = set.keys().cloned().collect::<Vec<_>>().join(", ");
                parts.push(format!("set {names}"));
            }
            if !unset.is_empty() {
                parts.push(format!("unset {}", unset.join(", ")));
            }
            let prefix = if *workflow_scope {
                "use environment"
            } else {
                "with environment"
            };
            if parts.is_empty() {
                prefix.to_owned()
            } else {
                format!("{prefix}: {}", parts.join("; "))
            }
        }
        StepKind::Interactive => "interactively".to_owned(),
        StepKind::HandOver => "hand over to".to_owned(),
        StepKind::LaunchDetached { output } => match output {
            Some(path) => format!("launch detached to {}", format_value(path)),
            None => "launch detached".to_owned(),
        },
        StepKind::Redirect { target, path } => match (target, path) {
            (RedirectTarget::StderrFile, Some(path)) => {
                format!("stderr to {}", format_value(path))
            }
            (RedirectTarget::StderrAppend, Some(path)) => {
                format!("stderr appended to {}", format_value(path))
            }
            (RedirectTarget::StderrMerged, _) => "stderr merged".to_owned(),
            _ => "stdout to stderr".to_owned(),
        },
    }
}

/// Build an explain plan for a what-if review. Unlike ordinary explain output,
/// each native process row carries a keyed token for the effective PATH so the
/// confirmation digest covers PATH entries beyond the primary executable.
pub fn explain_json_for_what_if(
    program: &Program,
    registry: &Registry,
    program_path: &str,
    inputs: &BTreeMap<String, Value>,
    path_hmac_key: &[u8; crate::agent::what_if_key::KEY_BYTES],
    legacy: bool,
) -> Result<Json> {
    explain_json_version(
        program,
        registry,
        program_path,
        inputs,
        legacy,
        Some(*path_hmac_key),
        false,
        false,
    )
}

/// Original v1 shape, including its intentionally incomplete argv.
pub fn explain_json_v1(program: &Program, registry: &Registry, program_path: &str) -> Result<Json> {
    explain_json_version(
        program,
        registry,
        program_path,
        &BTreeMap::new(),
        true,
        None,
        false,
        false,
    )
}

fn explain_json_version(
    program: &Program,
    registry: &Registry,
    program_path: &str,
    inputs: &BTreeMap<String, Value>,
    legacy: bool,
    path_hmac_key: Option<[u8; crate::agent::what_if_key::KEY_BYTES]>,
    structure: bool,
    with_tree: bool,
) -> Result<Json> {
    let mut known = BTreeMap::new();
    let mut known_literals = BTreeMap::new();
    let mut path_literals = BTreeMap::new();
    let mut path_sensitive_literals = BTreeSet::new();
    for declaration in program.inputs.iter().filter(|_| !legacy) {
        let resolved = crate::inputs::resolve(
            std::slice::from_ref(declaration),
            &inputs
                .iter()
                .filter(|(name, _)| *name == &declaration.name)
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect(),
            false,
        )
        .ok();
        let value = resolved
            .as_ref()
            .and_then(|values| values.get(&declaration.name));
        if let Some(value) = value {
            let shown = if crate::ast::is_sensitive(declaration) {
                let key = crate::agent::what_if_key::load_or_create()?;
                let mut message = declaration.name.as_bytes().to_vec();
                message.push(0);
                message.extend(serde_json::to_vec(&crate::inputs::literal_json(value)?)?);
                let digest = crate::agent::what_if_key::hmac_sha256(&key, &message);
                json!({"sensitive": true, "hmac_sha256": digest.iter().map(|b| format!("{b:02x}")).collect::<String>()})
            } else {
                known_literals.insert(declaration.name.clone(), value.clone());
                encode_literal(crate::inputs::literal_json(value)?)
            };
            let safe_for_path_analysis = !crate::ast::is_sensitive(declaration)
                || declaration
                    .source
                    .as_ref()
                    .and_then(InputSource::environment_name)
                    .is_some_and(is_path_name);
            if safe_for_path_analysis {
                path_literals.insert(declaration.name.clone(), value.clone());
                if crate::ast::is_sensitive(declaration) {
                    path_sensitive_literals.insert(declaration.name.clone());
                }
            }
            known.insert(declaration.name.clone(), shown);
        }
    }
    let mut walker = Walker {
        registry,
        known,
        known_literals,
        path_literals,
        path_sensitive_literals,
        path_inferred_bindings: BTreeSet::new(),
        path_sensitive_bindings: BTreeMap::new(),
        definitions: &program.definitions,
        rows: Vec::new(),
        stack: Vec::new(),
        cwd: Cwd::Known(Vec::new()),
        environment_tainted_next: false,
        environment_path_only_next: true,
        environment_path_next: None,
        workflow_path: None,
        workflow_environment_tainted: false,
        workflow_environment_path_only: true,
        depth: 0,
        control_flow_depth: 0,
        cwd_poisoned: false,
        group_tainted: false,
        group_environment_path_only: true,
        initial_working_directory: std::env::current_dir().ok(),
        program_directory: crate::program_files::program_directory(std::path::Path::new(
            program_path,
        )),
        path_hmac_key,
        structure,
        blocks: Vec::new(),
        build_tree: with_tree,
        tree_events: Vec::new(),
    };
    if let Some(crate::ast::Trigger::Listen {
        source: crate::ast::ListenSource::Applet(call),
        line,
        ..
    }) = &program.trigger
    {
        let before = walker.rows.len();
        walker.invocation(*line, "listen_source", call, None, true, TreeSlot::Leaf);
        if with_tree {
            if let Some(row) = walker.rows.get_mut(before) {
                row.label = Some(format!("listen to {}", format_invocation_label(call)));
            }
        }
    }
    walker.steps(&program.steps, None);
    if structure {
        // The trigger row is walked before the steps, outside any block.
        for row in &mut walker.rows {
            row.depth.get_or_insert(0);
        }
    }
    let mut plan = summary_object(program_path, &walker.rows, legacy);
    plan["inputs"] = program.inputs.iter().map(input_summary).collect();
    plan["flags"] = program.inputs.iter().filter_map(flag_entry).collect();
    if with_tree {
        plan["tree"] = Json::Array(build_tree(&walker.rows, &walker.tree_events, legacy));
    }
    Ok(plan)
}

/// One declared program input, with its allowed values when `one of` is used.
fn input_summary(input: &crate::ast::InputDeclaration) -> Json {
    let mut spec = json!({
        "name": input.name,
        "type": input.kind.to_string(),
        "required": input.default.is_none(),
        "line": input.line,
    });
    if let Some(choices) = &input.choices {
        spec["choices"] = choices.clone().into();
    }
    // A prompt is listed with its question, so a reviewer sees what will be asked.
    if let Some(crate::ast::InputSource::Prompt { question, secret }) = &input.source {
        spec["prompt"] = json!({ "question": question, "secret": secret });
    }
    if let Some(env) = match &input.source {
        Some(InputSource::Flag { env, .. } | InputSource::Option { env, .. }) => env.as_deref(),
        _ => None,
    } {
        spec["env"] = json!(env);
    }
    spec
}

struct Walker<'a> {
    known: BTreeMap<String, Json>,
    known_literals: BTreeMap<String, Value>,
    /// Private analysis values used only by the narrow static PATH evaluator.
    /// Sensitive inputs are never rendered from this map.
    path_literals: BTreeMap<String, Value>,
    path_sensitive_literals: BTreeSet<String>,
    path_inferred_bindings: BTreeSet<String>,
    /// Inferred values that contain PATH input bytes, mapped to the safe public
    /// PATH prefix before the first sensitive component. None means no prefix.
    path_sensitive_bindings: BTreeMap<String, Option<String>>,
    registry: &'a Registry,
    definitions: &'a BTreeMap<String, ReusableProgram>,
    rows: Vec<Row>,
    /// Definitions currently being expanded, for cycle detection.
    stack: Vec<String>,
    cwd: Cwd,
    /// Set by an environment change that can alter the next command.
    environment_tainted_next: bool,
    /// True when every pending sensitive change is a static PATH update.
    environment_path_only_next: bool,
    /// PATH override from a per-command environment suffix. An inner `None`
    /// means its value is runtime-derived and cannot be reviewed statically.
    environment_path_next: Option<PathOverride>,
    workflow_path: Option<PathOverride>,
    workflow_environment_tainted: bool,
    /// True when every persistent sensitive change is a static PATH update.
    workflow_environment_path_only: bool,
    /// Taint for the current pipeline group. Every stage of the group shares it.
    group_tainted: bool,
    /// True when every tainted change in the current group is a static PATH update.
    group_environment_path_only: bool,
    /// Nesting depth of branch, loop, try, and called bodies.
    depth: usize,
    /// Nesting depth of conditional, loop, and try bodies, excluding called bodies.
    control_flow_depth: usize,
    /// Set by a folder change nested in a body. The folder stays unknown after it.
    cwd_poisoned: bool,
    /// The process's starting directory, where runtime relative executables resolve.
    initial_working_directory: Option<std::path::PathBuf>,
    /// The calling program's directory. Called files are shown relative to it.
    program_directory: Option<std::path::PathBuf>,
    path_hmac_key: Option<[u8; crate::agent::what_if_key::KEY_BYTES]>,
    /// Emit control-flow structure (`condition`, `depth`, `parent`, `iterates`, `binds`,
    /// `reads_bindings`). Off for the published shape.
    structure: bool,
    /// Ids of the open block rows, innermost last. Block rows are `if`, `while`,
    /// `for each`, `repeat`, `try`, temporary scopes and called program bodies.
    blocks: Vec<String>,
    /// Collect `tree_events` for the nested `"tree"` output of `explain_tree`.
    build_tree: bool,
    tree_events: Vec<TreeEvent>,
}

#[derive(Clone, Copy)]
enum TreeSlot {
    Leaf,
    If,
    Body,
}

enum TreeEvent {
    Leaf(usize),
    OpenBody(usize),
    CloseBody,
    OpenIf(usize),
    Otherwise { line: usize },
    CloseIf,
    OpenTry(usize),
    Catch { line: usize, binding: String },
    Finally { line: usize },
    CloseTry,
}

impl Walker<'_> {
    /// Resolve the filesystem working directory when the explanation walk still
    /// has a known cwd. Runtime begins in the process's current directory;
    /// `program_directory` is for source-relative file lookup, not command cwd.
    fn known_working_directory(&self) -> Option<std::path::PathBuf> {
        let base = self.initial_working_directory.clone()?;
        match &self.cwd {
            Cwd::Known(components) => Some(
                components
                    .iter()
                    .fold(base, |path, component| path.join(component)),
            ),
            Cwd::Unknown => None,
        }
    }

    /// Infer a binding only for the portable `%s`/`%%` printf subset and only
    /// when the resolved executable is the platform's standard utility. No
    /// command is run; the explicit row marker records that this is an inference.
    fn infer_printf_binding(
        &self,
        call: &Invocation,
    ) -> Option<(String, String, bool, Option<String>)> {
        let environment_taint_is_path_only = (!self.environment_tainted_next
            || self.environment_path_only_next)
            && (!self.workflow_environment_tainted || self.workflow_environment_path_only);
        if !call.direct
            || self.depth != 0
            || !environment_taint_is_path_only
            || call.operation != "printf"
            || call.parameters.len() != 1
            || call.cache
            || call.status_binding.is_some()
            || call.result_binding.is_some()
            || call.retry.is_some()
            || call.discard_stderr
        {
            return None;
        }
        let binding = call.binding.as_ref()?.clone();
        if !self.resolves_to_standard_printf() {
            return None;
        }
        let Value::List(argument_sources) = call.parameters.get("arguments")? else {
            return None;
        };
        let arguments = argument_sources
            .iter()
            .map(|value| resolve_static(value, &self.path_literals))
            .collect::<Option<Vec<_>>>()?;
        let Some(Value::String(format)) = arguments.first() else {
            return None;
        };
        if format.starts_with('-') || format.contains('\\') {
            return None;
        }
        let mut output = String::new();
        let mut sensitive_offset = match argument_sources.first() {
            Some(Value::Reference(name))
                if self.path_sensitive_literals.contains(name)
                    || self.path_sensitive_bindings.contains_key(name) =>
            {
                Some(0)
            }
            _ => None,
        };
        let mut argument_index = 1;
        let mut chars = format.chars();
        while let Some(character) = chars.next() {
            if character != '%' {
                output.push(character);
                continue;
            }
            match chars.next()? {
                '%' => output.push('%'),
                's' => {
                    let source = argument_sources.get(argument_index)?;
                    let Value::String(argument) = arguments.get(argument_index)? else {
                        return None;
                    };
                    if let Value::Reference(name) = source {
                        if self.path_sensitive_literals.contains(name)
                            || self.path_sensitive_bindings.contains_key(name)
                        {
                            sensitive_offset.get_or_insert(output.len());
                        }
                    }
                    output.push_str(argument);
                    argument_index += 1;
                }
                _ => return None,
            }
        }
        if argument_index != arguments.len() || output.contains('\0') {
            return None;
        }
        let safe_prefix = sensitive_offset.map(|offset| safe_public_path_prefix(&output, offset));
        Some((
            binding,
            output,
            sensitive_offset.is_some(),
            safe_prefix.flatten(),
        ))
    }

    #[cfg(unix)]
    fn resolves_to_standard_printf(&self) -> bool {
        const LOADER_OVERRIDES: &[&str] = &[
            "LD_PRELOAD",
            "LD_AUDIT",
            "LD_LIBRARY_PATH",
            "DYLD_INSERT_LIBRARIES",
            "DYLD_LIBRARY_PATH",
            "DYLD_FRAMEWORK_PATH",
            "DYLD_FALLBACK_LIBRARY_PATH",
            "DYLD_IMAGE_SUFFIX",
        ];
        let present_override = LOADER_OVERRIDES
            .iter()
            .find(|name| std::env::var_os(name).is_some());
        if present_override.is_some() {
            return false;
        }
        let Some(cwd) = self.known_working_directory() else {
            return false;
        };
        let path_override = self
            .environment_path_next
            .as_ref()
            .or(self.workflow_path.as_ref());
        let resolved = match path_override {
            Some(PathOverride::Set {
                lookup_path: Some(path),
                ..
            }) => crate::runtime::binary_path_with_path("printf", &cwd, Some(path)),
            Some(PathOverride::Set {
                lookup_path: None, ..
            }) => return false,
            Some(PathOverride::Unset) => crate::runtime::binary_path_with_path(
                "printf",
                &cwd,
                Some(std::ffi::OsStr::new("")),
            ),
            Some(PathOverride::Runtime) => return false,
            None => crate::runtime::binary_path("printf", &cwd),
        };
        let Ok(resolved) = resolved else {
            return false;
        };
        let Ok(resolved) = std::fs::canonicalize(resolved) else {
            return false;
        };
        resolved == std::path::Path::new("/usr/bin/printf")
            || resolved == std::path::Path::new("/bin/printf")
    }

    #[cfg(windows)]
    fn resolves_to_standard_printf(&self) -> bool {
        false
    }

    /// Walk a step list in order. A called definition's body is inlined after its
    /// `CallProgram`, using a relative `end` offset. The definition is walked once
    /// through the call, so the inlined copy is skipped. An invalid offset falls
    /// back to walking the inlined steps, so no step is skipped uncounted.
    fn steps(&mut self, steps: &[Step], scope: Option<&str>) {
        let ids = crate::ast::step_ids(steps);
        let mut pending_interrupt_closes: Vec<usize> = Vec::new();
        let mut index = 0;
        while index < steps.len() {
            while let Some(pos) = pending_interrupt_closes
                .iter()
                .position(|&target| target <= index)
            {
                pending_interrupt_closes.swap_remove(pos);
                if self.build_tree {
                    self.tree_events.push(TreeEvent::CloseBody);
                }
            }
            let step = &steps[index];
            let stdout_redirected = index > 0
                && matches!(
                    &steps[index - 1].kind,
                    StepKind::Redirect {
                        target: RedirectTarget::StdoutToStderr,
                        ..
                    }
                );
            let inferred_path_binding = match &step.kind {
                StepKind::Invoke {
                    call,
                    connection: Connection::Start,
                } if self.depth == 0 && !stdout_redirected => self.infer_printf_binding(call),
                _ => None,
            };
            let target = match &step.kind {
                StepKind::CallProgram { end, .. } => index
                    .checked_add(*end)
                    .filter(|target| *target > index && *target <= steps.len()),
                _ => None,
            };
            let before = self.rows.len();
            let stdout = match step.kind.program_stdout() {
                Some(true)
                    if (matches!(&step.kind, StepKind::Invoke { call, .. } if !call.cache)
                        || matches!(&step.kind, StepKind::AwaitJob { .. }))
                        && !crate::ast::has_stdout_consumer(steps, index + 1) =>
                {
                    "stream"
                }
                Some(true) => "unbound_final_value",
                _ => "none",
            };
            let id = ids[index].clone();
            // A block's opener, its clause markers (`otherwise`, `catch`, `finally`) and its
            // closer sit at the block's own level, so they take the depth and parent outside it.
            let clause = matches!(
                &step.kind,
                StepKind::Otherwise { .. } | StepKind::Catch { .. } | StepKind::Finally
            );
            let closer = matches!(
                &step.kind,
                StepKind::EndIf
                    | StepKind::EndLoop { .. }
                    | StepKind::EndTry
                    | StepKind::EndTempScope { .. }
            );
            let popped = if clause || closer {
                self.blocks.pop()
            } else {
                None
            };
            let depth = self.blocks.len();
            let parent = self.blocks.last().cloned();
            let opens_block = match &step.kind {
                StepKind::If { .. }
                | StepKind::IfCommand { .. }
                | StepKind::Loop { .. }
                | StepKind::Try { .. }
                | StepKind::TempScope { .. } => true,
                StepKind::CallProgram { .. } => target.is_some(),
                _ => false,
            };
            let outer_blocks = self.blocks.len();
            if opens_block {
                self.blocks.push(id.clone());
            }
            let step_index = index;
            match (&step.kind, target) {
                (StepKind::CallProgram { call, .. }, Some(target)) => {
                    self.call_program(step.line, call, scope);
                    self.blocks.truncate(outer_blocks);
                    index = target;
                }
                _ => {
                    self.step(step.line, &step.kind, scope);
                    index += 1;
                }
            }
            if self.build_tree {
                if let StepKind::OnInterrupt { end } = &step.kind {
                    let close_at = step_index.saturating_add(*end).min(steps.len());
                    if close_at > step_index + 1 {
                        self.tree_events.push(TreeEvent::OpenBody(before));
                        pending_interrupt_closes.push(close_at);
                    } else {
                        self.tree_events.push(TreeEvent::OpenBody(before));
                        self.tree_events.push(TreeEvent::CloseBody);
                    }
                }
            }
            if let (true, Some(block)) = (clause, popped) {
                self.blocks.push(block);
            }
            // Any runtime binding may shadow an input. Stop substituting inputs
            // after such a step rather than claiming a stale value in the plan.
            let may_bind = match &step.kind {
                StepKind::BindValue { .. }
                | StepKind::CaptureBytes { .. }
                | StepKind::Read { .. }
                | StepKind::ReadStdin { .. }
                | StepKind::ReadCallInput { .. }
                | StepKind::ParseJson { .. }
                | StepKind::TakeJson { .. }
                | StepKind::TakeJsonDynamic { .. }
                | StepKind::TempScope { .. }
                | StepKind::Catch { .. }
                | StepKind::TaskGroup { .. }
                | StepKind::SpawnJob { .. }
                | StepKind::InspectJob { .. }
                | StepKind::AwaitJob { .. }
                | StepKind::Loop { .. }
                | StepKind::CallProgram { .. } => true,
                StepKind::Invoke { call, .. } | StepKind::IfCommand { call, .. } => {
                    call.binding.is_some()
                        || call.status_binding.is_some()
                        || call.result_binding.is_some()
                }
                _ => false,
            };
            if may_bind {
                self.known.clear();
                self.known_literals.clear();
                self.path_literals.clear();
                self.path_inferred_bindings.clear();
                self.path_sensitive_literals.clear();
                self.path_sensitive_bindings.clear();
                if let Some((binding, value, contains_sensitive, safe_prefix)) =
                    inferred_path_binding
                {
                    self.path_literals
                        .insert(binding.clone(), Value::String(value.clone()));
                    self.path_inferred_bindings.insert(binding.clone());
                    if contains_sensitive {
                        self.path_sensitive_bindings.insert(binding, safe_prefix);
                    }
                }
            }
            // Rows from a nested body already carry their own ids; this step's rows take its id.
            // The structure fields follow the same rule: only rows without an id are this step's.
            let structure = self.structure;
            let reads: Vec<String> = if structure {
                step_operand_references(&step.kind)
                    .into_iter()
                    .map(str::to_owned)
                    .collect()
            } else {
                Vec::new()
            };
            let mut binds = if structure {
                step_binds(&step.kind).map(str::to_owned)
            } else {
                None
            };
            let build_tree = self.build_tree;
            for row in &mut self.rows[before..] {
                if row.program_stdout.is_none() {
                    row.program_stdout = Some(stdout);
                }
                if build_tree && row.id.is_none() && row.label.is_none() {
                    row.label = Some(format_step_label(&step.kind, row.applet.as_deref()));
                }
                if structure && row.id.is_none() {
                    row.depth = Some(depth);
                    row.parent = parent.clone();
                    row.reads_bindings = reads.clone();
                    row.binds = binds.take();
                }
                row.id.get_or_insert_with(|| id.clone());
            }
        }
        while pending_interrupt_closes.pop().is_some() {
            if self.build_tree {
                self.tree_events.push(TreeEvent::CloseBody);
            }
        }
    }

    /// Classify one step. Every variant is named; there is no catch-all arm.
    fn step(&mut self, line: usize, kind: &StepKind, scope: Option<&str>) {
        // Branch, loop, and try blocks nest; their closers end the nesting.
        match kind {
            StepKind::If { .. }
            | StepKind::IfCommand { .. }
            | StepKind::Loop { .. }
            | StepKind::Try { .. } => {
                self.depth += 1;
                self.control_flow_depth += 1;
            }
            StepKind::EndIf | StepKind::EndLoop { .. } | StepKind::EndTry => {
                self.depth = self.depth.saturating_sub(1);
                self.control_flow_depth = self.control_flow_depth.saturating_sub(1);
            }
            _ => {}
        }
        match kind {
            StepKind::TempScope { kind: temp, .. } => {
                // The scope creates a path other commands write to, so it is a write.
                let kind = match temp {
                    crate::ast::TempKind::File => "temporary_file",
                    crate::ast::TempKind::Directory => "temporary_directory",
                };
                let row_idx = self.rows.len();
                self.file_write(line, kind, None, scope);
                if self.build_tree {
                    self.tree_events.push(TreeEvent::OpenBody(row_idx));
                }
            }
            StepKind::EndTempScope { .. } => {
                self.push_plain(line, "end_temporary", scope);
                if self.build_tree {
                    self.tree_events.push(TreeEvent::CloseBody);
                }
            }
            StepKind::TaskGroup {
                limit, tasks, each, ..
            } => {
                let before = self.rows.len();
                for call in tasks {
                    self.invocation(line, "task_group", call, scope, true, TreeSlot::Leaf);
                }
                // A `parallel for each` task row is the loop body, so it names the loop source.
                if self.structure {
                    if let Some(each) = each {
                        let source = iterates_json(&each.binding, &each.values);
                        let source_text = format!(
                            "parallel for each {} in {} at most {limit}",
                            each.binding,
                            format_value(&each.values)
                        );
                        for row in &mut self.rows[before..] {
                            row.iterates = Some(source.clone());
                            if self.build_tree {
                                row.loop_source = Some(source_text.clone());
                            }
                        }
                    }
                }
            }
            StepKind::SpawnJob { stages, .. } => {
                for stage in stages {
                    self.invocation(line, "spawn_job", &stage.call, scope, true, TreeSlot::Leaf);
                }
            }
            StepKind::InspectJob { .. } => self.push_leaf(line, "inspect_job", scope),
            StepKind::AwaitJob { .. } => self.push_leaf(line, "await_job", scope),
            StepKind::CancelJob { .. } => self.push_leaf(line, "cancel_job", scope),
            StepKind::Loop { kind, .. } => match kind {
                LoopKind::WhileCommand {
                    call,
                    expect_success,
                } => {
                    let row_idx = self.rows.len();
                    self.invocation(line, "while_command", call, scope, true, TreeSlot::Body);
                    if self.build_tree {
                        if let Some(row) = self.rows.get_mut(row_idx) {
                            let cond_text = format!(
                                "{} {}",
                                format_command_head(call),
                                if *expect_success { "succeeds" } else { "fails" }
                            );
                            row.condition_text = Some(cond_text.clone());
                            row.loop_source = Some(format!("while {cond_text}"));
                            row.expect_success = Some(*expect_success);
                        }
                    }
                }
                LoopKind::Repeat { count } => {
                    let mut row = Row::plain(line, "loop_repeat", scope);
                    if self.build_tree {
                        row.loop_source = Some(format_loop_kind(kind));
                        row.repeat_count = Some(operand_json(count));
                    }
                    let row_idx = self.rows.len();
                    self.rows.push(row);
                    if self.build_tree {
                        self.tree_events.push(TreeEvent::OpenBody(row_idx));
                    }
                }
                LoopKind::ForEach { binding, values } => {
                    let mut row = Row::plain(line, "loop_for_each", scope);
                    if self.structure {
                        row.iterates = Some(iterates_json(binding, values));
                    }
                    if self.build_tree {
                        row.loop_source = Some(format_loop_kind(kind));
                    }
                    let row_idx = self.rows.len();
                    self.rows.push(row);
                    if self.build_tree {
                        self.tree_events.push(TreeEvent::OpenBody(row_idx));
                    }
                }
                LoopKind::While { condition } => {
                    let mut row = Row::plain(line, "loop_while", scope);
                    if self.structure {
                        row.condition = Some(condition_json(condition));
                    }
                    if self.build_tree {
                        row.condition_text = Some(format_condition(condition));
                        row.loop_source = Some(format_loop_kind(kind));
                    }
                    let row_idx = self.rows.len();
                    self.rows.push(row);
                    if self.build_tree {
                        self.tree_events.push(TreeEvent::OpenBody(row_idx));
                    }
                }
            },
            StepKind::EndLoop { .. } => {
                self.push_plain(line, "end_loop", scope);
                if self.build_tree {
                    self.tree_events.push(TreeEvent::CloseBody);
                }
            }
            StepKind::If { condition, .. } => {
                let mut row = Row::plain(line, "if", scope);
                if self.structure {
                    row.condition = Some(condition_json(condition));
                }
                if self.build_tree {
                    row.condition_text = Some(format_condition(condition));
                }
                let row_idx = self.rows.len();
                self.rows.push(row);
                if self.build_tree {
                    self.tree_events.push(TreeEvent::OpenIf(row_idx));
                }
            }
            StepKind::IfCommand {
                call,
                expect_success,
                ..
            } => {
                let row_idx = self.rows.len();
                self.invocation(line, "if_command", call, scope, true, TreeSlot::If);
                if self.build_tree {
                    if let Some(row) = self.rows.get_mut(row_idx) {
                        row.condition_text = Some(format!(
                            "{} {}",
                            format_command_head(call),
                            if *expect_success { "succeeds" } else { "fails" }
                        ));
                        row.expect_success = Some(*expect_success);
                    }
                }
            }
            StepKind::Otherwise { .. } => {
                self.push_plain(line, "otherwise", scope);
                if self.build_tree {
                    self.tree_events.push(TreeEvent::Otherwise { line });
                }
            }
            StepKind::EndIf => {
                self.push_plain(line, "end_if", scope);
                if self.build_tree {
                    self.tree_events.push(TreeEvent::CloseIf);
                }
            }
            // Reached only when the offset is invalid. The inlined body is then
            // walked as ordinary steps, so this marker must not walk it again.
            StepKind::CallProgram { .. } => {
                let row_idx = self.rows.len();
                self.push_plain(line, "call_program", scope);
                if self.build_tree {
                    self.tree_events.push(TreeEvent::OpenBody(row_idx));
                }
            }
            StepKind::EndCall => {
                self.push_plain(line, "end_call", scope);
                if self.build_tree {
                    self.tree_events.push(TreeEvent::CloseBody);
                }
            }
            StepKind::BreakLoop => self.push_leaf(line, "break_loop", scope),
            StepKind::ContinueLoop => self.push_leaf(line, "continue_loop", scope),
            StepKind::Return => self.push_leaf(line, "return", scope),
            StepKind::Exit { .. } => self.push_leaf(line, "exit", scope),
            StepKind::Fail { .. } => self.push_leaf(line, "fail", scope),
            StepKind::Try { .. } => {
                let row_idx = self.rows.len();
                self.push_plain(line, "try", scope);
                if self.build_tree {
                    self.tree_events.push(TreeEvent::OpenTry(row_idx));
                }
            }
            StepKind::Catch { binding, .. } => {
                self.push_plain(line, "catch", scope);
                if self.build_tree {
                    self.tree_events.push(TreeEvent::Catch {
                        line,
                        binding: binding.clone(),
                    });
                }
            }
            StepKind::Finally => {
                self.push_plain(line, "finally", scope);
                if self.build_tree {
                    self.tree_events.push(TreeEvent::Finally { line });
                }
            }
            StepKind::EndTry => {
                self.push_plain(line, "end_try", scope);
                if self.build_tree {
                    self.tree_events.push(TreeEvent::CloseTry);
                }
            }
            StepKind::ReadCallInput { .. } => self.push_leaf(line, "call_input", scope),
            StepKind::UseFolder { path } => {
                let mut row = Row::plain(line, "use_folder", scope);
                row.cwd_change = Some(true);
                self.change_folder(&mut row, path);
                self.push_leaf_row(row);
            }
            StepKind::UseValue { .. } => self.push_leaf(line, "use_value", scope),
            StepKind::BindValue { binding, .. } => {
                let mut row = Row::plain(line, "bind_value", scope);
                row.binding = Some(binding.clone());
                row.process = Some(false);
                self.push_leaf_row(row);
            }
            StepKind::CaptureBytes { .. } => self.push_leaf(line, "capture_bytes", scope),
            StepKind::UseBytes { .. } => self.push_leaf(line, "use_bytes", scope),
            StepKind::OnInterrupt { .. } => self.push_plain(line, "on_interrupt", scope),
            StepKind::Read { path, .. } => {
                let mut row = Row::plain(line, "read", scope);
                row.reads = Some(true);
                set_path(&mut row, path);
                self.push_leaf_row(row);
            }
            StepKind::ReadStdin { .. } => {
                // Standard input may be a file, so treat it as a read.
                let mut row = Row::plain(line, "read_stdin", scope);
                row.reads = Some(true);
                self.push_leaf_row(row);
            }
            StepKind::ParseJson { .. } => self.push_leaf(line, "parse_json", scope),
            StepKind::TakeJson { .. } => self.push_leaf(line, "take_json", scope),
            StepKind::TakeJsonDynamic { .. } => self.push_leaf(line, "take_json", scope),
            StepKind::EncodeJson { .. } => self.push_leaf(line, "encode_json", scope),
            StepKind::Invoke { call, connection } => {
                // A `pipe to` stage continues the current pipeline group, so it
                // inherits that group's taint. Other connections start a group.
                let starts_group = *connection != Connection::Pipe;
                self.invocation(line, "invoke", call, scope, starts_group, TreeSlot::Leaf);
            }
            StepKind::Save { path, .. } => {
                let row_idx = self.rows.len();
                self.file_write(line, "save", Some(path), scope);
                if self.build_tree {
                    self.tree_events.push(TreeEvent::Leaf(row_idx));
                }
            }
            StepKind::Append { path } => {
                let row_idx = self.rows.len();
                self.file_write(line, "append", Some(path), scope);
                if self.build_tree {
                    self.tree_events.push(TreeEvent::Leaf(row_idx));
                }
            }
            StepKind::Environment {
                set,
                unset,
                workflow_scope,
            } => {
                // A change to a loader or interpreter variable, or any runtime
                // value, can change which program runs. Taint the next command.
                let sensitive = set
                    .iter()
                    .any(|(name, value)| is_sensitive_name(name) || has_reference(value))
                    || unset.iter().any(|name| is_sensitive_name(name));
                let path_only = self.depth == 0
                    && workflow_path_only_update(
                        set,
                        unset,
                        &self.path_inferred_bindings,
                        &self.path_sensitive_literals,
                        &self.path_sensitive_bindings,
                    );
                let mut row = Row::plain(line, "environment", scope);
                row.modifies_next_invocation = true;
                row.environment_sensitive = sensitive;
                if sensitive {
                    self.environment_path_only_next = if self.environment_tainted_next {
                        self.environment_path_only_next && path_only
                    } else {
                        path_only
                    };
                }
                self.environment_tainted_next |= sensitive;
                let path_update = if let Some((_, value)) = set.iter().rev().find(|(name, _)| {
                    name.as_str() == "PATH" || (cfg!(windows) && name.eq_ignore_ascii_case("PATH"))
                }) {
                    let referenced_name = match value {
                        Value::Reference(name) => Some(name.as_str()),
                        _ => None,
                    };
                    let inferred_printf = referenced_name
                        .is_some_and(|name| self.path_inferred_bindings.contains(name));
                    Some(match resolve_static(value, &self.path_literals) {
                        Some(Value::String(path)) => PathOverride::Set {
                            path: std::ffi::OsString::from(path.as_str()),
                            inferred_printf,
                            lookup_path: referenced_name
                                .and_then(|name| self.path_sensitive_bindings.get(name))
                                .cloned()
                                .map(|safe| safe.map(std::ffi::OsString::from))
                                .unwrap_or_else(|| {
                                    if referenced_name.is_some_and(|name| {
                                        self.path_sensitive_literals.contains(name)
                                    }) {
                                        None
                                    } else {
                                        Some(std::ffi::OsString::from(path.as_str()))
                                    }
                                }),
                            has_sensitive_tail: referenced_name.is_some_and(|name| {
                                self.path_sensitive_literals.contains(name)
                                    || self.path_sensitive_bindings.contains_key(name)
                            }),
                        },
                        _ => PathOverride::Runtime,
                    })
                } else if unset.iter().any(|name| {
                    name.as_str() == "PATH" || (cfg!(windows) && name.eq_ignore_ascii_case("PATH"))
                }) {
                    Some(PathOverride::Unset)
                } else {
                    None
                };
                if *workflow_scope {
                    if self.control_flow_depth > 0 && path_update.is_some() {
                        // The walker visits every conditional/loop/try body in
                        // source order. A workflow PATH update there may not run,
                        // so its value cannot survive the control-flow join.
                        self.workflow_path = Some(PathOverride::Runtime);
                    } else if let Some(update) = path_update {
                        self.workflow_path = Some(update);
                    }
                    if sensitive {
                        self.workflow_environment_path_only = if self.workflow_environment_tainted {
                            self.workflow_environment_path_only && path_only
                        } else {
                            path_only
                        };
                    }
                    self.workflow_environment_tainted |= sensitive;
                } else {
                    self.environment_path_next = path_update;
                }
                self.push_leaf_row(row);
            }
            StepKind::Interactive => {
                // Hands the terminal to the next native command.
                let mut row = Row::plain(line, "interactive", scope);
                row.modifies_next_invocation = true;
                self.push_leaf_row(row);
            }
            StepKind::HandOver => {
                // Replaces the script with the next native command.
                let mut row = Row::plain(line, "hand over to", scope);
                row.modifies_next_invocation = true;
                self.push_leaf_row(row);
            }
            StepKind::LaunchDetached { output } => {
                // Starts the next native command unowned; the script does not wait for it.
                // Its output file is a write, reported like a redirect target.
                if let Some(path) = output {
                    let out_idx = self.rows.len();
                    self.file_write(line, "launch detached output", Some(path), scope);
                    if let Some(row) = self.rows.last_mut() {
                        row.modifies_next_invocation = true;
                    }
                    if self.build_tree {
                        self.tree_events.push(TreeEvent::Leaf(out_idx));
                    }
                }
                let mut row = Row::plain(line, "launch detached", scope);
                row.modifies_next_invocation = true;
                self.push_leaf_row(row);
            }
            StepKind::Redirect { target, path } => match target {
                RedirectTarget::StderrFile | RedirectTarget::StderrAppend => {
                    let row_idx = self.rows.len();
                    self.file_write(line, "redirect", path.as_ref(), scope);
                    if let Some(row) = self.rows.last_mut() {
                        row.modifies_next_invocation = true;
                    }
                    if self.build_tree {
                        self.tree_events.push(TreeEvent::Leaf(row_idx));
                    }
                }
                RedirectTarget::StderrMerged | RedirectTarget::StdoutToStderr => {
                    let mut row = Row::plain(line, "redirect", scope);
                    row.modifies_next_invocation = true;
                    self.push_leaf_row(row);
                }
            },
        }
    }

    fn push_plain(&mut self, line: usize, kind: &'static str, scope: Option<&str>) {
        self.rows.push(Row::plain(line, kind, scope));
    }

    fn push_leaf(&mut self, line: usize, kind: &'static str, scope: Option<&str>) {
        self.push_leaf_row(Row::plain(line, kind, scope));
    }

    fn push_leaf_row(&mut self, row: Row) {
        let row_idx = self.rows.len();
        self.rows.push(row);
        if self.build_tree {
            self.tree_events.push(TreeEvent::Leaf(row_idx));
        }
    }

    /// A step that writes a file. The path is normalised against the working
    /// directory. A runtime destination is recorded as runtime, and never guessed.
    fn file_write(
        &mut self,
        line: usize,
        kind: &'static str,
        path: Option<&Value>,
        scope: Option<&str>,
    ) {
        let mut row = Row::plain(line, kind, scope);
        row.writes = Some(true);
        if let Some(path) = path {
            self.resolve_write_path(&mut row, path);
        }
        self.rows.push(row);
    }

    fn resolve_write_path(&self, row: &mut Row, path: &Value) {
        let Value::String(text) = path else {
            row.path_is_runtime = true;
            return;
        };
        // Lexical checks are advisory. A `..` component or an absolute path is
        // always flagged, whether or not it would normalise inside the folder.
        if is_absolute(text) || has_parent_component(text) {
            row.path = Some(text.clone());
            row.escapes_cwd = true;
            return;
        }
        // A nested folder change stays in effect even after a called body restores
        // the caller's folder, so the destination is runtime from here on.
        if self.cwd_poisoned {
            row.path_is_runtime = true;
            return;
        }
        match &self.cwd {
            Cwd::Unknown => row.path_is_runtime = true,
            Cwd::Known(base) => {
                let (normalised, _) = join_relative(base, text);
                row.path = Some(normalised);
            }
        }
    }

    /// Apply a folder change: a literal relative folder moves the known position,
    /// while an absolute or runtime folder makes relative paths unknown.
    fn change_folder(&mut self, row: &mut Row, path: &Value) {
        // A folder change inside a branch, loop, try block, or called body may not
        // happen on every path. The folder is unknown from here to the end of the
        // walk, and this does not recover.
        if self.depth > 0 {
            self.cwd_poisoned = true;
        }
        let Value::String(text) = path else {
            row.path_is_runtime = true;
            self.cwd = Cwd::Unknown;
            return;
        };
        row.path = Some(text.clone());
        let lexical_escape = is_absolute(text) || has_parent_component(text);
        row.escapes_cwd = lexical_escape;
        if self.cwd_poisoned || lexical_escape {
            self.cwd = Cwd::Unknown;
            return;
        }
        let normalised = match &self.cwd {
            Cwd::Known(base) => join_relative(base, text).0,
            Cwd::Unknown => return,
        };
        self.cwd = Cwd::Known(
            normalised
                .split('/')
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect(),
        );
    }

    fn invocation(
        &mut self,
        line: usize,
        kind: &'static str,
        call: &Invocation,
        scope: Option<&str>,
        starts_group: bool,
        slot: TreeSlot,
    ) {
        // An environment change before a group's first command taints the whole
        // group. A change before a `pipe to` stage taints the group from there on.
        // Every stage in a tainted group is undeclared, not only the first.
        let pending_environment_tainted = std::mem::take(&mut self.environment_tainted_next);
        let pending_environment_path_only = if pending_environment_tainted {
            self.environment_path_only_next
        } else {
            true
        };
        let pending = pending_environment_tainted || self.workflow_environment_tainted;
        let pending_path_only = pending_environment_path_only
            && (!self.workflow_environment_tainted || self.workflow_environment_path_only);
        self.environment_path_only_next = true;
        let path_override = self
            .environment_path_next
            .take()
            .or_else(|| self.workflow_path.clone());
        let inherited_path = path_override
            .is_none()
            .then(|| std::env::var_os("PATH"))
            .flatten();
        let effective_path_hmac_sha256 = self
            .path_hmac_key
            .as_ref()
            .map(|key| effective_path_hmac(path_override.as_ref(), inherited_path.as_deref(), key));
        if starts_group {
            self.group_tainted = pending;
            self.group_environment_path_only = pending_path_only;
        } else {
            self.group_tainted |= pending;
            self.group_environment_path_only &= pending_path_only;
        }
        let tainted = self.group_tainted;
        let inferred_printf_path = matches!(
            path_override.as_ref(),
            Some(PathOverride::Set {
                inferred_printf: true,
                ..
            })
        );
        let mut row = Row {
            line,
            kind,
            scope: scope.map(str::to_owned),
            invocation: true,
            direct: call.direct,
            environment_tainted: tainted,
            environment_path_only: tainted && self.group_environment_path_only,
            effective_path_hmac_sha256,
            ..Row::default()
        };
        // A declared retry is shown whether or not the command resolves. `idempotent`
        // reflects the manifest-level retry-safety rule used for replay.
        row.timeout_ms = call.timeout_ms;
        row.kill_after_ms = call.kill_after_ms;
        row.timeout_signal = call.timeout_signal.map(crate::ast::TimeoutSignal::as_str);
        row.retry = call.retry.map(|policy| {
            let idempotent = !call.direct
                && self
                    .registry
                    .resolve_call(call)
                    .is_ok_and(crate::runtime::resume::applet_retry_safe);
            json!({
                "attempts": u64::from(policy.retries) + 1,
                "backoff_ms": policy.backoff_ms,
                "doubling": policy.doubling,
                "even_if_uncertain": policy.even_if_uncertain,
                "idempotent": idempotent,
            })
        });
        let empty = BTreeMap::new();
        let empty_literals = BTreeMap::new();
        let known = if scope.is_none() { &self.known } else { &empty };
        let sensitive_output = call.marks_sensitive_output();
        let parameters: BTreeMap<String, Json> = call
            .parameters
            .iter()
            .map(|(name, value)| {
                (
                    name.clone(),
                    if sensitive_output {
                        json!({"withheld":"secret"})
                    } else {
                        display_value(value, known)
                    },
                )
            })
            .collect();
        row.argv = Some(Vec::new());
        if !call.direct {
            row.parameters = Some(json!(parameters));
        }
        if call.direct {
            row.argv = Some(match parameters.get("arguments") {
                Some(Json::Array(items)) => items
                    .iter()
                    .map(|item| match item {
                        Json::Bool(_) | Json::Number(_) => Json::String(item.to_string()),
                        _ => item.clone(),
                    })
                    .collect(),
                Some(value) => vec![value.clone()],
                None => vec![],
            });
            // A quoted executable bypasses the catalog, so its effects are unknown.
            row.binary = Some(call.operation.clone());
            row.process = Some(true);
            if is_elevated_direct_invocation(&call.operation, row.argv.as_deref()) {
                row.elevated = true;
                row.elevated_audit = Some(json!({
                    "applet": null,
                    "binary": call.operation,
                    "transport": detect_elevation_transport(&call.operation),
                    "arguments_redacted": true,
                }));
            }
            if let Some(cwd) = self.known_working_directory() {
                let resolved = match path_override.as_ref() {
                    Some(PathOverride::Set {
                        lookup_path: Some(path),
                        ..
                    }) => crate::runtime::binary_path_with_path(&call.operation, &cwd, Some(path)),
                    Some(PathOverride::Set {
                        lookup_path: None, ..
                    }) => Err(anyhow::anyhow!(
                        "PATH contains a sensitive unresolved component"
                    )),
                    Some(PathOverride::Unset) => crate::runtime::binary_path_with_path(
                        &call.operation,
                        &cwd,
                        Some(std::ffi::OsStr::new("")),
                    ),
                    Some(PathOverride::Runtime) => Err(anyhow::anyhow!("PATH is a runtime value")),
                    None => crate::runtime::binary_path(&call.operation, &cwd),
                };
                let has_sensitive_tail = matches!(
                    path_override.as_ref(),
                    Some(PathOverride::Set {
                        has_sensitive_tail: true,
                        ..
                    })
                );
                row.resolved = if resolved.is_ok() {
                    Some(true)
                } else if has_sensitive_tail {
                    None
                } else {
                    Some(false)
                };
                row.resolved_path = resolved
                    .ok()
                    .and_then(|path| std::fs::canonicalize(path).ok())
                    .map(|path| path.to_string_lossy().into_owned());
                row.resolved_path_inferred = inferred_printf_path && row.resolved_path.is_some();
            }
            row.undeclared = true;
            self.push_slot_row(row, slot);
            return;
        }
        let Ok(manifest) = self.registry.resolve_call(call) else {
            row.argv = Some(vec![
                json!({"unresolved_applet": call.operation, "parameters": parameters}),
            ]);
            row.applet = Some(call.operation.clone());
            row.sudo_session = sudo_session_action(&call.operation);
            row.inhibit = inhibit_action(&call.operation);
            row.resolved = Some(false);
            row.undeclared = true;
            self.push_slot_row(row, slot);
            return;
        };
        row.legacy_argv = if sensitive_output || call.parameters.values().any(has_reference) {
            None
        } else {
            manifest.build_arguments(&call.parameters).ok()
        };
        row.resolved = Some(true);
        row.applet = Some(manifest.name_for(call).to_owned());
        row.sudo_session = sudo_session_action(manifest.name_for(call));
        row.inhibit = inhibit_action(manifest.name_for(call));
        row.binary = Some(manifest.binary_for(call).to_owned());
        row.builtin = Some(manifest.builtin.is_some());
        row.process = Some(
            manifest.builtin.is_none()
                && !matches!(
                    manifest.execution_backend(),
                    crate::contracts::AppletBackend::InProcess
                        | crate::contracts::AppletBackend::ProgramModule
                        | crate::contracts::AppletBackend::Remote
                ),
        );
        if row.process == Some(true) {
            if let Some(cwd) = self.known_working_directory() {
                let resolved = match path_override.as_ref() {
                    Some(PathOverride::Set {
                        lookup_path: Some(path),
                        ..
                    }) => crate::runtime::binary_path_for_applet_with_path(
                        manifest,
                        call,
                        &cwd,
                        Some(path),
                    ),
                    Some(PathOverride::Set {
                        lookup_path: None, ..
                    }) => Err(anyhow::anyhow!(
                        "PATH contains a sensitive unresolved component"
                    )),
                    Some(PathOverride::Unset) => crate::runtime::binary_path_for_applet_with_path(
                        manifest,
                        call,
                        &cwd,
                        Some(std::ffi::OsStr::new("")),
                    ),
                    Some(PathOverride::Runtime) => Err(anyhow::anyhow!("PATH is a runtime value")),
                    None => crate::runtime::binary_path_for_applet(manifest, call, &cwd),
                };
                row.resolved_path = resolved
                    .ok()
                    .and_then(|path| std::fs::canonicalize(path).ok())
                    .map(|path| path.to_string_lossy().into_owned());
                row.resolved_path_inferred = inferred_printf_path && row.resolved_path.is_some();
            }
        }
        // When every parameter is known and public, use the same manifest
        // renderer as execution (including path expansion and JSON arguments).
        let literals = if scope.is_none() {
            &self.known_literals
        } else {
            &empty_literals
        };
        let resolved: Option<BTreeMap<String, Value>> = call
            .parameters
            .iter()
            .map(|(name, value)| resolve_static(value, literals).map(|value| (name.clone(), value)))
            .collect();
        let rendered = (!sensitive_output)
            .then_some(resolved)
            .flatten()
            .and_then(|values| manifest.build_arguments(&values).ok());
        row.argv = Some(
            rendered
                .map(|args| args.into_iter().map(Json::String).collect())
                .unwrap_or_else(|| manifest.explain_arguments(&parameters)),
        );
        // The builtin `cd` changes the working directory for later steps.
        // Detect the builtin the way the runtime does: by its manifest field, not
        // by name. A destination that is not a literal leaves the folder unknown.
        if manifest.builtin == Some(Builtin::Cd) {
            row.cwd_change = Some(true);
            if let Some(path) = call.parameters.get("path") {
                let path = path.clone();
                self.change_folder(&mut row, &path);
            } else {
                self.cwd = Cwd::Unknown;
            }
        }
        match manifest.execution_contract() {
            Some(_) if tainted => {
                // A tainted environment can change what this program does, so its
                // declared effects no longer describe this run.
                row.undeclared = true;
            }
            Some(contract) => {
                row.effects = Some(contract.effects.clone());
                row.capabilities = Some(contract.capabilities.clone());
                row.irreversible_effects = crate::contracts::irreversible_effects(contract)
                    .into_iter()
                    .map(str::to_owned)
                    .collect();
                row.reversible_effects = crate::contracts::reversible_effects(contract)
                    .into_iter()
                    .map(str::to_owned)
                    .collect();
                row.confirmable_effects = crate::contracts::confirmable_effects(contract)
                    .into_iter()
                    .map(str::to_owned)
                    .collect();
                row.reversibility = contract
                    .effects
                    .iter()
                    .filter_map(|effect| {
                        contract
                            .reversibility
                            .get(effect)
                            .map(|entry| (effect.clone(), entry.clone()))
                    })
                    .collect();
                row.writes = Some(
                    contract
                        .effects
                        .iter()
                        .any(|effect| is_write_effect(effect)),
                );
                row.network = Some(
                    contract
                        .effects
                        .iter()
                        .any(|effect| effect.starts_with("network.")),
                );
                let capability_elevated = contract
                    .capabilities
                    .iter()
                    .any(|cap| cap == "privilege.elevate" || cap == "elevate.root");
                let argv_elevated =
                    is_elevated_direct_invocation(manifest.binary_for(call), row.argv.as_deref());
                if capability_elevated || argv_elevated {
                    row.elevated = true;
                    row.elevated_audit = Some(redacted_elevated_audit(
                        manifest.name_for(call),
                        manifest.binary_for(call),
                        &parameters,
                    ));
                }
            }
            None => row.undeclared = true,
        }
        let row_idx = self.rows.len();
        self.rows.push(row);
        if manifest.execution_backend() == crate::manifest::AppletBackend::ProgramModule {
            // A module whose body calls itself, directly or through another module, is
            // shown once and marked unresolved, so the gate refuses it by default.
            let key = format!("module:{}", call.operation);
            let module = (!self.stack.contains(&key))
                .then_some(manifest)
                .and_then(|manifest| {
                    manifest
                        .execution_contract()
                        .and_then(|contract| contract.program.as_ref())
                        .zip(manifest.origin())
                        .and_then(|(reference, origin)| {
                            let root = origin.parent()?;
                            crate::modules::load_program_module(reference, origin, root).ok()
                        })
                });
            let Some(module) = module else {
                if let Some(row) = self.rows.last_mut() {
                    row.resolved = Some(false);
                    row.undeclared = true;
                    row.effects = None;
                    row.capabilities = None;
                }
                self.emit_slot_event(row_idx, slot);
                return;
            };
            let opened_module_body = self.build_tree && matches!(slot, TreeSlot::Leaf);
            if opened_module_body {
                self.tree_events.push(TreeEvent::OpenBody(row_idx));
            } else {
                self.emit_slot_event(row_idx, slot);
            }
            self.stack.push(key);
            self.depth += 1;
            if let Some(definition) = module.finite_definition() {
                self.steps(&definition.steps, Some(&call.operation));
            } else {
                if let Some(crate::ast::Trigger::Listen {
                    source: crate::ast::ListenSource::Applet(source),
                    line,
                    ..
                }) = &module.program.trigger
                {
                    let trigger_idx = self.rows.len();
                    self.invocation(
                        *line,
                        "listen_source",
                        source,
                        Some(&call.operation),
                        true,
                        TreeSlot::Leaf,
                    );
                    if self.build_tree {
                        if let Some(row) = self.rows.get_mut(trigger_idx) {
                            row.label =
                                Some(format!("listen to {}", format_invocation_label(source)));
                        }
                    }
                }
                self.steps(&module.program.steps, Some(&call.operation));
            }
            self.depth = self.depth.saturating_sub(1);
            self.stack.pop();
            if opened_module_body {
                self.tree_events.push(TreeEvent::CloseBody);
            }
        } else {
            self.emit_slot_event(row_idx, slot);
        }
    }

    fn push_slot_row(&mut self, row: Row, slot: TreeSlot) {
        let row_idx = self.rows.len();
        self.rows.push(row);
        self.emit_slot_event(row_idx, slot);
    }

    fn emit_slot_event(&mut self, row_idx: usize, slot: TreeSlot) {
        if !self.build_tree {
            return;
        }
        match slot {
            TreeSlot::Leaf => self.tree_events.push(TreeEvent::Leaf(row_idx)),
            TreeSlot::If => self.tree_events.push(TreeEvent::OpenIf(row_idx)),
            TreeSlot::Body => self.tree_events.push(TreeEvent::OpenBody(row_idx)),
        }
    }

    /// A reusable program call. Its steps are walked in place, so their effects
    /// count toward this plan. A cycle or missing definition is undeclared. The
    /// working directory is restored afterwards, as the call's `EndCall` does.
    fn call_program(&mut self, line: usize, call: &Invocation, scope: Option<&str>) {
        let name = call.operation.clone();
        let mut row = Row::plain(line, "call_program", scope);
        row.status_binding = call.status_binding.clone();
        // A file call is shown relative to the file that makes it: the innermost called
        // file on the stack, or the top-level program when the call is in that program.
        let caller = self
            .stack
            .iter()
            .rev()
            .find_map(|open| {
                crate::program_files::file_key_display_path(open)
                    .and_then(|path| std::path::Path::new(path).parent())
                    .map(std::path::Path::to_path_buf)
            })
            .or_else(|| self.program_directory.clone());
        row.applet = Some(crate::program_files::display_key(&name, caller.as_deref()));
        if self.stack.contains(&name) {
            row.resolved = Some(false);
            row.undeclared = true;
            let row_idx = self.rows.len();
            self.rows.push(row);
            if self.build_tree {
                self.tree_events.push(TreeEvent::OpenBody(row_idx));
                self.tree_events.push(TreeEvent::CloseBody);
            }
            return;
        }
        // Copy the shared reference so the definition does not borrow `self`.
        let definitions = self.definitions;
        let Some(definition) = definitions.get(&name) else {
            row.resolved = Some(false);
            row.undeclared = true;
            let row_idx = self.rows.len();
            self.rows.push(row);
            if self.build_tree {
                self.tree_events.push(TreeEvent::OpenBody(row_idx));
                self.tree_events.push(TreeEvent::CloseBody);
            }
            return;
        };
        row.resolved = Some(true);
        let row_idx = self.rows.len();
        self.rows.push(row);
        if self.build_tree {
            self.tree_events.push(TreeEvent::OpenBody(row_idx));
        }
        let saved_cwd = self.cwd.clone();
        let saved_workflow_path = self.workflow_path.clone();
        let saved_workflow_taint = self.workflow_environment_tainted;
        let saved_workflow_path_only = self.workflow_environment_path_only;
        self.stack.push(name.clone());
        // A called body may run on some paths only, so its folder changes are nested.
        self.depth += 1;
        self.steps(&definition.steps, Some(&name));
        self.depth = self.depth.saturating_sub(1);
        self.stack.pop();
        if self.build_tree {
            self.tree_events.push(TreeEvent::CloseBody);
        }
        self.cwd = saved_cwd;
        self.workflow_path = saved_workflow_path;
        self.workflow_environment_tainted = saved_workflow_taint;
        self.workflow_environment_path_only = saved_workflow_path_only;
    }
}

enum TreeFrame {
    Body {
        node: Json,
        body: Vec<Json>,
    },
    If {
        node: Json,
        body: Vec<Json>,
        otherwise: Option<Vec<Json>>,
        otherwise_line: Option<usize>,
        in_otherwise: bool,
    },
    Try {
        node: Json,
        body: Vec<Json>,
        catch: Option<Vec<Json>>,
        catch_binding: Option<String>,
        catch_line: Option<usize>,
        finally: Option<Vec<Json>>,
        finally_line: Option<usize>,
        clause: TryClause,
    },
}

#[derive(Clone, Copy)]
enum TryClause {
    Body,
    Catch,
    Finally,
}

fn push_tree_child(roots: &mut Vec<Json>, frames: &mut [TreeFrame], child: Json) {
    match frames.last_mut() {
        None => roots.push(child),
        Some(TreeFrame::Body { body, .. }) => body.push(child),
        Some(TreeFrame::If {
            body,
            otherwise,
            in_otherwise,
            ..
        }) => {
            if *in_otherwise {
                otherwise.get_or_insert_with(Vec::new).push(child);
            } else {
                body.push(child);
            }
        }
        Some(TreeFrame::Try {
            body,
            catch,
            finally,
            clause,
            ..
        }) => match clause {
            TryClause::Body => body.push(child),
            TryClause::Catch => catch.get_or_insert_with(Vec::new).push(child),
            TryClause::Finally => finally.get_or_insert_with(Vec::new).push(child),
        },
    }
}

fn finalize_tree_frame(frame: TreeFrame) -> Json {
    match frame {
        TreeFrame::Body { mut node, body } => {
            node["body"] = Json::Array(body);
            node
        }
        TreeFrame::If {
            mut node,
            body,
            otherwise,
            otherwise_line,
            ..
        } => {
            node["body"] = Json::Array(body);
            if let Some(otherwise_line) = otherwise_line {
                node["otherwise_line"] = json!(otherwise_line);
            }
            if let Some(otherwise) = otherwise {
                node["otherwise"] = Json::Array(otherwise);
            }
            node
        }
        TreeFrame::Try {
            mut node,
            body,
            catch,
            catch_binding,
            catch_line,
            finally,
            finally_line,
            ..
        } => {
            node["body"] = Json::Array(body);
            if let Some(catch_line) = catch_line {
                node["catch_line"] = json!(catch_line);
            }
            if let Some(catch_binding) = catch_binding {
                node["catch_binding"] = json!(catch_binding);
            }
            if let Some(catch) = catch {
                node["catch"] = Json::Array(catch);
            }
            if let Some(finally_line) = finally_line {
                node["finally_line"] = json!(finally_line);
            }
            if let Some(finally) = finally {
                node["finally"] = Json::Array(finally);
            }
            node
        }
    }
}

fn row_to_tree_node(row: &Row, legacy: bool) -> Json {
    let mut node = json!({
        "id": row.id,
        "line": row.line,
        "kind": row.kind,
    });
    if let Some(scope) = &row.scope {
        node["scope"] = json!(scope);
    }
    if let Some(label) = &row.label {
        node["label"] = json!(label);
    }
    if let Some(condition) = &row.condition {
        node["condition"] = condition.clone();
    }
    if let Some(condition_text) = &row.condition_text {
        node["condition_text"] = json!(condition_text);
    }
    if let Some(expect_success) = row.expect_success {
        node["expect_success"] = json!(expect_success);
    }
    if let Some(iterates) = &row.iterates {
        node["iterates"] = iterates.clone();
    }
    if let Some(loop_source) = &row.loop_source {
        node["source"] = json!(loop_source);
    }
    if let Some(count) = &row.repeat_count {
        node["count"] = count.clone();
    }
    if let Some(applet) = &row.applet {
        node["applet"] = json!(applet);
    }
    if let Some(binary) = &row.binary {
        node["binary"] = json!(binary);
    }
    if legacy {
        if let Some(argv) = &row.legacy_argv {
            node["argv"] = json!(argv);
        }
    } else {
        if let Some(argv) = &row.argv {
            node["argv"] = json!(argv);
        }
        if let Some(parameters) = &row.parameters {
            node["parameters"] = parameters.clone();
        }
    }
    if row.invocation {
        node["effects"] = json!(row.effects);
        node["capabilities"] = json!(row.capabilities);
    }
    if let Some(binds) = &row.binds {
        node["binds"] = json!(binds);
    }
    if !row.reads_bindings.is_empty() {
        node["reads_bindings"] = json!(row.reads_bindings);
    }
    if row.writes == Some(true) {
        node["writes"] = json!(true);
    }
    if row.network == Some(true) {
        node["network"] = json!(true);
    }
    if row.reads == Some(true) {
        node["reads"] = json!(true);
    }
    if row.cwd_change == Some(true) {
        node["cwd_change"] = json!(true);
    }
    if row.undeclared {
        node["undeclared"] = json!(true);
    }
    if row_privileged(row) {
        node["privileged"] = json!(true);
    }
    if let Some(path) = &row.path {
        node["path"] = json!(path);
    }
    if row.path_is_runtime {
        node["path_is_runtime"] = json!(true);
    }
    if row.escapes_cwd {
        node["escapes_cwd"] = json!(true);
    }
    if let Some(resolved) = row.resolved {
        node["resolved"] = json!(resolved);
    }
    if let Some(resolved_path) = &row.resolved_path {
        node["resolved_path"] = json!(resolved_path);
    }
    if let Some(binding) = &row.binding {
        node["binding"] = json!(binding);
    }
    if let Some(status_binding) = &row.status_binding {
        node["status_binding"] = json!(status_binding);
    }
    node
}

fn build_tree(rows: &[Row], events: &[TreeEvent], legacy: bool) -> Vec<Json> {
    let mut roots: Vec<Json> = Vec::new();
    let mut frames: Vec<TreeFrame> = Vec::new();
    for event in events {
        match event {
            TreeEvent::Leaf(idx) => {
                if let Some(row) = rows.get(*idx) {
                    push_tree_child(&mut roots, &mut frames, row_to_tree_node(row, legacy));
                }
            }
            TreeEvent::OpenBody(idx) => {
                if let Some(row) = rows.get(*idx) {
                    frames.push(TreeFrame::Body {
                        node: row_to_tree_node(row, legacy),
                        body: Vec::new(),
                    });
                }
            }
            TreeEvent::CloseBody => {
                if matches!(frames.last(), Some(TreeFrame::Body { .. })) {
                    if let Some(frame) = frames.pop() {
                        push_tree_child(&mut roots, &mut frames, finalize_tree_frame(frame));
                    }
                }
            }
            TreeEvent::OpenIf(idx) => {
                if let Some(row) = rows.get(*idx) {
                    frames.push(TreeFrame::If {
                        node: row_to_tree_node(row, legacy),
                        body: Vec::new(),
                        otherwise: None,
                        otherwise_line: None,
                        in_otherwise: false,
                    });
                }
            }
            TreeEvent::Otherwise { line } => {
                if let Some(TreeFrame::If {
                    otherwise,
                    otherwise_line,
                    in_otherwise,
                    ..
                }) = frames.last_mut()
                {
                    *in_otherwise = true;
                    *otherwise_line = Some(*line);
                    otherwise.get_or_insert_with(Vec::new);
                }
            }
            TreeEvent::CloseIf => {
                if matches!(frames.last(), Some(TreeFrame::If { .. })) {
                    if let Some(frame) = frames.pop() {
                        push_tree_child(&mut roots, &mut frames, finalize_tree_frame(frame));
                    }
                }
            }
            TreeEvent::OpenTry(idx) => {
                if let Some(row) = rows.get(*idx) {
                    frames.push(TreeFrame::Try {
                        node: row_to_tree_node(row, legacy),
                        body: Vec::new(),
                        catch: None,
                        catch_binding: None,
                        catch_line: None,
                        finally: None,
                        finally_line: None,
                        clause: TryClause::Body,
                    });
                }
            }
            TreeEvent::Catch { line, binding } => {
                if let Some(TreeFrame::Try {
                    catch,
                    catch_binding,
                    catch_line,
                    clause,
                    ..
                }) = frames.last_mut()
                {
                    *clause = TryClause::Catch;
                    *catch_line = Some(*line);
                    *catch_binding = Some(binding.clone());
                    catch.get_or_insert_with(Vec::new);
                }
            }
            TreeEvent::Finally { line } => {
                if let Some(TreeFrame::Try {
                    finally,
                    finally_line,
                    clause,
                    ..
                }) = frames.last_mut()
                {
                    *clause = TryClause::Finally;
                    *finally_line = Some(*line);
                    finally.get_or_insert_with(Vec::new);
                }
            }
            TreeEvent::CloseTry => {
                if matches!(frames.last(), Some(TreeFrame::Try { .. })) {
                    if let Some(frame) = frames.pop() {
                        push_tree_child(&mut roots, &mut frames, finalize_tree_frame(frame));
                    }
                }
            }
        }
    }
    while let Some(frame) = frames.pop() {
        push_tree_child(&mut roots, &mut frames, finalize_tree_frame(frame));
    }
    roots
}

// Keep literal records structurally distinct from references and secret markers.
fn encode_literal(value: Json) -> Json {
    match value {
        Json::Array(items) => Json::Array(items.into_iter().map(encode_literal).collect()),
        Json::Object(fields) => {
            json!({"record": fields.into_iter().map(|(key, value)| (key, encode_literal(value))).collect::<serde_json::Map<String, Json>>() })
        }
        scalar => scalar,
    }
}

/// The `condition` object of an `if` row. Operands are shown as written: a
/// reference is its name, never the value an input supplies.
fn condition_json(condition: &Condition) -> Json {
    let op = match condition.operator {
        ConditionOperator::Equals => "equals",
        ConditionOperator::Contains => "contains",
    };
    json!({
        "left": operand_json(&condition.left),
        "op": op,
        "negated": condition.negated,
        "right": operand_json(&condition.right),
    })
}

fn operand_json(value: &Value) -> Json {
    match value {
        Value::Reference(name) => json!({"ref": name}),
        Value::List(items) => json!({"list": items.iter().map(operand_json).collect::<Vec<_>>()}),
        Value::Record(fields) => json!({
            "record": fields
                .iter()
                .map(|(name, value)| (name.clone(), operand_json(value)))
                .collect::<serde_json::Map<String, Json>>()
        }),
        // A literal that cannot be rendered is marked, not shown as a false value.
        literal => match crate::inputs::literal_json(literal) {
            Ok(shown) => json!({"literal": shown}),
            Err(_) => json!({"unrendered": true}),
        },
    }
}

/// The `iterates` object of a loop row: the loop variable and its source. A reference
/// shows its name and a literal list shows its length. No value is shown.
fn iterates_json(variable: &str, values: &Value) -> Json {
    let source = match values {
        Value::Reference(name) => json!({"ref": name}),
        Value::List(items) => json!({"literal_list": items.len()}),
        _ => json!({"unrendered": true}),
    };
    json!({"variable": variable, "source": source})
}

/// The name of the binding a step introduces. A call names its result, else its
/// status. A spawned job's name is a handle rather than a binding, so it is not listed.
fn step_binds(kind: &StepKind) -> Option<&str> {
    match kind {
        StepKind::Invoke { call, .. }
        | StepKind::IfCommand { call, .. }
        | StepKind::CallProgram { call, .. }
        | StepKind::Loop {
            kind: LoopKind::WhileCommand { call, .. },
            ..
        } => call
            .binding
            .as_deref()
            .or(call.result_binding.as_deref())
            .or(call.status_binding.as_deref()),
        StepKind::TaskGroup { binding, .. }
        | StepKind::InspectJob { binding, .. }
        | StepKind::CaptureBytes { binding }
        | StepKind::ParseJson { binding }
        | StepKind::BindValue { binding, .. }
        | StepKind::TakeJson { binding, .. }
        | StepKind::TakeJsonDynamic { binding, .. }
        | StepKind::TempScope { binding, .. }
        | StepKind::Catch { binding, .. } => Some(binding.as_str()),
        StepKind::AwaitJob {
            status_binding,
            result_binding,
            ..
        } => status_binding.as_deref().or(result_binding.as_deref()),
        StepKind::Read { binding, .. }
        | StepKind::ReadStdin { binding }
        | StepKind::ReadCallInput { binding } => binding.as_deref(),
        _ => None,
    }
}

/// The bindings a step's operands refer to, in order of first use. A call's
/// parameters are taken in name order, which is how the call stores them. Only
/// names are returned, never values.
fn step_operand_references(kind: &StepKind) -> Vec<&str> {
    let mut names = Vec::new();
    match kind {
        StepKind::Invoke { call, .. }
        | StepKind::IfCommand { call, .. }
        | StepKind::CallProgram { call, .. }
        | StepKind::Loop {
            kind: LoopKind::WhileCommand { call, .. },
            ..
        } => call_references(call, &mut names),
        StepKind::TaskGroup { tasks, each, .. } => {
            if let Some(each) = each {
                value_references(&each.values, &mut names);
            }
            for call in tasks {
                call_references(call, &mut names);
            }
        }
        StepKind::SpawnJob { stages, .. } => {
            for stage in stages {
                call_references(&stage.call, &mut names);
            }
        }
        StepKind::If { condition, .. } => condition_references(condition, &mut names),
        StepKind::Loop { kind, .. } => match kind {
            LoopKind::Repeat { count } => value_references(count, &mut names),
            LoopKind::ForEach { values, .. } => value_references(values, &mut names),
            LoopKind::While { condition } => condition_references(condition, &mut names),
            LoopKind::WhileCommand { .. } => {}
        },
        StepKind::Exit { status } => value_references(status, &mut names),
        StepKind::Fail { message, status } => {
            value_references(message, &mut names);
            if let Some(status) = status {
                value_references(status, &mut names);
            }
        }
        StepKind::UseFolder { path } | StepKind::Read { path, .. } => {
            value_references(path, &mut names)
        }
        StepKind::UseValue { source }
        | StepKind::BindValue { source, .. }
        | StepKind::EncodeJson { source }
        | StepKind::TakeJson { source, .. } => value_references(source, &mut names),
        StepKind::TakeJsonDynamic {
            pointer, source, ..
        } => {
            value_references(pointer, &mut names);
            value_references(source, &mut names);
        }
        StepKind::Save { path, .. } | StepKind::Append { path } => {
            value_references(path, &mut names)
        }
        StepKind::Environment { set, .. } => {
            for value in set.values() {
                value_references(value, &mut names);
            }
        }
        StepKind::Redirect {
            path: Some(path), ..
        }
        | StepKind::LaunchDetached { output: Some(path) } => value_references(path, &mut names),
        StepKind::UseBytes { binding } => names.push(binding.as_str()),
        _ => {}
    }
    let mut seen = BTreeSet::new();
    names.retain(|name| seen.insert(*name));
    names
}

fn call_references<'a>(call: &'a Invocation, names: &mut Vec<&'a str>) {
    for value in call.parameters.values() {
        value_references(value, names);
    }
}

fn condition_references<'a>(condition: &'a Condition, names: &mut Vec<&'a str>) {
    value_references(&condition.left, names);
    value_references(&condition.right, names);
}

fn value_references<'a>(value: &'a Value, names: &mut Vec<&'a str>) {
    match value {
        Value::Reference(name) => names.push(name.as_str()),
        Value::List(items) => {
            for item in items {
                value_references(item, names);
            }
        }
        Value::Record(fields) => {
            for field in fields.values() {
                value_references(field, names);
            }
        }
        _ => {}
    }
}

fn resolve_static(value: &Value, known: &BTreeMap<String, Value>) -> Option<Value> {
    match value {
        Value::Reference(name) => known.get(name).cloned(),
        Value::List(items) => items
            .iter()
            .map(|v| resolve_static(v, known))
            .collect::<Option<Vec<_>>>()
            .map(Value::List),
        Value::Record(fields) => fields
            .iter()
            .map(|(k, v)| resolve_static(v, known).map(|v| (k.clone(), v)))
            .collect::<Option<BTreeMap<_, _>>>()
            .map(Value::Record),
        literal => Some(literal.clone()),
    }
}

fn display_value(value: &Value, known: &BTreeMap<String, Json>) -> Json {
    match value {
        Value::Reference(name) => known
            .get(name)
            .cloned()
            .unwrap_or_else(|| json!({"ref": name})),
        Value::List(items) => Json::Array(
            items
                .iter()
                .map(|item| display_value(item, known))
                .collect(),
        ),
        Value::Record(fields) => {
            json!({"record": fields.iter().map(|(name, value)| (name.clone(), display_value(value, known))).collect::<serde_json::Map<String, Json>>() })
        }
        _ => crate::inputs::literal_json(value).unwrap_or(Json::Null),
    }
}

/// True for an environment name that can change which program runs or loads.
fn is_sensitive_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    let inert = upper.starts_with("LC_") || INERT_NAMES.iter().any(|known| upper == *known);
    !inert
}

fn is_path_name(name: &str) -> bool {
    if cfg!(windows) {
        name.eq_ignore_ascii_case("PATH")
    } else {
        name == "PATH"
    }
}

/// Return only complete PATH entries that precede the first sensitive bytes.
/// A partial entry can depend on the secret, so it must not be used to publish
/// an executable path. No separator means no component is known to be public.
fn safe_public_path_prefix(value: &str, sensitive_offset: usize) -> Option<String> {
    let value = value.get(..sensitive_offset)?;
    #[cfg(windows)]
    let separator = ';';
    #[cfg(not(windows))]
    let separator = ':';
    let separator_index = value.rfind(separator)?;
    // A leading separator is itself a known empty entry (the current directory).
    let end = if separator_index == 0 {
        separator_index + separator.len_utf8()
    } else {
        separator_index
    };
    Some(value[..end].to_owned())
}

fn effective_path_hmac(
    path_override: Option<&PathOverride>,
    inherited_path: Option<&std::ffi::OsStr>,
    key: &[u8; crate::agent::what_if_key::KEY_BYTES],
) -> String {
    let mut message = b"execute-what-if-effective-path-v1\0".to_vec();
    match path_override {
        Some(PathOverride::Set { path, .. }) => {
            message.extend_from_slice(b"set\0");
            append_path_bytes(&mut message, path.as_encoded_bytes());
        }
        Some(PathOverride::Unset) => message.extend_from_slice(b"unset\0"),
        Some(PathOverride::Runtime) => message.extend_from_slice(b"runtime-derived\0"),
        None => match inherited_path {
            Some(path) => {
                message.extend_from_slice(b"inherited-present\0");
                append_path_bytes(&mut message, path.as_encoded_bytes());
            }
            None => message.extend_from_slice(b"inherited-absent\0"),
        },
    }
    crate::agent::what_if_key::hmac_sha256(key, &message)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn append_path_bytes(message: &mut Vec<u8>, path: &[u8]) {
    message.extend_from_slice(&(path.len() as u64).to_be_bytes());
    message.extend_from_slice(path);
}

/// Only a static PATH change or a narrowly inferred, non-sensitive PATH binding
/// can be represented safely by an executable digest in a what-if review. Other
/// sensitive values may change what the child loads even when its executable path
/// stays the same.
fn workflow_path_only_update(
    set: &BTreeMap<String, Value>,
    unset: &[String],
    inferred_bindings: &BTreeSet<String>,
    sensitive_literals: &BTreeSet<String>,
    sensitive_bindings: &BTreeMap<String, Option<String>>,
) -> bool {
    let path_is_reviewable =
        if let Some((_, value)) = set.iter().rev().find(|(name, _)| is_path_name(name)) {
            match value {
                Value::String(_) => true,
                // Only accept a direct reference to the explain walk's narrow,
                // non-executing printf inference. Its resolved value is included in
                // the keyed PATH identity, while unknown or sensitive-derived
                // bindings remain unreviewable.
                Value::Reference(name) => {
                    inferred_bindings.contains(name)
                        && !sensitive_literals.contains(name)
                        && !sensitive_bindings.contains_key(name)
                }
                Value::List(_)
                | Value::Record(_)
                | Value::Integer(_)
                | Value::Bool(_)
                | Value::Null
                | Value::Number(_) => false,
            }
        } else {
            unset.iter().any(|name| is_path_name(name))
        };
    path_is_reviewable
        && !set.iter().any(|(name, value)| {
            !is_path_name(name) && (is_sensitive_name(name) || has_reference(value))
        })
        && !unset
            .iter()
            .any(|name| !is_path_name(name) && is_sensitive_name(name))
}

/// True when a value depends on the program's runtime state.
fn has_reference(value: &Value) -> bool {
    match value {
        Value::Reference(_) => true,
        Value::List(items) => items.iter().any(has_reference),
        Value::Record(fields) => fields.values().any(has_reference),
        Value::String(_) | Value::Integer(_) | Value::Bool(_) | Value::Null | Value::Number(_) => {
            false
        }
    }
}

/// Record a literal path, or mark the destination as runtime-determined.
fn set_path(row: &mut Row, path: &Value) {
    match path {
        Value::String(text) => row.path = Some(text.clone()),
        _ => row.path_is_runtime = true,
    }
}

/// True for a path that does not resolve under the program's folder: a POSIX or
/// Windows-rooted path, a drive path, or a home path (`~`, `~/...`, `~\...`). A
/// home path is never joined to the tracked folder as a relative path.
fn is_absolute(text: &str) -> bool {
    let bytes = text.as_bytes();
    text.starts_with('/')
        || text.starts_with('\\')
        || is_home_path(text)
        || (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
}

/// True for `~`, `~/...`, and `~\...`. The path is reported literally, because
/// the expanded location depends on the environment at run time.
fn is_home_path(text: &str) -> bool {
    text == "~" || text.starts_with("~/") || text.starts_with("~\\")
}

/// True when any component of a path is `..`, whichever separator is used.
fn has_parent_component(text: &str) -> bool {
    text.split(['/', '\\']).any(|segment| segment == "..")
}

/// Join a relative path to a base, normalising `.` and `..`. The boolean is true
/// when `..` climbs above the base, so the path leaves the program's folder.
fn join_relative(base: &[String], text: &str) -> (String, bool) {
    let mut parts: Vec<String> = base.to_vec();
    let mut escapes = false;
    for segment in text.split(['/', '\\']) {
        match segment {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    escapes = true;
                }
            }
            other => parts.push(other.to_owned()),
        }
    }
    (parts.join("/"), escapes)
}

fn is_write_effect(effect: &str) -> bool {
    effect.starts_with("fs.write") || effect.starts_with("file.write") || effect.contains(".write")
}

fn sudo_session_action(applet: &str) -> Option<&'static str> {
    match applet {
        "sudo.authorize" => Some("authorize"),
        "sudo.revoke" => Some("revoke"),
        "sudo.withhold" => Some("withhold"),
        "sudo.status" => Some("status"),
        _ => None,
    }
}

fn inhibit_action(applet: &str) -> Option<&'static str> {
    match applet {
        "inhibit.acquire" => Some("acquire"),
        "inhibit.release" => Some("release"),
        "inhibit.list" => Some("list"),
        _ => None,
    }
}

/// Whether a row is a privileged step: an elevated applet call, `sudo.authorize`,
/// an elevator, or a wrapper that can run another program. An invocation whose
/// binary is unknown is privileged, so an unclassified step cannot pass as
/// harmless. Both the written binary and the canonical resolved path are checked,
/// so an absolute path, symlink, or alias to a listed launcher stays privileged,
/// matching `check_privileged_launch`.
fn row_privileged(row: &Row) -> bool {
    row.elevated
        || row.sudo_session == Some("authorize")
        || (row.invocation
            && is_privileged_step(row.binary.as_deref(), row.resolved_path.as_deref()))
}

fn is_elevated_flag(arg: &Json) -> bool {
    matches!(
        arg.as_str(),
        Some(flag)
            if flag == crate::privilege::elevated::ELEVATED_FLAG
                || flag == crate::privilege::elevated::HELPER_SUBCOMMAND
    )
}

fn is_elevated_direct_invocation(binary: &str, argv: Option<&[Json]>) -> bool {
    let Some(argv) = argv else {
        return false;
    };
    let has_flag = argv.iter().any(is_elevated_flag);
    if !has_flag {
        return false;
    }
    let normalized = crate::privilege::normalized_name(binary);
    if normalized.as_deref() == Some("execute-applet") {
        return true;
    }
    if crate::privilege::is_elevator(binary) {
        return argv.iter().any(|arg| {
            arg.as_str().is_some_and(|text| {
                crate::privilege::normalized_name(text).as_deref() == Some("execute-applet")
            })
        });
    }
    false
}

fn detect_elevation_transport(binary: &str) -> &'static str {
    match crate::privilege::normalized_name(binary).as_deref() {
        Some("pkexec") => "pkexec",
        Some("sudo") | Some("sudo-rs") => "sudo",
        _ => "helper",
    }
}

fn sha256_hex_string(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn redacted_elevated_audit(
    applet: &str,
    binary: &str,
    parameters: &BTreeMap<String, Json>,
) -> Json {
    let mut paths = Vec::new();
    let mut content = Vec::new();
    let mut mode = None;
    let mut owner = None;
    let mut group = None;
    for (name, value) in parameters {
        match name.as_str() {
            "path" | "lock" | "target" => {
                if let Some(path) = value.as_str() {
                    paths.push(json!({"parameter": name, "path": path}));
                }
            }
            "content" | "line" | "value" => {
                if let Some(text) = value.as_str() {
                    content.push(
                        json!({"parameter": name, "sha256": sha256_hex_string(text.as_bytes())}),
                    );
                }
            }
            "mode" => mode = Some(value.clone()),
            "owner" => owner = Some(value.clone()),
            "group" => group = Some(value.clone()),
            _ => {}
        }
    }
    let mut audit = json!({
        "applet": applet,
        "binary": binary,
        "transport": detect_elevation_transport(binary),
        "paths": paths,
        "content": content,
    });
    if let Some(mode) = mode {
        audit["mode"] = mode;
    }
    if let Some(owner) = owner {
        audit["owner"] = owner;
    }
    if let Some(group) = group {
        audit["group"] = group;
    }
    audit
}

/// Attach structured elevated applet audit records (from `privilege::elevated::audit_record`)
/// to an explain plan JSON object. Plans with no elevated records keep their strict
/// `explain.v1`/`explain.v2` shape unchanged.
pub fn attach_elevated_calls(plan: &mut Json, records: &[crate::privilege::elevated::AuditRecord]) {
    if records.is_empty() {
        return;
    }
    let mut entries = plan
        .get("elevated")
        .and_then(Json::as_array)
        .cloned()
        .unwrap_or_default();
    for record in records {
        entries.push(record.to_json());
    }
    let count = entries.len();
    plan["elevated"] = Json::Array(entries);
    if let Some(summary) = plan.get_mut("summary").and_then(Json::as_object_mut) {
        summary.insert("elevated".to_owned(), json!(true));
        summary.insert("elevated_invocations".to_owned(), json!(count));
        summary.insert("privileged".to_owned(), json!(true));
    }
}

fn summary_object(program_path: &str, rows: &[Row], legacy: bool) -> Json {
    let mut executables = BTreeSet::new();
    let mut write_effects = BTreeSet::new();
    let mut irreversible_effects = BTreeSet::new();
    let mut reversible_effects = BTreeSet::new();
    let mut confirmable_effects = BTreeSet::new();
    let mut elevated_entries = Vec::new();
    let mut sudo_entries = Vec::new();
    let mut inhibit_entries = Vec::new();
    let mut write_paths = Vec::new();
    let mut runtime_write_paths = 0usize;
    let mut escaping_write_paths = 0usize;
    let mut invocations = 0usize;
    let mut undeclared = 0usize;
    let mut privileged_invocations = 0usize;
    let mut tainted = 0usize;
    let mut writes = false;
    let mut network = false;
    let mut reads = false;
    let mut cwd_changes = false;
    let mut modifies_next = false;
    for row in rows {
        if row.invocation {
            invocations += 1;
        }
        if let (true, Some(binary)) = (row.invocation, &row.binary) {
            executables.insert(binary.clone());
        }
        if row_privileged(row) {
            privileged_invocations += 1;
        }
        if row.elevated {
            let mut entry = json!({
                "step_id": row.id,
                "line": row.line,
                "applet": row.applet,
                "binary": row.binary,
            });
            if let Some(audit) = &row.elevated_audit {
                entry["audit"] = audit.clone();
            }
            elevated_entries.push(entry);
        }
        if let Some(action) = row.sudo_session {
            let mut entry = json!({
                "step_id": row.id,
                "line": row.line,
                "applet": row.applet,
                "action": action,
            });
            if action == "authorize" {
                let mode = match row
                    .parameters
                    .as_ref()
                    .and_then(|params| params.get("mode"))
                {
                    None => Some("cached"),
                    Some(Json::String(value)) if value == "cached" => Some("cached"),
                    Some(Json::String(value)) if value == "per_command" => Some("per_command"),
                    _ => None,
                };
                if let Some(mode) = mode {
                    entry["mode"] = json!(mode);
                }
            }
            sudo_entries.push(entry);
        }
        if let Some(action) = row.inhibit {
            let mut entry = json!({
                "step_id": row.id,
                "line": row.line,
                "applet": row.applet,
                "action": action,
            });
            if action == "acquire" {
                if let Some(params) = row.parameters.as_ref().and_then(Json::as_object) {
                    if let Some(what) = params.get("what") {
                        entry["what"] = what.clone();
                    }
                    if let Some(why) = params.get("why") {
                        entry["why"] = why.clone();
                    }
                    if let Some(who) = params.get("who") {
                        entry["who"] = who.clone();
                    }
                    let mode = match params.get("mode") {
                        None => Some("block"),
                        Some(Json::String(value)) if value == "block" => Some("block"),
                        Some(Json::String(value)) if value == "delay" => Some("delay"),
                        _ => None,
                    };
                    if let Some(mode) = mode {
                        entry["mode"] = json!(mode);
                    }
                }
            }
            inhibit_entries.push(entry);
        }
        if row.undeclared {
            undeclared += 1;
        }
        if row.environment_tainted {
            tainted += 1;
        }
        if row.writes == Some(true) {
            writes = true;
        }
        if row.network == Some(true) {
            network = true;
        }
        if row.reads == Some(true) {
            reads = true;
        }
        if row.cwd_change == Some(true) {
            cwd_changes = true;
        }
        if row.modifies_next_invocation {
            modifies_next = true;
        }
        if let Some(effects) = &row.effects {
            for effect in effects.iter().filter(|effect| is_write_effect(effect)) {
                write_effects.insert(effect.clone());
            }
        }
        irreversible_effects.extend(row.irreversible_effects.iter().cloned());
        reversible_effects.extend(row.reversible_effects.iter().cloned());
        confirmable_effects.extend(row.confirmable_effects.iter().cloned());
        if row.writes == Some(true) && matches!(row.kind, "save" | "append" | "redirect") {
            if row.path_is_runtime {
                runtime_write_paths += 1;
            } else if let Some(path) = &row.path {
                write_paths.push(path.clone());
            }
            if row.escapes_cwd {
                escaping_write_paths += 1;
            }
        }
    }
    let steps: Vec<Json> = rows.iter().map(|row| row.to_json(legacy)).collect();
    let mut plan = json!({
        "protocol": if legacy { LEGACY_PROTOCOL } else { PROTOCOL },
        "language_version": crate::parser::LANGUAGE_VERSION,
        "program": program_path,
        "steps": steps,
        "summary": {
            "invocations": invocations,
            "executables": executables.into_iter().collect::<Vec<_>>(),
            "writes": writes,
            "write_effects": write_effects.into_iter().collect::<Vec<_>>(),
            "write_paths": write_paths,
            "runtime_write_paths": runtime_write_paths,
            "escaping_write_paths": escaping_write_paths,
            "network": network,
            "reads": reads,
            "cwd_changes": cwd_changes,
            "modifies_next_invocation": modifies_next,
            "environment_tainted_invocations": tainted,
            "undeclared_invocations": undeclared,
            "effects_declared": undeclared == 0,
            "privileged": privileged_invocations > 0,
            "privileged_invocations": privileged_invocations
        }
    });
    // Published only when a contract declares reversibility entries, so plans
    // without them keep the existing summary shape.
    if !irreversible_effects.is_empty() {
        plan["summary"]["irreversible_effects"] = json!(irreversible_effects);
    }
    if !reversible_effects.is_empty() {
        plan["summary"]["reversible_effects"] = json!(reversible_effects);
    }
    if !confirmable_effects.is_empty() {
        plan["summary"]["confirmable_effects"] = json!(confirmable_effects);
    }
    // Published only when at least one step is an elevated applet call, so plans
    // without elevated steps remain valid under strict explain.v1/explain.v2 schemas.
    if !elevated_entries.is_empty() {
        plan["summary"]["elevated"] = json!(true);
        plan["summary"]["elevated_invocations"] = json!(elevated_entries.len());
        plan["elevated"] = Json::Array(elevated_entries);
    }
    // Published only when at least one step invokes a `sudo.*` session applet, so
    // non-sudo plans remain valid under strict explain.v1/explain.v2 schemas.
    if !sudo_entries.is_empty() {
        plan["summary"]["sudo_session"] = json!(true);
        plan["summary"]["sudo_session_events"] = json!(sudo_entries.len());
        plan["sudo_session"] = Json::Array(sudo_entries);
    }
    // Published only when at least one step invokes an `inhibit.*` applet, so
    // plans without inhibitors remain valid under strict explain.v1/explain.v2 schemas.
    if !inhibit_entries.is_empty() {
        plan["summary"]["inhibitors"] = json!(inhibit_entries.len());
        plan["inhibitors"] = Json::Array(inhibit_entries);
    }
    plan
}

#[cfg(test)]
mod path_hmac_tests {
    use super::*;

    #[test]
    fn effective_path_hmac_distinguishes_empty_unset_and_inherited_modes() {
        let key = [0x5a; crate::agent::what_if_key::KEY_BYTES];
        let empty = PathOverride::Set {
            path: std::ffi::OsString::new(),
            inferred_printf: false,
            lookup_path: Some(std::ffi::OsString::new()),
            has_sensitive_tail: false,
        };
        let unset = PathOverride::Unset;
        assert_ne!(
            effective_path_hmac(Some(&empty), None, &key),
            effective_path_hmac(Some(&unset), None, &key),
            "PATH empty and PATH unset are different child environments"
        );

        assert_ne!(
            effective_path_hmac(None, Some(std::ffi::OsStr::new("unset")), &key),
            effective_path_hmac(None, None, &key),
            "an inherited PATH value cannot collide with an absent PATH"
        );
    }
}
