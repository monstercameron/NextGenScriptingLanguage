//! Structured results for applet execution and explicit recovery.
//!
//! Ordinary applet outcomes keep their declared manifest classification.
//! Runtime failures use separate kinds and never invent an exit status.

use super::control_flow::FinallyUnwindContext;
use crate::ast::Value;
pub use crate::contracts::EffectCertainty;
use crate::contracts::{Outcome, OutcomeKind};
use std::collections::BTreeMap;
use std::fmt;
use std::time::Instant;

/// Stable classification of an applet execution result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionKind {
    Success,
    Absence,
    Failure,
    Retryable,
    Timeout,
    Cancelled,
    Signaled,
    SpawnError,
    TransportError,
    ContractDecodeError,
    IoError,
    OutputLimit,
    CapacityError,
    ResourceExhaust,
    /// A native command stopped itself to read the terminal (SIGTTIN or SIGTTOU)
    /// without being the terminal's foreground process group (issue #524).
    TerminalInputRequired,
    UnknownError,
}

impl ExecutionKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Absence => "absence",
            Self::Failure => "failure",
            Self::Retryable => "retryable",
            Self::Timeout => "timeout",
            Self::Cancelled => "cancelled",
            Self::Signaled => "signaled",
            Self::SpawnError => "spawn_error",
            Self::TransportError => "transport_error",
            Self::ContractDecodeError => "contract_decode_error",
            Self::IoError => "io_error",
            Self::OutputLimit => "output_limit",
            Self::CapacityError => "capacity_error",
            Self::ResourceExhaust => "resource_exhaust",
            Self::TerminalInputRequired => "terminal_input_required",
            Self::UnknownError => "unknown_error",
        }
    }

    pub const fn from_outcome(kind: OutcomeKind) -> Self {
        match kind {
            OutcomeKind::Success => Self::Success,
            OutcomeKind::Absence => Self::Absence,
            OutcomeKind::Failure => Self::Failure,
            OutcomeKind::Retryable => Self::Retryable,
        }
    }

    /// Coarse-grained error category suitable for retry policies and envelopes.
    pub const fn category(self) -> ErrorCategory {
        match self {
            Self::Success => ErrorCategory::Success,
            Self::Absence => ErrorCategory::Absence,
            Self::Failure => ErrorCategory::Execution,
            Self::Retryable => ErrorCategory::Transient,
            Self::Timeout => ErrorCategory::Timeout,
            Self::Cancelled => ErrorCategory::Cancellation,
            Self::Signaled => ErrorCategory::Signal,
            Self::SpawnError => ErrorCategory::Launch,
            Self::TransportError => ErrorCategory::Transport,
            Self::ContractDecodeError => ErrorCategory::Contract,
            Self::IoError => ErrorCategory::Io,
            Self::OutputLimit | Self::CapacityError | Self::ResourceExhaust => {
                ErrorCategory::Resource
            }
            Self::TerminalInputRequired => ErrorCategory::Interaction,
            Self::UnknownError => ErrorCategory::Unknown,
        }
    }

    /// Whether this kind represents an execution failure rather than a normal
    /// success or absence outcome.
    pub const fn is_error(self) -> bool {
        !matches!(self, Self::Success | Self::Absence)
    }

    /// Whether this kind may be retried automatically when effect certainty
    /// proves retrying is safe (i.e. not `EffectCertainty::Uncertain`).
    pub const fn is_potentially_retryable(self) -> bool {
        matches!(
            self,
            Self::Retryable | Self::Timeout | Self::TransportError | Self::CapacityError
        )
    }

    /// Stable symbolic fallback code when no exit-status, HTTP, errno, or
    /// signal code is available.
    pub const fn default_code(self) -> &'static str {
        self.as_str()
    }
}

/// Coarse-grained error category derived from [`ExecutionKind`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCategory {
    Success,
    Absence,
    Execution,
    Transient,
    Timeout,
    Cancellation,
    Signal,
    Launch,
    Transport,
    Contract,
    Io,
    Resource,
    Interaction,
    Unknown,
}

impl ErrorCategory {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Absence => "absence",
            Self::Execution => "execution",
            Self::Transient => "transient",
            Self::Timeout => "timeout",
            Self::Cancellation => "cancellation",
            Self::Signal => "signal",
            Self::Launch => "launch",
            Self::Transport => "transport",
            Self::Contract => "contract",
            Self::Io => "io",
            Self::Resource => "resource",
            Self::Interaction => "interaction",
            Self::Unknown => "unknown",
        }
    }
}

impl fmt::Display for ErrorCategory {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Machine-readable error envelope synthesizing classification, retryability,
/// source step line, exit status, transport/OS codes, and formatted error chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorEnvelope {
    pub kind: ExecutionKind,
    pub category: ErrorCategory,
    pub code: String,
    pub retryable: bool,
    pub effect_certainty: EffectCertainty,
    pub step_line: Option<usize>,
    pub exit_status: Option<i32>,
    pub signal: Option<i32>,
    pub signal_name: Option<String>,
    pub errno_name: Option<String>,
    pub os_error: Option<i32>,
    pub http_status: Option<u16>,
    pub http_class: Option<String>,
    pub outcome: Option<String>,
    pub message: String,
    pub chain: Vec<String>,
}

impl ErrorEnvelope {
    /// Render the deduplicated error cause chain as a single line.
    pub fn formatted_chain(&self) -> String {
        self.chain.join(": ")
    }

    /// Project the envelope into a structured runtime record value.
    pub fn to_value(&self) -> Value {
        let mut fields = BTreeMap::new();
        fields.insert("kind".into(), Value::String(self.kind.as_str().into()));
        fields.insert(
            "category".into(),
            Value::String(self.category.as_str().into()),
        );
        fields.insert("code".into(), Value::String(self.code.clone()));
        fields.insert("retryable".into(), Value::Bool(self.retryable));
        fields.insert(
            "effect_certainty".into(),
            Value::String(self.effect_certainty.as_str().into()),
        );
        fields.insert(
            "step_line".into(),
            self.step_line
                .map(|line| Value::Integer(i64::try_from(line).unwrap_or(i64::MAX)))
                .unwrap_or(Value::Null),
        );
        fields.insert("exit_status".into(), optional_integer(self.exit_status));
        fields.insert("signal".into(), optional_integer(self.signal));
        fields.insert(
            "signal_name".into(),
            optional_text(self.signal_name.as_deref()),
        );
        fields.insert(
            "errno_name".into(),
            optional_text(self.errno_name.as_deref()),
        );
        fields.insert("os_error".into(), optional_integer(self.os_error));
        fields.insert(
            "http_status".into(),
            optional_integer(self.http_status.map(i32::from)),
        );
        fields.insert(
            "http_class".into(),
            optional_text(self.http_class.as_deref()),
        );
        fields.insert("outcome".into(), optional_text(self.outcome.as_deref()));
        fields.insert("message".into(), Value::String(self.message.clone()));
        fields.insert(
            "error_chain".into(),
            Value::List(self.chain.iter().cloned().map(Value::String).collect()),
        );
        Value::Record(fields)
    }
}

/// Which capture budget a genuine output-limit failure exhausted. The
/// runtime's capture code sets this when its own limit check fails, so
/// callers never have to recognise a limit failure from formatted text,
/// which can contain untrusted child stderr.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputLimitScope {
    /// The single invocation's own output limit.
    Element,
    /// The shared parallel-group output budget.
    Shared,
}

/// The observed state of one command in a native pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StageState {
    Exited,
    Signaled,
    SpawnFailed,
    NotStarted,
    Unknown,
}

impl StageState {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Exited => "exited",
            Self::Signaled => "signaled",
            Self::SpawnFailed => "spawn_failed",
            Self::NotStarted => "not_started",
            Self::Unknown => "unknown",
        }
    }
}

/// One pipeline stage, including the status and captured diagnostic bytes
/// known when the execution result was assembled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageResult {
    pub line: usize,
    pub applet: String,
    pub state: StageState,
    pub status: Option<i32>,
    pub signal: Option<i32>,
    pub outcome: Option<String>,
    pub kind: Option<ExecutionKind>,
    pub effect_certainty: EffectCertainty,
    /// The runtime observed the next stage close stdin while forwarding output.
    pub broken_pipe: bool,
    /// `None` means stderr was inherited or discarded. `Some(Vec::new())`
    /// means it was captured and empty.
    pub stderr: Option<Vec<u8>>,
}

impl StageResult {
    pub fn not_started(line: usize, applet: impl Into<String>) -> Self {
        Self {
            line,
            applet: applet.into(),
            state: StageState::NotStarted,
            status: None,
            signal: None,
            outcome: None,
            kind: None,
            effect_certainty: EffectCertainty::NotStarted,
            broken_pipe: false,
            stderr: None,
        }
    }

    pub fn spawn_failed(line: usize, applet: impl Into<String>) -> Self {
        Self {
            line,
            applet: applet.into(),
            state: StageState::SpawnFailed,
            status: None,
            signal: None,
            outcome: None,
            kind: Some(ExecutionKind::SpawnError),
            effect_certainty: EffectCertainty::NotStarted,
            broken_pipe: false,
            stderr: None,
        }
    }

    pub fn unknown(line: usize, applet: impl Into<String>) -> Self {
        Self {
            line,
            applet: applet.into(),
            state: StageState::Unknown,
            status: None,
            signal: None,
            outcome: None,
            kind: None,
            effect_certainty: EffectCertainty::Uncertain,
            broken_pipe: false,
            stderr: None,
        }
    }

    pub fn exited(
        line: usize,
        applet: impl Into<String>,
        status: i32,
        outcome: Outcome,
        stderr: Option<Vec<u8>>,
    ) -> Self {
        let effect_certainty = outcome.effect_certainty;
        Self {
            line,
            applet: applet.into(),
            state: StageState::Exited,
            status: Some(status),
            signal: None,
            outcome: Some(outcome.name),
            kind: Some(ExecutionKind::from_outcome(outcome.kind)),
            effect_certainty,
            broken_pipe: false,
            stderr,
        }
    }

    pub fn with_broken_pipe(mut self, broken_pipe: bool) -> Self {
        self.broken_pipe = broken_pipe;
        self
    }

    pub fn signaled(
        line: usize,
        applet: impl Into<String>,
        signal: Option<i32>,
        stderr: Option<Vec<u8>>,
    ) -> Self {
        Self {
            line,
            applet: applet.into(),
            state: StageState::Signaled,
            status: None,
            signal,
            outcome: None,
            kind: Some(ExecutionKind::Signaled),
            effect_certainty: EffectCertainty::Uncertain,
            broken_pipe: false,
            stderr,
        }
    }

    /// A stage the kernel killed for exceeding an installed resource bound
    /// (`SIGXCPU` past the CPU-time limit, `SIGXFSZ` past the file-size
    /// limit). The state stays `signaled` — the child was signaled — while
    /// the kind names the exhausted resource instead of a bare signal death.
    pub fn resource_exhausted(
        line: usize,
        applet: impl Into<String>,
        signal: Option<i32>,
        stderr: Option<Vec<u8>>,
    ) -> Self {
        Self {
            line,
            applet: applet.into(),
            state: StageState::Signaled,
            status: None,
            signal,
            outcome: None,
            kind: Some(ExecutionKind::ResourceExhaust),
            effect_certainty: EffectCertainty::Uncertain,
            broken_pipe: false,
            stderr,
        }
    }

    /// A stage stopped by `SIGTTIN` or `SIGTTOU` because it attempted to read
    /// or write the controlling terminal from a background process group (issue #524).
    /// The state stays `signaled` while the kind is `TerminalInputRequired`.
    pub fn terminal_input_required(
        line: usize,
        applet: impl Into<String>,
        signal: Option<i32>,
        stderr: Option<Vec<u8>>,
    ) -> Self {
        Self {
            line,
            applet: applet.into(),
            state: StageState::Signaled,
            status: None,
            signal,
            outcome: None,
            kind: Some(ExecutionKind::TerminalInputRequired),
            effect_certainty: EffectCertainty::Uncertain,
            broken_pipe: false,
            stderr,
        }
    }

    pub fn to_value(&self) -> Value {
        let mut fields = BTreeMap::new();
        fields.insert("line".into(), Value::Integer(self.line as i64));
        fields.insert("applet".into(), Value::String(self.applet.clone()));
        fields.insert("state".into(), Value::String(self.state.as_str().into()));
        fields.insert("status".into(), optional_integer(self.status));
        fields.insert("signal".into(), optional_integer(self.signal));
        fields.insert("outcome".into(), optional_text(self.outcome.as_deref()));
        fields.insert(
            "kind".into(),
            self.kind
                .map(|kind| Value::String(kind.as_str().into()))
                .unwrap_or(Value::Null),
        );
        fields.insert(
            "effect_certainty".into(),
            Value::String(self.effect_certainty.as_str().into()),
        );
        fields.insert("broken_pipe".into(), Value::Bool(self.broken_pipe));
        fields.insert(
            "stderr".into(),
            self.stderr
                .as_deref()
                .map(bytes_value)
                .unwrap_or_else(|| Value::List(Vec::new())),
        );
        fields.insert("stderr_captured".into(), Value::Bool(self.stderr.is_some()));
        Value::Record(fields)
    }
}

/// Bounded successful-invocation metadata retained by `RunResult`. Raw output
/// and stderr stay on the existing output/catch paths; these byte counts and
/// capture flags preserve what the runtime actually observed without
/// duplicating potentially large buffers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageMetadata {
    pub index: usize,
    pub line: usize,
    pub applet: String,
    pub state: StageState,
    pub status: Option<i32>,
    pub signal: Option<i32>,
    pub outcome: Option<String>,
    pub kind: Option<ExecutionKind>,
    pub effect_certainty: EffectCertainty,
    pub broken_pipe: bool,
    pub stderr_captured: bool,
    pub stderr_bytes: usize,
}

impl StageMetadata {
    fn from_stage(index: usize, stage: &StageResult) -> Self {
        Self {
            index,
            line: stage.line,
            applet: stage.applet.clone(),
            state: stage.state,
            status: stage.status,
            signal: stage.signal,
            outcome: stage.outcome.clone(),
            kind: stage.kind,
            effect_certainty: stage.effect_certainty,
            broken_pipe: stage.broken_pipe,
            stderr_captured: stage.stderr.is_some(),
            stderr_bytes: stage.stderr.as_ref().map_or(0, Vec::len),
        }
    }

    fn to_value(&self) -> Value {
        let mut fields = BTreeMap::new();
        fields.insert("index".into(), Value::Integer(self.index as i64));
        fields.insert("line".into(), Value::Integer(self.line as i64));
        fields.insert("applet".into(), Value::String(self.applet.clone()));
        fields.insert("state".into(), Value::String(self.state.as_str().into()));
        fields.insert("status".into(), optional_integer(self.status));
        fields.insert("signal".into(), optional_integer(self.signal));
        fields.insert("outcome".into(), optional_text(self.outcome.as_deref()));
        fields.insert(
            "kind".into(),
            self.kind
                .map(|kind| Value::String(kind.as_str().into()))
                .unwrap_or(Value::Null),
        );
        fields.insert(
            "effect_certainty".into(),
            Value::String(self.effect_certainty.as_str().into()),
        );
        fields.insert("broken_pipe".into(), Value::Bool(self.broken_pipe));
        fields.insert("stderr_captured".into(), Value::Bool(self.stderr_captured));
        fields.insert(
            "stderr_bytes".into(),
            Value::Integer(self.stderr_bytes as i64),
        );
        Value::Record(fields)
    }
}

/// One completed logical invocation, which may contain several native
/// pipeline stages. Top-level status/outcome refer to the terminal backend
/// result; each stage keeps its own observed status and signal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionRecord {
    pub line: usize,
    /// Stable id of the step that ran the invocation (its label or derived id).
    pub step_id: Option<String>,
    pub applet: String,
    pub kind: ExecutionKind,
    pub outcome: Option<String>,
    pub status: Option<i32>,
    pub signal: Option<i32>,
    pub effect_certainty: EffectCertainty,
    pub stdout_captured: bool,
    pub stdout_bytes: usize,
    pub stderr_captured: bool,
    pub stderr_bytes: usize,
    pub stages: Vec<StageMetadata>,
    /// Number of pipeline stages omitted by the per-run metadata bound.
    pub stages_dropped: usize,
}

/// The fields one execution record is projected from.
struct ExecutionFields<'a> {
    line: usize,
    applet: String,
    kind: ExecutionKind,
    outcome: Option<&'a str>,
    status: Option<i32>,
    signal: Option<i32>,
    effect_certainty: EffectCertainty,
    stdout: Option<&'a [u8]>,
    stderr: Option<&'a [u8]>,
    source_stages: &'a [StageResult],
    stage_limit: usize,
}

impl ExecutionRecord {
    pub fn from_result(line: usize, applet: impl Into<String>, result: &ExecutionResult) -> Self {
        Self::from_result_with_stage_limit(line, applet, result, MAX_EXECUTION_STAGES)
    }

    fn from_result_with_stage_limit(
        line: usize,
        applet: impl Into<String>,
        result: &ExecutionResult,
        stage_limit: usize,
    ) -> Self {
        Self::from_fields(ExecutionFields {
            line,
            applet: applet.into(),
            kind: result.kind,
            outcome: result.outcome.as_deref(),
            status: result.status,
            signal: result.signal,
            effect_certainty: result.effect_certainty,
            stdout: result.stdout.as_deref(),
            stderr: result.stderr.as_deref(),
            source_stages: &result.stages,
            stage_limit,
        })
    }

    /// Project the metadata available at a completed invocation boundary
    /// without first owning copies of its captured output buffers.
    pub fn from_outcome(
        line: usize,
        applet: impl Into<String>,
        outcome: &Outcome,
        stdout: Option<&[u8]>,
        stderr: Option<&[u8]>,
        stages: &[StageResult],
    ) -> Self {
        Self::from_outcome_with_stage_limit(
            line,
            applet,
            outcome,
            stdout,
            stderr,
            stages,
            MAX_EXECUTION_STAGES,
        )
    }

    fn from_outcome_with_stage_limit(
        line: usize,
        applet: impl Into<String>,
        outcome: &Outcome,
        stdout: Option<&[u8]>,
        stderr: Option<&[u8]>,
        stages: &[StageResult],
        stage_limit: usize,
    ) -> Self {
        let effect_certainty = combine_effect_certainty(
            std::iter::once(outcome.effect_certainty)
                .chain(stages.iter().map(|stage| stage.effect_certainty)),
        );
        Self::from_fields(ExecutionFields {
            line,
            applet: applet.into(),
            kind: ExecutionKind::from_outcome(outcome.kind),
            outcome: Some(&outcome.name),
            status: Some(outcome.status),
            signal: None,
            effect_certainty,
            stdout,
            stderr,
            source_stages: stages,
            stage_limit,
        })
    }

    fn from_fields(fields: ExecutionFields<'_>) -> Self {
        let ExecutionFields {
            line,
            applet,
            kind,
            outcome,
            status,
            signal,
            effect_certainty,
            stdout,
            stderr,
            source_stages,
            stage_limit,
        } = fields;
        let stage_count = source_stages.len();
        let retained_stage_count = stage_count.min(stage_limit);
        let prefix_count = retained_stage_count.saturating_sub(1);
        let last_index = stage_count.checked_sub(1);
        let stages = source_stages
            .iter()
            .enumerate()
            .filter(|(index, _)| {
                *index < prefix_count || (retained_stage_count > 0 && Some(*index) == last_index)
            })
            .map(|(index, stage)| StageMetadata::from_stage(index, stage))
            .collect();
        Self {
            line,
            step_id: super::current_step_id().map(|id| id.to_string()),
            applet,
            kind,
            outcome: outcome.map(str::to_owned),
            status,
            signal,
            effect_certainty,
            stdout_captured: stdout.is_some(),
            stdout_bytes: stdout.map_or(0, <[u8]>::len),
            stderr_captured: stderr.is_some(),
            stderr_bytes: stderr.map_or(0, <[u8]>::len),
            stages,
            stages_dropped: stage_count - retained_stage_count,
        }
    }

    pub fn to_value(&self) -> Value {
        let mut fields = BTreeMap::new();
        fields.insert("line".into(), Value::Integer(self.line as i64));
        fields.insert("step_id".into(), optional_text(self.step_id.as_deref()));
        fields.insert("applet".into(), Value::String(self.applet.clone()));
        fields.insert("kind".into(), Value::String(self.kind.as_str().into()));
        fields.insert("outcome".into(), optional_text(self.outcome.as_deref()));
        fields.insert("status".into(), optional_integer(self.status));
        fields.insert("signal".into(), optional_integer(self.signal));
        fields.insert(
            "code".into(),
            optional_text(self.status.and_then(exit_status_code)),
        );
        fields.insert(
            "signal_name".into(),
            optional_text(self.signal.and_then(signal_name)),
        );
        fields.insert(
            "effect_certainty".into(),
            Value::String(self.effect_certainty.as_str().into()),
        );
        fields.insert("stdout_captured".into(), Value::Bool(self.stdout_captured));
        fields.insert(
            "stdout_bytes".into(),
            Value::Integer(self.stdout_bytes as i64),
        );
        fields.insert("stderr_captured".into(), Value::Bool(self.stderr_captured));
        fields.insert(
            "stderr_bytes".into(),
            Value::Integer(self.stderr_bytes as i64),
        );
        fields.insert(
            "stages".into(),
            Value::List(self.stages.iter().map(StageMetadata::to_value).collect()),
        );
        fields.insert(
            "stages_dropped".into(),
            Value::Integer(self.stages_dropped as i64),
        );
        Value::Record(fields)
    }
}

pub const MAX_EXECUTION_RECORDS: usize = 256;
pub const MAX_EXECUTION_STAGES: usize = 4096;

/// Retain a bounded execution history without copying captured byte buffers.
/// Callers can expose `executions` and the drop counters additively while
/// keeping ordinary workflow stdout unchanged.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExecutionHistory {
    pub executions: Vec<ExecutionRecord>,
    pub dropped_executions: usize,
    pub dropped_stages: usize,
}

impl ExecutionHistory {
    pub fn push(&mut self, line: usize, applet: impl Into<String>, result: &ExecutionResult) {
        if self.executions.len() >= MAX_EXECUTION_RECORDS {
            self.dropped_executions = self.dropped_executions.saturating_add(1);
            self.dropped_stages = self.dropped_stages.saturating_add(result.stages.len());
            return;
        }

        let retained_stages: usize = self.executions.iter().map(|item| item.stages.len()).sum();
        let remaining = MAX_EXECUTION_STAGES.saturating_sub(retained_stages);
        let record = ExecutionRecord::from_result_with_stage_limit(line, applet, result, remaining);
        self.dropped_stages = self.dropped_stages.saturating_add(record.stages_dropped);
        self.executions.push(record);
    }

    /// Retain metadata for a completed invocation directly from borrowed
    /// captures. Returns the stored record when it also matches the normal
    /// per-invocation stage projection, so a requested trace can reuse it.
    pub fn push_outcome(
        &mut self,
        line: usize,
        applet: impl Into<String>,
        outcome: &Outcome,
        stdout: Option<&[u8]>,
        stderr: Option<&[u8]>,
        stages: &[StageResult],
    ) -> Option<&ExecutionRecord> {
        if self.executions.len() >= MAX_EXECUTION_RECORDS {
            self.dropped_executions = self.dropped_executions.saturating_add(1);
            self.dropped_stages = self.dropped_stages.saturating_add(stages.len());
            return None;
        }

        let retained_stages: usize = self.executions.iter().map(|item| item.stages.len()).sum();
        let remaining = MAX_EXECUTION_STAGES.saturating_sub(retained_stages);
        let trace_stages = stages.len().min(MAX_EXECUTION_STAGES);
        let record = ExecutionRecord::from_outcome_with_stage_limit(
            line, applet, outcome, stdout, stderr, stages, remaining,
        );
        self.dropped_stages = self.dropped_stages.saturating_add(record.stages_dropped);
        self.executions.push(record);
        (remaining >= trace_stages).then(|| self.executions.last().expect("record was just pushed"))
    }

    pub fn to_value(&self) -> Value {
        let mut fields = BTreeMap::new();
        fields.insert(
            "executions".into(),
            Value::List(
                self.executions
                    .iter()
                    .map(ExecutionRecord::to_value)
                    .collect(),
            ),
        );
        fields.insert(
            "dropped_executions".into(),
            Value::Integer(self.dropped_executions as i64),
        );
        fields.insert(
            "dropped_stages".into(),
            Value::Integer(self.dropped_stages as i64),
        );
        Value::Record(fields)
    }
}

/// Complete applet result available to explicit source-level recovery.
#[derive(Debug, Clone, PartialEq)]
pub struct ExecutionResult {
    pub kind: ExecutionKind,
    pub outcome: Option<String>,
    /// Only populated when the backend returned an actual process/app-result
    /// status. Timeouts, signals, launch errors and transport errors have none.
    pub status: Option<i32>,
    pub signal: Option<i32>,
    /// Captured terminal stdout. `None` means it was not retained.
    pub stdout: Option<Vec<u8>>,
    /// Decoded typed output when its schema accepted the successful response.
    pub value: Option<Value>,
    pub stderr: Option<Vec<u8>>,
    pub stages: Vec<StageResult>,
    pub message: Option<String>,
    pub effect_certainty: EffectCertainty,
    /// Set only by the runtime's own capture-limit check on an
    /// `ExecutionKind::OutputLimit` failure; `None` for every other result,
    /// including limit failures classified after a completed response.
    pub output_limit_scope: Option<OutputLimitScope>,
}

impl ExecutionResult {
    pub fn from_outcome(
        outcome: Outcome,
        stdout: Option<Vec<u8>>,
        stderr: Option<Vec<u8>>,
        value: Option<Value>,
        stages: Vec<StageResult>,
    ) -> Self {
        let effect_certainty = combine_effect_certainty(
            std::iter::once(outcome.effect_certainty)
                .chain(stages.iter().map(|stage| stage.effect_certainty)),
        );
        Self {
            kind: ExecutionKind::from_outcome(outcome.kind),
            outcome: Some(outcome.name),
            status: Some(outcome.status),
            signal: None,
            stdout,
            value,
            stderr,
            stages,
            message: None,
            effect_certainty,
            output_limit_scope: None,
        }
    }

    pub fn runtime_failure(
        kind: ExecutionKind,
        message: impl Into<String>,
        effect_certainty: EffectCertainty,
    ) -> Self {
        Self {
            kind,
            outcome: None,
            status: None,
            signal: None,
            stdout: None,
            value: None,
            stderr: None,
            stages: Vec::new(),
            message: Some(message.into()),
            effect_certainty,
            output_limit_scope: None,
        }
    }

    pub fn to_value(&self) -> Value {
        let mut fields = BTreeMap::new();
        fields.insert("kind".into(), Value::String(self.kind.as_str().into()));
        fields.insert("outcome".into(), optional_text(self.outcome.as_deref()));
        fields.insert("status".into(), optional_integer(self.status));
        fields.insert("signal".into(), optional_integer(self.signal));
        fields.insert(
            "code".into(),
            optional_text(self.status.and_then(exit_status_code)),
        );
        fields.insert(
            "signal_name".into(),
            optional_text(self.signal.and_then(signal_name)),
        );
        fields.insert(
            "stdout".into(),
            self.stdout
                .as_deref()
                .map(bytes_value)
                .unwrap_or_else(|| Value::List(Vec::new())),
        );
        fields.insert("stdout_captured".into(), Value::Bool(self.stdout.is_some()));
        fields.insert("value".into(), self.value.clone().unwrap_or(Value::Null));
        fields.insert("value_captured".into(), Value::Bool(self.value.is_some()));
        fields.insert(
            "stderr".into(),
            self.stderr
                .as_deref()
                .map(bytes_value)
                .unwrap_or_else(|| Value::List(Vec::new())),
        );
        fields.insert("stderr_captured".into(), Value::Bool(self.stderr.is_some()));
        fields.insert(
            "stages".into(),
            Value::List(self.stages.iter().map(StageResult::to_value).collect()),
        );
        fields.insert("message".into(), optional_text(self.message.as_deref()));
        fields.insert(
            "effect_certainty".into(),
            Value::String(self.effect_certainty.as_str().into()),
        );
        insert_io_fields(&mut fields, None);
        insert_http_fields(&mut fields, None);
        Value::Record(fields)
    }

    /// Build a source-visible execution record. Unlike the bounded run
    /// history and trace projection, this explicit binding includes captured
    /// terminal bytes and a decoded value when one was requested. Stage
    /// metadata remains bounded by `MAX_EXECUTION_STAGES`.
    pub fn to_source_value(&self, line: usize, applet: impl Into<String>) -> Value {
        let Value::Record(mut fields) = ExecutionRecord::from_result(line, applet, self).to_value()
        else {
            unreachable!("execution metadata projection is a record")
        };
        fields.insert(
            "stdout".into(),
            self.stdout
                .as_deref()
                .map(bytes_value)
                .unwrap_or_else(|| Value::List(Vec::new())),
        );
        fields.insert("value".into(), self.value.clone().unwrap_or(Value::Null));
        fields.insert("value_captured".into(), Value::Bool(self.value.is_some()));
        fields.insert(
            "stderr".into(),
            self.stderr
                .as_deref()
                .map(bytes_value)
                .unwrap_or_else(|| Value::List(Vec::new())),
        );
        fields.insert("message".into(), optional_text(self.message.as_deref()));
        Value::Record(fields)
    }

    /// Return the source line most closely associated with this result:
    /// the last started failing stage, else the last started stage, else the
    /// final recorded stage.
    pub fn step_line(&self) -> Option<usize> {
        self.stages
            .iter()
            .rev()
            .find(|stage| {
                stage.state != StageState::NotStarted
                    && stage.kind.is_some_and(ExecutionKind::is_error)
            })
            .or_else(|| {
                self.stages
                    .iter()
                    .rev()
                    .find(|stage| stage.state != StageState::NotStarted)
            })
            .or_else(|| self.stages.last())
            .map(|stage| stage.line)
    }

    /// Whether this result is conservatively safe to retry without an explicit
    /// uncertain-effect override.
    pub fn is_retryable(&self) -> bool {
        self.kind.is_potentially_retryable() && self.effect_certainty != EffectCertainty::Uncertain
    }

    /// Build a structured [`ErrorEnvelope`] from this execution result.
    pub fn error_envelope(&self, line: Option<usize>) -> ErrorEnvelope {
        build_error_envelope(self, None, None, line, Vec::new())
    }
}

/// Typed error wrapper used by backend adapters that know why an invocation
/// failed. It carries no implied status code.
#[derive(Debug, Clone)]
pub struct ExecutionFailure {
    pub result: ExecutionResult,
    /// The I/O error behind a launch failure, when one was observed. It is kept
    /// beside the result, not inside it, so the result's shape stays unchanged.
    pub(crate) io: Option<IoErrorDetail>,
    /// Milliseconds from spawn to reap for a timeout outcome (issue #310). Unset otherwise.
    pub(crate) elapsed_ms: Option<u64>,
    /// Declared/effective timeout policy details for a timeout outcome (issue #310).
    /// Kept beside the result like `io` and `elapsed_ms`.
    pub(crate) timeout: Option<TimeoutDetail>,
    /// Structured HTTP error metadata when a failure came from an HTTP response
    /// (issue #238). Kept beside the result like `io` and `elapsed_ms`.
    pub(crate) http: Option<crate::contracts::HttpErrorInfo>,
}

impl ExecutionFailure {
    pub fn new(result: ExecutionResult) -> Self {
        Self {
            result,
            io: None,
            elapsed_ms: None,
            timeout: None,
            http: None,
        }
    }

    pub fn error_value(&self) -> Value {
        let mut value = self.result.to_value();
        if let Value::Record(fields) = &mut value {
            insert_io_fields(fields, self.io);
            insert_http_fields(fields, self.http);
            insert_elapsed_field(fields, self.elapsed_ms);
            insert_timeout_fields(fields, self.timeout);
        }
        value
    }

    /// Build a structured [`ErrorEnvelope`] including attached I/O and HTTP metadata.
    pub fn error_envelope(&self) -> ErrorEnvelope {
        build_error_envelope(&self.result, self.io, self.http, None, Vec::new())
    }
}

/// Timeout policy metadata surfaced on a timeout failure record (issue #310).
/// Kept beside `ExecutionResult` so non-timeout records keep their exact shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct TimeoutDetail {
    pub(crate) timeout_ms: Option<u64>,
    pub(crate) kill_after_ms: Option<u64>,
    pub(crate) timeout_signal: Option<crate::ast::TimeoutSignal>,
}

impl TimeoutDetail {
    pub(crate) const fn is_empty(self) -> bool {
        self.timeout_ms.is_none() && self.kill_after_ms.is_none() && self.timeout_signal.is_none()
    }
}

/// Record the spawn-to-reap time on a timeout failure (issue #310). Other errors pass through.
pub(crate) fn attach_timeout_elapsed(mut error: anyhow::Error, started: Instant) -> anyhow::Error {
    attach_timeout_elapsed_in_place(&mut error, started);
    error
}

fn attach_timeout_elapsed_in_place(error: &mut anyhow::Error, started: Instant) {
    if let Some(failure) = error.downcast_mut::<ExecutionFailure>() {
        if failure.result.kind == ExecutionKind::Timeout {
            failure.elapsed_ms =
                Some(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX));
        }
        return;
    }
    if let Some(wrapper) = error.downcast_mut::<super::AppletInvocationError>() {
        attach_timeout_elapsed_in_place(&mut wrapper.source, started);
    }
}

/// Add `elapsed_ms` to a timeout record. Records of other failures keep their shape.
fn insert_elapsed_field(fields: &mut BTreeMap<String, Value>, elapsed_ms: Option<u64>) {
    if let Some(elapsed_ms) = elapsed_ms {
        fields.insert(
            "elapsed_ms".into(),
            Value::Integer(i64::try_from(elapsed_ms).unwrap_or(i64::MAX)),
        );
    }
}

/// Add `timeout_ms`, `kill_after_ms`, and `timeout_signal` to a timeout record when set.
fn insert_timeout_fields(fields: &mut BTreeMap<String, Value>, timeout: Option<TimeoutDetail>) {
    let Some(detail) = timeout else {
        return;
    };
    if let Some(timeout_ms) = detail.timeout_ms {
        fields.insert(
            "timeout_ms".into(),
            Value::Integer(i64::try_from(timeout_ms).unwrap_or(i64::MAX)),
        );
    }
    if let Some(kill_after_ms) = detail.kill_after_ms {
        fields.insert(
            "kill_after_ms".into(),
            Value::Integer(i64::try_from(kill_after_ms).unwrap_or(i64::MAX)),
        );
    }
    if let Some(signal) = detail.timeout_signal {
        fields.insert(
            "timeout_signal".into(),
            Value::String(signal.as_str().into()),
        );
    }
}

/// The I/O error behind a launch or file failure: its kind and raw OS error number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct IoErrorDetail {
    pub(crate) kind: std::io::ErrorKind,
    pub(crate) os_error: Option<i32>,
}

impl IoErrorDetail {
    pub(crate) fn from_io(error: &std::io::Error) -> Self {
        Self {
            kind: error.kind(),
            os_error: error.raw_os_error(),
        }
    }
}

/// Adds the two I/O error fields to a failure record. `os_error` is the raw
/// platform number: errno on Unix, a Win32 error code on Windows, so it differs
/// between platforms. `errno_name` is the portable name, derived from the kind
/// through `errno_name_for_kind`, and is null when the kind is ambiguous. Both
/// are null when the record has no I/O error, including every successful result.
fn insert_io_fields(fields: &mut BTreeMap<String, Value>, io: Option<IoErrorDetail>) {
    fields.insert(
        "errno_name".into(),
        optional_text(io.and_then(|io| errno_name_for_kind(io.kind))),
    );
    fields.insert(
        "os_error".into(),
        optional_integer(io.and_then(|io| io.os_error)),
    );
}

/// Adds structured HTTP error fields to a failure record (issue #238).
/// `http_status` is the numeric status code, `http_class` is `redirect`,
/// `client_error`, or `server_error`, and `code` is set to the symbolic HTTP
/// code (e.g. `http_not_found`, `http_rate_limited`, `http_server_error`) when
/// no exit-status `code` is already present.
fn insert_http_fields(
    fields: &mut BTreeMap<String, Value>,
    http: Option<crate::contracts::HttpErrorInfo>,
) {
    fields.insert(
        "http_status".into(),
        optional_integer(http.map(|info| i32::from(info.status))),
    );
    fields.insert(
        "http_class".into(),
        optional_text(http.and_then(|info| info.class)),
    );
    if let Some(code) = http.and_then(|info| info.code) {
        if matches!(fields.get("code"), None | Some(Value::Null)) {
            fields.insert("code".into(), Value::String(code.to_owned()));
        }
    }
}

/// The structured HTTP error metadata of a runtime error, looking through an
/// applet invocation wrapper.
fn http_error_for_error(error: &anyhow::Error) -> Option<crate::contracts::HttpErrorInfo> {
    if let Some(error) = error.downcast_ref::<super::AppletInvocationError>() {
        return http_error_for_error(&error.source);
    }
    if let Some(failure) = error.downcast_ref::<ExecutionFailure>() {
        return failure.http;
    }
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(error) = error.downcast_ref::<crate::contracts::RemoteError>() {
        return error.http_error();
    }
    #[cfg(all(feature = "model", not(target_arch = "wasm32")))]
    if let Some(info) = crate::models::http_error(error) {
        return Some(info);
    }
    None
}

/// The I/O detail of a runtime error, looking through an applet invocation wrapper.
fn io_detail_for_error(error: &anyhow::Error) -> Option<IoErrorDetail> {
    if let Some(failure) = error.downcast_ref::<ExecutionFailure>() {
        return failure.io;
    }
    if let Some(error) = error.downcast_ref::<super::AppletInvocationError>() {
        return io_detail_for_error(&error.source);
    }
    error
        .downcast_ref::<std::io::Error>()
        .map(IoErrorDetail::from_io)
}

/// Classify a rejected successful response while retaining the actual
/// completed status and any bytes already captured from its stage.
pub fn contract_decode_failure(
    error: &anyhow::Error,
    outcome: Outcome,
    stdout: Option<Vec<u8>>,
    stderr: Option<Vec<u8>>,
    stages: Vec<StageResult>,
) -> ExecutionFailure {
    output_decode_failure(error, Some(outcome), stdout, stderr, stages)
}

/// Classify a boundary that rejected bytes after a backend returned a valid
/// completed status. Unlike a native streaming cap, this case retains the
/// actual response status and declared outcome.
pub fn completed_output_limit_failure(
    message: impl Into<String>,
    outcome: Outcome,
    line: usize,
    applet: impl Into<String>,
    stdout: Option<Vec<u8>>,
    stderr: Option<Vec<u8>>,
) -> ExecutionFailure {
    let mut result = ExecutionResult::from_outcome(
        outcome.clone(),
        stdout,
        stderr.clone(),
        None,
        vec![StageResult::exited(
            line,
            applet,
            outcome.status,
            outcome,
            stderr,
        )],
    );
    result.kind = ExecutionKind::OutputLimit;
    result.message = Some(message.into());
    ExecutionFailure::new(result)
}

/// Classify any rejected output boundary, including legacy UTF-8 binding,
/// while retaining an optional actual status/outcome and all captured data.
pub fn output_decode_failure(
    error: &anyhow::Error,
    outcome: Option<Outcome>,
    stdout: Option<Vec<u8>>,
    stderr: Option<Vec<u8>>,
    stages: Vec<StageResult>,
) -> ExecutionFailure {
    let mut result = if let Some(outcome) = outcome {
        ExecutionResult::from_outcome(outcome, stdout, stderr, None, stages)
    } else {
        ExecutionResult::runtime_failure(
            ExecutionKind::ContractDecodeError,
            format!("{error:#}"),
            EffectCertainty::Uncertain,
        )
    };
    result.kind = ExecutionKind::ContractDecodeError;
    // A response that cannot be decoded does not establish whether the
    // applet's declared effect completed as intended.
    result.effect_certainty = EffectCertainty::Uncertain;
    result.message = Some(format!("{error:#}"));
    ExecutionFailure::new(result)
}

impl fmt::Display for ExecutionFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(message) = &self.result.message {
            formatter.write_str(message)
        } else {
            formatter.write_str(self.result.kind.as_str())
        }
    }
}

impl std::error::Error for ExecutionFailure {}

/// The typed execution failure attached to a runtime error, looking through an
/// applet invocation wrapper.
fn execution_failure_for_error(error: &anyhow::Error) -> Option<&ExecutionFailure> {
    if let Some(failure) = error.downcast_ref::<ExecutionFailure>() {
        return Some(failure);
    }
    if let Some(wrapper) = error.downcast_ref::<super::AppletInvocationError>() {
        return execution_failure_for_error(&wrapper.source);
    }
    None
}

/// The typed task-group failure attached to a runtime error, looking through an
/// applet invocation wrapper.
fn task_group_failure_for_error(error: &anyhow::Error) -> Option<&super::tasks::TaskGroupFailure> {
    if let Some(failure) = error.downcast_ref::<super::tasks::TaskGroupFailure>() {
        return Some(failure);
    }
    if let Some(wrapper) = error.downcast_ref::<super::AppletInvocationError>() {
        return task_group_failure_for_error(&wrapper.source);
    }
    None
}

fn resolve_envelope_code(
    result: &ExecutionResult,
    io: Option<IoErrorDetail>,
    http: Option<crate::contracts::HttpErrorInfo>,
) -> String {
    if let Some(code) = result.status.and_then(exit_status_code) {
        return code.to_owned();
    }
    if let Some(code) = http.and_then(|info| info.code) {
        return code.to_owned();
    }
    if result.kind == ExecutionKind::Timeout {
        return result.kind.default_code().to_owned();
    }
    if let Some(name) = io.and_then(|detail| errno_name_for_kind(detail.kind)) {
        return name.to_owned();
    }
    if let Some(name) = result.signal.and_then(signal_name) {
        return name.to_owned();
    }
    result.kind.default_code().to_owned()
}

fn build_error_envelope(
    result: &ExecutionResult,
    io: Option<IoErrorDetail>,
    http: Option<crate::contracts::HttpErrorInfo>,
    line_override: Option<usize>,
    chain: Vec<String>,
) -> ErrorEnvelope {
    let message = result
        .message
        .as_deref()
        .filter(|text| !text.is_empty())
        .or_else(|| chain.first().map(String::as_str))
        .unwrap_or_else(|| result.kind.as_str())
        .to_owned();
    let chain = if chain.is_empty() {
        vec![message.clone()]
    } else {
        chain
    };
    ErrorEnvelope {
        kind: result.kind,
        category: result.kind.category(),
        code: resolve_envelope_code(result, io, http),
        retryable: result.is_retryable(),
        effect_certainty: result.effect_certainty,
        step_line: line_override.or_else(|| result.step_line()),
        exit_status: result.status,
        signal: result.signal,
        signal_name: result.signal.and_then(signal_name).map(str::to_owned),
        errno_name: io
            .and_then(|detail| errno_name_for_kind(detail.kind))
            .map(str::to_owned),
        os_error: io.and_then(|detail| detail.os_error),
        http_status: http.map(|info| info.status),
        http_class: http.and_then(|info| info.class).map(str::to_owned),
        outcome: result.outcome.clone(),
        message,
        chain,
    }
}

/// Collect the deduplicated cause messages from a runtime error chain,
/// skipping redundant [`AppletInvocationError`] wrapper frames whose `Display`
/// already renders the full inner chain.
pub fn error_chain_messages(error: &anyhow::Error) -> Vec<String> {
    let mut messages = Vec::new();
    for cause in error.chain() {
        if cause.is::<super::AppletInvocationError>() {
            continue;
        }
        let text = cause.to_string();
        if text.is_empty() || messages.last().is_some_and(|prev| prev == &text) {
            continue;
        }
        messages.push(text);
    }
    if messages.is_empty() {
        let fallback = format!("{error:#}");
        if !fallback.is_empty() {
            messages.push(fallback);
        }
    }
    messages
}

/// Format a runtime error chain into a single non-redundant diagnostic string.
pub fn format_error_chain(error: &anyhow::Error) -> String {
    error_chain_messages(error).join(": ")
}

/// Build a structured [`ErrorEnvelope`] for any runtime error.
pub fn error_envelope(error: &anyhow::Error) -> ErrorEnvelope {
    let result = result_for_error(error);
    let io = io_detail_for_error(error);
    let http = http_error_for_error(error);
    let chain = error_chain_messages(error);
    build_error_envelope(&result, io, http, None, chain)
}

/// Convert a runtime error into the stable value exposed by `catch`.
/// Unrecognized errors are conservative: the effect may have happened.
/// A caught task-group failure also carries a `task_group` record with its
/// failed task, outcome, uncertainty and redacted partial results.
pub fn error_value(error: &anyhow::Error) -> Value {
    let mut value = result_for_error(error).to_value();
    if let Value::Record(fields) = &mut value {
        insert_io_fields(fields, io_detail_for_error(error));
        insert_http_fields(fields, http_error_for_error(error));
        let failure = execution_failure_for_error(error);
        insert_elapsed_field(fields, failure.and_then(|item| item.elapsed_ms));
        insert_timeout_fields(fields, failure.and_then(|item| item.timeout));
    }
    if let (Value::Record(fields), Some(failure)) =
        (&mut value, task_group_failure_for_error(error))
    {
        fields.insert("task_group".into(), task_group_value(failure));
    }
    value
}

/// Structured task-group metadata for `catch`. The partial results and message
/// were redacted when the group failure was built.
fn task_group_value(failure: &super::tasks::TaskGroupFailure) -> Value {
    let mode = match failure.mode {
        crate::ast::TaskGroupMode::Join => "join",
        crate::ast::TaskGroupMode::Race => "race",
    };
    let mut fields = BTreeMap::new();
    fields.insert("mode".into(), Value::String(mode.into()));
    fields.insert(
        "failed_task".into(),
        Value::String(failure.failed_task.clone()),
    );
    fields.insert(
        "outcome".into(),
        optional_text(
            failure
                .outcome
                .as_ref()
                .map(|outcome| outcome.name.as_str()),
        ),
    );
    fields.insert(
        "status".into(),
        optional_integer(failure.outcome.as_ref().map(|outcome| outcome.status)),
    );
    fields.insert("uncertain".into(), Value::Bool(failure.uncertain));
    fields.insert(
        "launched_processes".into(),
        Value::Integer(i64::try_from(failure.launched_processes).unwrap_or(i64::MAX)),
    );
    fields.insert(
        "partial_results_schema_version".into(),
        optional_integer(failure.partial_results_schema_version.map(i32::from)),
    );
    fields.insert("partial_results".into(), failure.partial_results.clone());
    Value::Record(fields)
}

/// Preserve the typed execution metadata carried by a runtime error.
pub(crate) fn result_for_error(error: &anyhow::Error) -> ExecutionResult {
    if let Some(failure) = error.downcast_ref::<ExecutionFailure>() {
        let mut result = failure.result.clone();
        if let Some(context) = error.downcast_ref::<FinallyUnwindContext>() {
            retain_unwind_context(&mut result, context);
        }
        return result;
    }
    if let Some(error) = error.downcast_ref::<super::AppletInvocationError>() {
        return result_for_error(&error.source);
    }

    if let Some(job) = error.downcast_ref::<super::jobs::JobSpawnFailure>() {
        let mut result = job.result.clone();
        if let Some(context) = error.downcast_ref::<FinallyUnwindContext>() {
            retain_unwind_context(&mut result, context);
        }
        return result;
    }

    if let Some(failure) = error.downcast_ref::<super::tasks::TaskGroupFailure>() {
        let mut result = task_group_failure_result(failure);
        if let Some(context) = error.downcast_ref::<FinallyUnwindContext>() {
            retain_unwind_context(&mut result, context);
        }
        return result;
    }

    if let Some(command) = error.downcast_ref::<super::CommandFailed>() {
        let mut result = command_failure_result(command);
        if let Some(context) = error.downcast_ref::<FinallyUnwindContext>() {
            retain_unwind_context(&mut result, context);
        }
        return result;
    }

    if let Some(timed_out) = error.downcast_ref::<super::CommandTimedOut>() {
        let unwind = error.downcast_ref::<FinallyUnwindContext>();
        let mut result = ExecutionResult::runtime_failure(
            ExecutionKind::Timeout,
            if unwind.is_some() {
                timed_out.to_string()
            } else {
                error.to_string()
            },
            // A bare runtime deadline can occur after earlier steps have
            // completed, so only a backend that knows no work began may
            // claim NotStarted.
            EffectCertainty::Uncertain,
        );
        if let Some(context) = unwind {
            retain_unwind_context(&mut result, context);
        }
        return result;
    }

    if let Some(budget) = error.downcast_ref::<super::control_flow::CleanupBudgetExceeded>() {
        let mut result = ExecutionResult::runtime_failure(
            ExecutionKind::CapacityError,
            budget.to_string(),
            EffectCertainty::Uncertain,
        );
        if let Some(context) = error.downcast_ref::<FinallyUnwindContext>() {
            retain_unwind_context(&mut result, context);
        }
        return result;
    }

    if error.downcast_ref::<std::io::Error>().is_some() {
        return ExecutionResult::runtime_failure(
            ExecutionKind::IoError,
            format!("{error:#}"),
            EffectCertainty::Uncertain,
        );
    }

    if let Some(worker) = error.downcast_ref::<super::worker_backend::WorkerError>() {
        let mut result = worker_error_result(worker, None);
        if let Some(context) = error.downcast_ref::<FinallyUnwindContext>() {
            retain_unwind_context(&mut result, context);
        }
        return result;
    }

    #[cfg(not(target_arch = "wasm32"))]
    if let Some(remote) = error.downcast_ref::<crate::contracts::RemoteError>() {
        let (kind, message) = remote_error_kind(remote);
        let mut result = ExecutionResult::runtime_failure(
            kind,
            message,
            remote_effect_certainty(remote.effect_certainty),
        );
        if let Some(context) = error.downcast_ref::<FinallyUnwindContext>() {
            retain_unwind_context(&mut result, context);
        }
        return result;
    }

    #[cfg(all(feature = "model", not(target_arch = "wasm32")))]
    if crate::models::http_error(error).is_some() {
        return ExecutionResult::runtime_failure(
            ExecutionKind::TransportError,
            crate::models::diagnostic(error),
            EffectCertainty::Uncertain,
        );
    }

    ExecutionResult::runtime_failure(
        ExecutionKind::UnknownError,
        error.to_string(),
        EffectCertainty::Uncertain,
    )
}

/// Classify a failed task group by its failed task's declared outcome. Without
/// an outcome, or when any sibling may have acted, the effect stays uncertain.
fn task_group_failure_result(failure: &super::tasks::TaskGroupFailure) -> ExecutionResult {
    let (kind, certainty) = match &failure.outcome {
        Some(outcome) => (
            ExecutionKind::from_outcome(outcome.kind),
            outcome.effect_certainty,
        ),
        None => (ExecutionKind::UnknownError, EffectCertainty::Uncertain),
    };
    let effect_certainty = if failure.uncertain {
        EffectCertainty::Uncertain
    } else {
        certainty
    };
    let mut result = ExecutionResult::runtime_failure(kind, failure.to_string(), effect_certainty);
    result.outcome = failure.outcome.as_ref().map(|outcome| outcome.name.clone());
    result.status = failure.outcome.as_ref().map(|outcome| outcome.status);
    result
}

/// The typed output-limit scope carried by a runtime error, when the
/// runtime's own capture check produced the failure. Only typed error data
/// is consulted: formatted diagnostic text can contain untrusted child
/// stderr, so a child that prints a limit message never matches here.
pub(crate) fn output_limit_scope(error: &anyhow::Error) -> Option<OutputLimitScope> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<ExecutionFailure>())
        .filter(|failure| failure.result.kind == ExecutionKind::OutputLimit)
        .and_then(|failure| failure.result.output_limit_scope)
}

/// Convert a typed worker failure into an execution record, attaching the
/// applet's source location and declared outcome when the runtime has them.
pub(crate) fn worker_failure(
    error: &super::worker_backend::WorkerError,
    line: usize,
    applet: impl Into<String>,
    outcome: Option<Outcome>,
) -> ExecutionFailure {
    ExecutionFailure::new(worker_error_result(
        error,
        Some((line, applet.into(), outcome)),
    ))
}

/// Convert a remote invocation failure while preserving the transport's
/// explicit effect certainty. A missing response is represented by an
/// unknown/not-started stage; it never acquires a fabricated process status.
#[cfg(all(feature = "remote", not(target_arch = "wasm32")))]
pub(crate) fn remote_failure(
    error: &crate::contracts::RemoteError,
    line: usize,
    applet: impl Into<String>,
) -> ExecutionFailure {
    let (kind, message) = remote_error_kind(error);
    let certainty = remote_effect_certainty(error.effect_certainty);
    let stage = if certainty == EffectCertainty::NotStarted {
        StageResult::not_started(line, applet)
    } else {
        let mut stage = StageResult::unknown(line, applet);
        stage.kind = Some(kind);
        stage.effect_certainty = certainty;
        stage
    };
    let mut result = ExecutionResult::runtime_failure(kind, message, certainty);
    result.stages.push(stage);
    let mut failure = ExecutionFailure::new(result);
    failure.http = error.http_error();
    failure
}

fn worker_error_result(
    error: &super::worker_backend::WorkerError,
    stage_context: Option<(usize, String, Option<Outcome>)>,
) -> ExecutionResult {
    use super::worker_backend::WorkerErrorKind;
    let kind = match error.kind {
        WorkerErrorKind::Timeout => ExecutionKind::Timeout,
        WorkerErrorKind::Cancelled => ExecutionKind::Cancelled,
        WorkerErrorKind::SpawnError => ExecutionKind::SpawnError,
        WorkerErrorKind::TransportError => ExecutionKind::TransportError,
        WorkerErrorKind::ProtocolError => ExecutionKind::ContractDecodeError,
        WorkerErrorKind::OutputLimit => ExecutionKind::OutputLimit,
        WorkerErrorKind::IoError => ExecutionKind::IoError,
        WorkerErrorKind::UnknownError => ExecutionKind::UnknownError,
        WorkerErrorKind::CapacityError => ExecutionKind::CapacityError,
    };
    let stage_outcome = stage_context
        .as_ref()
        .and_then(|(_, _, outcome)| outcome.clone());
    let certainty = if error.uncertain_effect {
        EffectCertainty::Uncertain
    } else if let Some(outcome) = stage_outcome.as_ref() {
        outcome.effect_certainty
    } else if error.completed_status.is_some() {
        // Without a manifest, the known response is the strongest available
        // fact. The applet adapter supplies its declared certainty below.
        EffectCertainty::KnownResponse
    } else {
        EffectCertainty::NotStarted
    };
    let mut result = ExecutionResult::runtime_failure(kind, error.to_string(), certainty);
    result.status = error.completed_status;
    result.outcome = stage_outcome.as_ref().map(|outcome| outcome.name.clone());
    result.stdout = error.captured_stdout.clone();
    result.stderr = error.captured_stderr.clone();
    if let Some((line, applet, _)) = stage_context {
        let state = match error.completed_status {
            Some(_) => StageState::Exited,
            None if error.kind == WorkerErrorKind::SpawnError => StageState::SpawnFailed,
            None if certainty == EffectCertainty::NotStarted => StageState::NotStarted,
            None => StageState::Unknown,
        };
        result.stages.push(StageResult {
            line,
            applet,
            state,
            status: error.completed_status,
            signal: None,
            outcome: stage_outcome.as_ref().map(|outcome| outcome.name.clone()),
            kind: stage_outcome
                .as_ref()
                .map(|outcome| ExecutionKind::from_outcome(outcome.kind))
                .or(Some(kind)),
            effect_certainty: certainty,
            broken_pipe: false,
            stderr: error.captured_stderr.clone(),
        });
    }
    result
}

/// Read certainty directly from typed runtime failures. Unknown errors remain
/// conservative so orchestration layers never mistake missing metadata for a
/// safe-to-retry result.
pub fn effect_certainty(error: &anyhow::Error) -> EffectCertainty {
    if let Some(failure) = error.downcast_ref::<ExecutionFailure>() {
        return failure.result.effect_certainty;
    }
    if let Some(error) = error.downcast_ref::<super::AppletInvocationError>() {
        return effect_certainty(&error.source);
    }

    if let Some(error) = error.downcast_ref::<super::jobs::JobSpawnFailure>() {
        return error.result.effect_certainty;
    }
    if let Some(failure) = error.downcast_ref::<super::tasks::TaskGroupFailure>() {
        return task_group_failure_result(failure).effect_certainty;
    }
    if let Some(error) = error.downcast_ref::<super::CommandFailed>() {
        return command_failure_result(error).effect_certainty;
    }
    if error.downcast_ref::<super::CommandTimedOut>().is_some() {
        return EffectCertainty::Uncertain;
    }
    if let Some(error) = error.downcast_ref::<super::worker_backend::WorkerError>() {
        if error.uncertain_effect {
            EffectCertainty::Uncertain
        } else if error.completed_status.is_some() {
            EffectCertainty::KnownResponse
        } else {
            EffectCertainty::NotStarted
        }
    } else {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(error) = error.downcast_ref::<crate::contracts::RemoteError>() {
            return remote_effect_certainty(error.effect_certainty);
        }
        EffectCertainty::Uncertain
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn remote_effect_certainty(certainty: crate::contracts::EffectCertainty) -> EffectCertainty {
    match certainty {
        crate::contracts::EffectCertainty::NotStarted => EffectCertainty::NotStarted,
        crate::contracts::EffectCertainty::KnownResponse => EffectCertainty::KnownResponse,
        crate::contracts::EffectCertainty::Uncertain => EffectCertainty::Uncertain,
    }
}

/// Keep the earlier failure named by a `finally` context in the finalizer's
/// message. The finalizer's status and kind stay as they were.
fn retain_unwind_context(result: &mut ExecutionResult, context: &FinallyUnwindContext) {
    let finalizer = result.message.take().unwrap_or_default();
    result.message = Some(if finalizer.is_empty() {
        context.to_string()
    } else {
        format!("{context}; {finalizer}")
    });
}

fn command_failure_result(error: &super::CommandFailed) -> ExecutionResult {
    if let Some(status) = error.status.code() {
        let outcome = error.outcome.clone().unwrap_or(Outcome {
            status,
            name: format!("exit_{status}"),
            kind: OutcomeKind::Failure,
            effect_certainty: EffectCertainty::Uncertain,
        });
        let mut result = ExecutionResult::from_outcome(
            outcome.clone(),
            error.stdout.clone(),
            error.stderr.clone(),
            None,
            if error.stages.is_empty() {
                vec![StageResult::exited(
                    error.line,
                    error.operation.clone(),
                    status,
                    outcome,
                    error.stderr.clone(),
                )]
            } else {
                error.stages.clone()
            },
        );
        result.effect_certainty =
            combine_effect_certainty(result.stages.iter().map(|stage| stage.effect_certainty));
        result.message = Some(if error.diagnostic.is_empty() {
            error.to_string()
        } else {
            error.diagnostic.clone()
        });
        result
    } else {
        let signal = exit_signal(error.status);
        let exhausted = signal.and_then(resource_limit_signal);
        let terminal_input = error
            .stages
            .iter()
            .any(|stage| stage.kind == Some(ExecutionKind::TerminalInputRequired));
        let mut result = ExecutionResult::runtime_failure(
            if terminal_input {
                ExecutionKind::TerminalInputRequired
            } else if exhausted.is_some() {
                ExecutionKind::ResourceExhaust
            } else if signal.is_some() {
                ExecutionKind::Signaled
            } else {
                ExecutionKind::UnknownError
            },
            error.diagnostic.clone(),
            EffectCertainty::Uncertain,
        );
        result.signal = signal;
        result.stdout = error.stdout.clone();
        result.stderr = error.stderr.clone();
        if result.message.as_deref() == Some("") {
            result.message = Some(error.to_string());
        }
        result.stages = if error.stages.is_empty() {
            vec![match (signal, exhausted) {
                (Some(signal), Some(_)) => StageResult::resource_exhausted(
                    error.line,
                    error.operation.clone(),
                    Some(signal),
                    error.stderr.clone(),
                ),
                (Some(signal), None) => StageResult::signaled(
                    error.line,
                    error.operation.clone(),
                    Some(signal),
                    error.stderr.clone(),
                ),
                (None, _) => StageResult::unknown(error.line, error.operation.clone()),
            }]
        } else {
            error.stages.clone()
        };
        result
    }
}

fn combine_effect_certainty(
    certainties: impl IntoIterator<Item = EffectCertainty>,
) -> EffectCertainty {
    let mut saw_response = false;
    for certainty in certainties {
        match certainty {
            EffectCertainty::Uncertain => return EffectCertainty::Uncertain,
            EffectCertainty::KnownResponse => saw_response = true,
            EffectCertainty::NotStarted => {}
        }
    }
    if saw_response {
        EffectCertainty::KnownResponse
    } else {
        EffectCertainty::NotStarted
    }
}

#[cfg(unix)]
pub(crate) fn exit_signal(status: std::process::ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    status.signal()
}

#[cfg(not(unix))]
pub(crate) fn exit_signal(_status: std::process::ExitStatus) -> Option<i32> {
    None
}

/// Name the resource bound whose breach kills with `signal`, when the kernel
/// reports the breach as a signal at all. `SIGXCPU` past `RLIMIT_CPU` and
/// `SIGXFSZ` past `RLIMIT_FSIZE` are deterministic kernel kills; other
/// deaths under installed limits (address-space allocation failures,
/// `RLIMIT_NPROC` fork denials, the OOM killer's `SIGKILL`) keep their
/// natural classification because the status cannot attribute them.
#[cfg(unix)]
pub(crate) fn resource_limit_signal(signal: i32) -> Option<&'static str> {
    if signal == libc::SIGXCPU {
        Some("CPU time")
    } else if signal == libc::SIGXFSZ {
        Some("file size")
    } else {
        None
    }
}

#[cfg(not(unix))]
pub(crate) fn resource_limit_signal(_signal: i32) -> Option<&'static str> {
    None
}

#[cfg(not(target_arch = "wasm32"))]
fn remote_error_kind(error: &crate::contracts::RemoteError) -> (ExecutionKind, String) {
    use crate::contracts::RemoteErrorKind;
    let kind = match &error.kind {
        RemoteErrorKind::Cancelled => ExecutionKind::Cancelled,
        RemoteErrorKind::Timeout => ExecutionKind::Timeout,
        RemoteErrorKind::Transport
        | RemoteErrorKind::HttpStatus(_)
        | RemoteErrorKind::StreamClosed => ExecutionKind::TransportError,
        RemoteErrorKind::InvalidResponse
        | RemoteErrorKind::RequestIdMismatch
        | RemoteErrorKind::UnsupportedProtocolVersion(_)
        | RemoteErrorKind::InvalidStream => ExecutionKind::ContractDecodeError,
        RemoteErrorKind::ResponseTooLarge | RemoteErrorKind::StreamTooLarge => {
            ExecutionKind::OutputLimit
        }
        RemoteErrorKind::RequestTooLarge => ExecutionKind::CapacityError,
        _ => ExecutionKind::UnknownError,
    };
    (kind, error.to_string())
}

fn optional_integer(value: Option<i32>) -> Value {
    value
        .map(|value| Value::Integer(i64::from(value)))
        .unwrap_or(Value::Null)
}

fn optional_text(value: Option<&str>) -> Value {
    value
        .map(|value| Value::String(value.to_owned()))
        .unwrap_or(Value::Null)
}

fn bytes_value(bytes: &[u8]) -> Value {
    Value::List(
        bytes
            .iter()
            .map(|byte| Value::Integer(i64::from(*byte)))
            .collect(),
    )
}

pub use crate::contracts::exit_status_code;

/// POSIX signal name for a signal number of the platform this build runs on.
/// The numbers come from the libc constants, so they differ correctly between
/// Linux and macOS (SIGBUS, SIGUSR1, SIGCHLD and others). Windows has no
/// signals, so every number is unnamed there.
#[cfg(unix)]
pub fn signal_name(signal: i32) -> Option<&'static str> {
    const NAMES: &[(i32, &str)] = &[
        (libc::SIGHUP, "SIGHUP"),
        (libc::SIGINT, "SIGINT"),
        (libc::SIGQUIT, "SIGQUIT"),
        (libc::SIGILL, "SIGILL"),
        (libc::SIGTRAP, "SIGTRAP"),
        (libc::SIGABRT, "SIGABRT"),
        (libc::SIGBUS, "SIGBUS"),
        (libc::SIGFPE, "SIGFPE"),
        (libc::SIGKILL, "SIGKILL"),
        (libc::SIGUSR1, "SIGUSR1"),
        (libc::SIGSEGV, "SIGSEGV"),
        (libc::SIGUSR2, "SIGUSR2"),
        (libc::SIGPIPE, "SIGPIPE"),
        (libc::SIGALRM, "SIGALRM"),
        (libc::SIGTERM, "SIGTERM"),
        (libc::SIGCHLD, "SIGCHLD"),
        (libc::SIGCONT, "SIGCONT"),
        (libc::SIGSTOP, "SIGSTOP"),
        (libc::SIGTSTP, "SIGTSTP"),
        (libc::SIGTTIN, "SIGTTIN"),
        (libc::SIGTTOU, "SIGTTOU"),
        (libc::SIGURG, "SIGURG"),
        (libc::SIGXCPU, "SIGXCPU"),
        (libc::SIGXFSZ, "SIGXFSZ"),
        (libc::SIGVTALRM, "SIGVTALRM"),
        (libc::SIGPROF, "SIGPROF"),
        (libc::SIGWINCH, "SIGWINCH"),
        (libc::SIGSYS, "SIGSYS"),
    ];
    NAMES
        .iter()
        .find(|(number, _)| *number == signal)
        .map(|(_, name)| *name)
}

#[cfg(not(unix))]
pub fn signal_name(_signal: i32) -> Option<&'static str> {
    None
}

/// Detect common command invocations that may prompt on the controlling terminal
/// unless passed an explicit non-interactive flag (issue #524).
///
/// Returns actionable flag advice for runtime `SIGTTIN`/`SIGTTOU` diagnostics
/// and static `check`/`explain` lints, or `None` when the command is unrecognized
/// or already requests non-interactive mode.
pub fn detect_interactive_prompt_command(binary: &str, argv: &[&str]) -> Option<&'static str> {
    let program = binary.rsplit(['/', '\\']).next().unwrap_or(binary);
    match program {
        "sudo" => (!has_sudo_non_interactive(argv))
            .then_some("pass `-n` (`--non-interactive`) to `sudo`, or run it with `interactively`"),
        "ssh" => (!has_ssh_batch_mode("ssh", argv))
            .then_some("pass `-o BatchMode=yes` to `ssh`, or run it with `interactively`"),
        "scp" => (!has_ssh_batch_mode("scp", argv))
            .then_some("pass `-o BatchMode=yes` to `scp`, or run it with `interactively`"),
        "sftp" => (!has_ssh_batch_mode("sftp", argv))
            .then_some("pass `-o BatchMode=yes` to `sftp`, or run it with `interactively`"),
        "su" => (!has_su_non_interactive(argv)).then_some(
            "`su` prompts for a password on the terminal; run it with `interactively` or use `sudo -n`",
        ),
        _ => None,
    }
}

fn has_sudo_non_interactive(argv: &[&str]) -> bool {
    let mut index = 0;
    while index < argv.len() {
        let arg = argv[index];
        if arg == "--" {
            return false;
        }
        if arg == "--non-interactive" {
            return true;
        }
        if let Some(flags) = arg
            .strip_prefix('-')
            .filter(|rest| !rest.starts_with('-') && !rest.is_empty())
        {
            let mut chars = flags.chars().peekable();
            while let Some(ch) = chars.next() {
                if ch == 'n' {
                    return true;
                }
                if matches!(
                    ch,
                    'a' | 'C'
                        | 'c'
                        | 'D'
                        | 'd'
                        | 'g'
                        | 'h'
                        | 'p'
                        | 'R'
                        | 'r'
                        | 'T'
                        | 't'
                        | 'U'
                        | 'u'
                ) {
                    if chars.peek().is_none() {
                        index += 1;
                    }
                    break;
                }
            }
        }
        index += 1;
    }
    false
}

fn has_su_non_interactive(argv: &[&str]) -> bool {
    for &arg in argv {
        if arg == "--" {
            return false;
        }
        if arg == "--non-interactive" {
            return true;
        }
    }
    false
}

fn parse_batch_mode_option(option: &str) -> Option<bool> {
    let trimmed = option.trim();
    let (key, value) = trimmed
        .split_once('=')
        .or_else(|| trimmed.split_once(char::is_whitespace))?;
    if !key.trim().eq_ignore_ascii_case("batchmode") {
        return None;
    }
    let value = value.trim();
    if value.eq_ignore_ascii_case("yes") {
        Some(true)
    } else if value.eq_ignore_ascii_case("no") {
        Some(false)
    } else {
        None
    }
}

fn ssh_option_takes_value(program: &str, ch: char) -> bool {
    match program {
        "ssh" => matches!(
            ch,
            'B' | 'b'
                | 'c'
                | 'D'
                | 'E'
                | 'e'
                | 'F'
                | 'I'
                | 'i'
                | 'J'
                | 'L'
                | 'l'
                | 'm'
                | 'O'
                | 'o'
                | 'p'
                | 'Q'
                | 'R'
                | 'S'
                | 'W'
                | 'w'
        ),
        "scp" => matches!(ch, 'c' | 'F' | 'i' | 'J' | 'l' | 'o' | 'P' | 'S' | 'X'),
        "sftp" => matches!(
            ch,
            'B' | 'b' | 'c' | 'D' | 'F' | 'i' | 'J' | 'l' | 'o' | 'P' | 'R' | 'S' | 's' | 'X'
        ),
        _ => false,
    }
}

fn has_ssh_batch_mode(program: &str, argv: &[&str]) -> bool {
    // OpenSSH uses the first value obtained for each option (first-match-wins).
    let mut batch_mode: Option<bool> = None;
    let mut index = 0;
    while index < argv.len() {
        let arg = argv[index];
        if arg == "--" {
            break;
        }
        if let Some(flags) = arg
            .strip_prefix('-')
            .filter(|rest| !rest.starts_with('-') && !rest.is_empty())
        {
            let mut chars = flags.char_indices();
            while let Some((pos, ch)) = chars.next() {
                if ch == 'o' {
                    let rest = &flags[pos + ch.len_utf8()..];
                    let option = if !rest.is_empty() {
                        Some(rest)
                    } else {
                        index += 1;
                        argv.get(index).copied()
                    };
                    if let Some(parsed) = option.and_then(parse_batch_mode_option) {
                        batch_mode.get_or_insert(parsed);
                    }
                    break;
                }
                if ssh_option_takes_value(program, ch) {
                    if chars.as_str().is_empty() {
                        index += 1;
                    }
                    break;
                }
            }
        } else if program == "ssh" {
            // `ssh` stops option parsing at the first non-option destination operand.
            break;
        }
        index += 1;
    }
    batch_mode == Some(true)
}

/// Errno name for an I/O error kind, only where the kind identifies exactly
/// one errno. Ambiguous kinds (`WouldBlock`, `InvalidInput`, `Unsupported`,
/// `Other`, and anything new) have no name. std maps Windows error codes to
/// these kinds, so the names match across platforms.
pub fn errno_name_for_kind(kind: std::io::ErrorKind) -> Option<&'static str> {
    use std::io::ErrorKind;
    Some(match kind {
        ErrorKind::NotFound => "ENOENT",
        ErrorKind::PermissionDenied => "EACCES",
        ErrorKind::AlreadyExists => "EEXIST",
        ErrorKind::ConnectionRefused => "ECONNREFUSED",
        ErrorKind::ConnectionReset => "ECONNRESET",
        ErrorKind::ConnectionAborted => "ECONNABORTED",
        ErrorKind::NotConnected => "ENOTCONN",
        ErrorKind::AddrInUse => "EADDRINUSE",
        ErrorKind::AddrNotAvailable => "EADDRNOTAVAIL",
        ErrorKind::BrokenPipe => "EPIPE",
        ErrorKind::TimedOut => "ETIMEDOUT",
        ErrorKind::Interrupted => "EINTR",
        ErrorKind::OutOfMemory => "ENOMEM",
        ErrorKind::StorageFull => "ENOSPC",
        ErrorKind::ResourceBusy => "EBUSY",
        ErrorKind::ExecutableFileBusy => "ETXTBSY",
        ErrorKind::IsADirectory => "EISDIR",
        ErrorKind::NotADirectory => "ENOTDIR",
        ErrorKind::DirectoryNotEmpty => "ENOTEMPTY",
        ErrorKind::ReadOnlyFilesystem => "EROFS",
        ErrorKind::CrossesDevices => "EXDEV",
        ErrorKind::FileTooLarge => "EFBIG",
        ErrorKind::ArgumentListTooLong => "E2BIG",
        ErrorKind::TooManyLinks => "EMLINK",
        ErrorKind::Deadlock => "EDEADLK",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;

    fn fields(value: Value) -> BTreeMap<String, Value> {
        let Value::Record(fields) = value else {
            panic!("expected a record");
        };
        fields
    }

    #[test]
    fn unknown_errors_are_conservative_and_have_no_synthetic_status_or_captures() {
        let result = fields(error_value(&anyhow!("opaque runtime failure")));

        assert_eq!(
            result.get("kind"),
            Some(&Value::String("unknown_error".into()))
        );
        assert_eq!(result.get("status"), Some(&Value::Null));
        assert_eq!(result.get("stdout_captured"), Some(&Value::Bool(false)));
        assert_eq!(result.get("stderr_captured"), Some(&Value::Bool(false)));
        assert_eq!(
            result.get("effect_certainty"),
            Some(&Value::String("uncertain".into()))
        );
        assert_eq!(
            result.get("message"),
            Some(&Value::String("opaque runtime failure".into()))
        );
    }

    #[test]
    fn bare_runtime_timeout_is_conservative_without_backend_start_evidence() {
        let error = anyhow::Error::new(super::super::CommandTimedOut);
        let result = fields(error_value(&error));

        assert_eq!(result.get("kind"), Some(&Value::String("timeout".into())));
        assert_eq!(result.get("status"), Some(&Value::Null));
        assert_eq!(
            result.get("effect_certainty"),
            Some(&Value::String("uncertain".into()))
        );
    }

    #[test]
    fn io_errors_keep_a_distinct_kind_and_conservative_certainty() {
        let error = anyhow::Error::new(std::io::Error::other("pipe closed"));
        let result = fields(error_value(&error));

        assert_eq!(result.get("kind"), Some(&Value::String("io_error".into())));
        assert_eq!(result.get("status"), Some(&Value::Null));
        assert_eq!(
            result.get("effect_certainty"),
            Some(&Value::String("uncertain".into()))
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn remote_timeout_keeps_backend_effect_certainty_and_timeout_kind() {
        let error = anyhow::Error::new(crate::contracts::RemoteError {
            kind: crate::contracts::RemoteErrorKind::Timeout,
            effect_certainty: crate::contracts::EffectCertainty::Uncertain,
        });
        let result = fields(error_value(&error));

        assert_eq!(result.get("kind"), Some(&Value::String("timeout".into())));
        assert_eq!(result.get("status"), Some(&Value::Null));
        assert_eq!(
            result.get("effect_certainty"),
            Some(&Value::String("uncertain".into()))
        );
    }

    #[cfg(all(feature = "remote", not(target_arch = "wasm32")))]
    #[test]
    fn remote_failure_keeps_stage_context_without_inventing_status() {
        let failure = remote_failure(
            &crate::contracts::RemoteError {
                kind: crate::contracts::RemoteErrorKind::Cancelled,
                effect_certainty: crate::contracts::EffectCertainty::Uncertain,
            },
            12,
            "fixture.remote",
        );
        let result = fields(failure.error_value());

        assert_eq!(result.get("kind"), Some(&Value::String("cancelled".into())));
        assert_eq!(result.get("status"), Some(&Value::Null));
        assert_eq!(
            result.get("effect_certainty"),
            Some(&Value::String("uncertain".into()))
        );
        let Some(Value::List(stages)) = result.get("stages") else {
            panic!("expected remote stage record");
        };
        let stage = fields(stages[0].clone());
        assert_eq!(stage.get("line"), Some(&Value::Integer(12)));
        assert_eq!(stage.get("state"), Some(&Value::String("unknown".into())));
        assert_eq!(stage.get("status"), Some(&Value::Null));
    }

    #[test]
    fn contract_decode_failures_keep_the_completed_status_and_captured_stdout() {
        let error = anyhow!("output did not match the declared JSON schema");
        let failure = contract_decode_failure(
            &error,
            Outcome {
                status: 0,
                name: "success".into(),
                kind: OutcomeKind::Success,
                effect_certainty: EffectCertainty::KnownResponse,
            },
            Some(Vec::new()),
            None,
            vec![StageResult::exited(
                9,
                "fixture",
                0,
                Outcome {
                    status: 0,
                    name: "success".into(),
                    kind: OutcomeKind::Success,
                    effect_certainty: EffectCertainty::KnownResponse,
                },
                None,
            )],
        );
        let result = fields(failure.error_value());

        assert_eq!(
            result.get("kind"),
            Some(&Value::String("contract_decode_error".into()))
        );
        assert_eq!(result.get("status"), Some(&Value::Integer(0)));
        assert_eq!(result.get("stdout_captured"), Some(&Value::Bool(true)));
        assert_eq!(result.get("stdout"), Some(&Value::List(Vec::new())));
        assert_eq!(
            result.get("effect_certainty"),
            Some(&Value::String("uncertain".into()))
        );
        assert_eq!(
            result.get("stages"),
            Some(&Value::List(vec![StageResult::exited(
                9,
                "fixture",
                0,
                Outcome {
                    status: 0,
                    name: "success".into(),
                    kind: OutcomeKind::Success,
                    effect_certainty: EffectCertainty::KnownResponse,
                },
                None,
            )
            .to_value()]))
        );
    }

    #[test]
    fn completed_response_output_limit_keeps_its_real_status_and_empty_capture() {
        let failure = completed_output_limit_failure(
            "response exceeds the configured output limit",
            Outcome {
                status: 0,
                name: "success".into(),
                kind: OutcomeKind::Success,
                effect_certainty: EffectCertainty::KnownResponse,
            },
            4,
            "fixture",
            Some(Vec::new()),
            Some(Vec::new()),
        );
        let result = fields(failure.error_value());

        assert_eq!(
            result.get("kind"),
            Some(&Value::String("output_limit".into()))
        );
        assert_eq!(result.get("status"), Some(&Value::Integer(0)));
        assert_eq!(result.get("stdout_captured"), Some(&Value::Bool(true)));
        assert_eq!(result.get("stderr_captured"), Some(&Value::Bool(true)));
        assert_eq!(
            result.get("effect_certainty"),
            Some(&Value::String("known_response".into()))
        );
    }

    #[test]
    fn output_limit_scope_ignores_limit_text_in_child_diagnostics() {
        // A signalled child whose stderr copies the limit message: the
        // formatted diagnostic carries the phrase, but the typed kind is
        // `Signaled`, so no limit scope may be derived from it.
        let mut signalled = ExecutionResult::runtime_failure(
            ExecutionKind::Signaled,
            "output exceeds the limit of 999 bytes",
            EffectCertainty::Uncertain,
        );
        signalled.stderr = Some(b"output exceeds the limit of 999 bytes".to_vec());
        let signalled: anyhow::Error = ExecutionFailure::new(signalled).into();
        assert_eq!(output_limit_scope(&signalled), None);

        // The same phrase as a bare formatted error is not a typed signal.
        let bare = anyhow!("captured output exceeds the shared group limit of 12 bytes");
        assert_eq!(output_limit_scope(&bare), None);

        // A genuine capture-limit failure carries its scope as typed data.
        for scope in [OutputLimitScope::Element, OutputLimitScope::Shared] {
            let mut limited = ExecutionResult::runtime_failure(
                ExecutionKind::OutputLimit,
                "task group output exceeds the limit of 12 bytes",
                EffectCertainty::Uncertain,
            );
            limited.output_limit_scope = Some(scope);
            let limited: anyhow::Error = ExecutionFailure::new(limited).into();
            assert_eq!(output_limit_scope(&limited), Some(scope));
        }
    }

    #[test]
    fn execution_history_bounds_stage_and_record_metadata() {
        let outcome = Outcome {
            status: 0,
            name: "success".into(),
            kind: OutcomeKind::Success,
            effect_certainty: EffectCertainty::KnownResponse,
        };
        let stages = (0..MAX_EXECUTION_STAGES + 4)
            .map(|index| {
                StageResult::exited(
                    index + 1,
                    format!("stage_{index}"),
                    0,
                    outcome.clone(),
                    (index == 0).then(Vec::new),
                )
            })
            .collect();
        let result = ExecutionResult::from_outcome(
            outcome,
            Some(Vec::new()),
            Some(b"warn".to_vec()),
            None,
            stages,
        );
        let mut history = ExecutionHistory::default();
        history.push(3, "fixture", &result);

        assert_eq!(history.executions.len(), 1);
        assert_eq!(history.executions[0].stages.len(), MAX_EXECUTION_STAGES);
        assert_eq!(history.executions[0].stages_dropped, 4);
        assert_eq!(
            history.executions[0].stages.last().map(|stage| stage.index),
            Some(MAX_EXECUTION_STAGES + 3)
        );
        assert_eq!(history.dropped_stages, 4);
        assert!(history.executions[0].stdout_captured);
        assert_eq!(history.executions[0].stdout_bytes, 0);
        assert!(history.executions[0].stderr_captured);
        assert_eq!(history.executions[0].stderr_bytes, 4);

        let one_stage_result = ExecutionResult::from_outcome(
            Outcome {
                status: 0,
                name: "success".into(),
                kind: OutcomeKind::Success,
                effect_certainty: EffectCertainty::KnownResponse,
            },
            None,
            None,
            None,
            vec![StageResult::exited(
                2,
                "late_stage",
                0,
                Outcome {
                    status: 0,
                    name: "success".into(),
                    kind: OutcomeKind::Success,
                    effect_certainty: EffectCertainty::KnownResponse,
                },
                None,
            )],
        );
        history.push(5, "later", &one_stage_result);
        assert!(history.executions[1].stages.is_empty());
        assert_eq!(history.executions[1].stages_dropped, 1);
        assert_eq!(history.dropped_stages, 5);

        let small_result = ExecutionResult::from_outcome(
            Outcome {
                status: 0,
                name: "success".into(),
                kind: OutcomeKind::Success,
                effect_certainty: EffectCertainty::KnownResponse,
            },
            None,
            None,
            None,
            Vec::new(),
        );
        for _ in 0..MAX_EXECUTION_RECORDS - history.executions.len() {
            history.push(4, "fixture", &small_result);
        }
        assert_eq!(history.executions.len(), MAX_EXECUTION_RECORDS);
        history.push(4, "overflow", &small_result);
        assert_eq!(history.dropped_executions, 1);
    }

    #[test]
    fn completed_result_certainty_includes_uncertain_earlier_stages() {
        let earlier_outcome = Outcome {
            status: 0,
            name: "completed_with_uncertain_effect".into(),
            kind: OutcomeKind::Success,
            effect_certainty: EffectCertainty::Uncertain,
        };
        let terminal_outcome = Outcome {
            status: 0,
            name: "success".into(),
            kind: OutcomeKind::Success,
            effect_certainty: EffectCertainty::KnownResponse,
        };
        let result = ExecutionResult::from_outcome(
            terminal_outcome.clone(),
            Some(Vec::new()),
            None,
            None,
            vec![
                StageResult::exited(1, "earlier", 0, earlier_outcome, None),
                StageResult::exited(2, "terminal", 0, terminal_outcome, None),
            ],
        );

        assert_eq!(result.effect_certainty, EffectCertainty::Uncertain);
        assert_eq!(
            fields(result.to_value()).get("effect_certainty"),
            Some(&Value::String("uncertain".into()))
        );
        assert_eq!(
            ExecutionRecord::from_result(2, "pipeline", &result).effect_certainty,
            EffectCertainty::Uncertain
        );
    }

    #[test]
    fn trace_projection_is_bounded_metadata_and_omits_payloads() {
        let outcome = Outcome {
            status: 0,
            name: "success".into(),
            kind: OutcomeKind::Success,
            effect_certainty: EffectCertainty::KnownResponse,
        };
        let stages = (0..MAX_EXECUTION_STAGES + 17)
            .map(|index| {
                StageResult::exited(
                    index + 1,
                    format!("stage_{index}"),
                    0,
                    outcome.clone(),
                    Some(b"secret stage diagnostic".to_vec()),
                )
            })
            .collect();
        let result = ExecutionResult::from_outcome(
            outcome,
            Some(b"secret standard output".to_vec()),
            Some(b"secret standard error".to_vec()),
            Some(Value::String("secret decoded value".into())),
            stages,
        );

        // Successful invocation trace events use this same bounded metadata
        // projection instead of `ExecutionResult::to_value`, which is the
        // full-fidelity source-level error/catch representation.
        let projection = ExecutionRecord::from_result(8, "fixture", &result).to_value();
        let projection = fields(projection);
        assert!(!projection.contains_key("stdout"));
        assert!(!projection.contains_key("stderr"));
        assert!(!projection.contains_key("value"));
        assert_eq!(projection.get("stdout_captured"), Some(&Value::Bool(true)));
        assert_eq!(
            projection.get("stdout_bytes"),
            Some(&Value::Integer(b"secret standard output".len() as i64))
        );
        assert_eq!(
            projection.get("stderr_bytes"),
            Some(&Value::Integer(b"secret standard error".len() as i64))
        );
        assert_eq!(projection.get("stages_dropped"), Some(&Value::Integer(17)));
        let Some(Value::List(stages)) = projection.get("stages") else {
            panic!("expected bounded stage metadata");
        };
        assert_eq!(stages.len(), MAX_EXECUTION_STAGES);
        let terminal_stage = fields(stages.last().expect("terminal stage").clone());
        assert_eq!(
            terminal_stage.get("index"),
            Some(&Value::Integer((MAX_EXECUTION_STAGES + 16) as i64))
        );
        assert!(!terminal_stage.contains_key("stderr"));
        assert_eq!(
            terminal_stage.get("stderr_bytes"),
            Some(&Value::Integer(b"secret stage diagnostic".len() as i64))
        );
    }

    #[test]
    fn applet_invocation_wrapper_retains_the_inner_structured_failure() {
        let source = anyhow::Error::new(ExecutionFailure::new(ExecutionResult::runtime_failure(
            ExecutionKind::TransportError,
            "connection dropped after request transmission",
            EffectCertainty::Uncertain,
        )));
        let error = anyhow::Error::new(super::super::AppletInvocationError {
            source,
            launched_processes: 0,
        });
        let result = fields(error_value(&error));

        assert_eq!(
            result.get("kind"),
            Some(&Value::String("transport_error".into()))
        );
        assert_eq!(
            result.get("effect_certainty"),
            Some(&Value::String("uncertain".into()))
        );
        assert_eq!(effect_certainty(&error), EffectCertainty::Uncertain);
    }

    #[cfg(unix)]
    #[test]
    fn command_failure_preserves_real_status_and_captured_empty_streams() {
        use std::os::unix::process::ExitStatusExt;

        let outcome = Outcome {
            status: 7,
            name: "invalid_input".into(),
            kind: OutcomeKind::Failure,
            effect_certainty: EffectCertainty::Uncertain,
        };
        let error = super::super::CommandFailed {
            line: 3,
            operation: "example".into(),
            status: std::process::ExitStatus::from_raw(7 << 8),
            outcome: Some(outcome.clone()),
            diagnostic: String::new(),
            stderr: Some(Vec::new()),
            stdout: Some(Vec::new()),
            stages: vec![StageResult::exited(
                3,
                "example",
                7,
                outcome,
                Some(Vec::new()),
            )],
        };
        let error = anyhow::Error::new(error);
        let result = fields(error_value(&error));

        assert_eq!(result.get("kind"), Some(&Value::String("failure".into())));
        assert_eq!(
            result.get("outcome"),
            Some(&Value::String("invalid_input".into()))
        );
        assert_eq!(result.get("status"), Some(&Value::Integer(7)));
        assert_eq!(result.get("stdout_captured"), Some(&Value::Bool(true)));
        assert_eq!(result.get("stdout"), Some(&Value::List(Vec::new())));
        assert_eq!(result.get("stderr_captured"), Some(&Value::Bool(true)));
        assert_eq!(result.get("stderr"), Some(&Value::List(Vec::new())));
        assert_eq!(
            result.get("effect_certainty"),
            Some(&Value::String("uncertain".into()))
        );
    }

    #[cfg(any(unix, windows))]
    fn exit_status(code: i32) -> std::process::ExitStatus {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            std::process::ExitStatus::from_raw(code << 8)
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::ExitStatusExt;
            std::process::ExitStatus::from_raw(code as u32)
        }
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn finally_failure_keeps_earlier_command_failure_in_message_with_its_own_status() {
        let command_failure = |status: i32, diagnostic: &str| super::super::CommandFailed {
            line: 3,
            operation: "sh".into(),
            status: exit_status(status),
            outcome: None,
            diagnostic: diagnostic.into(),
            stderr: None,
            stdout: None,
            stages: Vec::new(),
        };
        let prior = anyhow::Error::new(command_failure(7, "body failed"));
        let finalizer = anyhow::Error::new(command_failure(9, "cleanup failed"))
            .context(FinallyUnwindContext::new(&prior));

        let result = fields(error_value(&finalizer));

        assert_eq!(result.get("status"), Some(&Value::Integer(9)));
        assert_eq!(result.get("kind"), Some(&Value::String("failure".into())));
        let Some(Value::String(message)) = result.get("message") else {
            panic!("expected a message");
        };
        assert!(
            message.starts_with("finally block failed while unwinding earlier error:"),
            "{message}"
        );
        assert!(message.contains("body failed"), "{message}");
        assert!(message.contains("cleanup failed"), "{message}");
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn finally_failure_context_keeps_non_command_error_message_unchanged() {
        let prior = anyhow!("prior runtime failure");
        let finalizer =
            anyhow!("cleanup runtime failure").context(FinallyUnwindContext::new(&prior));

        let result = fields(error_value(&finalizer));

        assert_eq!(result.get("status"), Some(&Value::Null));
        assert_eq!(
            result.get("message"),
            Some(&Value::String(
                "finally block failed while unwinding earlier error: prior runtime failure".into()
            ))
        );
    }

    #[cfg(unix)]
    #[test]
    fn pipeline_failure_certainty_includes_every_observed_stage() {
        use std::os::unix::process::ExitStatusExt;

        let completed = Outcome {
            status: 0,
            name: "success".into(),
            kind: OutcomeKind::Success,
            effect_certainty: EffectCertainty::KnownResponse,
        };
        let not_started = Outcome {
            status: 75,
            name: "busy".into(),
            kind: OutcomeKind::Retryable,
            effect_certainty: EffectCertainty::NotStarted,
        };
        let error = super::super::CommandFailed {
            line: 2,
            operation: "retryable-stage".into(),
            status: std::process::ExitStatus::from_raw(75 << 8),
            outcome: Some(not_started.clone()),
            diagnostic: String::new(),
            stderr: None,
            stdout: None,
            stages: vec![
                StageResult::exited(1, "upstream", 0, completed, None),
                StageResult::exited(2, "retryable-stage", 75, not_started, None),
            ],
        };
        let result = fields(error_value(&anyhow::Error::new(error)));

        assert_eq!(
            result.get("effect_certainty"),
            Some(&Value::String("known_response".into()))
        );
    }

    #[cfg(unix)]
    #[test]
    fn signaled_command_has_no_exit_status_and_keeps_signal_separate() {
        use std::os::unix::process::ExitStatusExt;

        let status = std::process::ExitStatus::from_raw(libc::SIGTERM);
        let error = super::super::CommandFailed {
            line: 4,
            operation: "sleep".into(),
            status,
            outcome: None,
            diagnostic: "interrupted".into(),
            stderr: None,
            stdout: None,
            stages: vec![StageResult::signaled(4, "sleep", Some(libc::SIGTERM), None)],
        };
        let error = anyhow::Error::new(error);
        let result = fields(error_value(&error));

        assert_eq!(result.get("kind"), Some(&Value::String("signaled".into())));
        assert_eq!(result.get("status"), Some(&Value::Null));
        assert_eq!(
            result.get("signal"),
            Some(&Value::Integer(libc::SIGTERM as i64))
        );
        assert_eq!(
            result.get("effect_certainty"),
            Some(&Value::String("uncertain".into()))
        );
    }

    #[test]
    fn exit_statuses_map_to_sysexits_and_shell_codes_only() {
        let named = [
            (64, "usage"),
            (65, "data_error"),
            (66, "no_input"),
            (69, "unavailable"),
            (70, "software"),
            (75, "temp_fail"),
            (77, "no_permission"),
            (78, "config"),
            (126, "not_executable"),
            (127, "not_found"),
            (130, "interrupted"),
        ];
        for (status, code) in named {
            assert_eq!(exit_status_code(status), Some(code), "status {status}");
        }
        // Statuses without a standard meaning are never guessed.
        for status in [0, 1, 2, 3, 63, 71, 76, 125, 128, 129, 131, 255, -1] {
            assert_eq!(exit_status_code(status), None, "status {status}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn signal_names_use_the_platform_signal_numbers() {
        let named = [
            (libc::SIGHUP, "SIGHUP"),
            (libc::SIGINT, "SIGINT"),
            (libc::SIGQUIT, "SIGQUIT"),
            (libc::SIGILL, "SIGILL"),
            (libc::SIGTRAP, "SIGTRAP"),
            (libc::SIGABRT, "SIGABRT"),
            (libc::SIGBUS, "SIGBUS"),
            (libc::SIGFPE, "SIGFPE"),
            (libc::SIGKILL, "SIGKILL"),
            (libc::SIGUSR1, "SIGUSR1"),
            (libc::SIGSEGV, "SIGSEGV"),
            (libc::SIGUSR2, "SIGUSR2"),
            (libc::SIGPIPE, "SIGPIPE"),
            (libc::SIGALRM, "SIGALRM"),
            (libc::SIGTERM, "SIGTERM"),
            (libc::SIGCHLD, "SIGCHLD"),
            (libc::SIGCONT, "SIGCONT"),
            (libc::SIGSTOP, "SIGSTOP"),
            (libc::SIGTSTP, "SIGTSTP"),
            (libc::SIGTTIN, "SIGTTIN"),
            (libc::SIGTTOU, "SIGTTOU"),
            (libc::SIGURG, "SIGURG"),
            (libc::SIGXCPU, "SIGXCPU"),
            (libc::SIGXFSZ, "SIGXFSZ"),
            (libc::SIGVTALRM, "SIGVTALRM"),
            (libc::SIGPROF, "SIGPROF"),
            (libc::SIGWINCH, "SIGWINCH"),
            (libc::SIGSYS, "SIGSYS"),
        ];
        for (number, name) in named {
            assert_eq!(signal_name(number), Some(name), "signal {number}");
        }
        assert_eq!(signal_name(0), None);
        assert_eq!(signal_name(999), None);
    }

    #[cfg(not(unix))]
    #[test]
    fn windows_has_no_signal_names() {
        for signal in [1, 2, 9, 15] {
            assert_eq!(signal_name(signal), None);
        }
    }

    #[test]
    fn errno_names_come_only_from_unambiguous_error_kinds() {
        use std::io::ErrorKind;

        assert_eq!(errno_name_for_kind(ErrorKind::NotFound), Some("ENOENT"));
        assert_eq!(
            errno_name_for_kind(ErrorKind::PermissionDenied),
            Some("EACCES")
        );
        assert_eq!(
            errno_name_for_kind(ErrorKind::AlreadyExists),
            Some("EEXIST")
        );
        assert_eq!(errno_name_for_kind(ErrorKind::StorageFull), Some("ENOSPC"));
        for kind in [
            ErrorKind::WouldBlock,
            ErrorKind::InvalidInput,
            ErrorKind::InvalidData,
            ErrorKind::Unsupported,
            ErrorKind::UnexpectedEof,
            ErrorKind::Other,
        ] {
            assert_eq!(errno_name_for_kind(kind), None, "{kind:?}");
        }
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn caught_command_failure_record_exposes_the_not_found_code() {
        let error = super::super::CommandFailed {
            line: 2,
            operation: "missing-tool".into(),
            status: exit_status(127),
            outcome: None,
            diagnostic: "missing-tool: command not found".into(),
            stderr: None,
            stdout: None,
            stages: Vec::new(),
        };
        let result = fields(error_value(&anyhow::Error::new(error)));

        assert_eq!(result.get("status"), Some(&Value::Integer(127)));
        assert_eq!(result.get("code"), Some(&Value::String("not_found".into())));
        assert_eq!(result.get("signal_name"), Some(&Value::Null));
        // The existing fields keep their names and meaning.
        assert_eq!(result.get("kind"), Some(&Value::String("failure".into())));
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn unlisted_exit_status_record_has_null_code() {
        let error = super::super::CommandFailed {
            line: 2,
            operation: "tool".into(),
            status: exit_status(2),
            outcome: None,
            diagnostic: "tool failed".into(),
            stderr: None,
            stdout: None,
            stages: Vec::new(),
        };
        let result = fields(error_value(&anyhow::Error::new(error)));

        assert_eq!(result.get("status"), Some(&Value::Integer(2)));
        assert_eq!(result.get("code"), Some(&Value::Null));
    }

    #[test]
    fn kept_status_record_carries_the_same_code_field() {
        let outcome = Outcome {
            status: 75,
            name: "busy".into(),
            kind: OutcomeKind::Retryable,
            effect_certainty: EffectCertainty::NotStarted,
        };
        let result = ExecutionResult::from_outcome(outcome, None, None, None, Vec::new());
        let record = fields(result.to_source_value(3, "tool"));

        assert_eq!(record.get("code"), Some(&Value::String("temp_fail".into())));
        assert_eq!(record.get("status"), Some(&Value::Integer(75)));
    }

    #[cfg(unix)]
    #[test]
    fn caught_signal_record_names_the_signal_next_to_its_number() {
        use std::os::unix::process::ExitStatusExt;

        let status = std::process::ExitStatus::from_raw(libc::SIGPIPE);
        let error = super::super::CommandFailed {
            line: 4,
            operation: "producer".into(),
            status,
            outcome: None,
            diagnostic: "stopped".into(),
            stderr: None,
            stdout: None,
            stages: vec![StageResult::signaled(
                4,
                "producer",
                Some(libc::SIGPIPE),
                None,
            )],
        };
        let result = fields(error_value(&anyhow::Error::new(error)));

        assert_eq!(
            result.get("signal_name"),
            Some(&Value::String("SIGPIPE".into()))
        );
        assert_eq!(result.get("code"), Some(&Value::Null));
    }

    #[test]
    fn io_errors_carry_their_errno_name_and_raw_os_number() {
        use std::io::{Error, ErrorKind};

        // A missing file: ENOENT is 2 on Unix and maps to NotFound on Windows too.
        let missing = fields(error_value(&anyhow::Error::new(Error::from_raw_os_error(
            2,
        ))));
        assert_eq!(
            missing.get("errno_name"),
            Some(&Value::String("ENOENT".into()))
        );
        assert_eq!(missing.get("os_error"), Some(&Value::Integer(2)));
        assert_eq!(missing.get("kind"), Some(&Value::String("io_error".into())));

        let denied = fields(error_value(&anyhow::Error::new(Error::new(
            ErrorKind::PermissionDenied,
            "denied",
        ))));
        assert_eq!(
            denied.get("errno_name"),
            Some(&Value::String("EACCES".into()))
        );
        assert_eq!(denied.get("os_error"), Some(&Value::Null));

        // No OS code: the kind still names the errno, but os_error stays null.
        let bare = fields(error_value(&anyhow::Error::new(Error::new(
            ErrorKind::NotFound,
            "gone",
        ))));
        assert_eq!(
            bare.get("errno_name"),
            Some(&Value::String("ENOENT".into()))
        );
        assert_eq!(bare.get("os_error"), Some(&Value::Null));

        // An ambiguous kind has no name, and a non-I/O error has neither field.
        let ambiguous = fields(error_value(&anyhow::Error::new(Error::new(
            ErrorKind::InvalidInput,
            "bad",
        ))));
        assert_eq!(ambiguous.get("errno_name"), Some(&Value::Null));
        let other = fields(error_value(&anyhow::anyhow!("opaque runtime failure")));
        assert_eq!(other.get("errno_name"), Some(&Value::Null));
        assert_eq!(other.get("os_error"), Some(&Value::Null));
    }

    #[test]
    fn launch_failure_keeps_the_io_kind_and_os_number_of_its_spawn_error() {
        let mut failure = ExecutionFailure::new(ExecutionResult::runtime_failure(
            ExecutionKind::SpawnError,
            "line 2: spawning tool: not found",
            EffectCertainty::NotStarted,
        ));
        failure.io = Some(IoErrorDetail::from_io(&std::io::Error::from_raw_os_error(
            2,
        )));
        let caught = fields(error_value(&anyhow::Error::new(failure.clone())));
        let direct = fields(failure.error_value());

        for record in [caught, direct] {
            assert_eq!(
                record.get("kind"),
                Some(&Value::String("spawn_error".into()))
            );
            assert_eq!(
                record.get("errno_name"),
                Some(&Value::String("ENOENT".into()))
            );
            assert_eq!(record.get("os_error"), Some(&Value::Integer(2)));
            assert_eq!(record.get("status"), Some(&Value::Null));
        }
    }

    #[test]
    fn successful_results_have_no_io_fields() {
        let outcome = Outcome {
            status: 0,
            name: "success".into(),
            kind: OutcomeKind::Success,
            effect_certainty: EffectCertainty::Uncertain,
        };
        let result =
            fields(ExecutionResult::from_outcome(outcome, None, None, None, Vec::new()).to_value());

        assert_eq!(result.get("errno_name"), Some(&Value::Null));
        assert_eq!(result.get("os_error"), Some(&Value::Null));
    }

    #[test]
    fn timeout_record_reports_elapsed_ms_and_other_failures_do_not() {
        let started = std::time::Instant::now();
        std::thread::sleep(std::time::Duration::from_millis(5));
        let timeout = ExecutionResult::runtime_failure(
            ExecutionKind::Timeout,
            "command pipeline timed out",
            EffectCertainty::Uncertain,
        );
        let error =
            attach_timeout_elapsed(anyhow::Error::new(ExecutionFailure::new(timeout)), started);
        match fields(error_value(&error)).get("elapsed_ms") {
            Some(Value::Integer(ms)) => assert!(*ms >= 5, "elapsed_ms was {ms}"),
            other => panic!("expected an integer elapsed_ms, got {other:?}"),
        }

        let cancelled = ExecutionResult::runtime_failure(
            ExecutionKind::Cancelled,
            "workflow cancelled by signal",
            EffectCertainty::Uncertain,
        );
        let error = attach_timeout_elapsed(
            anyhow::Error::new(ExecutionFailure::new(cancelled)),
            started,
        );
        assert!(!fields(error_value(&error)).contains_key("elapsed_ms"));
    }

    #[test]
    fn timeout_record_reports_timeout_detail_fields_and_other_failures_do_not() {
        let mut timeout = ExecutionResult::runtime_failure(
            ExecutionKind::Timeout,
            "command pipeline timed out",
            EffectCertainty::Uncertain,
        );
        timeout.signal = Some(9);
        let mut failure = ExecutionFailure::new(timeout);
        failure.timeout = Some(TimeoutDetail {
            timeout_ms: Some(1_000),
            kill_after_ms: Some(250),
            timeout_signal: Some(crate::ast::TimeoutSignal::Int),
        });
        let direct = fields(failure.error_value());
        let caught = fields(error_value(&anyhow::Error::new(failure)));
        for record in [direct, caught] {
            assert_eq!(record.get("kind"), Some(&Value::String("timeout".into())));
            assert_eq!(record.get("signal"), Some(&Value::Integer(9)));
            assert_eq!(record.get("timeout_ms"), Some(&Value::Integer(1_000)));
            assert_eq!(record.get("kill_after_ms"), Some(&Value::Integer(250)));
            assert_eq!(
                record.get("timeout_signal"),
                Some(&Value::String("INT".into()))
            );
        }

        let other = ExecutionFailure::new(ExecutionResult::runtime_failure(
            ExecutionKind::Cancelled,
            "workflow cancelled by signal",
            EffectCertainty::Uncertain,
        ));
        let other_fields = fields(other.error_value());
        assert!(!other_fields.contains_key("timeout_ms"));
        assert!(!other_fields.contains_key("kill_after_ms"));
        assert!(!other_fields.contains_key("timeout_signal"));
    }

    #[test]
    fn stage_result_terminal_input_required_records_kind_and_signal() {
        let stage =
            StageResult::terminal_input_required(3, "sudo", Some(21), Some(b"prompt".to_vec()));
        assert_eq!(stage.line, 3);
        assert_eq!(stage.applet, "sudo");
        assert_eq!(stage.state, StageState::Signaled);
        assert_eq!(stage.status, None);
        assert_eq!(stage.signal, Some(21));
        assert_eq!(stage.kind, Some(ExecutionKind::TerminalInputRequired));
        assert_eq!(stage.effect_certainty, EffectCertainty::Uncertain);
        assert_eq!(stage.stderr, Some(b"prompt".to_vec()));
    }

    #[test]
    fn detect_interactive_prompt_command_flags_prompting_forms() {
        // sudo
        assert!(
            detect_interactive_prompt_command("sudo", &["apt", "update"])
                .is_some_and(|hint| hint.contains("-n") && hint.contains("interactively"))
        );
        assert!(
            detect_interactive_prompt_command("/usr/bin/sudo", &["-u", "root", "ls"]).is_some()
        );
        assert!(detect_interactive_prompt_command("sudo", &["-p", "-n", "ls"]).is_some());
        assert!(detect_interactive_prompt_command("sudo", &["-un", "ls"]).is_some());
        assert!(detect_interactive_prompt_command("sudo", &["--", "-n", "ls"]).is_some());
        assert_eq!(
            detect_interactive_prompt_command("sudo", &["-n", "ls"]),
            None
        );
        assert_eq!(
            detect_interactive_prompt_command("sudo", &["-En", "ls"]),
            None
        );
        assert_eq!(
            detect_interactive_prompt_command("sudo", &["--non-interactive", "ls"]),
            None
        );

        // ssh / scp / sftp
        for tool in ["ssh", "scp", "sftp"] {
            assert!(
                detect_interactive_prompt_command(tool, &["user@host"]).is_some_and(|hint| hint
                    .contains("BatchMode=yes")
                    && hint.contains("interactively"))
            );
            assert_eq!(
                detect_interactive_prompt_command(tool, &["-o", "BatchMode=yes", "user@host"]),
                None
            );
            assert_eq!(
                detect_interactive_prompt_command(tool, &["-oBatchMode=yes", "user@host"]),
                None
            );
            assert_eq!(
                detect_interactive_prompt_command(tool, &["-o", "batchmode yes", "user@host"]),
                None
            );
            assert_eq!(
                detect_interactive_prompt_command(tool, &["-qoBatchMode=yes", "user@host"]),
                None
            );
            assert!(
                detect_interactive_prompt_command(tool, &["-o", "BatchMode=no", "user@host"])
                    .is_some()
            );
            // OpenSSH first-match-wins semantics.
            assert_eq!(
                detect_interactive_prompt_command(
                    tool,
                    &["-o", "BatchMode=yes", "-o", "BatchMode=no", "user@host"]
                ),
                None
            );
            assert!(detect_interactive_prompt_command(
                tool,
                &["-o", "BatchMode=no", "-o", "BatchMode=yes", "user@host"]
            )
            .is_some());
        }
        assert_eq!(
            detect_interactive_prompt_command(
                "/usr/bin/ssh",
                &["-p", "2222", "-o", "BatchMode=yes", "user@host"]
            ),
            None
        );
        // Options after the ssh destination host are remote command arguments.
        assert!(
            detect_interactive_prompt_command("ssh", &["user@host", "-o", "BatchMode=yes"])
                .is_some()
        );

        // su
        assert!(detect_interactive_prompt_command("su", &["-", "root"])
            .is_some_and(|hint| hint.contains("interactively")));
        assert_eq!(
            detect_interactive_prompt_command("su", &["--non-interactive", "-", "root"]),
            None
        );

        // Non-prompting commands
        assert_eq!(detect_interactive_prompt_command("ls", &["-la"]), None);
        assert_eq!(detect_interactive_prompt_command("echo", &["sudo"]), None);
    }

    #[test]
    fn execution_kind_categories_and_retryability_are_exhaustive_and_consistent() {
        let cases = [
            (ExecutionKind::Success, ErrorCategory::Success, false, false),
            (ExecutionKind::Absence, ErrorCategory::Absence, false, false),
            (
                ExecutionKind::Failure,
                ErrorCategory::Execution,
                true,
                false,
            ),
            (
                ExecutionKind::Retryable,
                ErrorCategory::Transient,
                true,
                true,
            ),
            (ExecutionKind::Timeout, ErrorCategory::Timeout, true, true),
            (
                ExecutionKind::Cancelled,
                ErrorCategory::Cancellation,
                true,
                false,
            ),
            (ExecutionKind::Signaled, ErrorCategory::Signal, true, false),
            (
                ExecutionKind::SpawnError,
                ErrorCategory::Launch,
                true,
                false,
            ),
            (
                ExecutionKind::TransportError,
                ErrorCategory::Transport,
                true,
                true,
            ),
            (
                ExecutionKind::ContractDecodeError,
                ErrorCategory::Contract,
                true,
                false,
            ),
            (ExecutionKind::IoError, ErrorCategory::Io, true, false),
            (
                ExecutionKind::OutputLimit,
                ErrorCategory::Resource,
                true,
                false,
            ),
            (
                ExecutionKind::CapacityError,
                ErrorCategory::Resource,
                true,
                true,
            ),
            (
                ExecutionKind::ResourceExhaust,
                ErrorCategory::Resource,
                true,
                false,
            ),
            (
                ExecutionKind::TerminalInputRequired,
                ErrorCategory::Interaction,
                true,
                false,
            ),
            (
                ExecutionKind::UnknownError,
                ErrorCategory::Unknown,
                true,
                false,
            ),
        ];
        for (kind, category, is_error, potentially_retryable) in cases {
            assert_eq!(kind.category(), category, "{kind:?}");
            assert_eq!(kind.category().to_string(), category.as_str(), "{kind:?}");
            assert_eq!(kind.is_error(), is_error, "{kind:?}");
            assert_eq!(
                kind.is_potentially_retryable(),
                potentially_retryable,
                "{kind:?}"
            );
            assert_eq!(kind.default_code(), kind.as_str(), "{kind:?}");
        }
    }

    #[test]
    fn error_envelope_synthesizes_metadata_and_respects_effect_certainty() {
        let outcome = Outcome {
            status: 75,
            name: "busy".into(),
            kind: OutcomeKind::Retryable,
            effect_certainty: EffectCertainty::NotStarted,
        };
        let result = ExecutionResult::from_outcome(
            outcome.clone(),
            None,
            None,
            None,
            vec![
                StageResult::exited(
                    10,
                    "upstream",
                    0,
                    Outcome {
                        status: 0,
                        name: "success".into(),
                        kind: OutcomeKind::Success,
                        effect_certainty: EffectCertainty::KnownResponse,
                    },
                    None,
                ),
                StageResult::exited(11, "worker", 75, outcome, None),
                StageResult::not_started(12, "downstream"),
            ],
        );
        let env = result.error_envelope(None);
        assert_eq!(env.kind, ExecutionKind::Retryable);
        assert_eq!(env.category, ErrorCategory::Transient);
        assert_eq!(env.code, "temp_fail");
        assert!(env.retryable);
        assert_eq!(env.step_line, Some(11));
        assert_eq!(env.exit_status, Some(75));
        assert_eq!(env.outcome.as_deref(), Some("busy"));

        let record = fields(env.to_value());
        assert_eq!(
            record.get("category"),
            Some(&Value::String("transient".into()))
        );
        assert_eq!(record.get("code"), Some(&Value::String("temp_fail".into())));
        assert_eq!(record.get("retryable"), Some(&Value::Bool(true)));
        assert_eq!(record.get("step_line"), Some(&Value::Integer(11)));
        assert_eq!(record.get("exit_status"), Some(&Value::Integer(75)));

        // Uncertain timeout must never advertise automatic retryability.
        let uncertain_timeout = ExecutionResult::runtime_failure(
            ExecutionKind::Timeout,
            "timed out after launch",
            EffectCertainty::Uncertain,
        );
        assert!(!uncertain_timeout.is_retryable());
        assert!(!uncertain_timeout.error_envelope(Some(4)).retryable);
    }

    #[test]
    fn applet_invocation_wrapper_preserves_timeout_details_and_clean_chain() {
        let mut inner = ExecutionResult::runtime_failure(
            ExecutionKind::Timeout,
            "pipeline timed out",
            EffectCertainty::Uncertain,
        );
        inner.stages.push(StageResult::unknown(17, "slow-tool"));
        let mut failure = ExecutionFailure::new(inner);
        failure.timeout = Some(TimeoutDetail {
            timeout_ms: Some(500),
            kill_after_ms: Some(100),
            timeout_signal: Some(crate::ast::TimeoutSignal::Term),
        });
        let started = Instant::now();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let wrapped = anyhow::Error::new(super::super::AppletInvocationError {
            source: anyhow::Error::new(failure).context("running step"),
            launched_processes: 1,
        });
        let wrapped = attach_timeout_elapsed(wrapped, started);

        let caught = fields(error_value(&wrapped));
        assert_eq!(caught.get("kind"), Some(&Value::String("timeout".into())));
        assert_eq!(caught.get("timeout_ms"), Some(&Value::Integer(500)));
        assert_eq!(caught.get("kill_after_ms"), Some(&Value::Integer(100)));
        assert_eq!(
            caught.get("timeout_signal"),
            Some(&Value::String("TERM".into()))
        );
        assert!(matches!(caught.get("elapsed_ms"), Some(Value::Integer(ms)) if *ms >= 2));

        let env = error_envelope(&wrapped);
        assert_eq!(env.category, ErrorCategory::Timeout);
        assert_eq!(env.code, "timeout");
        assert_eq!(env.step_line, Some(17));
        assert_eq!(env.chain, vec!["running step", "pipeline timed out"]);
        assert_eq!(env.formatted_chain(), "running step: pipeline timed out");
    }

    #[test]
    fn finally_unwind_context_is_retained_on_typed_runtime_failures() {
        let prior = anyhow!("primary step failed");
        let failure = ExecutionFailure::new(ExecutionResult::runtime_failure(
            ExecutionKind::IoError,
            "cleanup io failed",
            EffectCertainty::Uncertain,
        ));
        let error = anyhow::Error::new(failure).context(FinallyUnwindContext::new(&prior));
        let caught = fields(error_value(&error));
        let Some(Value::String(message)) = caught.get("message") else {
            panic!("expected a message");
        };
        assert!(message.contains("primary step failed"), "{message}");
        assert!(message.contains("cleanup io failed"), "{message}");

        let budget = anyhow::Error::new(super::super::control_flow::CleanupBudgetExceeded {
            after_success: false,
        })
        .context(FinallyUnwindContext::new(&prior));
        let budget_caught = fields(error_value(&budget));
        assert_eq!(
            budget_caught.get("kind"),
            Some(&Value::String("capacity_error".into()))
        );
        let Some(Value::String(budget_msg)) = budget_caught.get("message") else {
            panic!("expected a message");
        };
        assert!(budget_msg.contains("primary step failed"), "{budget_msg}");
        assert!(budget_msg.contains("cleanup step budget"), "{budget_msg}");
    }

    #[cfg(unix)]
    #[test]
    fn command_failure_preserves_terminal_input_required_classification() {
        use std::os::unix::process::ExitStatusExt;

        let error = super::super::CommandFailed {
            line: 6,
            operation: "sudo".into(),
            status: std::process::ExitStatus::from_raw(libc::SIGTTIN),
            outcome: None,
            diagnostic: "stopped waiting for terminal input".into(),
            stderr: None,
            stdout: None,
            stages: vec![StageResult::terminal_input_required(
                6,
                "sudo",
                Some(libc::SIGTTIN),
                None,
            )],
        };
        let env = error_envelope(&anyhow::Error::new(error));
        assert_eq!(env.kind, ExecutionKind::TerminalInputRequired);
        assert_eq!(env.category, ErrorCategory::Interaction);
        assert_eq!(env.signal, Some(libc::SIGTTIN));
        assert_eq!(env.signal_name.as_deref(), Some("SIGTTIN"));
        assert_eq!(env.code, "SIGTTIN");
        assert_eq!(env.step_line, Some(6));
        assert_eq!(env.exit_status, None);
    }
}
