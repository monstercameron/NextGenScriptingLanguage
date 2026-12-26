//! Browser host for the shared Rust language core. No OS processes or network access.
//! Finite byte pipelines are buffered; this is not the native concurrent pipe host.
use crate::ast::{Connection, Invocation, ListenSource, Program, StepKind, Trigger, Value};
use crate::contracts::OutcomeKind;
use crate::manifest::{AppletOutput, Builtin, Manifest, Registry};
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

#[path = "runtime/calls.rs"]
mod calls;
#[path = "runtime/control.rs"]
mod control;
#[path = "runtime/loops.rs"]
mod loops;
include!("runtime/shared.rs");

const LIMIT: usize = 1024 * 1024;
const VERSIONED_CACHE_MAGIC: &[u8] = b"FLOW-CONTRACT-CACHE\0\x01";
const APPLETS: &[&str] = &[
    "cat", "cd", "echo", "false", "grep", "head", "ls", "mkdir", "printf", "pwd", "sort", "true",
    "uniq", "wc",
];

/// Sorted list of every applet supported by the browser host (both shell ports
/// and pure in-process core applets).
pub fn supported_applets() -> Vec<&'static str> {
    let mut names = APPLETS.to_vec();
    names.extend_from_slice(core::supported_applets());
    names.sort_unstable();
    names
}

#[derive(Debug)]
struct AppletFailure {
    kind: &'static str,
    outcome: String,
    status: i32,
    effect_certainty: &'static str,
    message: String,
}

impl std::fmt::Display for AppletFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for AppletFailure {}

fn outcome_kind_str(kind: OutcomeKind) -> &'static str {
    match kind {
        OutcomeKind::Success => "success",
        OutcomeKind::Absence => "absence",
        OutcomeKind::Failure => "failure",
        OutcomeKind::Retryable => "retryable",
    }
}

fn effect_certainty_str(certainty: crate::contracts::EffectCertainty) -> &'static str {
    match certainty {
        crate::contracts::EffectCertainty::NotStarted => "not_started",
        crate::contracts::EffectCertainty::KnownResponse => "known_response",
        crate::contracts::EffectCertainty::Uncertain => "uncertain",
    }
}

fn error_record(error: &anyhow::Error) -> Value {
    let failure = error.downcast_ref::<AppletFailure>();
    let mut fields = BTreeMap::new();
    fields.insert(
        "kind".into(),
        Value::String(failure.map_or("unknown_error", |f| f.kind).into()),
    );
    fields.insert(
        "outcome".into(),
        failure.map_or(Value::Null, |f| Value::String(f.outcome.clone())),
    );
    fields.insert(
        "status".into(),
        failure.map_or(Value::Null, |f| Value::Integer(i64::from(f.status))),
    );
    fields.insert("signal".into(), Value::Null);
    fields.insert("code".into(), Value::Null);
    fields.insert("signal_name".into(), Value::Null);
    fields.insert("stdout".into(), Value::List(Vec::new()));
    fields.insert("stdout_captured".into(), Value::Bool(false));
    fields.insert("value".into(), Value::Null);
    fields.insert("value_captured".into(), Value::Bool(false));
    fields.insert("stderr".into(), Value::List(Vec::new()));
    fields.insert("stderr_captured".into(), Value::Bool(false));
    fields.insert("stages".into(), Value::List(Vec::new()));
    fields.insert(
        "message".into(),
        Value::String(failure.map_or_else(|| format!("{error:#}"), |f| f.message.clone())),
    );
    fields.insert(
        "effect_certainty".into(),
        Value::String(failure.map_or("uncertain", |f| f.effect_certainty).into()),
    );
    fields.insert("errno_name".into(), Value::Null);
    fields.insert("os_error".into(), Value::Null);
    Value::Record(fields)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TryPhase {
    Body,
    Catch,
    Finally,
}

enum PendingTryExit {
    Error(anyhow::Error),
    Transfer {
        jump: usize,
        call_depth: usize,
        loop_depth: usize,
    },
}

struct TryFrame {
    catch: Option<(usize, String)>,
    finally: Option<usize>,
    /// Exclusive end index (index of EndTry + 1).
    end_marker: usize,
    call_depth: usize,
    loop_depth: usize,
    phase: TryPhase,
    pending: Option<PendingTryExit>,
    catch_binding_active: bool,
}

enum StepOutcome {
    Next(Option<usize>),
    Error(anyhow::Error),
}

fn drop_catch_binding(frame: &mut TryFrame, bindings: &mut BTreeMap<String, Value>) {
    if frame.catch_binding_active {
        if let Some((_, name)) = &frame.catch {
            bindings.remove(name);
        }
        frame.catch_binding_active = false;
    }
}

fn unwind_to<'a>(
    call_depth: usize,
    loop_depth: usize,
    frames: &mut Vec<calls::Frame<'a>>,
    call_end_indices: &mut Vec<usize>,
    loops: &mut loops::LoopStack,
    bindings: &mut BTreeMap<String, Value>,
    cwd: &mut PathBuf,
) -> Result<()> {
    while frames.len() > call_depth {
        let frame = frames.pop().expect("frame depth checked");
        call_end_indices.pop();
        if loops.depth() > frame.loop_depth {
            loops.unwind_to(frame.loop_depth, bindings)?;
        }
        *bindings = frame.bindings;
        *cwd = frame.cwd.path().to_path_buf();
    }
    if loops.depth() > loop_depth {
        loops.unwind_to(loop_depth, bindings)?;
    }
    Ok(())
}

fn route_transfer<'a>(
    target: usize,
    target_call_depth: usize,
    target_loop_depth: usize,
    tries: &mut Vec<TryFrame>,
    frames: &mut Vec<calls::Frame<'a>>,
    call_end_indices: &mut Vec<usize>,
    loops: &mut loops::LoopStack,
    bindings: &mut BTreeMap<String, Value>,
    cwd: &mut PathBuf,
) -> Result<usize> {
    loop {
        if let Some(frame) = tries.last_mut() {
            if frame.end_marker > target {
                unwind_to(
                    target_call_depth,
                    target_loop_depth,
                    frames,
                    call_end_indices,
                    loops,
                    bindings,
                    cwd,
                )?;
                return Ok(target);
            }
            if frame.phase == TryPhase::Finally {
                let mut frame = tries.pop().expect("active try");
                drop_catch_binding(&mut frame, bindings);
                continue;
            }
            if let Some(finally) = frame.finally {
                drop_catch_binding(frame, bindings);
                frame.phase = TryPhase::Finally;
                frame.pending = Some(PendingTryExit::Transfer {
                    jump: target,
                    call_depth: target_call_depth,
                    loop_depth: target_loop_depth,
                });
                let call_depth = frame.call_depth;
                let loop_depth = frame.loop_depth;
                unwind_to(
                    call_depth,
                    loop_depth,
                    frames,
                    call_end_indices,
                    loops,
                    bindings,
                    cwd,
                )?;
                return Ok(finally);
            }
            let mut frame = tries.pop().expect("active try");
            drop_catch_binding(&mut frame, bindings);
        } else {
            unwind_to(
                target_call_depth,
                target_loop_depth,
                frames,
                call_end_indices,
                loops,
                bindings,
                cwd,
            )?;
            return Ok(target);
        }
    }
}

fn route_error<'a>(
    mut error: anyhow::Error,
    tries: &mut Vec<TryFrame>,
    frames: &mut Vec<calls::Frame<'a>>,
    call_end_indices: &mut Vec<usize>,
    loops: &mut loops::LoopStack,
    bindings: &mut BTreeMap<String, Value>,
    cwd: &mut PathBuf,
    data: &mut Vec<u8>,
) -> Result<usize> {
    let status_capture_depth = frames
        .iter()
        .rposition(|frame| frame.status_binding.is_some())
        .map(|pos| pos + 1);
    let applet_failure_status = error
        .downcast_ref::<AppletFailure>()
        .map(|failure| failure.status);
    loop {
        if let Some(frame) = tries.last_mut() {
            // If an outer status-capturing call owns a failed applet outcome and
            // no try inside that call remains active, let the call capture status.
            if let (Some(min_depth), Some(status)) = (status_capture_depth, applet_failure_status) {
                if frame.call_depth < min_depth {
                    let capture_index = min_depth - 1;
                    frames[capture_index].exit_status = Some(i64::from(status));
                    let call_depth = capture_index + 1;
                    let loop_depth = frames[capture_index].loop_depth;
                    unwind_to(
                        call_depth,
                        loop_depth,
                        frames,
                        call_end_indices,
                        loops,
                        bindings,
                        cwd,
                    )?;
                    return Ok(call_end_indices[capture_index]);
                }
            }
            let frame_call_depth = frame.call_depth;
            let frame_loop_depth = frame.loop_depth;
            match frame.phase {
                TryPhase::Body => {
                    if let Some((marker, binding_name)) = frame.catch.clone() {
                        frame.phase = TryPhase::Catch;
                        frame.catch_binding_active = true;
                        unwind_to(
                            frame_call_depth,
                            frame_loop_depth,
                            frames,
                            call_end_indices,
                            loops,
                            bindings,
                            cwd,
                        )?;
                        data.clear();
                        bindings.insert(binding_name, error_record(&error));
                        return Ok(marker + 1);
                    }
                    if let Some(finally) = frame.finally {
                        drop_catch_binding(frame, bindings);
                        frame.phase = TryPhase::Finally;
                        frame.pending = Some(PendingTryExit::Error(error));
                        unwind_to(
                            frame_call_depth,
                            frame_loop_depth,
                            frames,
                            call_end_indices,
                            loops,
                            bindings,
                            cwd,
                        )?;
                        return Ok(finally);
                    }
                    let mut frame = tries.pop().expect("active try");
                    drop_catch_binding(&mut frame, bindings);
                }
                TryPhase::Catch => {
                    drop_catch_binding(frame, bindings);
                    if let Some(finally) = frame.finally {
                        frame.phase = TryPhase::Finally;
                        frame.pending = Some(PendingTryExit::Error(error));
                        unwind_to(
                            frame_call_depth,
                            frame_loop_depth,
                            frames,
                            call_end_indices,
                            loops,
                            bindings,
                            cwd,
                        )?;
                        return Ok(finally);
                    }
                    error = error.context("catch block failed");
                    tries.pop();
                }
                TryPhase::Finally => {
                    let mut frame = tries.pop().expect("active try");
                    drop_catch_binding(&mut frame, bindings);
                    match frame.pending.take() {
                        Some(PendingTryExit::Error(prior)) => {
                            error = error.context(format!(
                                "finally block failed while unwinding earlier error: {prior:#}"
                            ));
                        }
                        Some(PendingTryExit::Transfer { .. }) => {
                            error = error
                                .context("finally block failed while unwinding pending transfer");
                        }
                        None => {}
                    }
                }
            }
        } else {
            if let (Some(min_depth), Some(status)) = (status_capture_depth, applet_failure_status) {
                let capture_index = min_depth - 1;
                frames[capture_index].exit_status = Some(i64::from(status));
                let call_depth = capture_index + 1;
                let loop_depth = frames[capture_index].loop_depth;
                unwind_to(
                    call_depth,
                    loop_depth,
                    frames,
                    call_end_indices,
                    loops,
                    bindings,
                    cwd,
                )?;
                return Ok(call_end_indices[capture_index]);
            }
            return Err(error);
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub action: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub stdin: String,
    #[serde(default)]
    pub inputs: BTreeMap<String, String>,
}

#[derive(Default, Serialize)]
pub struct Response {
    pub ok: bool,
    pub stdout: String,
    pub error: String,
    pub files: BTreeMap<String, String>,
    /// Successful writes in this request, even when the bytes were unchanged.
    /// The virtual filesystem's 128-file bound also bounds this receipt.
    pub written_files: BTreeSet<String>,
    pub cwd: String,
    pub directories: Vec<String>,
    pub trace: Vec<serde_json::Value>,
    pub cache_hits: usize,
    pub applet_calls: usize,
    #[serde(skip)]
    trace_bytes: usize,
    #[serde(skip)]
    trace_truncated: bool,
}

impl Response {
    fn append_stdout(&mut self, bytes: &[u8]) -> Result<()> {
        let text = String::from_utf8_lossy(bytes);
        if self.stdout.len().saturating_add(text.len()) > LIMIT {
            bail!("stdout exceeds 1 MiB browser limit");
        }
        self.stdout.push_str(&text);
        Ok(())
    }

    fn push_trace(&mut self, value: impl FnOnce() -> serde_json::Value) {
        if self.trace_truncated {
            return;
        }
        let value = value();
        // Loops can execute far more statements than the source-size limit.
        // Keep diagnostics bounded independently of the execution budget.
        struct Counter(usize);
        impl std::io::Write for Counter {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0 = self.0.saturating_add(bytes.len());
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        // Use the same serializer and escaping rules without allocating a
        // second copy of every trace entry just to measure its byte length.
        let mut counter = Counter(0);
        let bytes = serde_json::to_writer(&mut counter, &value)
            .map_or(LIMIT, |_| counter.0.saturating_add(1));
        if self.trace.len() >= 4095 || self.trace_bytes.saturating_add(bytes) > LIMIT - 1024 {
            self.trace.push(serde_json::json!({"operation":"trace truncated","reason":"browser trace limit: 4096 entries or 1 MiB"}));
            self.trace_truncated = true;
        } else {
            self.trace_bytes += bytes;
            self.trace.push(value);
        }
    }
}

pub struct BrowserSession {
    files: BTreeMap<String, Vec<u8>>,
    directories: BTreeSet<String>,
    cwd: String,
    cache: BTreeMap<String, Vec<u8>>,
    registry: Registry,
}

impl Default for BrowserSession {
    fn default() -> Self {
        let sources = [
            include_str!("../manifests/cat.json"),
            include_str!("../manifests/cd.json"),
            include_str!("../manifests/count.lines.json"),
            include_str!("../manifests/false.json"),
            include_str!("../manifests/grep.json"),
            include_str!("../manifests/head.json"),
            include_str!("../manifests/ls.json"),
            include_str!("../manifests/mkdir.json"),
            include_str!("../manifests/printf.json"),
            include_str!("../manifests/pwd.json"),
            include_str!("../manifests/sort.json"),
            include_str!("../manifests/uniq.json"),
            include_str!("../manifests/wc.json"),
            include_str!("../manifests/core.json_get.json"),
            include_str!("../manifests/core.json_keys.json"),
            include_str!("../manifests/core.json_length.json"),
            include_str!("../manifests/core.json_merge.json"),
            include_str!("../manifests/core.json_parse.json"),
            include_str!("../manifests/core.json_stringify.json"),
            include_str!("../manifests/core.json_set.json"),
            include_str!("../manifests/core.list_append.json"),
            include_str!("../manifests/core.list_make.json"),
            include_str!("../manifests/core.number_add.json"),
            include_str!("../manifests/core.number_compare.json"),
            include_str!("../manifests/core.record_make.json"),
            include_str!("../manifests/core.record_set.json"),
            include_str!("../manifests/core.text_format.json"),
            include_str!("../manifests/core.text_lower.json"),
            include_str!("../manifests/core.text_replace.json"),
            include_str!("../manifests/core.text_upper.json"),
        ];
        Self {
            files: BTreeMap::new(),
            directories: BTreeSet::from(["/".into(), "/workspace".into()]),
            cwd: "/workspace".into(),
            cache: BTreeMap::new(),
            registry: Registry::from_sources(&sources).expect("embedded applet manifests"),
        }
    }
}

impl BrowserSession {
    pub fn handle(&mut self, request: Request) -> Response {
        let mut response = Response::default();
        let result = self.dispatch(request, &mut response);
        response.ok = result.is_ok();
        if let Err(error) = result {
            response.error = format!("{error:#}");
        }
        response.files = self
            .files
            .iter()
            .map(|(path, bytes)| (path.clone(), String::from_utf8_lossy(bytes).into_owned()))
            .collect();
        response.cwd = self.cwd.clone();
        response.directories = self.directories.iter().cloned().collect();
        response
    }

    fn dispatch(&mut self, mut request: Request, response: &mut Response) -> Result<()> {
        match request.action.as_str() {
            "write" => {
                let path = absolute(&request.path, &self.cwd)?;
                self.write(&path, request.content.into_bytes())?;
                response.written_files.insert(path);
            }
            "reset" => *self = Self::default(),
            "inspect" => {}
            "command" => {
                let words = command_words(&request.command)?;
                let Some(command) = words.first() else {
                    return Ok(());
                };
                match command.as_str() {
                    "help" => response.stdout = "execute FILE.program [--input name=VALUE]\nexecute check FILE.program\nexecute explain FILE.program\nls · pwd · cd · cat · mkdir · echo · printf · sort · uniq · wc · head · grep · true · false\nUse the editor for .program pipelines. Commands have quoted argv, without shell expansion.\nBrowser applets have a documented flag subset. Files live in this tab's WASM memory.\nclear clears the terminal; reset restores the examples. No host files or network.\n".into(),
                    "execute" => {
                        let mut at = 1;
                        request.action = match words.get(at).map(String::as_str) {
                            Some("check") => {at += 1; "check"},
                            Some("explain") => {at += 1; "explain"},
                            _ => "run",
                        }.into();
                        let path = words.get(at).context("usage: execute [check|explain] FILE.program [--input name=VALUE]")?;
                        request.source = String::from_utf8(self.read(path, &self.cwd)?)?;
                        at += 1;
                        while at < words.len() {
                            if words[at] != "--input" { bail!("expected --input name=VALUE"); }
                            at += 1;
                            let (name, value) = words.get(at).and_then(|item| item.split_once('='))
                                .context("expected --input name=VALUE")?;
                            if request.inputs.insert(name.into(), value.into()).is_some() { bail!("duplicate input {name:?}"); }
                            at += 1;
                        }
                        self.execute(&request, response)?;
                    }
                    _ => {
                        let cwd = self.cwd.clone();
                        let (output, status) = self.applet(command, &words[1..], &[], &cwd)?;
                        response.stdout = String::from_utf8_lossy(&output).into_owned();
                        if status != 0 { bail!("{command} exited with status {status}"); }
                    }
                }
            }
            "run" | "check" | "explain" => self.execute(&request, response)?,
            _ => bail!("unknown browser request action {:?}", request.action),
        }
        Ok(())
    }

    fn execute(&mut self, request: &Request, response: &mut Response) -> Result<()> {
        if request.source.len() > 64 * 1024 {
            bail!("source exceeds 64 KiB browser limit");
        }
        let program = crate::parser::parse(&request.source)?;
        if program.steps.len() > 4096 {
            bail!("program exceeds 4096 expanded steps");
        }
        let supplied = crate::inputs::parse_cli(&program.inputs, &request.inputs)?;
        validate_with_arguments(&program, &self.registry, &supplied)?;
        let known = crate::inputs::known_values(&program.inputs, &supplied)?;
        preflight_inputs_with_loop_limit(
            &program,
            &self.registry,
            &known,
            loops::MAX_LOOP_ITERATIONS,
        )?;
        for step in &program.steps {
            let unsupported = match &step.kind {
                StepKind::Append { .. }
                | StepKind::Redirect { .. }
                | StepKind::Environment { .. } => Some("file redirection and append"),
                StepKind::Interactive => Some("terminal handoff (interactively)"),
                StepKind::HandOver => Some("hand over to (replaces the script)"),
                StepKind::LaunchDetached { .. } => Some("launch detached"),
                StepKind::TempScope { .. } | StepKind::EndTempScope { .. } => {
                    Some("temporary file and directory scopes")
                }
                StepKind::OnInterrupt { .. } => Some("on interrupt drain"),
                StepKind::CaptureBytes { .. } | StepKind::UseBytes { .. } => Some("byte captures"),
                StepKind::Exit { .. } | StepKind::Fail { .. } => {
                    Some("exit with status and fail with message")
                }
                StepKind::IfCommand { .. }
                | StepKind::Loop {
                    kind: crate::ast::LoopKind::WhileCommand { .. },
                    ..
                } => Some("command conditions"),
                StepKind::SpawnJob { .. }
                | StepKind::InspectJob { .. }
                | StepKind::AwaitJob { .. }
                | StepKind::CancelJob { .. } => Some("native background jobs"),
                StepKind::Invoke { call, .. } if call.result_binding.is_some() => {
                    Some("source-level execution result capture")
                }
                _ => None,
            };
            if let Some(feature) = unsupported {
                bail!(
                    "line {}: browser host does not support {feature}; use native execute",
                    step.line
                );
            }
            if let StepKind::Invoke { call, .. } = &step.kind {
                let manifest = self.registry.resolve_call(call)?;
                let binary = manifest.binary_for(call);
                let is_core = !call.direct && core::supports_name(manifest.name_for(call));
                if is_core && call.cache {
                    bail!(
                        "line {}: browser data applets do not support cache",
                        step.line
                    );
                }
                if call.direct && binary == "cd" {
                    bail!(
                        "line {}: cd is an interpreter builtin; use run cd with path",
                        step.line
                    );
                }
                if !APPLETS.contains(&binary) && !is_core {
                    bail!(
                        "line {}: {binary:?} is unavailable in the browser; use native execute",
                        step.line
                    );
                }
            }
        }
        if request.action == "check" {
            response.stdout = "Program checks passed (browser host).\n".into();
            return Ok(());
        }
        if request.action == "explain" {
            response.stdout = explain_with_inputs(&program, &self.registry, &supplied)? + "\n";
            return Ok(());
        }
        let mut bindings = crate::inputs::resolve(&program.inputs, &supplied, false)?;
        let mut cwd = PathBuf::from(&self.cwd);
        let mut frames: Vec<calls::Frame<'_>> = Vec::new();
        let mut call_end_indices = Vec::new();
        let mut loops = loops::LoopStack::default();
        let mut tries: Vec<TryFrame> = Vec::new();
        let mut data = Vec::new();
        let mut stdin = Some(request.stdin.as_bytes().to_vec());
        let mut index = 0;
        let mut program_stdout = true;
        while index < program.steps.len() {
            let step = &program.steps[index];
            let outcome = (|| -> Result<StepOutcome> {
                let mut jump = None;
                match &step.kind {
                    StepKind::Loop { kind, end } => {
                        if !loops.header_with_commands(
                            index,
                            kind,
                            &mut bindings,
                            &mut |_, _, _| {
                                bail!("command conditions are not supported in browser execution")
                            },
                        )? {
                            jump = Some(index + end);
                        }
                    }
                    StepKind::EndLoop { back } => {
                        let header = index
                            .checked_sub(*back)
                            .context("invalid loop back offset")?;
                        loops.end_iteration(header, &mut bindings)?;
                        jump = Some(header);
                    }
                    StepKind::If {
                        condition,
                        otherwise,
                        ..
                    } => {
                        let matched = control::evaluate(condition, &bindings)?;
                        response.push_trace(|| serde_json::json!({"line":step.line,"operation":"if","matched":matched}));
                        if !matched {
                            jump = Some(index + otherwise);
                        }
                    }
                    StepKind::Otherwise { end } => jump = Some(index + end),
                    StepKind::OnInterrupt { .. } => {
                        bail!("on interrupt is not supported in browser execution")
                    }
                    StepKind::CaptureBytes { .. } | StepKind::UseBytes { .. } => {
                        bail!("byte captures are not supported in browser execution")
                    }
                    StepKind::EndIf => {}
                    StepKind::BreakLoop | StepKind::ContinueLoop => {
                        // Same target rules as native: the innermost loop whose body
                        // contains this step. Break leaves it; continue reaches its EndLoop.
                        let finish = program.steps[..index]
                            .iter()
                            .enumerate()
                            .rev()
                            .find_map(|(header, candidate)| match candidate.kind {
                                StepKind::Loop { end, .. } if header + end > index => {
                                    Some(header + end)
                                }
                                _ => None,
                            })
                            .context("loop transfer is only valid inside a loop")?;
                        let call_depth = frames.len();
                        if matches!(step.kind, StepKind::BreakLoop) {
                            let outer = loops
                                .depth()
                                .checked_sub(1)
                                .context("break without an active loop")?;
                            jump = Some(route_transfer(
                                finish,
                                call_depth,
                                outer,
                                &mut tries,
                                &mut frames,
                                &mut call_end_indices,
                                &mut loops,
                                &mut bindings,
                                &mut cwd,
                            )?);
                        } else {
                            // The innermost loop stays active; its EndLoop restores body locals.
                            let target_loop_depth = loops.depth();
                            jump = Some(route_transfer(
                                finish.saturating_sub(1),
                                call_depth,
                                target_loop_depth,
                                &mut tries,
                                &mut frames,
                                &mut call_end_indices,
                                &mut loops,
                                &mut bindings,
                                &mut cwd,
                            )?);
                        }
                    }
                    StepKind::Return => {
                        // Same target as native: leave every loop opened inside the
                        // reusable program, then run its EndCall, which restores the caller.
                        let frame = frames.last().context("return outside a reusable program")?;
                        let call_depth = frames.len();
                        let loop_depth = frame.loop_depth;
                        let end = *call_end_indices
                            .last()
                            .context("return outside a reusable program")?;
                        jump = Some(route_transfer(
                            end,
                            call_depth,
                            loop_depth,
                            &mut tries,
                            &mut frames,
                            &mut call_end_indices,
                            &mut loops,
                            &mut bindings,
                            &mut cwd,
                        )?);
                    }
                    StepKind::Try {
                        catch,
                        finally,
                        end,
                    } => {
                        let catch = catch
                            .map(|offset| {
                                let marker = index + offset;
                                let Some(crate::ast::Step {
                                    kind: StepKind::Catch { binding, .. },
                                    ..
                                }) = program.steps.get(marker)
                                else {
                                    bail!("invalid catch marker at line {}", step.line);
                                };
                                Ok((marker, binding.clone()))
                            })
                            .transpose()?;
                        let finally = finally.map(|offset| index + offset);
                        let end_marker = index + end;
                        if end_marker <= index
                            || catch.as_ref().is_some_and(|(marker, _)| {
                                *marker <= index || *marker >= end_marker
                            })
                            || finally.is_some_and(|marker| marker <= index || marker >= end_marker)
                        {
                            bail!("invalid try block offsets");
                        }
                        if let Some(parent) = tries.last() {
                            if end_marker >= parent.end_marker {
                                bail!("try blocks are not properly nested");
                            }
                        }
                        tries.push(TryFrame {
                            catch,
                            finally,
                            end_marker,
                            call_depth: frames.len(),
                            loop_depth: loops.depth(),
                            phase: TryPhase::Body,
                            pending: None,
                            catch_binding_active: false,
                        });
                    }
                    StepKind::Catch { .. } => {
                        let frame = tries.last().context("catch marker without active try")?;
                        if frame.catch.as_ref().map(|(marker, _)| *marker) != Some(index) {
                            bail!("catch marker does not match active try");
                        }
                        match frame.phase {
                            TryPhase::Body => {
                                jump = Some(frame.finally.unwrap_or(frame.end_marker - 1));
                            }
                            TryPhase::Catch => bail!("catch marker was entered twice"),
                            TryPhase::Finally => bail!("catch marker appears after finally"),
                        }
                    }
                    StepKind::Finally => {
                        let frame = tries
                            .last_mut()
                            .context("finally marker without active try")?;
                        if frame.finally != Some(index) {
                            bail!("finally marker does not match active try");
                        }
                        if frame.phase != TryPhase::Finally {
                            drop_catch_binding(frame, &mut bindings);
                            frame.phase = TryPhase::Finally;
                        }
                    }
                    StepKind::EndTry => {
                        let mut frame = tries.pop().context("try end without active try")?;
                        if frame.end_marker != index + 1 {
                            bail!("try end does not match active try");
                        }
                        drop_catch_binding(&mut frame, &mut bindings);
                        match frame.pending {
                            None => {}
                            Some(PendingTryExit::Error(error)) => {
                                return Ok(StepOutcome::Error(error));
                            }
                            Some(PendingTryExit::Transfer {
                                jump: target,
                                call_depth,
                                loop_depth,
                            }) => {
                                jump = Some(route_transfer(
                                    target,
                                    call_depth,
                                    loop_depth,
                                    &mut tries,
                                    &mut frames,
                                    &mut call_end_indices,
                                    &mut loops,
                                    &mut bindings,
                                    &mut cwd,
                                )?);
                            }
                        }
                    }
                    StepKind::Exit { .. }
                    | StepKind::Fail { .. }
                    | StepKind::IfCommand { .. }
                    | StepKind::Append { .. }
                    | StepKind::Redirect { .. }
                    | StepKind::Environment { .. }
                    | StepKind::Interactive
                    | StepKind::HandOver
                    | StepKind::LaunchDetached { .. }
                    | StepKind::TempScope { .. }
                    | StepKind::EndTempScope { .. } => {
                        bail!("control flow feature was not validated for browser execution");
                    }
                    StepKind::CallProgram {
                        call,
                        inputs,
                        connection,
                        end,
                    } => {
                        let child = calls::bind(call, inputs, &bindings)?;
                        frames.push(calls::Frame {
                            name: &call.operation,
                            line: step.line,
                            binding: call.binding.as_deref(),
                            status_binding: call.status_binding.as_deref(),
                            exit_status: None,
                            loop_depth: loops.depth(),
                            bindings: std::mem::replace(&mut bindings, child),
                            cwd: crate::working_dir::WorkingDirectory::plain(cwd.clone()),
                        });
                        call_end_indices.push(index + end - 1);
                        if *connection == Connection::Start {
                            data.clear();
                        }
                    }
                    StepKind::EndCall => {
                        call_end_indices
                            .pop()
                            .context("program return without call")?;
                        let frame = frames.pop().context("program return without call")?;
                        if frame.binding.is_some() {
                            program_stdout = false;
                        }
                        bindings = frame.bindings;
                        cwd = frame.cwd.path().to_path_buf();
                        bind_text(frame.binding, &data, &mut bindings)?;
                        if let Some(name) = frame.status_binding {
                            bindings.insert(
                                name.to_owned(),
                                Value::Integer(frame.exit_status.unwrap_or(0)),
                            );
                        }
                        response.push_trace(|| serde_json::json!({"line":frame.line,"operation":"return","program":frame.name}));
                    }
                    StepKind::Read { path, binding } => {
                        let path = path_value(path, &bindings, &cwd)?;
                        data = self.read(&path.to_string_lossy(), &cwd.to_string_lossy())?;
                        bind_text(binding.as_deref(), &data, &mut bindings)?;
                    }
                    StepKind::ReadStdin { binding } => {
                        data = stdin.take().unwrap_or_default();
                        bind_text(binding.as_deref(), &data, &mut bindings)?;
                    }
                    StepKind::ReadCallInput { binding } => {
                        bind_text(binding.as_deref(), &data, &mut bindings)?
                    }
                    StepKind::UseValue { source } => {
                        data = text_value_bytes(source, &bindings, step.line)?;
                    }
                    StepKind::BindValue { source, binding } => {
                        let value = resolve(source, &bindings)?;
                        data = bound_value_bytes(&value, LIMIT)?;
                        bindings.insert(binding.clone(), value);
                    }
                    StepKind::UseFolder { path } => {
                        let next = path_value(path, &bindings, &cwd)?;
                        let next = absolute(&next.to_string_lossy(), &cwd.to_string_lossy())?;
                        if !self.directories.contains(&next) {
                            bail!("directory does not exist: {next}");
                        }
                        cwd = PathBuf::from(next);
                    }
                    StepKind::ParseJson { binding } => {
                        bindings.insert(binding.clone(), crate::structured::parse(&data)?);
                    }
                    StepKind::TakeJson {
                        pointer,
                        source,
                        kind,
                        binding,
                    } => {
                        let source = structured_source(source, &bindings)?;
                        let value =
                            crate::structured::take(pointer, &source, *kind, step.line)?.clone();
                        bindings.insert(binding.clone(), value);
                    }
                    StepKind::TakeJsonDynamic {
                        pointer,
                        source,
                        kind,
                        binding,
                    } => {
                        let pointer = resolve(pointer, &bindings)?;
                        let Value::String(pointer) = pointer else {
                            bail!("dynamic JSON pointer must be text");
                        };
                        crate::structured::validate_pointer(&pointer)?;
                        if pointer.len() > 4096
                            || pointer.bytes().filter(|byte| *byte == b'/').count() > 256
                        {
                            bail!("JSON pointer exceeds browser limit");
                        }
                        let source = structured_source(source, &bindings)?;
                        let value =
                            crate::structured::take(&pointer, &source, *kind, step.line)?.clone();
                        bindings.insert(binding.clone(), value);
                    }
                    StepKind::EncodeJson { source } => {
                        data = crate::structured::encode(
                            structured_source(source, &bindings)?.as_ref(),
                            LIMIT,
                        )?;
                    }
                    StepKind::Save { path, .. } => {
                        let path = path_value(path, &bindings, &cwd)?;
                        let path = absolute(&path.to_string_lossy(), &cwd.to_string_lossy())?;
                        self.write(&path, data.clone())?;
                        response.written_files.insert(path);
                    }
                    StepKind::TaskGroup { .. } => {
                        bail!("browser host does not support task groups");
                    }
                    StepKind::SpawnJob { .. }
                    | StepKind::InspectJob { .. }
                    | StepKind::AwaitJob { .. }
                    | StepKind::CancelJob { .. } => {
                        bail!("browser host does not support native background jobs");
                    }
                    StepKind::Invoke { call, connection } => {
                        let manifest = self.registry.resolve_call(call)?.clone();
                        let argv = arguments_for_call(call, &manifest, &bindings)?;
                        let binary = manifest.binary_for(call).to_string();
                        let core_name = (!call.direct)
                            .then(|| manifest.name_for(call))
                            .filter(|name| core::supports_name(name))
                            .map(str::to_owned);
                        if manifest.builtin == Some(Builtin::Cd) {
                            let next = absolute(&argv[0], &cwd.to_string_lossy())?;
                            if !self.directories.contains(&next) {
                                bail!("directory does not exist: {next}");
                            }
                            cwd = PathBuf::from(next);
                            data.clear();
                            return Ok(StepOutcome::Next(None));
                        }
                        if *connection == Connection::Start || !manifest.accepts_stdin {
                            data.clear();
                        }
                        let input_bytes = data.len();
                        // Include the complete virtual filesystem: cat/head file arguments cannot return stale hits.
                        let key = if call.cache {
                            let mut hash = Sha256::new();
                            let mut field = |bytes: &[u8]| {
                                hash.update((bytes.len() as u64).to_le_bytes());
                                hash.update(bytes);
                            };
                            field(&serde_json::to_vec(&(&binary, &argv, &cwd))?);
                            field(&data);
                            for (path, bytes) in &self.files {
                                field(path.as_bytes());
                                field(bytes);
                            }
                            Some(format!("{:x}", hash.finalize()))
                        } else {
                            None
                        };
                        let cached = key.as_ref().and_then(|key| self.cache.get(key)).cloned();
                        let hit = cached.is_some();
                        let mut typed_value = None;
                        let (output, status) = match cached {
                            Some(bytes) => {
                                response.cache_hits += 1;
                                read_cached_output(&manifest, &bytes)?
                            }
                            None => {
                                response.applet_calls += 1;
                                if let Some(name) = core_name.as_deref() {
                                    let value = core::execute(name, call, &bindings, &data)?;
                                    let mut bytes = bound_value_bytes(&value, LIMIT)?;
                                    if !matches!(value, Value::String(_)) {
                                        bytes.push(b'\n');
                                    }
                                    typed_value = Some(value);
                                    (bytes, 0)
                                } else {
                                    self.applet(&binary, &argv, &data, &cwd.to_string_lossy())?
                                }
                            }
                        };
                        let outcome = manifest.outcome_for(status);
                        let captured_call = if outcome.kind != OutcomeKind::Success
                            && call.status_binding.is_none()
                        {
                            frames
                                .iter()
                                .rposition(|frame| frame.status_binding.is_some())
                        } else {
                            None
                        };
                        let inner_try_handles = captured_call.is_some_and(|capture_index| {
                            tries.iter().any(|frame| frame.call_depth > capture_index)
                        });
                        if outcome.kind != OutcomeKind::Success
                            && call.status_binding.is_none()
                            && (captured_call.is_none() || inner_try_handles)
                        {
                            return Err(anyhow::Error::new(AppletFailure {
                                kind: outcome_kind_str(outcome.kind),
                                outcome: outcome.name.clone(),
                                status,
                                effect_certainty: effect_certainty_str(outcome.effect_certainty),
                                message: format!(
                                    "applet {:?} produced {:?} outcome (status {status})",
                                    manifest.name_for(call),
                                    outcome.name
                                ),
                            }));
                        }
                        if let Some(name) = &call.status_binding {
                            bindings.insert(name.clone(), Value::Integer(i64::from(status)));
                        }
                        if call.cache && !hit && outcome.kind == OutcomeKind::Success {
                            let entry = cached_output(&manifest, &output, status);
                            if self.cache.len() >= 256
                                || self.cache.values().map(Vec::len).sum::<usize>() + entry.len()
                                    > 4 * LIMIT
                            {
                                self.cache.clear();
                            }
                            self.cache.insert(key.expect("cache requested"), entry);
                        }
                        data = output;
                        if let (Some(name), Some(value)) = (&call.binding, typed_value) {
                            bindings.insert(name.clone(), value);
                        } else {
                            bind_applet_output(call, &manifest, &data, status, &mut bindings)?;
                        }
                        let output_bytes = data.len();
                        if !call.cache
                            && call.program_stdout_unbound()
                            && !crate::ast::has_stdout_consumer(&program.steps, index + 1)
                        {
                            response.append_stdout(&data)?;
                            data.clear();
                        }
                        response.push_trace(|| serde_json::json!({"line":step.line,"operation":binary,"argv":argv,"input_bytes":input_bytes,"output_bytes":output_bytes,"cache_hit":hit,"status":status}));
                        if let Some(capture_index) = captured_call {
                            frames[capture_index].exit_status = Some(i64::from(status));
                            loops.unwind_to(frames[capture_index].loop_depth, &mut bindings)?;
                            while frames.len() > capture_index + 1 {
                                let frame = frames.pop().expect("frame depth checked");
                                call_end_indices.pop();
                                bindings = frame.bindings;
                                cwd = frame.cwd.path().to_path_buf();
                            }
                            jump = Some(call_end_indices[capture_index]);
                        }
                    }
                }
                if data.len() > LIMIT {
                    bail!("output exceeds 1 MiB browser limit");
                }
                Ok(StepOutcome::Next(jump))
            })();
            let jump = match outcome {
                Ok(StepOutcome::Next(jump)) => jump,
                Ok(StepOutcome::Error(error)) => Some(route_error(
                    error,
                    &mut tries,
                    &mut frames,
                    &mut call_end_indices,
                    &mut loops,
                    &mut bindings,
                    &mut cwd,
                    &mut data,
                )?),
                Err(error) => {
                    let error = error.context(format!("line {}", step.line));
                    Some(route_error(
                        error,
                        &mut tries,
                        &mut frames,
                        &mut call_end_indices,
                        &mut loops,
                        &mut bindings,
                        &mut cwd,
                        &mut data,
                    )?)
                }
            };
            if let Some(eligible) = step.kind.program_stdout() {
                program_stdout = eligible;
            }
            index = jump.unwrap_or(index + 1);
        }
        if program_stdout {
            response.append_stdout(&data)?;
        }
        // Workflow cwd is local, matching native execute. Terminal cd persists separately.
        Ok(())
    }

    fn write(&mut self, path: &str, bytes: Vec<u8>) -> Result<()> {
        if self.directories.contains(path) {
            bail!("cannot overwrite a directory: {path}");
        }
        let parent = path
            .rsplit_once('/')
            .map(|(parent, _)| if parent.is_empty() { "/" } else { parent })
            .unwrap_or("/");
        if !self.directories.contains(parent) {
            bail!("parent directory does not exist: {parent}");
        }
        let total = self.files.values().map(Vec::len).sum::<usize>()
            - self.files.get(path).map_or(0, Vec::len)
            + bytes.len();
        if total > 4 * LIMIT
            || bytes.len() > LIMIT
            || (self.files.len() >= 128 && !self.files.contains_key(path))
        {
            bail!("virtual filesystem limit: 128 files, 1 MiB each, 4 MiB total");
        }
        self.files.insert(path.into(), bytes);
        Ok(())
    }

    fn read(&self, path: &str, cwd: &str) -> Result<Vec<u8>> {
        let path = absolute(path, cwd)?;
        self.files
            .get(&path)
            .cloned()
            .ok_or_else(|| anyhow!("file does not exist: {path}"))
    }
}

fn bind_text(
    name: Option<&str>,
    bytes: &[u8],
    bindings: &mut BTreeMap<String, Value>,
) -> Result<()> {
    if let Some(name) = name {
        bindings.insert(
            name.into(),
            Value::String(
                String::from_utf8(bytes.to_vec()).context("named results must be UTF-8 text")?,
            ),
        );
    }
    Ok(())
}

fn read_cached_output(manifest: &Manifest, entry: &[u8]) -> Result<(Vec<u8>, i32)> {
    if manifest.execution_contract().is_none() {
        return Ok((entry.to_vec(), 0));
    }
    let header = VERSIONED_CACHE_MAGIC.len() + std::mem::size_of::<i32>();
    if entry.len() < header || !entry.starts_with(VERSIONED_CACHE_MAGIC) {
        bail!("cached versioned applet result has an invalid header");
    }
    let status_at = VERSIONED_CACHE_MAGIC.len();
    let status = i32::from_le_bytes(
        entry[status_at..status_at + 4]
            .try_into()
            .expect("fixed cache status width"),
    );
    if manifest.outcome_for(status).kind != OutcomeKind::Success {
        bail!("cached versioned applet result has a non-success status {status}");
    }
    Ok((entry[header..].to_vec(), status))
}

fn cached_output(manifest: &Manifest, output: &[u8], status: i32) -> Vec<u8> {
    if manifest.execution_contract().is_none() {
        return output.to_vec();
    }
    let mut entry = Vec::with_capacity(VERSIONED_CACHE_MAGIC.len() + 4 + output.len());
    entry.extend_from_slice(VERSIONED_CACHE_MAGIC);
    entry.extend_from_slice(&status.to_le_bytes());
    entry.extend_from_slice(output);
    entry
}

fn bind_applet_output(
    call: &Invocation,
    manifest: &Manifest,
    bytes: &[u8],
    status: i32,
    bindings: &mut BTreeMap<String, Value>,
) -> Result<()> {
    let Some(name) = call.binding.as_deref() else {
        return Ok(());
    };
    if manifest.execution_contract().is_none() {
        return bind_text(Some(name), bytes, bindings);
    }
    let value = match manifest.decode_output(bytes, status)? {
        AppletOutput::Value(value) => value,
        AppletOutput::Bytes(bytes) => {
            Value::String(String::from_utf8(bytes).context("named results must be UTF-8 text")?)
        }
    };
    bindings.insert(name.to_owned(), value);
    Ok(())
}

fn absolute(path: &str, cwd: &str) -> Result<String> {
    if path.is_empty() || path.contains('\0') || path.len() > 4096 {
        bail!("invalid virtual path");
    }
    let full = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("{cwd}/{path}")
    };
    let mut parts = Vec::new();
    for part in full.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    bail!("path escapes virtual root");
                }
            }
            part => parts.push(part),
        }
    }
    Ok(format!("/{}", parts.join("/")))
}

/// Quoted literal arguments only. This is a launcher, not a second shell language.
fn command_words(source: &str) -> Result<Vec<String>> {
    if source.len() > 64 * 1024 {
        bail!("command exceeds 64 KiB");
    }
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    let mut started = false;
    let mut chars = source.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' if quote != Some('\'') => {
                word.push(chars.next().context("unfinished escape")?);
                started = true;
            }
            '\'' | '"' if quote == Some(ch) => quote = None,
            '\'' | '"' if quote.is_none() => {
                quote = Some(ch);
                started = true;
            }
            ch if ch.is_whitespace() && quote.is_none() => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            ch => {
                word.push(ch);
                started = true;
            }
        }
    }
    if quote.is_some() {
        bail!("unterminated quote");
    }
    if started {
        words.push(word);
    }
    Ok(words)
}

#[path = "browser/applets.rs"]
mod applets;
#[path = "browser/core.rs"]
mod core;

#[cfg(test)]
mod tests {
    use super::*;

    fn run(source: &str) -> Response {
        BrowserSession::default().handle(Request {
            action: "run".into(),
            source: source.into(),
            ..Default::default()
        })
    }

    #[test]
    fn break_leaves_only_the_innermost_loop() {
        let response = run(concat!(
            "repeat 2 times\n",
            "  repeat 3 times\n",
            "    run \"printf\" with arguments [\"in\\n\"]\n",
            "    break\n",
            "  run \"printf\" with arguments [\"out\\n\"]\n",
        ));
        assert!(response.ok, "{}", response.error);
        assert_eq!(response.stdout, "in\nout\nin\nout\n");
    }

    #[test]
    fn continue_skips_to_the_next_iteration() {
        let response = run(concat!(
            "repeat 3 times\n",
            "  run \"printf\" with arguments [\"skip\\n\"]\n",
            "  continue\n",
            "  run \"printf\" with arguments [\"never\\n\"]\n",
            "run \"printf\" with arguments [\"end\\n\"]\n",
        ));
        assert!(response.ok, "{}", response.error);
        assert_eq!(response.stdout, "skip\nskip\nskip\nend\n");
    }

    #[test]
    fn return_leaves_the_reusable_program_from_inside_a_loop() {
        let response = run(concat!(
            "define a program named first_word\n",
            "  repeat 3 times\n",
            "    use value \"early\"\n",
            "    return\n",
            "  use value \"late\"\n",
            "run program first_word as result\n",
            "run \"printf\" with arguments [\"%s\\n\", result]\n",
        ));
        assert!(response.ok, "{}", response.error);
        assert_eq!(response.stdout, "early\n");
    }

    #[test]
    fn check_accepts_break_and_continue() {
        let response = BrowserSession::default().handle(Request {
            action: "check".into(),
            source: concat!(
                "repeat 2 times\n",
                "  break\n",
                "repeat 2 times\n",
                "  continue\n",
            )
            .into(),
            ..Default::default()
        });
        assert!(response.ok, "{}", response.error);
    }

    #[test]
    fn try_catch_finally_handles_errors_and_always_runs_finally() {
        let response = run(concat!(
            "try\n",
            "  run \"printf\" with arguments [\"try\\n\"]\n",
            "  run \"false\"\n",
            "  run \"printf\" with arguments [\"unreachable\\n\"]\n",
            "catch err\n",
            "  run json.get with document err and pointer \"/kind\" as kind\n",
            "  run json.get with document err and pointer \"/status\" as status\n",
            "  run \"printf\" with arguments [\"catch:%s:%s\\n\", kind, status]\n",
            "finally\n",
            "  run \"printf\" with arguments [\"finally\\n\"]\n",
            "run \"printf\" with arguments [\"after\\n\"]\n",
        ));
        assert!(response.ok, "{}", response.error);
        assert_eq!(response.stdout, "try\ncatch:failure:1\nfinally\nafter\n");

        let ok_path = run(concat!(
            "try\n",
            "  run \"printf\" with arguments [\"ok\\n\"]\n",
            "catch err\n",
            "  run \"printf\" with arguments [\"bad\\n\"]\n",
            "finally\n",
            "  run \"printf\" with arguments [\"cleanup\\n\"]\n",
        ));
        assert!(ok_path.ok, "{}", ok_path.error);
        assert_eq!(ok_path.stdout, "ok\ncleanup\n");
    }

    #[test]
    fn try_finally_runs_on_uncaught_error_and_transfers() {
        let uncaught = run(concat!(
            "try\n",
            "  run \"false\"\n",
            "finally\n",
            "  run \"printf\" with arguments [\"cleaned\\n\"]\n",
            "run \"printf\" with arguments [\"after\\n\"]\n",
        ));
        assert!(!uncaught.ok);
        assert_eq!(uncaught.stdout, "cleaned\n");

        let on_break = run(concat!(
            "repeat 2 times\n",
            "  try\n",
            "    run \"printf\" with arguments [\"loop\\n\"]\n",
            "    break\n",
            "  finally\n",
            "    run \"printf\" with arguments [\"fin\\n\"]\n",
            "run \"printf\" with arguments [\"done\\n\"]\n",
        ));
        assert!(on_break.ok, "{}", on_break.error);
        assert_eq!(on_break.stdout, "loop\nfin\ndone\n");

        let on_return = run(concat!(
            "define a program named helper\n",
            "  try\n",
            "    use value \"early\"\n",
            "    then save to \"ret.txt\"\n",
            "    return\n",
            "    use value \"late\"\n",
            "    then save to \"ret.txt\"\n",
            "  finally\n",
            "    use value \"fin\"\n",
            "    then save to \"fin.txt\"\n",
            "run program helper\n",
            "read \"ret.txt\" as ret\n",
            "read \"fin.txt\" as fin\n",
            "run \"printf\" with arguments [\"%s:%s\\n\", fin, ret]\n",
        ));
        assert!(on_return.ok, "{}", on_return.error);
        assert_eq!(on_return.stdout, "fin:early\n");
    }

    #[test]
    fn try_catch_inside_status_capturing_call_handles_failure_locally() {
        let response = run(concat!(
            "define a program named guarded\n",
            "  try\n",
            "    run \"false\"\n",
            "  catch err\n",
            "    run \"printf\" with arguments [\"handled\\n\"]\n",
            "run program guarded and keep status as code\n",
            "run \"printf\" with arguments [\"code:%s\\n\", code]\n",
        ));
        assert!(response.ok, "{}", response.error);
        assert_eq!(response.stdout, "handled\ncode:0\n");
    }

    #[test]
    fn dynamic_json_pointers_work_in_take_get_and_set() {
        let response = run(concat!(
            "accept key as text with default \"/user/name\"\n",
            "use value {\"user\": {\"name\": \"Ada\"}} as doc\n",
            "take text at key from doc as taken\n",
            "run json.get with document doc and pointer key as fetched\n",
            "run json.set with document doc and pointer key and value \"Lin\" as updated\n",
            "take text at key from updated as after\n",
            "run \"printf\" with arguments [\"%s,%s,%s\\n\", taken, fetched, after]\n",
        ));
        assert!(response.ok, "{}", response.error);
        assert_eq!(response.stdout, "Ada,Ada,Lin\n");
    }

    #[test]
    fn expanded_core_applets_and_supported_list() {
        let all = supported_applets();
        for expected in [
            "record.make",
            "record.set",
            "list.make",
            "list.append",
            "json.get",
            "json.keys",
            "json.length",
            "json.merge",
            "json.parse",
            "json.set",
            "json.stringify",
            "text.format",
            "text.lower",
            "text.replace",
            "text.upper",
            "number.add",
            "number.compare",
        ] {
            assert!(all.contains(&expected), "missing applet {expected}");
        }

        let response = run(concat!(
            "run record.make with fields {\"name\": \"Ada\", \"count\": 2} as rec\n",
            "run record.set with record rec and key \"ok\" and value true as rec2\n",
            "run list.make with items [1, \"two\"] as items\n",
            "run list.append with list items and item 3 as items2\n",
            "run json.get with document rec2 and pointer \"/name\" as name\n",
            "run json.keys with document rec2 as keys\n",
            "run json.length with document items2 as len\n",
            "run json.merge with left {\"a\": 1, \"b\": 2} and right {\"b\": 3} as merged\n",
            "run text.upper with text name as upper\n",
            "run text.lower with text upper as lower\n",
            "run text.replace with text \"a-b-c\" and old \"-\" and new \"_\" as replaced\n",
            "run number.add with left 12 and right 30 as sum\n",
            "run number.compare with left 9 and right 10 as cmp\n",
            "run record.make with fields {\"rec\": rec2, \"items\": items2, \"keys\": keys, \"len\": len, \"merged\": merged, \"upper\": upper, \"lower\": lower, \"replaced\": replaced, \"sum\": sum, \"cmp\": cmp} as out\n",
            "then encode out as json\n",
        ));
        assert!(response.ok, "{}", response.error);
        let actual: serde_json::Value = serde_json::from_str(&response.stdout).unwrap();
        assert_eq!(actual["rec"]["ok"], serde_json::json!(true));
        assert_eq!(actual["items"], serde_json::json!([1, "two", 3]));
        assert_eq!(actual["keys"], serde_json::json!(["count", "name", "ok"]));
        assert_eq!(actual["len"], serde_json::json!(3));
        assert_eq!(actual["merged"], serde_json::json!({"a": 1, "b": 3}));
        assert_eq!(actual["upper"], serde_json::json!("ADA"));
        assert_eq!(actual["lower"], serde_json::json!("ada"));
        assert_eq!(actual["replaced"], serde_json::json!("a_b_c"));
        assert_eq!(actual["sum"], serde_json::json!(42));
        assert_eq!(actual["cmp"], serde_json::json!(-1));
    }
}
