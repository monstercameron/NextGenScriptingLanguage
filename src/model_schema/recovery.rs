//! Decision and ranking core for faults that match no recovery policy row
//! (issue #390).
//!
//! Everything here is pure except deterministic secret redaction via
//! `crate::redact`. The caller supplies the declared policy actions with their
//! reversibility status from `contracts`, the failure context, and an optional
//! advisory `FaultHint`; no model is called and no I/O happens in this module.
//!
//! For the lower-level `EvidenceBundle::new` constructor, callers must pass
//! already-redacted stderr text. The higher-level `rank_recovery_actions`
//! function always redacts `stderr_tail`, recent event names, tried action
//! entries, and advisory hint rationale BEFORE truncation, hashing, or hint
//! evaluation, and returns immediately with zero heap allocations on the
//! success path.

use crate::contracts::health::{
    Fault, FaultClass, FaultCode, ProbeState, RecoveryPolicy, RecoveryRow, Unmatched,
};
use crate::contracts::{AppletContract, EffectReversibilityStatus};
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

/// The fallback action that is always eligible and never supplied by a caller.
pub const ESCALATE: &str = "escalate";
/// Confidence percent a model answer needs before its label is acted on.
pub const DEFAULT_MINIMUM_CONFIDENCE: u8 = 85;
/// Confidence percent an advisory `fault_hint` needs before `accepted` is true.
pub const DEFAULT_FAULT_HINT_MINIMUM_CONFIDENCE: u8 = 80;
/// Largest stderr tail kept in an evidence bundle, in bytes.
pub const STDERR_TAIL_LIMIT: usize = 2048;
/// Number of most recent event names kept in an evidence bundle.
pub const EVENT_LIMIT: usize = 20;
/// Failed ranked actions after which the next decision is `escalate`.
pub const FAILED_ACTION_LIMIT: u8 = 2;

/// One declared action for an applet or service, with its reversibility.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Candidate<'a> {
    pub(crate) name: &'a str,
    pub(crate) reversibility: EffectReversibilityStatus<'a>,
}

/// The closed label set for one incident: eligible action names in sorted
/// order, with `escalate` always last.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EligibleSet {
    labels: Vec<String>,
}

impl EligibleSet {
    pub(crate) fn labels(&self) -> &[String] {
        &self.labels
    }

    fn contains(&self, label: &str) -> bool {
        self.labels.iter().any(|candidate| candidate == label)
    }
}

/// Only reversible and confirmable actions are eligible. `Irreversible` and
/// `Undeclared` actions are dropped, and a caller-supplied `escalate` is an error.
pub(crate) fn eligible_actions(candidates: &[Candidate<'_>]) -> Result<EligibleSet> {
    let mut seen = BTreeSet::new();
    for candidate in candidates {
        if candidate.name == ESCALATE {
            bail!("action name {ESCALATE:?} is reserved for the escalation fallback");
        }
        if !seen.insert(candidate.name) {
            bail!(
                "candidate action {:?} is declared more than once",
                candidate.name
            );
        }
    }
    let mut labels: Vec<String> = candidates
        .iter()
        .filter(|candidate| is_eligible(candidate.reversibility))
        .map(|candidate| candidate.name.to_owned())
        .collect();
    labels.sort();
    labels.push(ESCALATE.to_owned());
    Ok(EligibleSet { labels })
}

fn is_eligible(status: EffectReversibilityStatus<'_>) -> bool {
    matches!(
        status,
        EffectReversibilityStatus::Reversible { .. }
            | EffectReversibilityStatus::Confirmable { .. }
    )
}

/// Guard state for one incident. It allows at most one model decision, and
/// once `FAILED_ACTION_LIMIT` ranked actions have failed it forces `escalate`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IncidentState {
    decided: bool,
    failed_actions: u8,
}

impl IncidentState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_failed_action(&mut self) {
        self.failed_actions = self.failed_actions.saturating_add(1);
    }

    pub fn mark_decided(&mut self) {
        self.decided = true;
    }

    pub fn failed_actions(&self) -> u8 {
        self.failed_actions
    }

    pub fn has_decided(&self) -> bool {
        self.decided
    }
}

/// What the classifier returned: a label and a confidence percent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Verdict {
    pub(crate) label: String,
    pub(crate) confidence: u8,
}

/// Who produced the decision. `Policy` is a guard or deterministic rule that
/// ran without the classifier; `Model` means the classifier / advisory hint
/// was consulted, and its result was then accepted or rejected by the
/// threshold and closed-label checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decider {
    Policy,
    Model,
}

/// Why the decision came out as it did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    ModelChoice,
    BelowMinimum,
    OutOfSet,
    InvalidConfidence,
    TwoFailedActions,
    AlreadyDecided,
}

/// The recorded outcome of one decision. It holds no evidence text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Decision {
    pub(crate) decided_by: Decider,
    pub(crate) labels: Vec<String>,
    pub(crate) choice: String,
    pub(crate) confidence: Option<u8>,
    pub(crate) reason: Reason,
}

/// Decide one incident. Guards run first and never call `classify`. A
/// consulted label is chosen only when it is in `eligible` and its confidence
/// is at least `minimum`, and otherwise the choice is `escalate`.
pub(crate) fn decide(
    state: &mut IncidentState,
    eligible: &EligibleSet,
    minimum: u8,
    classify: impl FnOnce(&[String]) -> Verdict,
) -> Decision {
    if state.failed_actions >= FAILED_ACTION_LIMIT {
        return guard_escalation(eligible, Reason::TwoFailedActions);
    }
    if state.decided {
        return guard_escalation(eligible, Reason::AlreadyDecided);
    }
    state.decided = true;

    let verdict = classify(eligible.labels());
    let (choice, reason) = if !eligible.contains(&verdict.label) {
        (ESCALATE.to_owned(), Reason::OutOfSet)
    } else if verdict.confidence > 100 {
        (ESCALATE.to_owned(), Reason::InvalidConfidence)
    } else if verdict.confidence < minimum {
        (ESCALATE.to_owned(), Reason::BelowMinimum)
    } else {
        (verdict.label, Reason::ModelChoice)
    };
    Decision {
        decided_by: Decider::Model,
        labels: eligible.labels().to_vec(),
        choice,
        confidence: Some(verdict.confidence),
        reason,
    }
}

fn guard_escalation(eligible: &EligibleSet, reason: Reason) -> Decision {
    Decision {
        decided_by: Decider::Policy,
        labels: eligible.labels().to_vec(),
        choice: ESCALATE.to_owned(),
        confidence: None,
        reason,
    }
}

/// One action already tried in the incident and how it ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriedAction {
    pub action: String,
    pub outcome: String,
}

/// Typed evidence for the classifier. `stderr_tail` must already be redacted
/// by `crate::redact` before it is passed in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceBundle {
    pub fault_code: String,
    pub fault_class: String,
    pub stderr_tail: String,
    pub last_events: Vec<String>,
    pub tried: Vec<TriedAction>,
}

impl EvidenceBundle {
    /// Builds a bundle. The stderr keeps its final `STDERR_TAIL_LIMIT` bytes,
    /// with the cut moved forward to a char boundary, and the events keep
    /// their final `EVENT_LIMIT` names.
    pub fn new(
        fault_code: &str,
        fault_class: &str,
        redacted_stderr: &str,
        events: &[String],
        tried: Vec<TriedAction>,
    ) -> Self {
        let start = events.len().saturating_sub(EVENT_LIMIT);
        Self {
            fault_code: fault_code.to_owned(),
            fault_class: fault_class.to_owned(),
            stderr_tail: tail_within(redacted_stderr, STDERR_TAIL_LIMIT).to_owned(),
            last_events: events.get(start..).unwrap_or_default().to_vec(),
            tried,
        }
    }

    /// SHA-256 of a canonical encoding: a version tag, then each string and
    /// count as a length-prefixed field in fixed order. Equal bundles hash
    /// equally, and different field values cannot produce the same encoding.
    pub fn sha256(&self) -> String {
        let mut canonical = Vec::new();
        push_field(&mut canonical, "execute.recovery.evidence.v1");
        push_field(&mut canonical, &self.fault_code);
        push_field(&mut canonical, &self.fault_class);
        push_field(&mut canonical, &self.stderr_tail);
        push_count(&mut canonical, self.last_events.len());
        for event in &self.last_events {
            push_field(&mut canonical, event);
        }
        push_count(&mut canonical, self.tried.len());
        for attempt in &self.tried {
            push_field(&mut canonical, &attempt.action);
            push_field(&mut canonical, &attempt.outcome);
        }
        let mut hash = Sha256::new();
        hash.update(&canonical);
        format!("{:x}", hash.finalize())
    }
}

fn push_field(buffer: &mut Vec<u8>, value: &str) {
    push_count(buffer, value.len());
    buffer.extend_from_slice(value.as_bytes());
}

fn push_count(buffer: &mut Vec<u8>, count: usize) {
    buffer.extend_from_slice(&(count as u64).to_be_bytes());
}

/// The longest suffix of `text` that is at most `limit` bytes and starts on a
/// char boundary.
fn tail_within(text: &str, limit: usize) -> &str {
    if text.len() <= limit {
        return text;
    }
    let mut start = text.len() - limit;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    text.get(start..).unwrap_or_default()
}

/// Owned mirror of [`EffectReversibilityStatus`] for ranking policies and
/// doctor/record output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ActionReversibility {
    Reversible { compensate: String },
    Confirmable { confirm_within_ms: u64 },
    Irreversible,
    Undeclared,
}

impl ActionReversibility {
    /// Only reversible and confirmable actions are eligible for ranking.
    pub fn is_eligible(&self) -> bool {
        matches!(self, Self::Reversible { .. } | Self::Confirmable { .. })
    }
}

impl From<EffectReversibilityStatus<'_>> for ActionReversibility {
    fn from(status: EffectReversibilityStatus<'_>) -> Self {
        match status {
            EffectReversibilityStatus::Reversible { compensate } => Self::Reversible {
                compensate: compensate.to_owned(),
            },
            EffectReversibilityStatus::Confirmable { confirm_within_ms } => {
                Self::Confirmable { confirm_within_ms }
            }
            EffectReversibilityStatus::Irreversible => Self::Irreversible,
            EffectReversibilityStatus::Undeclared => Self::Undeclared,
        }
    }
}

/// Estimated impact scope of a declared recovery action. Ordered from smallest
/// to largest blast radius.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlastRadius {
    Local,
    Dependency,
    Service,
    System,
}

impl BlastRadius {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Dependency => "dependency",
            Self::Service => "service",
            Self::System => "system",
        }
    }

    const fn score(self) -> u32 {
        match self {
            Self::Local => 30,
            Self::Dependency => 20,
            Self::Service => 10,
            Self::System => 0,
        }
    }
}

/// One declared action in a [`RecoveryRankingPolicy`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryActionSpec {
    pub name: String,
    pub effect: Option<String>,
    pub reversibility: ActionReversibility,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub precondition_probes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fault_classes: Vec<FaultClass>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fault_codes: Vec<FaultCode>,
    pub blast_radius: BlastRadius,
    pub retries_remaining: u32,
    pub backoff_ms: u64,
}

/// Policy input for [`rank_recovery_actions`], combining recovery rows,
/// `unmatched` mode, declared safe actions, and confidence thresholds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryRankingPolicy {
    pub unmatched: Unmatched,
    pub rows: Vec<RecoveryRow>,
    pub actions: Vec<RecoveryActionSpec>,
    pub minimum_confidence: u8,
    pub fault_hint_minimum_confidence: u8,
}

impl RecoveryRankingPolicy {
    /// Builds a ranking policy with default thresholds (`85` for action ranking,
    /// `80` for advisory fault hints).
    pub fn new(unmatched: Unmatched, actions: Vec<RecoveryActionSpec>) -> Self {
        Self {
            unmatched,
            rows: Vec::new(),
            actions,
            minimum_confidence: DEFAULT_MINIMUM_CONFIDENCE,
            fault_hint_minimum_confidence: DEFAULT_FAULT_HINT_MINIMUM_CONFIDENCE,
        }
    }

    /// Builds a ranking policy from a validated [`AppletContract`],
    /// [`RecoveryPolicy`], and per-row attempt counts.
    pub fn from_contract(
        contract: &AppletContract,
        policy: &RecoveryPolicy,
        attempts: &BTreeMap<usize, u32>,
    ) -> Self {
        let mut actions: Vec<RecoveryActionSpec> = Vec::new();
        for (index, row) in policy.rows.iter().enumerate() {
            if row.action == ESCALATE {
                continue;
            }
            let remaining = row
                .retries
                .saturating_sub(attempts.get(&index).copied().unwrap_or(0));
            if let Some(existing) = actions.iter_mut().find(|spec| spec.name == row.action) {
                existing.retries_remaining = existing.retries_remaining.saturating_add(remaining);
                if let Some(probe) = &row.when_failing {
                    if !existing.precondition_probes.contains(probe) {
                        existing.precondition_probes.push(probe.clone());
                    }
                }
                if let Some(class) = row.on.class {
                    if !existing.fault_classes.contains(&class) {
                        existing.fault_classes.push(class);
                    }
                }
                if let Some(code) = row.on.code {
                    if !existing.fault_codes.contains(&code) {
                        existing.fault_codes.push(code);
                    }
                }
                continue;
            }
            let reversibility = row
                .effect
                .as_deref()
                .map(|effect| ActionReversibility::from(contract.effect_reversibility(effect)))
                .unwrap_or(ActionReversibility::Undeclared);
            let blast_radius = derive_blast_radius(&row.action, row.effect.as_deref());
            actions.push(RecoveryActionSpec {
                name: row.action.clone(),
                effect: row.effect.clone(),
                reversibility,
                precondition_probes: row.when_failing.clone().into_iter().collect(),
                fault_classes: row.on.class.into_iter().collect(),
                fault_codes: row.on.code.into_iter().collect(),
                blast_radius,
                retries_remaining: remaining,
                backoff_ms: row.backoff_ms,
            });
        }
        Self {
            unmatched: policy.unmatched,
            rows: policy.rows.clone(),
            actions,
            minimum_confidence: DEFAULT_MINIMUM_CONFIDENCE,
            fault_hint_minimum_confidence: DEFAULT_FAULT_HINT_MINIMUM_CONFIDENCE,
        }
    }
}

/// Failure context handed to [`rank_recovery_actions`].
///
/// When `fault` is `None`, the caller is on the success path and
/// `rank_recovery_actions` returns immediately without redacting, hashing,
/// sorting, or allocating.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FailureContext {
    pub fault: Option<Fault>,
    pub stderr_tail: String,
    pub last_events: Vec<String>,
    pub tried: Vec<TriedAction>,
    pub probe_states: BTreeMap<String, ProbeState>,
    pub row_attempts: BTreeMap<usize, u32>,
    pub incident_state: IncidentState,
    /// Caller-supplied secret literals passed directly to `crate::redact`.
    pub redact_literals: Vec<String>,
}

impl FailureContext {
    /// Zero-cost success-path context (`fault: None`).
    pub fn success() -> Self {
        Self::default()
    }

    /// Minimal failure-path context for one fault.
    pub fn for_fault(fault: Fault) -> Self {
        Self {
            fault: Some(fault),
            ..Self::default()
        }
    }
}

/// Advisory input from a classifier fixture (`jev.classify`).
///
/// `code` never replaces the recorded `fault.code`; programs may branch on it
/// only through `accepted`. `suggested_action` is checked against the closed
/// eligible set and threshold before it can ever be selected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FaultHint {
    pub code: FaultCode,
    pub confidence: u8,
    pub accepted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_confidence: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rationale: Option<String>,
}

impl FaultHint {
    /// Builds an advisory fault code hint evaluated against
    /// [`DEFAULT_FAULT_HINT_MINIMUM_CONFIDENCE`] (80).
    pub fn new(code: FaultCode, confidence: u8) -> Self {
        Self {
            code,
            confidence,
            accepted: confidence <= 100 && confidence >= DEFAULT_FAULT_HINT_MINIMUM_CONFIDENCE,
            suggested_action: None,
            action_confidence: None,
            rationale: None,
        }
    }

    /// Attaches an advisory action choice and confidence percent.
    pub fn with_suggested_action(mut self, action: impl Into<String>, confidence: u8) -> Self {
        self.suggested_action = Some(action.into());
        self.action_confidence = Some(confidence);
        self
    }

    /// Attaches free-form diagnostic rationale (redacted before use or output).
    pub fn with_rationale(mut self, rationale: impl Into<String>) -> Self {
        self.rationale = Some(rationale.into());
        self
    }
}

/// Redacted, threshold-checked copy of a [`FaultHint`] stored on a decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvaluatedFaultHint {
    pub code: FaultCode,
    pub confidence: u8,
    pub accepted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redacted_rationale: Option<String>,
}

/// High-level outcome of [`rank_recovery_actions`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RankingStatus {
    SkippedOnSuccess,
    TableMatched,
    Ranked,
    Escalated,
    UnmatchedFail,
}

impl RankingStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SkippedOnSuccess => "skipped_on_success",
            Self::TableMatched => "table_matched",
            Self::Ranked => "ranked",
            Self::Escalated => "escalated",
            Self::UnmatchedFail => "unmatched_fail",
        }
    }
}

/// Detailed reason for a [`RecoveryRankingDecision`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RankingReason {
    SuccessPath,
    TableRowMatched,
    TableRowDeclaredEscalate,
    TableRowIrreversible,
    TableRowUndeclared,
    UnmatchedFail,
    UnmatchedEscalate,
    DeterministicRank,
    ModelChoice,
    BelowMinimum,
    OutOfSet,
    InvalidConfidence,
    TwoFailedActions,
    AlreadyDecided,
    NoEligibleActions,
}

impl RankingReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SuccessPath => "success_path",
            Self::TableRowMatched => "table_row_matched",
            Self::TableRowDeclaredEscalate => "table_row_declared_escalate",
            Self::TableRowIrreversible => "table_row_irreversible",
            Self::TableRowUndeclared => "table_row_undeclared",
            Self::UnmatchedFail => "unmatched_fail",
            Self::UnmatchedEscalate => "unmatched_escalate",
            Self::DeterministicRank => "deterministic_rank",
            Self::ModelChoice => "model_choice",
            Self::BelowMinimum => "below_minimum",
            Self::OutOfSet => "out_of_set",
            Self::InvalidConfidence => "invalid_confidence",
            Self::TwoFailedActions => "two_failed_actions",
            Self::AlreadyDecided => "already_decided",
            Self::NoEligibleActions => "no_eligible_actions",
        }
    }
}

/// Why a declared policy action was excluded from the eligible ranking set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExclusionReason {
    Irreversible,
    UndeclaredReversibility,
    RetriesExhausted,
    ReservedName,
    Duplicate,
}

impl ExclusionReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Irreversible => "irreversible",
            Self::UndeclaredReversibility => "undeclared_reversibility",
            Self::RetriesExhausted => "retries_exhausted",
            Self::ReservedName => "reserved_name",
            Self::Duplicate => "duplicate",
        }
    }
}

/// A declared action that was refused entry into the eligible ranking set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExcludedAction {
    pub action: String,
    pub reason: ExclusionReason,
}

/// Advisory action suggestion that was rejected by closed-set or threshold guards.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefusedAdvisoryAction {
    pub action: String,
    pub reason: Reason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<u8>,
}

/// Component scores for one eligible declared action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScoreBreakdown {
    pub reversibility_score: u32,
    pub precondition_score: u32,
    pub blast_radius_score: u32,
    pub tried_penalty: u32,
    pub total_score: u32,
}

/// One eligible declared action and its deterministic score.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RankedActionScore {
    pub action: String,
    pub effect: Option<String>,
    pub reversibility: ActionReversibility,
    pub blast_radius: BlastRadius,
    pub backoff_ms: u64,
    pub score: ScoreBreakdown,
}

/// Structured output of [`rank_recovery_actions`]. Holds no raw secrets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryRankingDecision {
    pub status: RankingStatus,
    pub decided_by: Decider,
    pub reason: RankingReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub table_row: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub eligible_labels: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ranked: Vec<RankedActionScore>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded_actions: Vec<ExcludedAction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redacted_stderr_tail: Option<String>,
    pub redaction_count: usize,
    pub fault_hint_accepted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fault_hint: Option<EvaluatedFaultHint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused_advisory_action: Option<RefusedAdvisoryAction>,
    pub failed_actions: u8,
    pub dry_run: bool,
}

impl RecoveryRankingDecision {
    /// Zero-allocation decision returned on the success path (`fault: None`).
    pub fn skipped_on_success() -> Self {
        Self {
            status: RankingStatus::SkippedOnSuccess,
            decided_by: Decider::Policy,
            reason: RankingReason::SuccessPath,
            selected_action: None,
            confidence: None,
            table_row: None,
            eligible_labels: Vec::new(),
            ranked: Vec::new(),
            excluded_actions: Vec::new(),
            evidence_sha256: None,
            redacted_stderr_tail: None,
            redaction_count: 0,
            fault_hint_accepted: false,
            fault_hint: None,
            refused_advisory_action: None,
            failed_actions: 0,
            dry_run: false,
        }
    }
}

/// Redact a [`FailureContext`] into a bounded [`EvidenceBundle`] before any
/// advisory hint evaluation or classifier call.
///
/// Full text is always redacted *before* truncating to [`STDERR_TAIL_LIMIT`] so
/// a secret straddling the tail boundary cannot leave an unredacted fragment.
pub fn redact_failure_context(context: &FailureContext) -> (EvidenceBundle, usize) {
    let literal_refs: Vec<&str> = context.redact_literals.iter().map(String::as_str).collect();
    let mut redaction_count = 0usize;

    let (redacted_stderr, stderr_hits) = redact_context_text(&context.stderr_tail, &literal_refs);
    redaction_count = redaction_count.saturating_add(stderr_hits);

    let event_start = context.last_events.len().saturating_sub(EVENT_LIMIT);
    let mut redacted_events = Vec::with_capacity(context.last_events.len() - event_start);
    for event in context.last_events.get(event_start..).unwrap_or_default() {
        let (clean, hits) = redact_context_text(event, &literal_refs);
        redaction_count = redaction_count.saturating_add(hits);
        redacted_events.push(clean);
    }

    let mut redacted_tried = Vec::with_capacity(context.tried.len());
    for attempt in &context.tried {
        let (action, action_hits) = redact_context_text(&attempt.action, &literal_refs);
        let (outcome, outcome_hits) = redact_context_text(&attempt.outcome, &literal_refs);
        redaction_count = redaction_count
            .saturating_add(action_hits)
            .saturating_add(outcome_hits);
        redacted_tried.push(TriedAction { action, outcome });
    }

    let (fault_code, fault_class) = match context.fault {
        Some(fault) => (
            fault.code.map(FaultCode::as_str).unwrap_or("none"),
            fault.class.as_str(),
        ),
        None => ("none", "none"),
    };
    let bundle = EvidenceBundle::new(
        fault_code,
        fault_class,
        &redacted_stderr,
        &redacted_events,
        redacted_tried,
    );
    (bundle, redaction_count)
}

/// Deterministic + advisory recovery ranking for one incident (#390).
///
/// Guarantees:
/// - **Zero success-path overhead**: returns immediately with zero heap
///   allocations, no redaction, and no hashing when `failure_context.fault` is `None`.
/// - **Table row wins**: when a matching row in `policy.rows` applies, returns
///   `TableMatched` without consulting advisory hints.
/// - **Strict closed set**: ranked actions come exclusively from declared
///   reversible/confirmable actions in `policy.actions` with retries remaining,
///   plus `escalate`. Undeclared, irreversible, undeclared-reversibility, or
///   exhausted advisory suggestions are refused (`OutOfSet`) and escalate.
/// - **Redaction first**: `stderr_tail`, recent events, tried actions, hint
///   rationale, and refused advisory labels are redacted via `crate::redact`
///   before truncation, hashing, or returning.
/// - **Loop guards**: after two failed ranked actions or a prior model decision
///   in the same incident, forces `escalate` with `Decider::Policy`.
pub fn rank_recovery_actions(
    policy: &RecoveryRankingPolicy,
    failure_context: &FailureContext,
    fault_hint: Option<&FaultHint>,
) -> RecoveryRankingDecision {
    let Some(fault) = failure_context.fault else {
        return RecoveryRankingDecision::skipped_on_success();
    };

    if let Some(matched) = matching_table_row(
        policy,
        fault,
        &failure_context.probe_states,
        &failure_context.row_attempts,
    ) {
        return match matched {
            TableMatchOutcome::Act { row, action } => RecoveryRankingDecision {
                status: RankingStatus::TableMatched,
                decided_by: Decider::Policy,
                reason: RankingReason::TableRowMatched,
                selected_action: Some(action),
                confidence: None,
                table_row: Some(row),
                eligible_labels: Vec::new(),
                ranked: Vec::new(),
                excluded_actions: Vec::new(),
                evidence_sha256: None,
                redacted_stderr_tail: None,
                redaction_count: 0,
                fault_hint_accepted: false,
                fault_hint: None,
                refused_advisory_action: None,
                failed_actions: failure_context.incident_state.failed_actions(),
                dry_run: false,
            },
            TableMatchOutcome::Escalate { row, reason } => RecoveryRankingDecision {
                status: RankingStatus::Escalated,
                decided_by: Decider::Policy,
                reason,
                selected_action: Some(ESCALATE.to_owned()),
                confidence: None,
                table_row: Some(row),
                eligible_labels: vec![ESCALATE.to_owned()],
                ranked: Vec::new(),
                excluded_actions: Vec::new(),
                evidence_sha256: None,
                redacted_stderr_tail: None,
                redaction_count: 0,
                fault_hint_accepted: false,
                fault_hint: None,
                refused_advisory_action: None,
                failed_actions: failure_context.incident_state.failed_actions(),
                dry_run: false,
            },
        };
    }

    match policy.unmatched {
        Unmatched::Fail => {
            return RecoveryRankingDecision {
                status: RankingStatus::UnmatchedFail,
                decided_by: Decider::Policy,
                reason: RankingReason::UnmatchedFail,
                selected_action: None,
                confidence: None,
                table_row: None,
                eligible_labels: Vec::new(),
                ranked: Vec::new(),
                excluded_actions: Vec::new(),
                evidence_sha256: None,
                redacted_stderr_tail: None,
                redaction_count: 0,
                fault_hint_accepted: false,
                fault_hint: None,
                refused_advisory_action: None,
                failed_actions: failure_context.incident_state.failed_actions(),
                dry_run: false,
            };
        }
        Unmatched::Escalate => {
            return RecoveryRankingDecision {
                status: RankingStatus::Escalated,
                decided_by: Decider::Policy,
                reason: RankingReason::UnmatchedEscalate,
                selected_action: Some(ESCALATE.to_owned()),
                confidence: None,
                table_row: None,
                eligible_labels: vec![ESCALATE.to_owned()],
                ranked: Vec::new(),
                excluded_actions: Vec::new(),
                evidence_sha256: None,
                redacted_stderr_tail: None,
                redaction_count: 0,
                fault_hint_accepted: false,
                fault_hint: None,
                refused_advisory_action: None,
                failed_actions: failure_context.incident_state.failed_actions(),
                dry_run: false,
            };
        }
        Unmatched::Rank => {}
    }

    if failure_context.incident_state.failed_actions() >= FAILED_ACTION_LIMIT {
        return RecoveryRankingDecision {
            status: RankingStatus::Escalated,
            decided_by: Decider::Policy,
            reason: RankingReason::TwoFailedActions,
            selected_action: Some(ESCALATE.to_owned()),
            confidence: None,
            table_row: None,
            eligible_labels: eligible_labels_from_policy(&policy.actions),
            ranked: Vec::new(),
            excluded_actions: Vec::new(),
            evidence_sha256: None,
            redacted_stderr_tail: None,
            redaction_count: 0,
            fault_hint_accepted: false,
            fault_hint: None,
            refused_advisory_action: None,
            failed_actions: failure_context.incident_state.failed_actions(),
            dry_run: false,
        };
    }

    if failure_context.incident_state.has_decided() {
        return RecoveryRankingDecision {
            status: RankingStatus::Escalated,
            decided_by: Decider::Policy,
            reason: RankingReason::AlreadyDecided,
            selected_action: Some(ESCALATE.to_owned()),
            confidence: None,
            table_row: None,
            eligible_labels: eligible_labels_from_policy(&policy.actions),
            ranked: Vec::new(),
            excluded_actions: Vec::new(),
            evidence_sha256: None,
            redacted_stderr_tail: None,
            redaction_count: 0,
            fault_hint_accepted: false,
            fault_hint: None,
            refused_advisory_action: None,
            failed_actions: failure_context.incident_state.failed_actions(),
            dry_run: false,
        };
    }

    // Redact context BEFORE any advisory hint evaluation, truncation, or hashing.
    let (bundle, mut redaction_count) = redact_failure_context(failure_context);
    let literal_refs: Vec<&str> = failure_context
        .redact_literals
        .iter()
        .map(String::as_str)
        .collect();
    let evidence_sha256 = bundle.sha256();
    let redacted_stderr_tail = Some(bundle.stderr_tail.clone());

    let (evaluated_hint, accepted_hint_code) = match fault_hint {
        Some(hint) => {
            let accepted =
                hint.confidence <= 100 && hint.confidence >= policy.fault_hint_minimum_confidence;
            let redacted_rationale = hint.rationale.as_deref().map(|text| {
                let (clean, hits) = redact_context_text(text, &literal_refs);
                redaction_count = redaction_count.saturating_add(hits);
                clean
            });
            let code_for_bonus = if accepted && fault.code.is_none() {
                Some(hint.code)
            } else {
                None
            };
            (
                Some(EvaluatedFaultHint {
                    code: hint.code,
                    confidence: hint.confidence,
                    accepted,
                    redacted_rationale,
                }),
                code_for_bonus,
            )
        }
        None => (None, None),
    };
    let fault_hint_accepted = evaluated_hint.as_ref().is_some_and(|hint| hint.accepted);

    let (eligible_specs, excluded_actions) = partition_policy_actions(&policy.actions);
    let mut eligible_labels: Vec<String> = eligible_specs
        .iter()
        .map(|spec| spec.name.clone())
        .collect();
    eligible_labels.sort();
    eligible_labels.push(ESCALATE.to_owned());

    let mut ranked: Vec<RankedActionScore> = eligible_specs
        .iter()
        .map(|spec| {
            let score = score_action(
                spec,
                fault,
                accepted_hint_code,
                &failure_context.probe_states,
                &bundle.tried,
            );
            RankedActionScore {
                action: spec.name.clone(),
                effect: spec.effect.clone(),
                reversibility: spec.reversibility.clone(),
                blast_radius: spec.blast_radius,
                backoff_ms: spec.backoff_ms,
                score,
            }
        })
        .collect();

    ranked.sort_by(|a, b| {
        b.score
            .total_score
            .cmp(&a.score.total_score)
            .then_with(|| {
                b.score
                    .reversibility_score
                    .cmp(&a.score.reversibility_score)
            })
            .then_with(|| a.blast_radius.cmp(&b.blast_radius))
            .then_with(|| b.score.precondition_score.cmp(&a.score.precondition_score))
            .then_with(|| a.action.cmp(&b.action))
    });

    if let Some(suggested_raw) = fault_hint.and_then(|hint| hint.suggested_action.as_deref()) {
        let confidence = fault_hint
            .and_then(|hint| hint.action_confidence)
            .unwrap_or(0);
        if !eligible_labels.iter().any(|label| label == suggested_raw) {
            let (clean_suggested, hits) = redact_context_text(suggested_raw, &literal_refs);
            redaction_count = redaction_count.saturating_add(hits);
            return RecoveryRankingDecision {
                status: RankingStatus::Escalated,
                decided_by: Decider::Model,
                reason: RankingReason::OutOfSet,
                selected_action: Some(ESCALATE.to_owned()),
                confidence: Some(confidence),
                table_row: None,
                eligible_labels,
                ranked,
                excluded_actions,
                evidence_sha256: Some(evidence_sha256),
                redacted_stderr_tail,
                redaction_count,
                fault_hint_accepted,
                fault_hint: evaluated_hint,
                refused_advisory_action: Some(RefusedAdvisoryAction {
                    action: clean_suggested,
                    reason: Reason::OutOfSet,
                    confidence: Some(confidence),
                }),
                failed_actions: failure_context.incident_state.failed_actions(),
                dry_run: false,
            };
        }
        if confidence > 100 {
            return RecoveryRankingDecision {
                status: RankingStatus::Escalated,
                decided_by: Decider::Model,
                reason: RankingReason::InvalidConfidence,
                selected_action: Some(ESCALATE.to_owned()),
                confidence: Some(confidence),
                table_row: None,
                eligible_labels,
                ranked,
                excluded_actions,
                evidence_sha256: Some(evidence_sha256),
                redacted_stderr_tail,
                redaction_count,
                fault_hint_accepted,
                fault_hint: evaluated_hint,
                refused_advisory_action: Some(RefusedAdvisoryAction {
                    action: suggested_raw.to_owned(),
                    reason: Reason::InvalidConfidence,
                    confidence: Some(confidence),
                }),
                failed_actions: failure_context.incident_state.failed_actions(),
                dry_run: false,
            };
        }
        if confidence < policy.minimum_confidence {
            return RecoveryRankingDecision {
                status: RankingStatus::Escalated,
                decided_by: Decider::Model,
                reason: RankingReason::BelowMinimum,
                selected_action: Some(ESCALATE.to_owned()),
                confidence: Some(confidence),
                table_row: None,
                eligible_labels,
                ranked,
                excluded_actions,
                evidence_sha256: Some(evidence_sha256),
                redacted_stderr_tail,
                redaction_count,
                fault_hint_accepted,
                fault_hint: evaluated_hint,
                refused_advisory_action: Some(RefusedAdvisoryAction {
                    action: suggested_raw.to_owned(),
                    reason: Reason::BelowMinimum,
                    confidence: Some(confidence),
                }),
                failed_actions: failure_context.incident_state.failed_actions(),
                dry_run: false,
            };
        }
        let status = if suggested_raw == ESCALATE {
            RankingStatus::Escalated
        } else {
            RankingStatus::Ranked
        };
        return RecoveryRankingDecision {
            status,
            decided_by: Decider::Model,
            reason: RankingReason::ModelChoice,
            selected_action: Some(suggested_raw.to_owned()),
            confidence: Some(confidence),
            table_row: None,
            eligible_labels,
            ranked,
            excluded_actions,
            evidence_sha256: Some(evidence_sha256),
            redacted_stderr_tail,
            redaction_count,
            fault_hint_accepted,
            fault_hint: evaluated_hint,
            refused_advisory_action: None,
            failed_actions: failure_context.incident_state.failed_actions(),
            dry_run: false,
        };
    }

    if let Some(best) = ranked.first() {
        RecoveryRankingDecision {
            status: RankingStatus::Ranked,
            decided_by: Decider::Policy,
            reason: RankingReason::DeterministicRank,
            selected_action: Some(best.action.clone()),
            confidence: None,
            table_row: None,
            eligible_labels,
            ranked,
            excluded_actions,
            evidence_sha256: Some(evidence_sha256),
            redacted_stderr_tail,
            redaction_count,
            fault_hint_accepted,
            fault_hint: evaluated_hint,
            refused_advisory_action: None,
            failed_actions: failure_context.incident_state.failed_actions(),
            dry_run: false,
        }
    } else {
        RecoveryRankingDecision {
            status: RankingStatus::Escalated,
            decided_by: Decider::Policy,
            reason: RankingReason::NoEligibleActions,
            selected_action: Some(ESCALATE.to_owned()),
            confidence: None,
            table_row: None,
            eligible_labels,
            ranked,
            excluded_actions,
            evidence_sha256: Some(evidence_sha256),
            redacted_stderr_tail,
            redaction_count,
            fault_hint_accepted,
            fault_hint: evaluated_hint,
            refused_advisory_action: None,
            failed_actions: failure_context.incident_state.failed_actions(),
            dry_run: false,
        }
    }
}

enum TableMatchOutcome {
    Act { row: usize, action: String },
    Escalate { row: usize, reason: RankingReason },
}

fn matching_table_row(
    policy: &RecoveryRankingPolicy,
    fault: Fault,
    probe_states: &BTreeMap<String, ProbeState>,
    row_attempts: &BTreeMap<usize, u32>,
) -> Option<TableMatchOutcome> {
    for (index, row) in policy.rows.iter().enumerate() {
        let matched = match (row.on.code, row.on.class) {
            (Some(code), None) => fault.code == Some(code),
            (None, Some(class)) => fault.class == class,
            _ => false,
        };
        if !matched {
            continue;
        }
        if let Some(probe) = row.when_failing.as_deref() {
            if probe_states.get(probe) != Some(&ProbeState::Failing) {
                continue;
            }
        }
        if row.action == ESCALATE {
            return Some(TableMatchOutcome::Escalate {
                row: index,
                reason: RankingReason::TableRowDeclaredEscalate,
            });
        }
        let spec = policy.actions.iter().find(|spec| spec.name == row.action);
        match spec.map(|spec| &spec.reversibility) {
            Some(ActionReversibility::Irreversible) => {
                return Some(TableMatchOutcome::Escalate {
                    row: index,
                    reason: RankingReason::TableRowIrreversible,
                });
            }
            Some(ActionReversibility::Undeclared) | None => {
                return Some(TableMatchOutcome::Escalate {
                    row: index,
                    reason: RankingReason::TableRowUndeclared,
                });
            }
            Some(
                ActionReversibility::Reversible { .. } | ActionReversibility::Confirmable { .. },
            ) => {}
        }
        let used = row_attempts.get(&index).copied().unwrap_or(0);
        if used >= row.retries {
            continue;
        }
        return Some(TableMatchOutcome::Act {
            row: index,
            action: row.action.clone(),
        });
    }
    None
}

fn partition_policy_actions<'a>(
    actions: &'a [RecoveryActionSpec],
) -> (Vec<&'a RecoveryActionSpec>, Vec<ExcludedAction>) {
    let mut seen = BTreeSet::new();
    let mut eligible = Vec::new();
    let mut excluded = Vec::new();
    for spec in actions {
        if spec.name == ESCALATE {
            excluded.push(ExcludedAction {
                action: spec.name.clone(),
                reason: ExclusionReason::ReservedName,
            });
            continue;
        }
        if !seen.insert(spec.name.as_str()) {
            excluded.push(ExcludedAction {
                action: spec.name.clone(),
                reason: ExclusionReason::Duplicate,
            });
            continue;
        }
        match spec.reversibility {
            ActionReversibility::Irreversible => {
                excluded.push(ExcludedAction {
                    action: spec.name.clone(),
                    reason: ExclusionReason::Irreversible,
                });
            }
            ActionReversibility::Undeclared => {
                excluded.push(ExcludedAction {
                    action: spec.name.clone(),
                    reason: ExclusionReason::UndeclaredReversibility,
                });
            }
            ActionReversibility::Reversible { .. } | ActionReversibility::Confirmable { .. } => {
                if spec.retries_remaining == 0 {
                    excluded.push(ExcludedAction {
                        action: spec.name.clone(),
                        reason: ExclusionReason::RetriesExhausted,
                    });
                } else {
                    eligible.push(spec);
                }
            }
        }
    }
    (eligible, excluded)
}

fn eligible_labels_from_policy(actions: &[RecoveryActionSpec]) -> Vec<String> {
    let (eligible, _) = partition_policy_actions(actions);
    let mut labels: Vec<String> = eligible.into_iter().map(|spec| spec.name.clone()).collect();
    labels.sort();
    labels.push(ESCALATE.to_owned());
    labels
}

fn score_action(
    spec: &RecoveryActionSpec,
    fault: Fault,
    accepted_hint_code: Option<FaultCode>,
    probe_states: &BTreeMap<String, ProbeState>,
    tried: &[TriedAction],
) -> ScoreBreakdown {
    let reversibility_score: u32 = match spec.reversibility {
        ActionReversibility::Reversible { .. } => 40,
        ActionReversibility::Confirmable { .. } => 20,
        ActionReversibility::Irreversible | ActionReversibility::Undeclared => 0,
    };

    let probe_score: u32 = if spec.precondition_probes.is_empty() {
        15
    } else {
        let failing_count = spec
            .precondition_probes
            .iter()
            .filter(|probe| probe_states.get(*probe) == Some(&ProbeState::Failing))
            .count();
        if failing_count == spec.precondition_probes.len() {
            25
        } else if failing_count > 0 {
            10
        } else {
            0
        }
    };

    let fault_score: u32 = if fault
        .code
        .is_some_and(|code| spec.fault_codes.contains(&code))
    {
        20
    } else if spec.fault_classes.contains(&fault.class) {
        15
    } else if accepted_hint_code.is_some_and(|code| spec.fault_codes.contains(&code)) {
        10
    } else {
        0
    };

    let precondition_score = probe_score.saturating_add(fault_score);
    let blast_radius_score = spec.blast_radius.score();
    let failed_tries = tried
        .iter()
        .filter(|entry| entry.action == spec.name && entry.outcome != "succeeded")
        .count() as u32;
    let tried_penalty = failed_tries.saturating_mul(15);

    let gross = reversibility_score
        .saturating_add(precondition_score)
        .saturating_add(blast_radius_score);
    let total_score = gross.saturating_sub(tried_penalty);

    ScoreBreakdown {
        reversibility_score,
        precondition_score,
        blast_radius_score,
        tried_penalty,
        total_score,
    }
}

fn derive_blast_radius(action: &str, effect: Option<&str>) -> BlastRadius {
    let is_token = |text: &str, words: &[&str]| {
        text.split(['.', '_', '-', ':', '/'])
            .any(|token| words.iter().any(|word| token.eq_ignore_ascii_case(word)))
    };
    let matches_any =
        |words: &[&str]| is_token(action, words) || effect.is_some_and(|e| is_token(e, words));
    if matches_any(&["system", "reboot", "shutdown", "kernel", "wipe", "host"]) {
        BlastRadius::System
    } else if matches_any(&["service", "daemon", "restart", "reload", "bus", "session"]) {
        BlastRadius::Service
    } else if matches_any(&[
        "dep",
        "dependency",
        "net",
        "network",
        "socket",
        "device",
        "db",
        "database",
    ]) {
        BlastRadius::Dependency
    } else {
        BlastRadius::Local
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn redact_context_text(input: &str, literals: &[&str]) -> (String, usize) {
    if input.is_empty() {
        return (String::new(), 0);
    }
    match crate::redact::redact_text(input, literals) {
        Ok(redaction) => (redaction.text, redaction.counts.total()),
        Err(_) => ("<redacted-unparseable-context>".to_owned(), 1),
    }
}

#[cfg(target_arch = "wasm32")]
fn redact_context_text(input: &str, _literals: &[&str]) -> (String, usize) {
    if input.is_empty() {
        (String::new(), 0)
    } else {
        ("<redacted>".to_owned(), 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contracts::health::{RankCandidate, RecoveryStep};
    use std::cell::Cell;

    fn reversible(name: &str) -> Candidate<'_> {
        Candidate {
            name,
            reversibility: EffectReversibilityStatus::Reversible {
                compensate: "service.undo",
            },
        }
    }

    fn set(names: &[&str]) -> EligibleSet {
        let candidates: Vec<Candidate<'_>> = names.iter().map(|name| reversible(name)).collect();
        eligible_actions(&candidates).expect("fixture set is valid")
    }

    fn verdict(label: &str, confidence: u8) -> Verdict {
        Verdict {
            label: label.to_owned(),
            confidence,
        }
    }

    #[test]
    fn eligibility_keeps_only_reversible_and_confirmable_kinds() {
        let candidates = [
            reversible("restart_bus"),
            Candidate {
                name: "pause_device",
                reversibility: EffectReversibilityStatus::Confirmable {
                    confirm_within_ms: 5000,
                },
            },
            Candidate {
                name: "wipe_cache",
                reversibility: EffectReversibilityStatus::Irreversible,
            },
            Candidate {
                name: "mystery",
                reversibility: EffectReversibilityStatus::Undeclared,
            },
        ];
        let eligible = eligible_actions(&candidates).expect("valid candidates");
        assert_eq!(
            eligible.labels(),
            ["pause_device", "restart_bus", "escalate"]
        );
    }

    #[test]
    fn escalate_is_always_present_and_reserved() {
        let empty = eligible_actions(&[]).expect("empty is valid");
        assert_eq!(empty.labels(), ["escalate"]);

        let refused = eligible_actions(&[reversible("escalate")]);
        assert!(refused.is_err(), "caller-supplied escalate must be refused");
    }

    #[test]
    fn duplicate_candidate_names_are_refused() {
        let duplicated = eligible_actions(&[reversible("restart_bus"), reversible("restart_bus")]);
        assert!(duplicated.is_err());
    }

    #[test]
    fn confident_in_set_answer_is_chosen() {
        let eligible = set(&["restart_bus", "restart_dep"]);
        let mut state = IncidentState::new();
        let decision = decide(&mut state, &eligible, 85, |_: &[String]| {
            verdict("restart_dep", 90)
        });
        assert_eq!(decision.choice, "restart_dep");
        assert_eq!(decision.decided_by, Decider::Model);
        assert_eq!(decision.reason, Reason::ModelChoice);
        assert_eq!(decision.confidence, Some(90));
        assert!(state.has_decided());
    }

    #[test]
    fn answer_at_default_threshold_is_chosen_and_below_escalates() {
        let eligible = set(&["restart_dep"]);
        let mut at = IncidentState::new();
        let chosen = decide(
            &mut at,
            &eligible,
            DEFAULT_MINIMUM_CONFIDENCE,
            |_: &[String]| verdict("restart_dep", DEFAULT_MINIMUM_CONFIDENCE),
        );
        assert_eq!(chosen.choice, "restart_dep");

        let mut below = IncidentState::new();
        let escalated = decide(
            &mut below,
            &eligible,
            DEFAULT_MINIMUM_CONFIDENCE,
            |_: &[String]| verdict("restart_dep", DEFAULT_MINIMUM_CONFIDENCE - 1),
        );
        assert_eq!(escalated.choice, ESCALATE);
        assert_eq!(escalated.reason, Reason::BelowMinimum);
        assert_eq!(escalated.decided_by, Decider::Model);
    }

    #[test]
    fn label_outside_the_closed_set_escalates_with_reason() {
        let eligible = set(&["restart_dep"]);
        let mut state = IncidentState::new();
        let decision = decide(&mut state, &eligible, 85, |_: &[String]| {
            verdict("rm_everything", 99)
        });
        assert_eq!(decision.choice, ESCALATE);
        assert_eq!(decision.reason, Reason::OutOfSet);
        assert_eq!(decision.labels, ["restart_dep", "escalate"]);
    }

    #[test]
    fn confidence_above_one_hundred_escalates() {
        let eligible = set(&["restart_dep"]);
        let mut state = IncidentState::new();
        let decision = decide(&mut state, &eligible, 85, |_: &[String]| {
            verdict("restart_dep", 200)
        });
        assert_eq!(decision.choice, ESCALATE);
        assert_eq!(decision.reason, Reason::InvalidConfidence);
    }

    #[test]
    fn second_decision_in_one_incident_does_not_call_classifier() {
        let eligible = set(&["restart_dep"]);
        let calls = Cell::new(0u32);
        let mut state = IncidentState::new();

        let first = decide(&mut state, &eligible, 85, |_: &[String]| {
            calls.set(calls.get() + 1);
            verdict("restart_dep", 95)
        });
        assert_eq!(first.choice, "restart_dep");
        assert_eq!(calls.get(), 1);

        let second = decide(&mut state, &eligible, 85, |_: &[String]| {
            calls.set(calls.get() + 1);
            verdict("restart_dep", 95)
        });
        assert_eq!(calls.get(), 1, "classifier must not run a second time");
        assert_eq!(second.choice, ESCALATE);
        assert_eq!(second.decided_by, Decider::Policy);
        assert_eq!(second.reason, Reason::AlreadyDecided);
        assert_eq!(second.confidence, None);
    }

    #[test]
    fn two_failed_actions_force_escalate_without_classifier() {
        let eligible = set(&["restart_dep"]);
        let calls = Cell::new(0u32);

        let mut one_failure = IncidentState::new();
        one_failure.record_failed_action();
        let still_ranked = decide(&mut one_failure, &eligible, 85, |_: &[String]| {
            calls.set(calls.get() + 1);
            verdict("restart_dep", 95)
        });
        assert_eq!(still_ranked.choice, "restart_dep");
        assert_eq!(calls.get(), 1);

        let mut two_failures = IncidentState::new();
        two_failures.record_failed_action();
        two_failures.record_failed_action();
        assert_eq!(two_failures.failed_actions(), 2);
        let forced = decide(&mut two_failures, &eligible, 85, |_: &[String]| {
            calls.set(calls.get() + 1);
            verdict("restart_dep", 95)
        });
        assert_eq!(calls.get(), 1, "classifier must not run after two failures");
        assert_eq!(forced.choice, ESCALATE);
        assert_eq!(forced.decided_by, Decider::Policy);
        assert_eq!(forced.reason, Reason::TwoFailedActions);
    }

    #[test]
    fn stderr_tail_cap_never_splits_a_multibyte_character() {
        // Each euro sign is three bytes, so a 2048-byte suffix would start mid-character.
        let stderr = "\u{20ac}".repeat(1000);
        let tail = tail_within(&stderr, STDERR_TAIL_LIMIT);
        assert!(tail.len() <= STDERR_TAIL_LIMIT);
        assert_eq!(tail.len(), 2046);
        assert!(tail.chars().all(|c| c == '\u{20ac}'));

        let short = "fine";
        assert_eq!(tail_within(short, STDERR_TAIL_LIMIT), short);
    }

    #[test]
    fn evidence_keeps_only_the_last_event_names() {
        let events: Vec<String> = (0..25).map(|index| format!("event.{index}")).collect();
        let bundle = EvidenceBundle::new("exit.1", "dependency_down", "", &events, Vec::new());
        assert_eq!(bundle.last_events.len(), EVENT_LIMIT);
        assert_eq!(
            bundle.last_events.first().map(String::as_str),
            Some("event.5")
        );
        assert_eq!(
            bundle.last_events.last().map(String::as_str),
            Some("event.24")
        );
    }

    fn sample_bundle() -> EvidenceBundle {
        EvidenceBundle::new(
            "exit.1",
            "dependency_down",
            "connection refused",
            &["start".to_owned(), "probe_failed".to_owned()],
            vec![TriedAction {
                action: "restart_dep".to_owned(),
                outcome: "failed".to_owned(),
            }],
        )
    }

    #[test]
    fn equal_bundles_hash_equally_and_a_changed_field_changes_the_hash() {
        let original = sample_bundle();
        assert_eq!(original.sha256(), sample_bundle().sha256());
        assert_eq!(original.sha256().len(), 64);

        let mut changed_code = sample_bundle();
        changed_code.fault_code = "exit.2".to_owned();
        assert_ne!(original.sha256(), changed_code.sha256());

        let mut changed_outcome = sample_bundle();
        changed_outcome.tried[0].outcome = "succeeded".to_owned();
        assert_ne!(original.sha256(), changed_outcome.sha256());

        let mut changed_event = sample_bundle();
        changed_event.last_events[0] = "start_again".to_owned();
        assert_ne!(original.sha256(), changed_event.sha256());

        let mut changed_stderr = sample_bundle();
        changed_stderr.stderr_tail.push('!');
        assert_ne!(original.sha256(), changed_stderr.sha256());
    }

    #[test]
    fn length_prefixes_keep_field_boundaries_unambiguous() {
        let mut joined = sample_bundle();
        joined.fault_code = "exit.1dependency".to_owned();
        joined.fault_class = "_down".to_owned();
        assert_ne!(sample_bundle().sha256(), joined.sha256());
    }

    /// A `RecoveryStep::Rank` as `select_recovery` produces it, with one
    /// irreversible action that the core must drop.
    fn rank_step() -> RecoveryStep<'static> {
        RecoveryStep::Rank {
            candidates: vec![
                RankCandidate {
                    action: "restart_dep",
                    reversibility: EffectReversibilityStatus::Reversible {
                        compensate: "service.undo",
                    },
                },
                RankCandidate {
                    action: "wipe_cache",
                    reversibility: EffectReversibilityStatus::Irreversible,
                },
            ],
        }
    }

    fn eligible_from_rank(step: &RecoveryStep<'_>) -> EligibleSet {
        let RecoveryStep::Rank { candidates } = step else {
            panic!("expected a rank step, got {step:?}");
        };
        let as_core: Vec<Candidate<'_>> = candidates
            .iter()
            .map(|candidate| Candidate {
                name: candidate.action,
                reversibility: candidate.reversibility,
            })
            .collect();
        eligible_actions(&as_core).expect("rank candidates are valid")
    }

    #[test]
    fn rank_step_choice_is_drawn_from_the_eligible_set() {
        let step = rank_step();
        let eligible = eligible_from_rank(&step);
        assert_eq!(eligible.labels(), ["restart_dep", "escalate"]);

        let mut state = IncidentState::new();
        let decision = decide(
            &mut state,
            &eligible,
            DEFAULT_MINIMUM_CONFIDENCE,
            |labels: &[String]| {
                assert!(labels.iter().any(|label| label == "restart_dep"));
                verdict("restart_dep", 90)
            },
        );
        assert_eq!(decision.choice, "restart_dep");
        assert_eq!(decision.reason, Reason::ModelChoice);
        assert_eq!(decision.decided_by, Decider::Model);
    }

    #[test]
    fn rank_step_label_outside_the_eligible_set_escalates() {
        let step = rank_step();
        let eligible = eligible_from_rank(&step);

        // `wipe_cache` is declared but irreversible, so it is not in the set.
        let mut state = IncidentState::new();
        let decision = decide(
            &mut state,
            &eligible,
            DEFAULT_MINIMUM_CONFIDENCE,
            |_: &[String]| verdict("wipe_cache", 99),
        );
        assert_eq!(decision.choice, ESCALATE);
        assert_eq!(decision.reason, Reason::OutOfSet);
        assert_eq!(decision.decided_by, Decider::Model);
    }
}
