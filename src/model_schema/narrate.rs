//! Deterministic verification of model-written narrations (issue #392).
//!
//! A narration is display text a model wrote about typed facts such as diff
//! rows, plan steps or run events. `verify` decides whether that text may be
//! shown. It enforces that every citation names a real fact, that every fact is
//! cited or omitted and never both, that irreversible facts are cited, that
//! every number, quoted token, path-like token and capitalised word traces to a
//! field of a fact the sentence cites, and that sentence count, sentence length
//! and control characters stay within bounds.
//!
//! On top of the core `verify` engine, `verify_narration` adds artifact-aware
//! grounded claim verification for all three Execute artifact kinds:
//!
//! - **Diffs** (`NarrationArtifact::from_diff_reports`, `from_diff_json`, `from_text_diff`)
//! - **Plans** (`NarrationArtifact::from_explain_plan`)
//! - **Run records** (`NarrationArtifact::from_run_record`, `from_run_record_jsonl`)
//!
//! It verifies cited applet names, effects, step IDs, exit statuses, and hex
//! fingerprints; rejects direct factual contradictions (e.g. claiming
//! `"no writes"` when `writes: true`, or `"succeeded"` when `exit_status != 0`);
//! redacts all facts and narration text via `crate::redact::redact_text`; and
//! falls back to `render_deterministic_narration` when model narration is
//! absent, offline, or rejected.
//!
//! Nothing here calls a model. A verified narration is display text only; it is
//! never an input to an approval (`is_approval_input` is always `false`).

use serde::{Deserialize, Serialize};
use serde_json::{json, Value as Json};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// Maximum text snippet length kept per parsed text-diff hunk, in bytes.
const MAX_DIFF_SNIPPET_BYTES: usize = 240;

/// Maximum byte length of a single fact field extracted from JSON artifacts.
const MAX_FIELD_BYTES: usize = 2_048;

/// Sentinel placed between strings when batch-redacting with a single pass so
/// placeholder numbering (`<token-1>`, `<token-2>`, ...) stays consistent.
const REDACT_BATCH_SEP: &str = "\n\x1f__EXEC_NARRATE_SEP__\x1f\n";

/// A scalar field value of a fact.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(untagged)]
pub(crate) enum Scalar {
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(String),
}

impl Scalar {
    /// The verbatim text of the value, used for quote and name checks.
    fn display(&self) -> String {
        match self {
            Scalar::Bool(value) => value.to_string(),
            Scalar::Int(value) => value.to_string(),
            Scalar::Float(value) => value.to_string(),
            Scalar::Text(value) => value.clone(),
        }
    }
}

/// A typed row that a narration may cite. `id` is the citation key.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub(crate) struct Fact {
    pub(crate) id: String,
    pub(crate) kind: String,
    pub(crate) fields: BTreeMap<String, Scalar>,
}

/// The strict shape the model is asked to produce through `llm.extract`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub(crate) struct Narration {
    pub(crate) sentences: Vec<Sentence>,
    pub(crate) omitted: Vec<String>,
}

/// One sentence of narration and the fact ids it claims to rest on.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub(crate) struct Sentence {
    pub(crate) text: String,
    pub(crate) cites: Vec<String>,
}

/// Bounds and the caller-supplied irreversibility marker.
///
/// A fact is irreversible when its kind is in `irreversible_kinds`, or when its
/// field `name` holds exactly `value` in `irreversible_field`. The marker comes
/// from the caller because the contract field of #327 is not wired yet.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Limits {
    pub(crate) max_sentences: usize,
    pub(crate) max_sentence_chars: usize,
    pub(crate) max_violations: usize,
    pub(crate) irreversible_kinds: BTreeSet<String>,
    pub(crate) irreversible_field: Option<(String, String)>,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_sentences: 200,
            max_sentence_chars: 2_000,
            max_violations: 1_000,
            irreversible_kinds: BTreeSet::new(),
            irreversible_field: None,
        }
    }
}

/// A narration that passed every rule.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Verified {
    pub(crate) narration: Narration,
}

/// One broken rule, naming the sentence index and the offending token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Violation {
    EmptySentence {
        sentence: usize,
    },
    SentenceTooLong {
        sentence: usize,
        chars: usize,
        max: usize,
    },
    TooManySentences {
        count: usize,
        max: usize,
    },
    ControlCharacter {
        sentence: usize,
        code: u32,
    },
    UnknownCitation {
        sentence: usize,
        id: String,
    },
    UnknownOmitted {
        id: String,
    },
    DuplicateFactId {
        id: String,
    },
    UncitedFact {
        id: String,
    },
    CitedAndOmitted {
        id: String,
    },
    IrreversibleNotCited {
        id: String,
    },
    InventedNumber {
        sentence: usize,
        token: String,
    },
    InventedQuote {
        sentence: usize,
        token: String,
    },
    InventedPath {
        sentence: usize,
        token: String,
    },
    InventedName {
        sentence: usize,
        token: String,
    },
    Truncated {
        limit: usize,
    },
}

impl fmt::Display for Violation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Violation::EmptySentence { sentence } => {
                write!(formatter, "sentence {sentence} is empty")
            }
            Violation::SentenceTooLong {
                sentence,
                chars,
                max,
            } => write!(
                formatter,
                "sentence {sentence} has {chars} characters, the limit is {max}"
            ),
            Violation::TooManySentences { count, max } => {
                write!(
                    formatter,
                    "narration has {count} sentences, the limit is {max}"
                )
            }
            Violation::ControlCharacter { sentence, code } => write!(
                formatter,
                "sentence {sentence} contains control character U+{code:04X}"
            ),
            Violation::UnknownCitation { sentence, id } => {
                write!(formatter, "sentence {sentence} cites unknown fact {id:?}")
            }
            Violation::UnknownOmitted { id } => {
                write!(formatter, "omitted list names unknown fact {id:?}")
            }
            Violation::DuplicateFactId { id } => write!(formatter, "fact id {id:?} is repeated"),
            Violation::UncitedFact { id } => {
                write!(formatter, "fact {id:?} is neither cited nor omitted")
            }
            Violation::CitedAndOmitted { id } => {
                write!(formatter, "fact {id:?} is both cited and omitted")
            }
            Violation::IrreversibleNotCited { id } => {
                write!(
                    formatter,
                    "irreversible fact {id:?} must be cited, not omitted"
                )
            }
            Violation::InventedNumber { sentence, token } => write!(
                formatter,
                "sentence {sentence}: number {token:?} does not occur in a cited fact"
            ),
            Violation::InventedQuote { sentence, token } => write!(
                formatter,
                "sentence {sentence}: quoted {token:?} does not occur in a cited fact"
            ),
            Violation::InventedPath { sentence, token } => write!(
                formatter,
                "sentence {sentence}: path {token:?} does not occur in a cited fact"
            ),
            Violation::InventedName { sentence, token } => write!(
                formatter,
                "sentence {sentence}: capitalised word {token:?} does not occur in a cited fact"
            ),
            Violation::Truncated { limit } => {
                write!(
                    formatter,
                    "more than {limit} violations; the rest are not listed"
                )
            }
        }
    }
}

/// Which Execute artifact a narration explains.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ArtifactKind {
    Diff,
    Plan,
    RunRecord,
}

impl ArtifactKind {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            ArtifactKind::Diff => "diff",
            ArtifactKind::Plan => "plan",
            ArtifactKind::RunRecord => "run_record",
        }
    }
}

impl fmt::Display for ArtifactKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.label())
    }
}

/// Typed ground-truth artifact prepared for verified narration.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct NarrationArtifact {
    pub(crate) kind: ArtifactKind,
    /// Plan fingerprint, `plan_sha256`, or `record_id` rendered in both paths.
    pub(crate) fingerprint: Option<String>,
    pub(crate) facts: Vec<Fact>,
    pub(crate) limits: Limits,
}

/// Structured violation diagnostic returned by [`verify_narration`].
///
/// Never stores raw secret values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NarrationViolation {
    Rule(Violation),
    FabricatedApplet {
        sentence: usize,
        applet: String,
    },
    FabricatedEffect {
        sentence: usize,
        effect: String,
    },
    FabricatedStepId {
        sentence: usize,
        step_id: String,
    },
    FabricatedStatus {
        sentence: usize,
        status: i64,
    },
    ContradictoryClaim {
        sentence: usize,
        claim: String,
        truth: String,
    },
    FabricatedSecret {
        sentence: usize,
        count: usize,
    },
    FingerprintMismatch {
        sentence: usize,
        expected: String,
        found: String,
    },
    Truncated {
        limit: usize,
    },
}

impl From<Violation> for NarrationViolation {
    fn from(value: Violation) -> Self {
        match value {
            Violation::Truncated { limit } => NarrationViolation::Truncated { limit },
            other => NarrationViolation::Rule(other),
        }
    }
}

impl fmt::Display for NarrationViolation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NarrationViolation::Rule(rule) => write!(formatter, "{rule}"),
            NarrationViolation::FabricatedApplet { sentence, applet } => write!(
                formatter,
                "sentence {sentence}: applet {applet:?} does not occur in a cited fact"
            ),
            NarrationViolation::FabricatedEffect { sentence, effect } => write!(
                formatter,
                "sentence {sentence}: effect {effect:?} does not occur in a cited fact"
            ),
            NarrationViolation::FabricatedStepId { sentence, step_id } => write!(
                formatter,
                "sentence {sentence}: step id {step_id:?} does not occur in a cited fact"
            ),
            NarrationViolation::FabricatedStatus { sentence, status } => write!(
                formatter,
                "sentence {sentence}: exit status {status} does not match any cited fact"
            ),
            NarrationViolation::ContradictoryClaim {
                sentence,
                claim,
                truth,
            } => write!(
                formatter,
                "sentence {sentence}: claim {claim:?} contradicts ground truth ({truth})"
            ),
            NarrationViolation::FabricatedSecret { sentence, count } => write!(
                formatter,
                "sentence {sentence}: contains {count} ungrounded secret value(s)"
            ),
            NarrationViolation::FingerprintMismatch {
                sentence,
                expected,
                found,
            } => write!(
                formatter,
                "sentence {sentence}: digest {found:?} does not match expected {expected:?}"
            ),
            NarrationViolation::Truncated { limit } => write!(
                formatter,
                "more than {limit} violations; the rest are not listed"
            ),
        }
    }
}

/// Verified, redacted display narration bound to an artifact's facts.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct VerifiedNarration {
    pub(crate) kind: ArtifactKind,
    pub(crate) fingerprint: Option<String>,
    pub(crate) narration: Narration,
    pub(crate) rendered: String,
    pub(crate) cited_count: usize,
    pub(crate) omitted_count: usize,
    pub(crate) redaction_count: usize,
    /// Always `false`: narration is display-only and never satisfies `--confirm`.
    pub(crate) is_approval_input: bool,
}

/// Why the deterministic fallback narrator was used instead of model output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FallbackReason {
    Absent,
    Offline,
    Rejected(Vec<NarrationViolation>),
}

/// Final display output produced by [`narrate_or_fallback`].
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum NarrationOutput {
    Verified(VerifiedNarration),
    Deterministic {
        rendered: String,
        kind: ArtifactKind,
        fingerprint: Option<String>,
        reason: FallbackReason,
        redaction_count: usize,
    },
}

impl NarrationOutput {
    pub(crate) fn rendered(&self) -> &str {
        match self {
            NarrationOutput::Verified(verified) => &verified.rendered,
            NarrationOutput::Deterministic { rendered, .. } => rendered,
        }
    }

    pub(crate) fn is_verified(&self) -> bool {
        matches!(self, NarrationOutput::Verified(_))
    }

    pub(crate) fn is_deterministic(&self) -> bool {
        matches!(self, NarrationOutput::Deterministic { .. })
    }

    pub(crate) fn fingerprint(&self) -> Option<&str> {
        match self {
            NarrationOutput::Verified(verified) => verified.fingerprint.as_deref(),
            NarrationOutput::Deterministic { fingerprint, .. } => fingerprint.as_deref(),
        }
    }

    /// Always `false`: narration text is never an approval input.
    pub(crate) const fn is_approval_input(&self) -> bool {
        false
    }
}

/// Strict `llm.extract` JSON schema for `{sentences: [{text, cites: [id]}], omitted: [id]}`.
///
/// Matches `crate::model_schema::validate_schema_definition`.
pub(crate) fn narration_schema_json() -> Json {
    json!({
        "type": "object",
        "properties": {
            "sentences": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "text": { "type": "string" },
                        "cites": {
                            "type": "array",
                            "items": { "type": "string" }
                        }
                    },
                    "required": ["text", "cites"],
                    "additionalProperties": false
                }
            },
            "omitted": {
                "type": "array",
                "items": { "type": "string" }
            }
        },
        "required": ["sentences", "omitted"],
        "additionalProperties": false
    })
}

/// Default verification limits with irreversible-fact markers enabled.
fn default_artifact_limits(extra_irreversible_kinds: &[&str]) -> Limits {
    let mut irreversible_kinds = BTreeSet::new();
    for kind in extra_irreversible_kinds {
        irreversible_kinds.insert((*kind).to_owned());
    }
    Limits {
        irreversible_kinds,
        irreversible_field: Some(("irreversible".to_owned(), "true".to_owned())),
        ..Limits::default()
    }
}

impl NarrationArtifact {
    /// Build a narration artifact from two `execute.what_if` report JSON objects.
    pub(crate) fn from_diff_reports(confirmed: &Json, current: &Json) -> Self {
        let confirmed_fp = confirmed.get("fingerprint").and_then(Json::as_str);
        let current_fp = current.get("fingerprint").and_then(Json::as_str);
        let fingerprint = current_fp.or(confirmed_fp).map(str::to_owned);

        let mut facts = Vec::new();
        let mut added_count = 0usize;
        let mut removed_count = 0usize;
        let mut changed_count = 0usize;
        let mut irreversible_total = 0usize;

        let confirmed_program = confirmed.get("program").and_then(Json::as_str);
        let current_program = current.get("program").and_then(Json::as_str);
        if confirmed_program != current_program {
            changed_count += 1;
            let mut fields = BTreeMap::new();
            insert_opt_text(&mut fields, "old", confirmed_program);
            insert_opt_text(&mut fields, "new", current_program);
            facts.push(Fact {
                id: "program".to_owned(),
                kind: "diff.program.changed".to_owned(),
                fields,
            });
        }

        let old_steps = index_steps_by_key(confirmed.get("plan"));
        let new_steps = index_steps_by_key(current.get("plan"));
        let mut matched_old = BTreeSet::new();
        let mut used_ids = BTreeSet::new();

        for (key, row) in &new_steps {
            match old_steps.get(key) {
                None => {
                    added_count += 1;
                    let irrev = step_is_irreversible(row);
                    if irrev {
                        irreversible_total += 1;
                    }
                    let id = unique_id(&mut used_ids, &format!("add-{}", key.0));
                    let mut fields = extract_plan_step_fields(row, &key.0, added_count);
                    fields.insert("change".to_owned(), Scalar::Text("added".to_owned()));
                    facts.push(Fact {
                        id,
                        kind: if irrev {
                            "diff.step.irreversible".to_owned()
                        } else {
                            "diff.step.added".to_owned()
                        },
                        fields,
                    });
                }
                Some(old_row) => {
                    matched_old.insert(key.clone());
                    if *old_row != *row {
                        changed_count += 1;
                        let irrev = step_is_irreversible(row) || step_is_irreversible(old_row);
                        if irrev {
                            irreversible_total += 1;
                        }
                        let diff_fields = changed_step_field_names(old_row, row);
                        let id = unique_id(&mut used_ids, &format!("chg-{}", key.0));
                        let mut fields = extract_plan_step_fields(row, &key.0, changed_count);
                        fields.insert("change".to_owned(), Scalar::Text("changed".to_owned()));
                        if !diff_fields.is_empty() {
                            fields.insert(
                                "changed_fields".to_owned(),
                                Scalar::Text(diff_fields.join(", ")),
                            );
                        }
                        if irrev {
                            fields.insert("irreversible".to_owned(), Scalar::Bool(true));
                        }
                        facts.push(Fact {
                            id,
                            kind: if irrev {
                                "diff.step.irreversible".to_owned()
                            } else {
                                "diff.step.changed".to_owned()
                            },
                            fields,
                        });
                    }
                }
            }
        }

        for (key, old_row) in &old_steps {
            if matched_old.contains(key) {
                continue;
            }
            removed_count += 1;
            let irrev = step_is_irreversible(old_row);
            if irrev {
                irreversible_total += 1;
            }
            let id = unique_id(&mut used_ids, &format!("rem-{}", key.0));
            let mut fields = extract_plan_step_fields(old_row, &key.0, removed_count);
            fields.insert("change".to_owned(), Scalar::Text("removed".to_owned()));
            facts.push(Fact {
                id,
                kind: if irrev {
                    "diff.step.irreversible".to_owned()
                } else {
                    "diff.step.removed".to_owned()
                },
                fields,
            });
        }

        // Inputs and cwd diffs from `settings`.
        let old_inputs = confirmed
            .pointer("/settings/inputs")
            .and_then(Json::as_object);
        let new_inputs = current
            .pointer("/settings/inputs")
            .and_then(Json::as_object);
        let mut input_names = BTreeSet::new();
        if let Some(map) = old_inputs {
            input_names.extend(map.keys().cloned());
        }
        if let Some(map) = new_inputs {
            input_names.extend(map.keys().cloned());
        }
        for name in input_names {
            let old_val = old_inputs.and_then(|m| m.get(&name));
            let new_val = new_inputs.and_then(|m| m.get(&name));
            if old_val != new_val {
                changed_count += 1;
                let id = unique_id(&mut used_ids, &format!("input-{name}"));
                let mut fields = BTreeMap::new();
                fields.insert("name".to_owned(), Scalar::Text(name));
                fields.insert("old".to_owned(), Scalar::Text(shown_json_opt(old_val)));
                fields.insert("new".to_owned(), Scalar::Text(shown_json_opt(new_val)));
                facts.push(Fact {
                    id,
                    kind: "diff.input.changed".to_owned(),
                    fields,
                });
            }
        }

        let old_cwd = confirmed.pointer("/settings/cwd").and_then(Json::as_str);
        let new_cwd = current.pointer("/settings/cwd").and_then(Json::as_str);
        if old_cwd != new_cwd {
            changed_count += 1;
            let mut fields = BTreeMap::new();
            insert_opt_text(&mut fields, "old", old_cwd);
            insert_opt_text(&mut fields, "new", new_cwd);
            facts.push(Fact {
                id: unique_id(&mut used_ids, "cwd"),
                kind: "diff.cwd.changed".to_owned(),
                fields,
            });
        }

        // Build summary fact first in list.
        let mut summary = BTreeMap::new();
        insert_opt_text(
            &mut summary,
            "program",
            current_program.or(confirmed_program),
        );
        insert_opt_text(&mut summary, "fingerprint", fingerprint.as_deref());
        insert_opt_text(&mut summary, "confirmed_fingerprint", confirmed_fp);
        summary.insert("added".to_owned(), Scalar::Int(added_count as i64));
        summary.insert("removed".to_owned(), Scalar::Int(removed_count as i64));
        summary.insert("changed".to_owned(), Scalar::Int(changed_count as i64));
        summary.insert(
            "total_changes".to_owned(),
            Scalar::Int((added_count + removed_count + changed_count) as i64),
        );
        if irreversible_total > 0 {
            summary.insert("irreversible".to_owned(), Scalar::Bool(true));
            summary.insert(
                "irreversible_count".to_owned(),
                Scalar::Int(irreversible_total as i64),
            );
        }
        if let Some(plan_summary) = current.pointer("/plan/summary").and_then(Json::as_object) {
            copy_summary_effect_flags(plan_summary, &mut summary);
        }
        facts.insert(
            0,
            Fact {
                id: "summary".to_owned(),
                kind: "diff.summary".to_owned(),
                fields: summary,
            },
        );

        NarrationArtifact {
            kind: ArtifactKind::Diff,
            fingerprint,
            facts,
            limits: default_artifact_limits(&["diff.step.irreversible"]),
        }
    }

    /// Build a narration artifact from a generic diff JSON object.
    ///
    /// Supports `{ "confirmed": {...}, "current": {...} }` as well as
    /// `{ "fingerprint": "...", "changes": [ ... ] }`.
    #[allow(dead_code)]
    pub(crate) fn from_diff_json(diff: &Json) -> Self {
        if let (Some(confirmed), Some(current)) = (diff.get("confirmed"), diff.get("current")) {
            return Self::from_diff_reports(confirmed, current);
        }
        let fingerprint = diff
            .get("fingerprint")
            .or_else(|| diff.get("plan_sha256"))
            .and_then(Json::as_str)
            .map(str::to_owned);
        let mut facts = Vec::new();
        let mut used_ids = BTreeSet::new();
        let mut added = 0i64;
        let mut removed = 0i64;
        let mut changed = 0i64;
        let mut irrev_count = 0i64;

        if let Some(items) = diff.get("changes").and_then(Json::as_array) {
            for (idx, item) in items.iter().enumerate() {
                let raw_id = item
                    .get("id")
                    .and_then(Json::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("d{}", idx + 1));
                let id = unique_id(&mut used_ids, &raw_id);
                let raw_kind = item
                    .get("kind")
                    .and_then(Json::as_str)
                    .unwrap_or("diff.change");
                match raw_kind {
                    "added" | "diff.step.added" | "diff.add" => added += 1,
                    "removed" | "diff.step.removed" | "diff.remove" => removed += 1,
                    _ => changed += 1,
                }
                let mut fields = BTreeMap::new();
                let mut irrev = false;
                if let Some(obj) = item.as_object() {
                    for (k, v) in obj {
                        if k == "id" || k == "kind" {
                            continue;
                        }
                        if k == "irreversible" && v.as_bool() == Some(true) {
                            irrev = true;
                        }
                        if k == "irreversible_effects"
                            && v.as_array().is_some_and(|a| !a.is_empty())
                        {
                            irrev = true;
                        }
                        insert_json_scalar(&mut fields, k, v);
                    }
                }
                if irrev {
                    irrev_count += 1;
                    fields.insert("irreversible".to_owned(), Scalar::Bool(true));
                }
                facts.push(Fact {
                    id,
                    kind: if irrev {
                        "diff.step.irreversible".to_owned()
                    } else {
                        raw_kind.to_owned()
                    },
                    fields,
                });
            }
        }

        let mut summary = BTreeMap::new();
        insert_opt_text(&mut summary, "fingerprint", fingerprint.as_deref());
        insert_opt_text(
            &mut summary,
            "program",
            diff.get("program").and_then(Json::as_str),
        );
        summary.insert("added".to_owned(), Scalar::Int(added));
        summary.insert("removed".to_owned(), Scalar::Int(removed));
        summary.insert("changed".to_owned(), Scalar::Int(changed));
        summary.insert(
            "total_changes".to_owned(),
            Scalar::Int(added + removed + changed),
        );
        if irrev_count > 0 {
            summary.insert("irreversible".to_owned(), Scalar::Bool(true));
            summary.insert("irreversible_count".to_owned(), Scalar::Int(irrev_count));
        }
        if let Some(writes) = diff.get("writes") {
            insert_json_scalar(&mut summary, "writes", writes);
        }
        if let Some(reads) = diff.get("reads") {
            insert_json_scalar(&mut summary, "reads", reads);
        }
        if let Some(network) = diff.get("network") {
            insert_json_scalar(&mut summary, "network", network);
        }
        facts.insert(
            0,
            Fact {
                id: "summary".to_owned(),
                kind: "diff.summary".to_owned(),
                fields: summary,
            },
        );

        NarrationArtifact {
            kind: ArtifactKind::Diff,
            fingerprint,
            facts,
            limits: default_artifact_limits(&["diff.step.irreversible"]),
        }
    }

    /// Build a narration artifact from a unified text diff.
    pub(crate) fn from_text_diff(diff_text: &str, fingerprint: Option<&str>) -> Self {
        let mut facts = Vec::new();
        let mut current_path: Option<String> = None;
        let mut file_index = 0usize;
        let mut hunk_index = 0usize;
        let mut total_added = 0i64;
        let mut total_removed = 0i64;

        let mut file_added = 0i64;
        let mut file_removed = 0i64;
        let mut file_status = "modified";
        let mut cur_hunk: Option<(String, i64, i64, Vec<String>)> = None;

        let flush_hunk =
            |facts: &mut Vec<Fact>,
             path: &Option<String>,
             hunk_idx: &mut usize,
             cur_hunk: &mut Option<(String, i64, i64, Vec<String>)>| {
                if let Some((header, add, rem, lines)) = cur_hunk.take() {
                    *hunk_idx += 1;
                    let mut fields = BTreeMap::new();
                    insert_opt_text(&mut fields, "path", path.as_deref());
                    fields.insert("header".to_owned(), Scalar::Text(header));
                    fields.insert("added".to_owned(), Scalar::Int(add));
                    fields.insert("removed".to_owned(), Scalar::Int(rem));
                    if !lines.is_empty() {
                        let snippet = truncate_utf8(&lines.join(" | "), MAX_DIFF_SNIPPET_BYTES);
                        fields.insert("snippet".to_owned(), Scalar::Text(snippet));
                    }
                    facts.push(Fact {
                        id: format!("hunk-{hunk_idx}"),
                        kind: "diff.hunk".to_owned(),
                        fields,
                    });
                }
            };

        let flush_file = |facts: &mut Vec<Fact>,
                          path: &mut Option<String>,
                          file_idx: &mut usize,
                          add: &mut i64,
                          rem: &mut i64,
                          status: &mut &'static str| {
            if let Some(file_path) = path.take() {
                *file_idx += 1;
                let mut fields = BTreeMap::new();
                fields.insert("path".to_owned(), Scalar::Text(file_path));
                fields.insert("added".to_owned(), Scalar::Int(*add));
                fields.insert("removed".to_owned(), Scalar::Int(*rem));
                fields.insert("status".to_owned(), Scalar::Text((*status).to_owned()));
                facts.push(Fact {
                    id: format!("file-{file_idx}"),
                    kind: "diff.file".to_owned(),
                    fields,
                });
                *add = 0;
                *rem = 0;
                *status = "modified";
            }
        };

        for line in diff_text.lines() {
            if let Some(rest) = line.strip_prefix("diff --git ") {
                flush_hunk(&mut facts, &current_path, &mut hunk_index, &mut cur_hunk);
                flush_file(
                    &mut facts,
                    &mut current_path,
                    &mut file_index,
                    &mut file_added,
                    &mut file_removed,
                    &mut file_status,
                );
                if let Some(b_part) = rest.split_whitespace().nth(1) {
                    current_path = Some(strip_diff_prefix(b_part));
                }
            } else if let Some(rest) = line.strip_prefix("--- ") {
                if rest.trim() == "/dev/null" {
                    file_status = "added";
                }
                if current_path.is_none() && rest.trim() != "/dev/null" {
                    current_path = Some(strip_diff_prefix(rest.trim()));
                }
            } else if let Some(rest) = line.strip_prefix("+++ ") {
                flush_hunk(&mut facts, &current_path, &mut hunk_index, &mut cur_hunk);
                let trimmed = rest.trim();
                if trimmed == "/dev/null" {
                    file_status = "removed";
                } else {
                    let next_path = strip_diff_prefix(trimmed);
                    if current_path.as_deref() != Some(next_path.as_str()) {
                        flush_file(
                            &mut facts,
                            &mut current_path,
                            &mut file_index,
                            &mut file_added,
                            &mut file_removed,
                            &mut file_status,
                        );
                        current_path = Some(next_path);
                    }
                }
            } else if line.starts_with("@@ ") {
                flush_hunk(&mut facts, &current_path, &mut hunk_index, &mut cur_hunk);
                cur_hunk = Some((line.to_owned(), 0, 0, Vec::new()));
            } else if let Some(added_line) = line.strip_prefix('+') {
                total_added += 1;
                file_added += 1;
                if let Some((_, add, _, lines)) = cur_hunk.as_mut() {
                    *add += 1;
                    if lines.len() < 4 && !added_line.trim().is_empty() {
                        lines.push(added_line.trim().to_owned());
                    }
                }
            } else if let Some(removed_line) = line.strip_prefix('-') {
                total_removed += 1;
                file_removed += 1;
                if let Some((_, _, rem, lines)) = cur_hunk.as_mut() {
                    *rem += 1;
                    if lines.len() < 4 && !removed_line.trim().is_empty() {
                        lines.push(removed_line.trim().to_owned());
                    }
                }
            }
        }
        flush_hunk(&mut facts, &current_path, &mut hunk_index, &mut cur_hunk);
        flush_file(
            &mut facts,
            &mut current_path,
            &mut file_index,
            &mut file_added,
            &mut file_removed,
            &mut file_status,
        );

        let mut summary = BTreeMap::new();
        insert_opt_text(&mut summary, "fingerprint", fingerprint);
        summary.insert("files".to_owned(), Scalar::Int(file_index as i64));
        summary.insert("hunks".to_owned(), Scalar::Int(hunk_index as i64));
        summary.insert("added".to_owned(), Scalar::Int(total_added));
        summary.insert("removed".to_owned(), Scalar::Int(total_removed));
        summary.insert(
            "changes".to_owned(),
            Scalar::Int(total_added + total_removed),
        );
        summary.insert(
            "writes".to_owned(),
            Scalar::Bool(file_index > 0 && (total_added > 0 || total_removed > 0)),
        );
        facts.insert(
            0,
            Fact {
                id: "summary".to_owned(),
                kind: "diff.summary".to_owned(),
                fields: summary,
            },
        );

        NarrationArtifact {
            kind: ArtifactKind::Diff,
            fingerprint: fingerprint.map(str::to_owned),
            facts,
            limits: default_artifact_limits(&["diff.step.irreversible"]),
        }
    }

    /// Build a narration artifact from an `execute explain --json` plan.
    pub(crate) fn from_explain_plan(plan: &Json, fingerprint: Option<&str>) -> Self {
        let fp = fingerprint
            .or_else(|| plan.get("fingerprint").and_then(Json::as_str))
            .map(str::to_owned);
        let mut facts = Vec::new();
        let mut used_ids = BTreeSet::new();

        let steps = plan
            .get("steps")
            .and_then(Json::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        let mut summary = BTreeMap::new();
        insert_opt_text(
            &mut summary,
            "program",
            plan.get("program").and_then(Json::as_str),
        );
        insert_opt_text(
            &mut summary,
            "protocol",
            plan.get("protocol").and_then(Json::as_str),
        );
        insert_opt_text(&mut summary, "fingerprint", fp.as_deref());
        summary.insert("steps".to_owned(), Scalar::Int(steps.len() as i64));

        if let Some(plan_summary) = plan.get("summary").and_then(Json::as_object) {
            copy_summary_effect_flags(plan_summary, &mut summary);
            for (key, value) in plan_summary {
                if !summary.contains_key(key) {
                    insert_json_scalar(&mut summary, key, value);
                }
            }
        }
        facts.push(Fact {
            id: unique_id(&mut used_ids, "summary"),
            kind: "plan.summary".to_owned(),
            fields: summary,
        });

        for (idx, step) in steps.iter().enumerate() {
            let base_id = step
                .get("id")
                .and_then(Json::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("step-{}", idx + 1));
            let id = unique_id(&mut used_ids, &base_id);
            let irrev = step_is_irreversible(step);
            let fields = extract_plan_step_fields(step, &base_id, idx + 1);
            facts.push(Fact {
                id,
                kind: if irrev {
                    "plan.step.irreversible".to_owned()
                } else {
                    "plan.step".to_owned()
                },
                fields,
            });
        }

        NarrationArtifact {
            kind: ArtifactKind::Plan,
            fingerprint: fp,
            facts,
            limits: default_artifact_limits(&["plan.step.irreversible"]),
        }
    }

    /// Build a narration artifact from a `show-run --json` or `run.json` document
    /// and optional parsed `trace.jsonl` step records.
    pub(crate) fn from_run_record(record: &Json, trace_steps: &[Json]) -> Self {
        let plan_sha256 = record
            .get("plan_sha256")
            .or_else(|| record.pointer("/plan/sha256"))
            .and_then(Json::as_str);
        let program_sha256 = record
            .get("program_sha256")
            .or_else(|| record.pointer("/program/sha256"))
            .and_then(Json::as_str);
        let record_id = record.get("record_id").and_then(Json::as_str);
        let fingerprint = plan_sha256.or(record_id).map(str::to_owned);

        let ok = record
            .get("ok")
            .or_else(|| record.pointer("/result/ok"))
            .and_then(Json::as_bool);
        let exit_status = record
            .get("exit_status")
            .or_else(|| record.pointer("/result/exit_status"))
            .and_then(Json::as_i64);
        let error = record
            .get("error")
            .or_else(|| record.pointer("/result/error"))
            .and_then(Json::as_str);
        let finished = record.get("finished").and_then(Json::as_bool);
        let truncated = record.get("truncated").and_then(Json::as_bool);
        let decision_count = record.get("decision_count").and_then(Json::as_u64);
        let audit_verified = record.get("audit_verified").and_then(Json::as_bool);
        let record_verified = record.get("record_verified").and_then(Json::as_bool);

        let mut facts = Vec::new();
        let mut used_ids = BTreeSet::new();
        let mut step_facts = Vec::new();
        let mut failed_steps = 0i64;
        let mut succeeded_steps = 0i64;
        let mut step_count = 0i64;

        let push_step = |step: &Json,
                         fallback_idx: usize,
                         used_ids: &mut BTreeSet<String>,
                         step_facts: &mut Vec<Fact>,
                         failed_steps: &mut i64,
                         succeeded_steps: &mut i64,
                         step_count: &mut i64| {
            let event = step.get("event").and_then(Json::as_str);
            if event == Some("model_decision") {
                let id = unique_id(used_ids, &format!("decision-{fallback_idx}"));
                let mut fields = BTreeMap::new();
                for key in [
                    "kind",
                    "label",
                    "decision",
                    "score",
                    "confidence",
                    "accepted",
                    "minimum",
                    "transport",
                    "model",
                ] {
                    if let Some(val) = step.get(key) {
                        insert_json_scalar(&mut fields, key, val);
                    }
                }
                step_facts.push(Fact {
                    id,
                    kind: "run.model_decision".to_owned(),
                    fields,
                });
                return;
            }
            *step_count += 1;
            let raw_id = step
                .get("id")
                .and_then(Json::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    let idx = step
                        .get("index")
                        .and_then(Json::as_u64)
                        .unwrap_or(fallback_idx as u64);
                    format!("step-{idx}")
                });
            let id = unique_id(used_ids, &raw_id);
            let mut fields = BTreeMap::new();
            fields.insert("step_id".to_owned(), Scalar::Text(raw_id));
            if let Some(idx) = step.get("index").and_then(Json::as_i64) {
                fields.insert("index".to_owned(), Scalar::Int(idx));
            } else {
                fields.insert("index".to_owned(), Scalar::Int(fallback_idx as i64));
            }
            if let Some(line) = step.get("line").and_then(Json::as_i64) {
                fields.insert("line".to_owned(), Scalar::Int(line));
            }
            for key in ["applets", "binaries", "argv"] {
                if let Some(val) = step.get(key) {
                    insert_json_scalar(&mut fields, key, val);
                }
            }
            let status = step.get("status").and_then(Json::as_i64);
            if let Some(s) = status {
                fields.insert("status".to_owned(), Scalar::Int(s));
            }
            if let Some(sig) = step.get("signal") {
                if !sig.is_null() {
                    insert_json_scalar(&mut fields, "signal", sig);
                }
            }
            let failed = step
                .get("failed")
                .and_then(Json::as_bool)
                .or_else(|| status.map(|s| s != 0))
                .unwrap_or(false);
            if failed {
                *failed_steps += 1;
            } else {
                *succeeded_steps += 1;
            }
            fields.insert("failed".to_owned(), Scalar::Bool(failed));
            if let Some(stage) = step.get("failed_stage").and_then(Json::as_str) {
                fields.insert("failed_stage".to_owned(), Scalar::Text(stage.to_owned()));
            }
            if let Some(outcome_name) = step.pointer("/outcome/name").and_then(Json::as_str) {
                fields.insert("outcome".to_owned(), Scalar::Text(outcome_name.to_owned()));
            }
            if let Some(wall_us) = step.get("wall_us").and_then(Json::as_i64) {
                fields.insert("wall_us".to_owned(), Scalar::Int(wall_us));
            }
            if let Some(bytes) = step.pointer("/stdout/bytes").and_then(Json::as_i64) {
                fields.insert("stdout_bytes".to_owned(), Scalar::Int(bytes));
            }
            if let Some(bytes) = step.pointer("/stderr/bytes").and_then(Json::as_i64) {
                fields.insert("stderr_bytes".to_owned(), Scalar::Int(bytes));
            }
            if let Some(tail) = step.pointer("/stderr/tail").and_then(Json::as_str) {
                if !tail.is_empty() {
                    fields.insert(
                        "stderr_tail".to_owned(),
                        Scalar::Text(truncate_utf8(tail, MAX_FIELD_BYTES)),
                    );
                }
            }
            step_facts.push(Fact {
                id,
                kind: "run.step".to_owned(),
                fields,
            });
        };

        if !trace_steps.is_empty() {
            for (idx, step) in trace_steps.iter().enumerate() {
                push_step(
                    step,
                    idx + 1,
                    &mut used_ids,
                    &mut step_facts,
                    &mut failed_steps,
                    &mut succeeded_steps,
                    &mut step_count,
                );
            }
        } else {
            let mut seen_fallback = BTreeSet::new();
            if let Some(failed_step) = record.get("failed_step").filter(|v| v.is_object()) {
                let key = failed_step.get("index").and_then(Json::as_u64).unwrap_or(0);
                seen_fallback.insert(key);
                push_step(
                    failed_step,
                    1,
                    &mut used_ids,
                    &mut step_facts,
                    &mut failed_steps,
                    &mut succeeded_steps,
                    &mut step_count,
                );
            }
            if let Some(slowest) = record.get("slowest_steps").and_then(Json::as_array) {
                for (idx, step) in slowest.iter().enumerate() {
                    if !step.is_object() {
                        continue;
                    }
                    let key = step.get("index").and_then(Json::as_u64).unwrap_or(0);
                    if key != 0 && !seen_fallback.insert(key) {
                        continue;
                    }
                    push_step(
                        step,
                        idx + 1,
                        &mut used_ids,
                        &mut step_facts,
                        &mut failed_steps,
                        &mut succeeded_steps,
                        &mut step_count,
                    );
                }
            }
        }

        let declared_steps = record
            .get("steps")
            .and_then(Json::as_i64)
            .unwrap_or(step_count);

        let mut summary = BTreeMap::new();
        insert_opt_text(&mut summary, "record_id", record_id);
        insert_opt_text(&mut summary, "program_sha256", program_sha256);
        insert_opt_text(&mut summary, "plan_sha256", plan_sha256);
        insert_opt_text(&mut summary, "fingerprint", fingerprint.as_deref());
        if let Some(v) = ok {
            summary.insert("ok".to_owned(), Scalar::Bool(v));
        }
        if let Some(v) = exit_status {
            summary.insert("exit_status".to_owned(), Scalar::Int(v));
        }
        insert_opt_text(&mut summary, "error", error);
        summary.insert("steps".to_owned(), Scalar::Int(declared_steps));
        if step_count > 0 || !trace_steps.is_empty() {
            summary.insert("failed_steps".to_owned(), Scalar::Int(failed_steps));
            summary.insert("succeeded_steps".to_owned(), Scalar::Int(succeeded_steps));
        }
        if let Some(v) = finished {
            summary.insert("finished".to_owned(), Scalar::Bool(v));
        }
        if let Some(v) = truncated {
            summary.insert("truncated".to_owned(), Scalar::Bool(v));
        }
        if let Some(v) = decision_count {
            summary.insert("decision_count".to_owned(), Scalar::Int(v as i64));
        }
        if let Some(v) = audit_verified {
            summary.insert("audit_verified".to_owned(), Scalar::Bool(v));
        }
        if let Some(v) = record_verified {
            summary.insert("record_verified".to_owned(), Scalar::Bool(v));
        }

        facts.push(Fact {
            id: "run".to_owned(),
            kind: "run.summary".to_owned(),
            fields: summary,
        });
        facts.extend(step_facts);

        NarrationArtifact {
            kind: ArtifactKind::RunRecord,
            fingerprint,
            facts,
            limits: default_artifact_limits(&[]),
        }
    }

    /// Build a narration artifact from a run record JSON document and raw `trace.jsonl` text.
    ///
    /// Malformed non-empty JSONL lines are recorded as explicit `run.trace_error` facts
    /// rather than silently dropped.
    pub(crate) fn from_run_record_jsonl(record: &Json, trace_jsonl: &str) -> Self {
        let mut trace_steps = Vec::new();
        let mut parse_errors = Vec::new();
        for (line_no, raw) in trace_jsonl.lines().enumerate() {
            if raw.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<Json>(raw) {
                Ok(value) => trace_steps.push(value),
                Err(_) => parse_errors.push(line_no + 1),
            }
        }
        let mut artifact = Self::from_run_record(record, &trace_steps);
        for line_no in parse_errors {
            let mut fields = BTreeMap::new();
            fields.insert("line".to_owned(), Scalar::Int(line_no as i64));
            fields.insert(
                "error".to_owned(),
                Scalar::Text("malformed trace line".to_owned()),
            );
            artifact.facts.push(Fact {
                id: format!("trace-error-{line_no}"),
                kind: "run.trace_error".to_owned(),
                fields,
            });
        }
        artifact
    }
}

/// Collects violations up to a bound, then records that the list was cut.
struct Collector {
    items: Vec<Violation>,
    limit: usize,
    truncated: bool,
}

impl Collector {
    fn push(&mut self, violation: Violation) {
        if self.items.len() < self.limit {
            self.items.push(violation);
        } else if !self.truncated {
            self.truncated = true;
            self.items.push(Violation::Truncated { limit: self.limit });
        }
    }
}

/// Collects `NarrationViolation`s up to a bound, then records truncation.
struct NarrationCollector {
    items: Vec<NarrationViolation>,
    limit: usize,
    truncated: bool,
}

impl NarrationCollector {
    fn push(&mut self, violation: NarrationViolation) {
        if self.items.len() < self.limit {
            self.items.push(violation);
        } else if !self.truncated {
            self.truncated = true;
            self.items
                .push(NarrationViolation::Truncated { limit: self.limit });
        }
    }
}

/// Checks a model narration against the facts it may cite.
///
/// Returns every violation found (bounded by `limits.max_violations`), or the
/// narration unchanged when every rule holds. Never panics on any input.
pub(crate) fn verify(
    facts: &[Fact],
    narration: &Narration,
    limits: &Limits,
) -> Result<Verified, Vec<Violation>> {
    let mut out = Collector {
        items: Vec::new(),
        limit: limits.max_violations,
        truncated: false,
    };
    if narration.sentences.len() > limits.max_sentences {
        out.push(Violation::TooManySentences {
            count: narration.sentences.len(),
            max: limits.max_sentences,
        });
    }

    let mut known: BTreeMap<&str, &Fact> = BTreeMap::new();
    for fact in facts {
        if known.contains_key(fact.id.as_str()) {
            out.push(Violation::DuplicateFactId {
                id: fact.id.clone(),
            });
        } else {
            known.insert(fact.id.as_str(), fact);
        }
    }

    let mut cited: BTreeSet<&str> = BTreeSet::new();
    for (index, sentence) in narration.sentences.iter().enumerate() {
        let mut cited_texts: Vec<String> = Vec::new();
        let mut cited_numbers: BTreeSet<String> = BTreeSet::new();
        for id in &sentence.cites {
            match known.get(id.as_str()) {
                Some(fact) => {
                    cited.insert(id.as_str());
                    for scalar in fact.fields.values() {
                        cited_texts.push(scalar.display());
                        cited_numbers.extend(field_numbers(scalar));
                    }
                }
                None => out.push(Violation::UnknownCitation {
                    sentence: index,
                    id: id.clone(),
                }),
            }
        }
        check_sentence(
            index,
            &sentence.text,
            &cited_texts,
            &cited_numbers,
            limits,
            &mut out,
        );
    }

    let mut omitted: BTreeSet<&str> = BTreeSet::new();
    for id in &narration.omitted {
        if !known.contains_key(id.as_str()) {
            out.push(Violation::UnknownOmitted { id: id.clone() });
        }
        omitted.insert(id.as_str());
    }

    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for fact in facts {
        if !seen.insert(fact.id.as_str()) {
            continue;
        }
        let is_cited = cited.contains(fact.id.as_str());
        let is_omitted = omitted.contains(fact.id.as_str());
        if is_cited && is_omitted {
            out.push(Violation::CitedAndOmitted {
                id: fact.id.clone(),
            });
        } else if is_irreversible(fact, limits) {
            if !is_cited {
                out.push(Violation::IrreversibleNotCited {
                    id: fact.id.clone(),
                });
            }
        } else if !is_cited && !is_omitted {
            out.push(Violation::UncitedFact {
                id: fact.id.clone(),
            });
        }
    }

    if out.items.is_empty() {
        Ok(Verified {
            narration: narration.clone(),
        })
    } else {
        Err(out.items)
    }
}

/// Redacts facts and candidate narration, verifies all core rules and
/// artifact-level grounded claims (applets, effects, step IDs, exit statuses,
/// hex fingerprints, secret grounding, and direct factual contradictions).
///
/// Never panics and never returns raw secret values in either output or violations.
pub(crate) fn verify_narration(
    artifact: &NarrationArtifact,
    candidate: &Narration,
    redact_literals: &[&str],
) -> Result<VerifiedNarration, Vec<NarrationViolation>> {
    let mut out = NarrationCollector {
        items: Vec::new(),
        limit: artifact.limits.max_violations,
        truncated: false,
    };

    // 1. Batch-redact facts so placeholder numbering is consistent across rows.
    let (redacted_facts, mut redaction_count) = redact_facts(&artifact.facts, redact_literals);
    let raw_known: BTreeMap<&str, &Fact> =
        artifact.facts.iter().map(|f| (f.id.as_str(), f)).collect();
    let redacted_known: BTreeMap<&str, &Fact> =
        redacted_facts.iter().map(|f| (f.id.as_str(), f)).collect();

    // 2. Redact each candidate sentence together with its cited raw facts so:
    //    - any secret matching a cited fact gets the exact same placeholder
    //    - any ungrounded secret gets a placeholder absent from cited facts
    //    - raw secrets never enter violations or rendered output
    let mut redacted_sentences = Vec::with_capacity(candidate.sentences.len());
    let mut secret_violations: Vec<(usize, usize)> = Vec::new();
    for (index, sentence) in candidate.sentences.iter().enumerate() {
        let mut fact_raw_values = Vec::new();
        for id in &sentence.cites {
            if let Some(fact) = raw_known.get(id.as_str()) {
                for scalar in fact.fields.values() {
                    if let Scalar::Text(value) = scalar {
                        fact_raw_values.push(value.as_str());
                    }
                }
            }
        }
        let (clean_text, ungrounded_secrets, hits) =
            redact_sentence_against_facts(&sentence.text, &fact_raw_values, redact_literals);
        redaction_count = redaction_count.saturating_add(hits);
        if ungrounded_secrets > 0 {
            secret_violations.push((index, ungrounded_secrets));
        }
        redacted_sentences.push(Sentence {
            text: clean_text,
            cites: sentence.cites.clone(),
        });
    }

    let redacted_candidate = Narration {
        sentences: redacted_sentences,
        omitted: candidate.omitted.clone(),
    };

    // 3. Run the core deterministic rules over the redacted facts & candidate.
    if let Err(core_violations) = verify(&redacted_facts, &redacted_candidate, &artifact.limits) {
        for violation in core_violations {
            out.push(violation.into());
        }
    }

    for (sentence, count) in secret_violations {
        out.push(NarrationViolation::FabricatedSecret { sentence, count });
    }

    // 4. Artifact-level grounded claim & contradiction checks per sentence.
    for (index, sentence) in redacted_candidate.sentences.iter().enumerate() {
        let cited_facts: Vec<&Fact> = sentence
            .cites
            .iter()
            .filter_map(|id| redacted_known.get(id.as_str()).copied())
            .collect();
        check_sentence_claims(
            index,
            &sentence.text,
            &cited_facts,
            artifact.fingerprint.as_deref(),
            &mut out,
        );
    }

    if !out.items.is_empty() {
        return Err(out.items);
    }

    let cited_ids: BTreeSet<&str> = redacted_candidate
        .sentences
        .iter()
        .flat_map(|s| s.cites.iter().map(String::as_str))
        .collect();
    let cited_count = cited_ids.len();
    let omitted_count = redacted_candidate
        .omitted
        .iter()
        .collect::<BTreeSet<_>>()
        .len();

    let rendered = render_verified_text(
        artifact.kind,
        artifact.fingerprint.as_deref(),
        &redacted_candidate,
        omitted_count,
        redact_literals,
    );

    Ok(VerifiedNarration {
        kind: artifact.kind,
        fingerprint: artifact.fingerprint.clone(),
        narration: redacted_candidate,
        rendered,
        cited_count,
        omitted_count,
        redaction_count,
        is_approval_input: false,
    })
}

/// Deterministic fallback narrator that always produces an accurate, redacted
/// summary for diffs, plans, and run records.
pub(crate) fn render_deterministic_narration(
    artifact: &NarrationArtifact,
    redact_literals: &[&str],
) -> String {
    let mut out = format!(
        "deterministic narration ({}) (no model text)\n",
        artifact.kind.label()
    );
    if let Some(fp) = artifact.fingerprint.as_deref() {
        out.push_str(&format!("fingerprint: {}\n", one_line(fp)));
    }
    if let Some(summary) = artifact.facts.first() {
        let line = format_artifact_summary(artifact.kind, summary);
        if !line.is_empty() {
            out.push_str(&line);
            out.push('\n');
        }
    }
    for fact in &artifact.facts {
        out.push_str(&one_line(&fact.id));
        out.push_str(" [");
        out.push_str(&one_line(&fact.kind));
        out.push(']');
        let fields: Vec<String> = fact
            .fields
            .iter()
            .map(|(name, value)| format!("{}={}", one_line(name), one_line(&value.display())))
            .collect();
        if !fields.is_empty() {
            out.push(' ');
            out.push_str(&fields.join(", "));
        }
        out.push('\n');
    }
    redact_text_safe(&out, redact_literals).0
}

/// Verify a candidate model narration when present and online, otherwise fall
/// back to [`render_deterministic_narration`].
pub(crate) fn narrate_or_fallback(
    artifact: &NarrationArtifact,
    candidate: Option<&Narration>,
    offline: bool,
    redact_literals: &[&str],
) -> NarrationOutput {
    if offline {
        let rendered = render_deterministic_narration(artifact, redact_literals);
        let (_, redaction_count) = redact_facts(&artifact.facts, redact_literals);
        return NarrationOutput::Deterministic {
            rendered,
            kind: artifact.kind,
            fingerprint: artifact.fingerprint.clone(),
            reason: FallbackReason::Offline,
            redaction_count,
        };
    }
    let Some(candidate) = candidate else {
        let rendered = render_deterministic_narration(artifact, redact_literals);
        let (_, redaction_count) = redact_facts(&artifact.facts, redact_literals);
        return NarrationOutput::Deterministic {
            rendered,
            kind: artifact.kind,
            fingerprint: artifact.fingerprint.clone(),
            reason: FallbackReason::Absent,
            redaction_count,
        };
    };
    match verify_narration(artifact, candidate, redact_literals) {
        Ok(verified) => NarrationOutput::Verified(verified),
        Err(violations) => {
            let rendered = render_deterministic_narration(artifact, redact_literals);
            let (_, redaction_count) = redact_facts(&artifact.facts, redact_literals);
            NarrationOutput::Deterministic {
                rendered,
                kind: artifact.kind,
                fingerprint: artifact.fingerprint.clone(),
                reason: FallbackReason::Rejected(violations),
                redaction_count,
            }
        }
    }
}

/// Redact every string field value across a slice of facts in one pass so
/// placeholder numbering stays consistent.
pub(crate) fn redact_facts(facts: &[Fact], literals: &[&str]) -> (Vec<Fact>, usize) {
    let mut positions: Vec<(usize, String)> = Vec::new();
    let mut texts: Vec<String> = Vec::new();
    for (fact_idx, fact) in facts.iter().enumerate() {
        for (name, scalar) in &fact.fields {
            if let Scalar::Text(value) = scalar {
                positions.push((fact_idx, name.clone()));
                texts.push(value.clone());
            }
        }
    }
    let (redacted_texts, count) = redact_strings_together(&texts, literals);
    let mut out = facts.to_vec();
    for ((fact_idx, name), clean) in positions.into_iter().zip(redacted_texts) {
        if let Some(fact) = out.get_mut(fact_idx) {
            fact.fields.insert(name, Scalar::Text(clean));
        }
    }
    (out, count)
}

fn render_verified_text(
    kind: ArtifactKind,
    fingerprint: Option<&str>,
    narration: &Narration,
    omitted_count: usize,
    redact_literals: &[&str],
) -> String {
    let mut out = format!("verified narration ({})\n", kind.label());
    if let Some(fp) = fingerprint {
        out.push_str(&format!("fingerprint: {}\n", one_line(fp)));
    }
    for sentence in &narration.sentences {
        let cites = sentence.cites.join(", ");
        out.push_str(&format!("{} [{}]\n", one_line(&sentence.text), cites));
    }
    if omitted_count > 0 {
        out.push_str(&format!("omitted: {omitted_count}\n"));
    }
    redact_text_safe(&out, redact_literals).0
}

fn format_artifact_summary(kind: ArtifactKind, summary: &Fact) -> String {
    let get_i64 = |k: &str| match summary.fields.get(k) {
        Some(Scalar::Int(v)) => Some(*v),
        _ => None,
    };
    let get_bool = |k: &str| match summary.fields.get(k) {
        Some(Scalar::Bool(v)) => Some(*v),
        _ => None,
    };
    match kind {
        ArtifactKind::Diff => {
            if let Some(files) = get_i64("files") {
                let added = get_i64("added").unwrap_or(0);
                let removed = get_i64("removed").unwrap_or(0);
                format!("summary: {files} file(s), +{added}/-{removed} lines")
            } else {
                let added = get_i64("added").unwrap_or(0);
                let removed = get_i64("removed").unwrap_or(0);
                let changed = get_i64("changed").unwrap_or(0);
                format!("summary: {added} added, {removed} removed, {changed} changed")
            }
        }
        ArtifactKind::Plan => {
            let steps = get_i64("steps").unwrap_or(0);
            let writes = get_i64("writes").unwrap_or(0);
            let reads = get_i64("reads").unwrap_or(0);
            let network = get_i64("network").unwrap_or(0);
            format!("summary: {steps} step(s), writes={writes}, reads={reads}, network={network}")
        }
        ArtifactKind::RunRecord => {
            let ok = get_bool("ok");
            let status = get_i64("exit_status");
            let steps = get_i64("steps").unwrap_or(0);
            let outcome = match ok {
                Some(true) => "ok",
                Some(false) => "failed",
                None => "unknown",
            };
            match status {
                Some(code) => format!("summary: {outcome} (exit_status={code}), {steps} step(s)"),
                None => format!("summary: {outcome}, {steps} step(s)"),
            }
        }
    }
}

fn check_sentence_claims(
    index: usize,
    text: &str,
    cited_facts: &[&Fact],
    expected_fingerprint: Option<&str>,
    out: &mut NarrationCollector,
) {
    if cited_facts.is_empty() {
        return;
    }

    // Gather ground-truth fields across all facts cited by this sentence.
    let mut fact_ids = BTreeSet::new();
    let mut step_ids = BTreeSet::new();
    let mut step_indices = BTreeSet::new();
    let mut step_lines = BTreeSet::new();
    let mut applets = BTreeSet::new();
    let mut effects = BTreeSet::new();
    let mut all_text_lower = Vec::new();
    let mut statuses = BTreeSet::new();
    let mut has_explicit_status = false;
    let mut known_digests = BTreeSet::new();

    if let Some(fp) = expected_fingerprint {
        known_digests.insert(fp.to_ascii_lowercase());
    }

    for fact in cited_facts {
        fact_ids.insert(fact.id.clone());
        step_ids.insert(fact.id.clone());
        for (name, scalar) in &fact.fields {
            let value = scalar.display();
            let lower = value.to_ascii_lowercase();
            all_text_lower.push(lower.clone());
            match name.as_str() {
                "step_id" => {
                    step_ids.insert(value);
                }
                "index" => {
                    if let Scalar::Int(i) = scalar {
                        step_indices.insert(*i);
                    }
                }
                "line" => {
                    if let Scalar::Int(i) = scalar {
                        step_lines.insert(*i);
                    }
                }
                "applet" | "applets" => {
                    for item in split_list_tokens(&value) {
                        applets.insert(item.to_ascii_lowercase());
                    }
                }
                "effects"
                | "write_effects"
                | "irreversible_effects"
                | "capabilities"
                | "effect" => {
                    for item in split_list_tokens(&value) {
                        effects.insert(item.to_ascii_lowercase());
                    }
                }
                "status" | "exit_status" => {
                    if let Scalar::Int(code) = scalar {
                        has_explicit_status = true;
                        statuses.insert(*code);
                    }
                }
                "fingerprint"
                | "confirmed_fingerprint"
                | "plan_sha256"
                | "program_sha256"
                | "record_id"
                | "sha256" => {
                    if !lower.is_empty() {
                        known_digests.insert(lower);
                    }
                }
                _ => {}
            }
        }
    }

    let joined_texts = all_text_lower.join("\n");

    // A. Dotted applet / effect names.
    check_applet_and_effect_tokens(index, text, &applets, &effects, &joined_texts, out);

    // B. Step id references (`step-3`, `step_foo`, `step #2`, `step s9`).
    check_step_id_references(
        index,
        text,
        &fact_ids,
        &step_ids,
        &step_indices,
        &step_lines,
        out,
    );

    // C. Exit status claims (`exit 0`, `exit code 1`, `status=2`, `exited with 1`).
    check_status_claims(index, text, has_explicit_status, &statuses, out);

    // D. Hex fingerprint / digest mismatches.
    check_fingerprint_tokens(
        index,
        text,
        expected_fingerprint,
        &known_digests,
        &joined_texts,
        out,
    );

    // E. Direct factual contradictions against cited facts.
    check_contradictions(index, text, cited_facts, out);
}

fn check_applet_and_effect_tokens(
    sentence: usize,
    text: &str,
    applets: &BTreeSet<String>,
    effects: &BTreeSet<String>,
    joined_texts: &str,
    out: &mut NarrationCollector,
) {
    let words: Vec<&str> = text.split_whitespace().collect();
    for (pos, raw) in words.iter().enumerate() {
        let token = raw
            .trim_matches(|c: char| {
                !(c.is_alphanumeric() || matches!(c, '.' | '_' | '-' | '/' | '\\' | '~'))
            })
            .trim_end_matches('.');
        let prev = pos.checked_sub(1).map(|p| {
            words[p]
                .trim_matches(|c: char| !c.is_alphanumeric())
                .to_ascii_lowercase()
        });
        let is_effect_ctx = matches!(prev.as_deref(), Some("effect" | "effects" | "irreversible"));

        if is_applet_like(token) {
            let lower = token.to_ascii_lowercase();
            let known = applets.contains(&lower)
                || effects.contains(&lower)
                || !find_word_matches(joined_texts, &lower).is_empty();
            if !known {
                if is_effect_ctx {
                    out.push(NarrationViolation::FabricatedEffect {
                        sentence,
                        effect: token.to_owned(),
                    });
                } else {
                    out.push(NarrationViolation::FabricatedApplet {
                        sentence,
                        applet: token.to_owned(),
                    });
                }
            }
        } else if is_effect_ctx
            && !token.is_empty()
            && !token.contains('/')
            && !token.contains('\\')
            && !is_effect_stopword(token)
            && token
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
            && token.contains('_')
        {
            let lower = token.to_ascii_lowercase();
            let known = effects.contains(&lower)
                || applets.contains(&lower)
                || !find_word_matches(joined_texts, &lower).is_empty();
            if !known {
                out.push(NarrationViolation::FabricatedEffect {
                    sentence,
                    effect: token.to_owned(),
                });
            }
        }
    }
}

fn is_applet_like(token: &str) -> bool {
    if token.contains('/') || token.contains('\\') || token.starts_with('~') {
        return false;
    }
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() < 2 || parts[0].len() < 2 {
        return false;
    }
    if !parts.iter().all(|part| {
        !part.is_empty()
            && part.chars().next().is_some_and(|c| c.is_ascii_lowercase())
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
    }) {
        return false;
    }
    let ext = parts[parts.len() - 1].to_ascii_lowercase();
    !is_file_extension(&ext)
}

fn is_file_extension(ext: &str) -> bool {
    matches!(
        ext,
        "rs" | "toml"
            | "json"
            | "jsonl"
            | "md"
            | "txt"
            | "sh"
            | "py"
            | "js"
            | "ts"
            | "go"
            | "c"
            | "h"
            | "cpp"
            | "hpp"
            | "java"
            | "yaml"
            | "yml"
            | "xml"
            | "html"
            | "css"
            | "sql"
            | "csv"
            | "tsv"
            | "log"
            | "cfg"
            | "conf"
            | "ini"
            | "lock"
            | "program"
            | "exe"
            | "bin"
            | "so"
            | "dylib"
            | "dll"
            | "zip"
            | "tar"
            | "gz"
            | "png"
            | "jpg"
            | "svg"
            | "pdf"
            | "service"
            | "timer"
            | "plist"
            | "env"
    )
}

fn is_effect_stopword(token: &str) -> bool {
    matches!(
        token.to_ascii_lowercase().as_str(),
        "is" | "are"
            | "was"
            | "were"
            | "of"
            | "on"
            | "in"
            | "at"
            | "to"
            | "for"
            | "with"
            | "without"
            | "and"
            | "or"
            | "none"
            | "null"
            | "true"
            | "false"
            | "change"
            | "changes"
            | "step"
            | "steps"
            | "row"
            | "rows"
            | "fact"
            | "facts"
    )
}

fn check_step_id_references(
    sentence: usize,
    text: &str,
    fact_ids: &BTreeSet<String>,
    step_ids: &BTreeSet<String>,
    step_indices: &BTreeSet<i64>,
    step_lines: &BTreeSet<i64>,
    out: &mut NarrationCollector,
) {
    let words: Vec<&str> = text.split_whitespace().collect();
    for (pos, raw) in words.iter().enumerate() {
        let token = raw
            .trim_matches(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '-' | '#' | '.')));
        // Direct `step-<id>` or `step_<id>` token.
        let lower = token.to_ascii_lowercase();
        if (lower.starts_with("step-") || lower.starts_with("step_")) && lower.len() > 5 {
            if !fact_ids.contains(token) && !step_ids.contains(token) {
                out.push(NarrationViolation::FabricatedStepId {
                    sentence,
                    step_id: token.to_owned(),
                });
            }
            continue;
        }
        // `step <id>` or `step #<n>`.
        if lower == "step" {
            let Some(next_raw) = words.get(pos + 1) else {
                continue;
            };
            let next = next_raw
                .trim_matches(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '-' | '#')));
            if next.is_empty() {
                continue;
            }
            if let Some(num_str) = next.strip_prefix('#') {
                if let Ok(num) = num_str.parse::<i64>() {
                    let matched = fact_ids.contains(num_str)
                        || step_ids.contains(num_str)
                        || step_ids.contains(&format!("step-{num}"))
                        || step_ids.contains(&format!("step_{num}"))
                        || step_indices.contains(&num)
                        || step_lines.contains(&num);
                    if !matched {
                        out.push(NarrationViolation::FabricatedStepId {
                            sentence,
                            step_id: next.to_owned(),
                        });
                    }
                }
                continue;
            }
            if let Ok(num) = next.parse::<i64>() {
                let matched = fact_ids.contains(next)
                    || step_ids.contains(next)
                    || step_ids.contains(&format!("step-{num}"))
                    || step_ids.contains(&format!("step_{num}"))
                    || step_indices.contains(&num)
                    || step_lines.contains(&num);
                if !matched {
                    out.push(NarrationViolation::FabricatedStepId {
                        sentence,
                        step_id: next.to_owned(),
                    });
                }
                continue;
            }
            // Non-numeric token after "step": only check id-like tokens (digits, `_`, `-`, or quoted).
            let quoted = next_raw.starts_with(['"', '\'', '`', '\u{201C}']);
            let id_like = quoted
                || next
                    .chars()
                    .any(|c| c.is_ascii_digit() || matches!(c, '_' | '-'));
            if id_like && !fact_ids.contains(next) && !step_ids.contains(next) {
                out.push(NarrationViolation::FabricatedStepId {
                    sentence,
                    step_id: next.to_owned(),
                });
            }
        }
    }
}

fn check_status_claims(
    sentence: usize,
    text: &str,
    has_explicit_status: bool,
    statuses: &BTreeSet<i64>,
    out: &mut NarrationCollector,
) {
    let lower = text.to_ascii_lowercase();
    let patterns = [
        "exit status",
        "exit code",
        "return code",
        "returned status",
        "exited with",
        "exited",
        "status=",
        "status:",
        "status",
        "rc=",
        "rc",
    ];
    let bytes = lower.as_bytes();
    let mut seen_offsets = BTreeSet::new();
    for pattern in patterns {
        let mut search_from = 0usize;
        while let Some(rel) = lower[search_from..].find(pattern) {
            let start = search_from + rel;
            let end = start + pattern.len();
            search_from = end;
            let before_ok = start == 0 || !is_word_byte(bytes[start - 1]);
            if !before_ok {
                continue;
            }
            let after_slice = &lower[end..];
            let trimmed = after_slice.trim_start_matches([' ', ':', '=', '\t']);
            // Require a separator when the pattern itself does not end with `=` or `:`.
            if !pattern.ends_with(['=', ':']) && after_slice.len() == trimmed.len() {
                continue;
            }
            // Skip "status changed" etc.
            let num_offset = lower.len() - trimmed.len();
            if !seen_offsets.insert(num_offset) {
                continue;
            }
            if let Some(code) = parse_leading_i64(trimmed) {
                if !has_explicit_status || !statuses.contains(&code) {
                    out.push(NarrationViolation::FabricatedStatus {
                        sentence,
                        status: code,
                    });
                }
            }
        }
    }
}

fn check_fingerprint_tokens(
    sentence: usize,
    text: &str,
    expected_fingerprint: Option<&str>,
    known_digests: &BTreeSet<String>,
    joined_texts: &str,
    out: &mut NarrationCollector,
) {
    let Some(expected) = expected_fingerprint else {
        return;
    };
    for raw in text.split_whitespace() {
        let token = raw.trim_matches(|c: char| !c.is_ascii_alphanumeric());
        if !looks_like_hex_digest(token) {
            continue;
        }
        let lower = token.to_ascii_lowercase();
        let matches_known = known_digests.iter().any(|digest| {
            digest == &lower || digest.starts_with(&lower) || lower.starts_with(digest)
        }) || joined_texts.contains(&lower);
        if !matches_known {
            out.push(NarrationViolation::FingerprintMismatch {
                sentence,
                expected: expected.to_owned(),
                found: token.to_owned(),
            });
        }
    }
}

fn looks_like_hex_digest(token: &str) -> bool {
    let len = token.len();
    if len < 12 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return false;
    }
    let has_digit = token.bytes().any(|b| b.is_ascii_digit());
    let has_alpha = token.bytes().any(|b| b.is_ascii_alphabetic());
    (has_digit && has_alpha) || len >= 32
}

fn check_contradictions(
    sentence: usize,
    text: &str,
    cited_facts: &[&Fact],
    out: &mut NarrationCollector,
) {
    let lower = text.to_ascii_lowercase();

    let mut writes_true = false;
    let mut writes_false_seen = false;
    let mut writes_unknown = false;

    let mut reads_true = false;
    let mut network_true = false;
    let mut privileged_true = false;
    let mut irreversible_true = false;
    let mut truncated_true = false;
    let mut audit_failed = false;
    let mut record_failed = false;

    let mut run_failed = false;
    let mut run_ok_seen = false;
    let mut any_nonzero_status = false;

    for fact in cited_facts {
        // writes
        match fact.fields.get("writes") {
            Some(Scalar::Bool(true)) => writes_true = true,
            Some(Scalar::Int(n)) if *n > 0 => writes_true = true,
            Some(Scalar::Bool(false)) | Some(Scalar::Int(0)) => writes_false_seen = true,
            _ => writes_unknown = true,
        }
        if field_nonempty_list(fact, "write_effects") || field_nonempty_list(fact, "write_paths") {
            writes_true = true;
        }
        // reads
        match fact.fields.get("reads") {
            Some(Scalar::Bool(true)) => reads_true = true,
            Some(Scalar::Int(n)) if *n > 0 => reads_true = true,
            _ => {}
        }
        // network
        match fact.fields.get("network") {
            Some(Scalar::Bool(true)) => network_true = true,
            Some(Scalar::Int(n)) if *n > 0 => network_true = true,
            _ => {}
        }
        // privileged / elevated
        match fact.fields.get("privileged") {
            Some(Scalar::Bool(true)) => privileged_true = true,
            _ => {}
        }
        if matches!(fact.fields.get("privileged_invocations"), Some(Scalar::Int(n)) if *n > 0)
            || matches!(fact.fields.get("elevated"), Some(Scalar::Bool(true)))
        {
            privileged_true = true;
        }
        // irreversible
        if fact.kind.ends_with(".irreversible")
            || matches!(fact.fields.get("irreversible"), Some(Scalar::Bool(true)))
            || field_nonempty_list(fact, "irreversible_effects")
        {
            irreversible_true = true;
        }
        // truncated
        if matches!(fact.fields.get("truncated"), Some(Scalar::Bool(true))) {
            truncated_true = true;
        }
        // audit / record verification
        if matches!(fact.fields.get("audit_verified"), Some(Scalar::Bool(false))) {
            audit_failed = true;
        }
        if matches!(
            fact.fields.get("record_verified"),
            Some(Scalar::Bool(false))
        ) {
            record_failed = true;
        }
        // status / ok / failed
        if matches!(fact.fields.get("ok"), Some(Scalar::Bool(false)))
            || matches!(fact.fields.get("failed"), Some(Scalar::Bool(true)))
            || matches!(fact.fields.get("failed_steps"), Some(Scalar::Int(n)) if *n > 0)
        {
            run_failed = true;
        }
        if let Some(Scalar::Int(code)) = fact
            .fields
            .get("status")
            .or_else(|| fact.fields.get("exit_status"))
        {
            if *code != 0 {
                run_failed = true;
                any_nonzero_status = true;
            } else {
                run_ok_seen = true;
            }
        }
        if matches!(fact.fields.get("ok"), Some(Scalar::Bool(true)))
            || matches!(fact.fields.get("failed"), Some(Scalar::Bool(false)))
        {
            run_ok_seen = true;
        }
    }

    // 1. Writes contradictions.
    if writes_true {
        for claim in [
            "no writes",
            "does not write",
            "doesn't write",
            "without writes",
            "without writing",
            "no write effects",
            "read-only",
            "read only",
            "writes: false",
            "writes=false",
            "zero writes",
            "0 writes",
        ] {
            if !find_phrase_matches(&lower, claim).is_empty() {
                out.push(NarrationViolation::ContradictoryClaim {
                    sentence,
                    claim: claim.to_owned(),
                    truth: "cited fact has writes enabled".to_owned(),
                });
                break;
            }
        }
    } else if writes_false_seen && !writes_unknown {
        for claim in ["writes: true", "writes=true", "performs writes"] {
            if contains_unnegated(&lower, claim) {
                out.push(NarrationViolation::ContradictoryClaim {
                    sentence,
                    claim: claim.to_owned(),
                    truth: "cited fact has writes=false".to_owned(),
                });
                break;
            }
        }
    }

    // 2. Reads contradictions.
    if reads_true {
        for claim in [
            "no reads",
            "does not read",
            "doesn't read",
            "reads: false",
            "reads=false",
            "zero reads",
            "0 reads",
        ] {
            if !find_phrase_matches(&lower, claim).is_empty() {
                out.push(NarrationViolation::ContradictoryClaim {
                    sentence,
                    claim: claim.to_owned(),
                    truth: "cited fact has reads enabled".to_owned(),
                });
                break;
            }
        }
    }

    // 3. Network contradictions.
    if network_true {
        for claim in [
            "no network",
            "no network access",
            "does not access the network",
            "doesn't access the network",
            "offline only",
            "network: false",
            "network=false",
            "zero network",
            "0 network",
        ] {
            if !find_phrase_matches(&lower, claim).is_empty() {
                out.push(NarrationViolation::ContradictoryClaim {
                    sentence,
                    claim: claim.to_owned(),
                    truth: "cited fact has network enabled".to_owned(),
                });
                break;
            }
        }
    }

    // 4. Privilege / elevation contradictions.
    if privileged_true {
        for claim in [
            "not privileged",
            "no privilege",
            "unprivileged",
            "no elevation",
            "not elevated",
            "privileged: false",
            "elevated: false",
        ] {
            if !find_phrase_matches(&lower, claim).is_empty() {
                out.push(NarrationViolation::ContradictoryClaim {
                    sentence,
                    claim: claim.to_owned(),
                    truth: "cited fact is privileged or elevated".to_owned(),
                });
                break;
            }
        }
    }

    // 5. Status / outcome contradictions.
    if run_failed {
        let truth = if any_nonzero_status {
            "cited fact has non-zero exit status".to_owned()
        } else {
            "cited fact recorded failure".to_owned()
        };
        let mut reported = false;
        for claim in [
            "succeeded",
            "successful",
            "success",
            "passed",
            "completed successfully",
            "exited cleanly",
            "ok: true",
            "ok=true",
        ] {
            if contains_unnegated(&lower, claim) {
                out.push(NarrationViolation::ContradictoryClaim {
                    sentence,
                    claim: claim.to_owned(),
                    truth: truth.clone(),
                });
                reported = true;
                break;
            }
        }
        if !reported {
            for claim in [
                "no errors",
                "no failures",
                "without error",
                "without errors",
                "zero failures",
                "0 failures",
            ] {
                if !find_phrase_matches(&lower, claim).is_empty() {
                    out.push(NarrationViolation::ContradictoryClaim {
                        sentence,
                        claim: claim.to_owned(),
                        truth,
                    });
                    break;
                }
            }
        }
    } else if run_ok_seen {
        for claim in [
            "failed",
            "failure",
            "unsuccessful",
            "errored",
            "ok: false",
            "ok=false",
        ] {
            if contains_unnegated(&lower, claim) {
                out.push(NarrationViolation::ContradictoryClaim {
                    sentence,
                    claim: claim.to_owned(),
                    truth: "cited fact succeeded with status 0".to_owned(),
                });
                break;
            }
        }
    }

    // 6. Irreversibility contradictions.
    if irreversible_true {
        for claim in [
            "all reversible",
            "fully reversible",
            "reversible only",
            "no irreversible",
            "nothing irreversible",
            "zero irreversible",
            "0 irreversible",
        ] {
            if !find_phrase_matches(&lower, claim).is_empty() {
                out.push(NarrationViolation::ContradictoryClaim {
                    sentence,
                    claim: claim.to_owned(),
                    truth: "cited fact has irreversible effects".to_owned(),
                });
                break;
            }
        }
    }

    // 7. Truncation contradictions.
    if truncated_true {
        for claim in ["not truncated", "complete trace", "no truncation"] {
            if !find_phrase_matches(&lower, claim).is_empty() {
                out.push(NarrationViolation::ContradictoryClaim {
                    sentence,
                    claim: claim.to_owned(),
                    truth: "cited fact is truncated".to_owned(),
                });
                break;
            }
        }
    }

    // 8. Audit / seal verification contradictions.
    if audit_failed {
        for claim in ["audit verified", "verified audit", "audit_verified: true"] {
            if contains_unnegated(&lower, claim) {
                out.push(NarrationViolation::ContradictoryClaim {
                    sentence,
                    claim: claim.to_owned(),
                    truth: "cited fact has audit_verified=false".to_owned(),
                });
                break;
            }
        }
    }
    if record_failed {
        for claim in [
            "record verified",
            "verified record",
            "seal verified",
            "verified seal",
            "record_verified: true",
        ] {
            if contains_unnegated(&lower, claim) {
                out.push(NarrationViolation::ContradictoryClaim {
                    sentence,
                    claim: claim.to_owned(),
                    truth: "cited fact has record_verified=false".to_owned(),
                });
                break;
            }
        }
    }
}

fn field_nonempty_list(fact: &Fact, name: &str) -> bool {
    match fact.fields.get(name) {
        Some(Scalar::Text(text)) => !text.trim().is_empty(),
        _ => false,
    }
}

fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn find_word_matches(haystack: &str, needle: &str) -> Vec<usize> {
    if needle.is_empty() {
        return Vec::new();
    }
    let bytes = haystack.as_bytes();
    let mut matches = Vec::new();
    let mut from = 0usize;
    while let Some(rel) = haystack[from..].find(needle) {
        let start = from + rel;
        let end = start + needle.len();
        let before_ok = start == 0 || (!is_word_byte(bytes[start - 1]) && bytes[start - 1] != b'.');
        let after_ok = end == bytes.len() || (!is_word_byte(bytes[end]) && bytes[end] != b'.');
        if before_ok && after_ok {
            matches.push(start);
        }
        from = end;
    }
    matches
}

fn find_phrase_matches(haystack: &str, phrase: &str) -> Vec<usize> {
    if phrase.is_empty() {
        return Vec::new();
    }
    let bytes = haystack.as_bytes();
    let mut matches = Vec::new();
    let mut from = 0usize;
    while let Some(rel) = haystack[from..].find(phrase) {
        let start = from + rel;
        let end = start + phrase.len();
        let before_ok = start == 0 || !is_word_byte(bytes[start - 1]);
        let after_ok = end == bytes.len() || !is_word_byte(bytes[end]);
        if before_ok && after_ok {
            matches.push(start);
        }
        from = end;
    }
    matches
}

fn contains_unnegated(lower: &str, phrase: &str) -> bool {
    for start in find_phrase_matches(lower, phrase) {
        let prefix = lower[..start].trim_end();
        let prev_words: Vec<&str> = prefix
            .split_whitespace()
            .rev()
            .take(2)
            .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric() && c != '\''))
            .collect();
        let negated_one = prev_words.first().is_some_and(|w| {
            matches!(
                *w,
                "not"
                    | "no"
                    | "never"
                    | "without"
                    | "none"
                    | "zero"
                    | "0"
                    | "neither"
                    | "didnt"
                    | "didn't"
                    | "doesnt"
                    | "doesn't"
                    | "dont"
                    | "don't"
                    | "cant"
                    | "can't"
                    | "cannot"
                    | "un"
            )
        });
        let negated_two = prev_words.len() == 2
            && matches!(
                (prev_words[1], prev_words[0]),
                ("did", "not")
                    | ("does", "not")
                    | ("do", "not")
                    | ("failed", "to")
                    | ("fail", "to")
                    | ("has", "not")
                    | ("have", "not")
                    | ("had", "not")
                    | ("is", "not")
                    | ("was", "not")
                    | ("were", "not")
            );
        if !negated_one && !negated_two {
            return true;
        }
    }
    false
}

fn parse_leading_i64(input: &str) -> Option<i64> {
    let bytes = input.as_bytes();
    let mut end = 0usize;
    if bytes.first() == Some(&b'-') {
        end = 1;
    }
    let digits_start = end;
    while end < bytes.len() && bytes[end].is_ascii_digit() {
        end += 1;
    }
    if end == digits_start {
        return None;
    }
    // Ensure the number is not immediately glued to letters (e.g., "0x10" or "2ms").
    if end < bytes.len() && bytes[end].is_ascii_alphabetic() {
        return None;
    }
    input[..end].parse::<i64>().ok()
}

fn is_irreversible(fact: &Fact, limits: &Limits) -> bool {
    if limits.irreversible_kinds.contains(&fact.kind) {
        return true;
    }
    match &limits.irreversible_field {
        Some((name, value)) => fact
            .fields
            .get(name)
            .is_some_and(|scalar| scalar.display() == *value),
        None => false,
    }
}

/// Runs the text rules for one sentence. `texts` and `numbers` come only from
/// the facts that sentence cites.
fn check_sentence(
    index: usize,
    text: &str,
    texts: &[String],
    numbers: &BTreeSet<String>,
    limits: &Limits,
    out: &mut Collector,
) {
    let chars: Vec<char> = text.chars().collect();
    if text.trim().is_empty() {
        out.push(Violation::EmptySentence { sentence: index });
    }
    if chars.len() > limits.max_sentence_chars {
        out.push(Violation::SentenceTooLong {
            sentence: index,
            chars: chars.len(),
            max: limits.max_sentence_chars,
        });
    }
    let controls: BTreeSet<u32> = chars
        .iter()
        .filter(|c| c.is_control() && **c != ' ')
        .map(|c| *c as u32)
        .collect();
    for code in controls {
        out.push(Violation::ControlCharacter {
            sentence: index,
            code,
        });
    }

    for number in scan_numbers(&chars) {
        if !numbers.contains(&number.value) {
            out.push(Violation::InventedNumber {
                sentence: index,
                token: number.spelling,
            });
        }
    }

    let spans = quoted_spans(&chars);
    for &(start, end) in &spans {
        let token: String = chars.get(start + 1..end).unwrap_or(&[]).iter().collect();
        if !token.is_empty() && !texts.iter().any(|field| field.contains(token.as_str())) {
            out.push(Violation::InventedQuote {
                sentence: index,
                token,
            });
        }
    }

    // Words outside quotes. A quoted span becomes one lowercase placeholder so
    // that word positions still mean "first word of the sentence".
    let masked = mask_quotes(&chars, &spans);
    let masked_text: String = masked.iter().collect();
    let mut seen_words = 0usize;
    for raw in masked_text.split_whitespace() {
        let token = trim_token(raw);
        if token.is_empty() {
            continue;
        }
        let first_word = seen_words == 0;
        seen_words += 1;
        let occurs = texts.iter().any(|field| field.contains(token));
        if token.contains('/') || token.contains('\\') || token.starts_with('~') {
            if !occurs {
                out.push(Violation::InventedPath {
                    sentence: index,
                    token: token.to_owned(),
                });
            }
        } else if !first_word && token.chars().next().is_some_and(char::is_uppercase) && !occurs {
            out.push(Violation::InventedName {
                sentence: index,
                token: token.to_owned(),
            });
        }
    }
}

/// Strips punctuation from both ends of a word but keeps path characters.
fn trim_token(word: &str) -> &str {
    word.trim_matches(|c: char| !(c.is_alphanumeric() || matches!(c, '/' | '\\' | '~' | '_')))
}

/// Replaces each quoted span with a lowercase placeholder word.
fn mask_quotes(chars: &[char], spans: &[(usize, usize)]) -> Vec<char> {
    let mut masked = Vec::with_capacity(chars.len());
    let mut next = 0usize;
    for &(start, end) in spans {
        masked.extend(chars.get(next..start).unwrap_or(&[]));
        masked.extend([' ', 'q', ' ']);
        next = end + 1;
    }
    masked.extend(chars.get(next..).unwrap_or(&[]));
    masked
}

/// The closing mark for an opening quote, if `open` can open a quote.
fn closer_for(open: char) -> Option<char> {
    match open {
        '"' => Some('"'),
        '\'' => Some('\''),
        '`' => Some('`'),
        '“' => Some('”'),
        '‘' => Some('’'),
        _ => None,
    }
}

/// Finds quoted spans as inclusive (open, close) char indices.
///
/// A straight quote opens only at the start of a word, so an apostrophe inside
/// a word does not start a quote. A closing mark must be followed by a
/// non-alphanumeric char or the end of the text. Unclosed openers are ignored.
fn quoted_spans(chars: &[char]) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    // For each closing mark: an opener at or after this index has no closer.
    let mut dead_from: BTreeMap<char, usize> = BTreeMap::new();
    let mut i = 0usize;
    while i < chars.len() {
        let Some(close) = closer_for(chars[i]) else {
            i += 1;
            continue;
        };
        let typographic_open = chars[i] == '“';
        let at_word_start = i == 0 || chars[i - 1].is_whitespace() || "([{<".contains(chars[i - 1]);
        let no_closer = dead_from.get(&close).is_some_and(|&from| i >= from);
        if (!typographic_open && !at_word_start) || no_closer {
            i += 1;
            continue;
        }
        let end = (i + 1..chars.len()).find(|&j| {
            chars[j] == close && (j + 1 == chars.len() || !chars[j + 1].is_alphanumeric())
        });
        match end {
            Some(j) => {
                spans.push((i, j));
                i = j + 1;
            }
            None => {
                dead_from.insert(close, i);
                i += 1;
            }
        }
    }
    spans
}

/// A number as written in text, with its canonical value for comparison.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Number {
    spelling: String,
    value: String,
}

/// Canonical decimal text: no leading zeros, no trailing fraction zeros, no
/// sign on zero. Two numbers are equal exactly when their canonical texts are.
fn canonical(negative: bool, integer: &str, fraction: &str) -> String {
    let integer = integer.trim_start_matches('0');
    let integer = if integer.is_empty() { "0" } else { integer };
    let fraction = fraction.trim_end_matches('0');
    let negative = negative && (integer != "0" || !fraction.is_empty());
    let mut value = String::new();
    if negative {
        value.push('-');
    }
    value.push_str(integer);
    if !fraction.is_empty() {
        value.push('.');
        value.push_str(fraction);
    }
    value
}

/// Canonical form of plain decimal text such as "-3", "0.12" or "1200".
fn canonical_plain(text: &str) -> String {
    let (negative, body) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let (integer, fraction) = body.split_once('.').unwrap_or((body, ""));
    canonical(negative, integer, fraction)
}

/// The numbers a field contributes. Text fields contribute the numbers they
/// contain; a percent sign does not scale, so "12%" needs a field value of 12.
fn field_numbers(scalar: &Scalar) -> Vec<String> {
    match scalar {
        Scalar::Int(value) => vec![canonical_plain(&value.to_string())],
        Scalar::Float(value) if value.is_finite() => vec![canonical_plain(&value.to_string())],
        Scalar::Float(_) | Scalar::Bool(_) => Vec::new(),
        Scalar::Text(text) => {
            let chars: Vec<char> = text.chars().collect();
            scan_numbers(&chars)
                .into_iter()
                .map(|number| number.value)
                .collect()
        }
    }
}

/// Finds numbers in text: an optional sign (not glued to a preceding word), a
/// digit run with optional comma groups of three (the first group at most three
/// digits), and an optional fraction. Anything else splits into separate numbers.
fn scan_numbers(chars: &[char]) -> Vec<Number> {
    let n = chars.len();
    let mut found = Vec::new();
    let mut i = 0usize;
    while i < n {
        if !chars[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let sign = if i >= 1
            && (chars[i - 1] == '-' || chars[i - 1] == '+')
            && (i < 2 || !chars[i - 2].is_alphanumeric())
        {
            Some(chars[i - 1])
        } else {
            None
        };
        let start = if sign.is_some() { i - 1 } else { i };
        let negative = sign == Some('-');

        let mut j = i;
        let mut integer = String::new();
        while j < n && chars[j].is_ascii_digit() {
            integer.push(chars[j]);
            j += 1;
        }
        let leading = integer.len();
        while leading <= 3
            && j + 4 <= n
            && chars[j] == ','
            && chars[j + 1..j + 4].iter().all(char::is_ascii_digit)
            && (j + 4 == n || !chars[j + 4].is_ascii_digit())
        {
            integer.extend(&chars[j + 1..j + 4]);
            j += 4;
        }
        let mut fraction = String::new();
        if j + 1 < n && chars[j] == '.' && chars[j + 1].is_ascii_digit() {
            j += 1;
            while j < n && chars[j].is_ascii_digit() {
                fraction.push(chars[j]);
                j += 1;
            }
        }
        found.push(Number {
            spelling: chars[start..j].iter().collect(),
            value: canonical(negative, &integer, &fraction),
        });
        i = j;
    }
    found
}

/// Deterministic fallback text built from the typed rows alone.
///
/// One line per fact, in input order, after a header that labels the output as
/// deterministic. The output never includes narration text, control characters
/// in the rows are flattened so each fact stays on one line, and secrets are
/// redacted via `crate::redact::redact_text`.
pub(crate) fn render_deterministic(facts: &[Fact]) -> String {
    let mut out = String::from("deterministic rendering of the typed rows (no model text)\n");
    for fact in facts {
        out.push_str(&one_line(&fact.id));
        out.push_str(" [");
        out.push_str(&one_line(&fact.kind));
        out.push(']');
        let fields: Vec<String> = fact
            .fields
            .iter()
            .map(|(name, value)| format!("{}={}", one_line(name), one_line(&value.display())))
            .collect();
        if !fields.is_empty() {
            out.push(' ');
            out.push_str(&fields.join(", "));
        }
        out.push('\n');
    }
    redact_text_safe(&out, &[]).0
}

fn one_line(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

// ---------------------------------------------------------------------------
// Redaction helpers (matching src/model_schema/recovery.rs wasm32 pattern)
// ---------------------------------------------------------------------------

#[cfg(not(target_arch = "wasm32"))]
fn redact_text_safe(input: &str, literals: &[&str]) -> (String, usize) {
    if input.is_empty() {
        return (String::new(), 0);
    }
    match crate::redact::redact_text(input, literals) {
        Ok(redaction) => (redaction.text, redaction.counts.total()),
        Err(_) => ("<redacted-unparseable-text>".to_owned(), 1),
    }
}

#[cfg(target_arch = "wasm32")]
fn redact_text_safe(input: &str, _literals: &[&str]) -> (String, usize) {
    if input.is_empty() {
        (String::new(), 0)
    } else {
        ("<redacted>".to_owned(), 1)
    }
}

fn redact_strings_together(values: &[String], literals: &[&str]) -> (Vec<String>, usize) {
    if values.is_empty() {
        return (Vec::new(), 0);
    }
    let joined = values.join(REDACT_BATCH_SEP);
    let (redacted, count) = redact_text_safe(&joined, literals);
    let parts: Vec<&str> = redacted.split(REDACT_BATCH_SEP).collect();
    if parts.len() == values.len() {
        (parts.into_iter().map(str::to_owned).collect(), count)
    } else {
        // Fallback when an unterminated PEM block swallowed the sentinel.
        let mut total = 0usize;
        let out = values
            .iter()
            .map(|item| {
                let (clean, hits) = redact_text_safe(item, literals);
                total = total.saturating_add(hits);
                clean
            })
            .collect();
        (out, total)
    }
}

/// Redacts a candidate sentence against its cited raw facts.
///
/// Returns `(redacted_sentence, ungrounded_secret_count, redaction_hits)`.
fn redact_sentence_against_facts(
    sentence: &str,
    cited_raw_texts: &[&str],
    literals: &[&str],
) -> (String, usize, usize) {
    let fact_prefix = cited_raw_texts.join("\n");
    let combined = format!("{fact_prefix}{REDACT_BATCH_SEP}{sentence}");
    let (redacted_combined, hits) = redact_text_safe(&combined, literals);
    let Some((redacted_prefix, redacted_sentence)) =
        redacted_combined.rsplit_once(REDACT_BATCH_SEP)
    else {
        // Unterminated PEM in facts swallowed the sentinel: fail closed.
        let (clean_sentence, sentence_hits) = redact_text_safe(sentence, literals);
        let ungrounded = if sentence_hits > 0 { sentence_hits } else { 1 };
        return (
            clean_sentence,
            ungrounded,
            hits.saturating_add(sentence_hits),
        );
    };

    let prefix_placeholders = extract_redact_placeholders(redacted_prefix);
    let sentence_placeholders = extract_redact_placeholders(redacted_sentence);
    let ungrounded = sentence_placeholders
        .iter()
        .filter(|placeholder| !prefix_placeholders.contains(*placeholder))
        .count();

    (redacted_sentence.to_owned(), ungrounded, hits)
}

fn extract_redact_placeholders(text: &str) -> BTreeSet<String> {
    const LABELS: &[&str] = &[
        "pem-unterminated",
        "pem-key",
        "literal",
        "url-credential",
        "token",
        "email",
        "ipv6",
        "ipv4",
        "mac",
    ];
    let mut found = BTreeSet::new();
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        let rest = &text[i + 1..];
        let mut matched = false;
        for label in LABELS {
            if let Some(after_label) = rest.strip_prefix(label) {
                if let Some(after_dash) = after_label.strip_prefix('-') {
                    let digit_len = after_dash.bytes().take_while(u8::is_ascii_digit).count();
                    if digit_len > 0 && after_dash.as_bytes().get(digit_len) == Some(&b'>') {
                        let end = i + 1 + label.len() + 1 + digit_len + 1;
                        found.insert(text[i..end].to_owned());
                        i = end;
                        matched = true;
                        break;
                    }
                }
            }
        }
        if !matched {
            i += 1;
        }
    }
    found
}

// ---------------------------------------------------------------------------
// JSON & text extraction helpers
// ---------------------------------------------------------------------------

fn unique_id(used: &mut BTreeSet<String>, base: &str) -> String {
    let base = if base.is_empty() { "fact" } else { base };
    if used.insert(base.to_owned()) {
        return base.to_owned();
    }
    let mut n = 2usize;
    loop {
        let candidate = format!("{base}#{n}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
        n += 1;
    }
}

fn insert_opt_text(fields: &mut BTreeMap<String, Scalar>, key: &str, value: Option<&str>) {
    if let Some(text) = value {
        if !text.is_empty() {
            fields.insert(
                key.to_owned(),
                Scalar::Text(truncate_utf8(text, MAX_FIELD_BYTES)),
            );
        }
    }
}

fn insert_json_scalar(fields: &mut BTreeMap<String, Scalar>, key: &str, value: &Json) {
    match value {
        Json::Null => {}
        Json::Bool(b) => {
            fields.insert(key.to_owned(), Scalar::Bool(*b));
        }
        Json::Number(n) => {
            if let Some(i) = n.as_i64() {
                fields.insert(key.to_owned(), Scalar::Int(i));
            } else if let Some(u) = n.as_u64() {
                fields.insert(
                    key.to_owned(),
                    Scalar::Int(i64::try_from(u).unwrap_or(i64::MAX)),
                );
            } else if let Some(f) = n.as_f64() {
                fields.insert(key.to_owned(), Scalar::Float(f));
            }
        }
        Json::String(s) => {
            fields.insert(
                key.to_owned(),
                Scalar::Text(truncate_utf8(s, MAX_FIELD_BYTES)),
            );
        }
        Json::Array(items) => {
            let parts: Vec<String> = items
                .iter()
                .filter_map(|item| match item {
                    Json::String(s) => Some(s.clone()),
                    Json::Number(n) => Some(n.to_string()),
                    Json::Bool(b) => Some(b.to_string()),
                    _ => None,
                })
                .collect();
            if !parts.is_empty() {
                fields.insert(
                    key.to_owned(),
                    Scalar::Text(truncate_utf8(&parts.join(", "), MAX_FIELD_BYTES)),
                );
            }
        }
        Json::Object(_) => {
            if is_withheld_json(value) {
                fields.insert(key.to_owned(), Scalar::Text("[sensitive]".to_owned()));
            }
        }
    }
}

fn copy_summary_effect_flags(
    plan_summary: &serde_json::Map<String, Json>,
    out: &mut BTreeMap<String, Scalar>,
) {
    for key in [
        "invocations",
        "writes",
        "reads",
        "network",
        "cwd_changes",
        "undeclared_invocations",
        "privileged_invocations",
        "escaping_write_paths",
        "runtime_write_paths",
        "effects_declared",
        "privileged",
        "elevated",
        "elevated_invocations",
        "write_effects",
        "write_paths",
        "irreversible_effects",
        "executables",
    ] {
        if let Some(value) = plan_summary.get(key) {
            insert_json_scalar(out, key, value);
        }
    }
}

fn extract_plan_step_fields(row: &Json, step_id: &str, index: usize) -> BTreeMap<String, Scalar> {
    let mut fields = BTreeMap::new();
    fields.insert("step_id".to_owned(), Scalar::Text(step_id.to_owned()));
    fields.insert("index".to_owned(), Scalar::Int(index as i64));
    if let Some(line) = row.get("line").and_then(Json::as_i64) {
        fields.insert("line".to_owned(), Scalar::Int(line));
    }
    if let Some(kind) = row.get("kind").and_then(Json::as_str) {
        fields.insert("step_kind".to_owned(), Scalar::Text(kind.to_owned()));
    }
    for key in [
        "applet",
        "binary",
        "path",
        "resolved_path",
        "effects",
        "capabilities",
        "irreversible_effects",
        "writes",
        "reads",
        "network",
        "cwd_change",
        "escapes_cwd",
        "undeclared",
        "privileged",
        "elevated",
        "sudo_session",
        "inhibit",
    ] {
        if let Some(value) = row.get(key) {
            insert_json_scalar(&mut fields, key, value);
        }
    }
    if step_is_irreversible(row) {
        fields.insert("irreversible".to_owned(), Scalar::Bool(true));
    }
    fields
}

fn step_is_irreversible(row: &Json) -> bool {
    row.get("irreversible").and_then(Json::as_bool) == Some(true)
        || row
            .get("irreversible_effects")
            .and_then(Json::as_array)
            .is_some_and(|arr| !arr.is_empty())
}

fn index_steps_by_key(plan: Option<&Json>) -> BTreeMap<(String, usize), &Json> {
    let mut out = BTreeMap::new();
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    let Some(steps) = plan.and_then(|p| p.get("steps")).and_then(Json::as_array) else {
        return out;
    };
    for row in steps {
        let key = match row.get("id").and_then(Json::as_str) {
            Some(id) if !id.is_empty() => id.to_owned(),
            _ => format!(
                "line-{}",
                row.get("line").and_then(Json::as_u64).unwrap_or(0)
            ),
        };
        let occ = seen.entry(key.clone()).or_insert(0);
        out.insert((key, *occ), row);
        *occ += 1;
    }
    out
}

fn changed_step_field_names(old: &Json, new: &Json) -> Vec<String> {
    let mut keys = BTreeSet::new();
    if let Some(obj) = old.as_object() {
        keys.extend(obj.keys().cloned());
    }
    if let Some(obj) = new.as_object() {
        keys.extend(obj.keys().cloned());
    }
    keys.into_iter()
        .filter(|k| old.get(k) != new.get(k))
        .collect()
}

fn is_withheld_json(value: &Json) -> bool {
    match value {
        Json::Object(map) => {
            map.get("sensitive") == Some(&Json::Bool(true))
                || map.contains_key("withheld")
                || map.contains_key("hmac_sha256")
                || map.values().any(is_withheld_json)
        }
        Json::Array(items) => items.iter().any(is_withheld_json),
        _ => false,
    }
}

fn shown_json_opt(value: Option<&Json>) -> String {
    match value {
        None => "absent".to_owned(),
        Some(v) if is_withheld_json(v) => "[sensitive]".to_owned(),
        Some(Json::String(s)) => truncate_utf8(s, MAX_FIELD_BYTES),
        Some(v) => truncate_utf8(&v.to_string(), MAX_FIELD_BYTES),
    }
}

fn strip_diff_prefix(raw: &str) -> String {
    raw.strip_prefix("a/")
        .or_else(|| raw.strip_prefix("b/"))
        .unwrap_or(raw)
        .to_owned()
}

fn split_list_tokens(text: &str) -> Vec<&str> {
    text.split(|c: char| c == ',' || c.is_whitespace())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect()
}

fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(value: &str) -> Scalar {
        Scalar::Text(value.to_owned())
    }

    fn fact(id: &str, kind: &str, fields: &[(&str, Scalar)]) -> Fact {
        Fact {
            id: id.to_owned(),
            kind: kind.to_owned(),
            fields: fields
                .iter()
                .map(|(name, value)| ((*name).to_owned(), value.clone()))
                .collect(),
        }
    }

    fn sentence(value: &str, cites: &[&str]) -> Sentence {
        Sentence {
            text: value.to_owned(),
            cites: cites.iter().map(|id| (*id).to_owned()).collect(),
        }
    }

    fn narration(sentences: Vec<Sentence>, omitted: &[&str]) -> Narration {
        Narration {
            sentences,
            omitted: omitted.iter().map(|id| (*id).to_owned()).collect(),
        }
    }

    /// The single diff row most tests cite: path, a count of 3, a label.
    fn diff_row() -> Vec<Fact> {
        vec![fact(
            "d1",
            "diff.change",
            &[
                ("path", text("src/app.rs")),
                ("count", Scalar::Int(3)),
                ("label", text("Deploy")),
            ],
        )]
    }

    fn violations(facts: &[Fact], narration: &Narration) -> Vec<Violation> {
        violations_with(facts, narration, &Limits::default())
    }

    fn violations_with(facts: &[Fact], narration: &Narration, limits: &Limits) -> Vec<Violation> {
        match verify(facts, narration, limits) {
            Ok(_) => Vec::new(),
            Err(found) => found,
        }
    }

    #[test]
    fn faithful_narration_passes() {
        let facts = vec![
            diff_row()[0].clone(),
            fact(
                "d2",
                "diff.change",
                &[("path", text("src/lib.rs")), ("count", Scalar::Int(30))],
            ),
            fact(
                "r1",
                "refund",
                &[("amount", Scalar::Int(13)), ("label", text("Refund"))],
            ),
        ];
        let narr = narration(
            vec![
                sentence("Changed `Deploy` in src/app.rs, 3 hunks.", &["d1"]),
                sentence("Left src/lib.rs with 30 changes.", &["d2"]),
                sentence("Refund of 13 is pending.", &["r1"]),
            ],
            &[],
        );
        let limits = Limits {
            irreversible_kinds: BTreeSet::from(["refund".to_owned()]),
            ..Limits::default()
        };
        let verified = verify(&facts, &narr, &limits);
        assert_eq!(
            verified,
            Ok(Verified {
                narration: narr.clone()
            })
        );
    }

    #[test]
    fn unknown_citation_is_reported_with_sentence_and_id() {
        let narr = narration(vec![sentence("Changed src/app.rs.", &["d1", "d9"])], &[]);
        assert_eq!(
            violations(&diff_row(), &narr),
            vec![Violation::UnknownCitation {
                sentence: 0,
                id: "d9".to_owned()
            }]
        );
    }

    #[test]
    fn uncited_fact_fails_unless_omitted() {
        let empty = narration(Vec::new(), &[]);
        assert_eq!(
            violations(&diff_row(), &empty),
            vec![Violation::UncitedFact {
                id: "d1".to_owned()
            }]
        );
        assert!(violations(&diff_row(), &narration(Vec::new(), &["d1"])).is_empty());
    }

    #[test]
    fn fact_both_cited_and_omitted_fails() {
        let narr = narration(vec![sentence("Changed src/app.rs.", &["d1"])], &["d1"]);
        assert_eq!(
            violations(&diff_row(), &narr),
            vec![Violation::CitedAndOmitted {
                id: "d1".to_owned()
            }]
        );
    }

    #[test]
    fn omitted_unknown_id_fails() {
        let narr = narration(vec![sentence("Changed src/app.rs.", &["d1"])], &["d7"]);
        assert_eq!(
            violations(&diff_row(), &narr),
            vec![Violation::UnknownOmitted {
                id: "d7".to_owned()
            }]
        );
    }

    #[test]
    fn omitted_irreversible_fact_fails() {
        let facts = vec![fact("r1", "refund", &[("amount", Scalar::Int(13))])];
        let limits = Limits {
            irreversible_kinds: BTreeSet::from(["refund".to_owned()]),
            ..Limits::default()
        };
        assert_eq!(
            violations_with(&facts, &narration(Vec::new(), &["r1"]), &limits),
            vec![Violation::IrreversibleNotCited {
                id: "r1".to_owned()
            }]
        );
    }

    #[test]
    fn irreversible_marker_field_is_honoured() {
        let facts = vec![fact(
            "s1",
            "step",
            &[("irreversible", text("yes")), ("name", text("Send"))],
        )];
        let limits = Limits {
            irreversible_field: Some(("irreversible".to_owned(), "yes".to_owned())),
            ..Limits::default()
        };
        assert_eq!(
            violations_with(&facts, &narration(Vec::new(), &["s1"]), &limits),
            vec![Violation::IrreversibleNotCited {
                id: "s1".to_owned()
            }]
        );
    }

    #[test]
    fn invented_number_fails() {
        let narr = narration(
            vec![sentence("Changed src/app.rs, 30 hunks.", &["d1"])],
            &[],
        );
        assert_eq!(
            violations(&diff_row(), &narr),
            vec![Violation::InventedNumber {
                sentence: 0,
                token: "30".to_owned()
            }]
        );
    }

    #[test]
    fn number_that_is_a_substring_of_a_real_number_fails() {
        let facts = vec![fact("d1", "diff.change", &[("count", Scalar::Int(13))])];
        let narr = narration(vec![sentence("Changed 3 files.", &["d1"])], &[]);
        assert_eq!(
            violations(&facts, &narr),
            vec![Violation::InventedNumber {
                sentence: 0,
                token: "3".to_owned()
            }]
        );
    }

    #[test]
    fn numbers_match_by_value_across_spellings() {
        let facts = vec![
            fact("d1", "diff.change", &[("count", Scalar::Int(3))]),
            fact("d2", "diff.change", &[("total", Scalar::Int(1200))]),
        ];
        let narr = narration(
            vec![sentence(
                "Changed 3.0 files, 03 times, 1,200 lines.",
                &["d1", "d2"],
            )],
            &[],
        );
        assert!(violations(&facts, &narr).is_empty());
    }

    #[test]
    fn percent_does_not_scale() {
        let facts = vec![fact("d1", "diff.change", &[("share", Scalar::Float(0.12))])];
        let narr = narration(vec![sentence("Share is 12%.", &["d1"])], &[]);
        assert_eq!(
            violations(&facts, &narr),
            vec![Violation::InventedNumber {
                sentence: 0,
                token: "12".to_owned()
            }]
        );
    }

    #[test]
    fn invented_quoted_token_fails() {
        let narr = narration(
            vec![sentence("Changed \"Release\" in src/app.rs.", &["d1"])],
            &[],
        );
        assert_eq!(
            violations(&diff_row(), &narr),
            vec![Violation::InventedQuote {
                sentence: 0,
                token: "Release".to_owned()
            }]
        );
    }

    #[test]
    fn typographic_and_backtick_quotes_of_real_text_pass() {
        let narr = narration(
            vec![sentence(
                "Changed \u{201C}Deploy\u{201D} and `Deploy` in src/app.rs.",
                &["d1"],
            )],
            &[],
        );
        assert!(violations(&diff_row(), &narr).is_empty());
    }

    #[test]
    fn invented_path_fails_for_slash_backslash_and_tilde() {
        let narr = narration(
            vec![
                sentence("Changed lib/other.rs.", &["d1"]),
                sentence("Changed lib\\other.txt.", &["d1"]),
                sentence("Read ~/notes.", &["d1"]),
            ],
            &[],
        );
        assert_eq!(
            violations(&diff_row(), &narr),
            vec![
                Violation::InventedPath {
                    sentence: 0,
                    token: "lib/other.rs".to_owned()
                },
                Violation::InventedPath {
                    sentence: 1,
                    token: "lib\\other.txt".to_owned()
                },
                Violation::InventedPath {
                    sentence: 2,
                    token: "~/notes".to_owned()
                },
            ]
        );
    }

    #[test]
    fn invented_capitalised_name_fails_but_sentence_start_is_exempt() {
        let narr = narration(vec![sentence("Changed Release now.", &["d1"])], &[]);
        assert_eq!(
            violations(&diff_row(), &narr),
            vec![Violation::InventedName {
                sentence: 0,
                token: "Release".to_owned()
            }]
        );
    }

    #[test]
    fn too_many_sentences_fails() {
        let narr = narration(
            vec![
                sentence("Changed src/app.rs.", &["d1"]),
                sentence("Changed src/app.rs.", &["d1"]),
            ],
            &[],
        );
        let limits = Limits {
            max_sentences: 1,
            ..Limits::default()
        };
        assert_eq!(
            violations_with(&diff_row(), &narr, &limits),
            vec![Violation::TooManySentences { count: 2, max: 1 }]
        );
    }

    #[test]
    fn overlong_sentence_fails() {
        let narr = narration(vec![sentence("Changed src/app.rs.", &["d1"])], &[]);
        let limits = Limits {
            max_sentence_chars: 10,
            ..Limits::default()
        };
        assert_eq!(
            violations_with(&diff_row(), &narr, &limits),
            vec![Violation::SentenceTooLong {
                sentence: 0,
                chars: 19,
                max: 10
            }]
        );
    }

    #[test]
    fn control_character_fails() {
        let narr = narration(vec![sentence("Changed\tsrc/app.rs.", &["d1"])], &[]);
        assert_eq!(
            violations(&diff_row(), &narr),
            vec![Violation::ControlCharacter {
                sentence: 0,
                code: 9
            }]
        );
    }

    #[test]
    fn empty_sentence_fails() {
        let narr = narration(vec![sentence("   ", &["d1"])], &[]);
        assert_eq!(
            violations(&diff_row(), &narr),
            vec![Violation::EmptySentence { sentence: 0 }]
        );
    }

    #[test]
    fn duplicate_fact_id_fails() {
        let mut facts = diff_row();
        facts.push(diff_row()[0].clone());
        let narr = narration(vec![sentence("Changed src/app.rs.", &["d1"])], &[]);
        assert_eq!(
            violations(&facts, &narr),
            vec![Violation::DuplicateFactId {
                id: "d1".to_owned()
            }]
        );
    }

    #[test]
    fn violations_are_bounded_with_a_truncation_marker() {
        let narr = narration(vec![sentence("Changed 1 2 3 4 5.", &["d1"])], &[]);
        let limits = Limits {
            max_violations: 2,
            ..Limits::default()
        };
        let found = violations_with(&diff_row(), &narr, &limits);
        assert_eq!(found.len(), 3);
        assert_eq!(found.last(), Some(&Violation::Truncated { limit: 2 }));
    }

    #[test]
    fn empty_inputs_do_not_panic() {
        assert!(verify(&[], &narration(Vec::new(), &[]), &Limits::default()).is_ok());
        let narr = narration(vec![sentence("", &[])], &[]);
        assert_eq!(
            violations(&[], &narr),
            vec![Violation::EmptySentence { sentence: 0 }]
        );
    }

    #[test]
    fn very_long_token_and_multibyte_text_do_not_panic() {
        let long = "X".repeat(50_000);
        let narr = narration(
            vec![sentence(
                &format!("Changed {long} and \u{00FC}ber \u{2014} ok."),
                &["d1"],
            )],
            &[],
        );
        let limits = Limits {
            max_sentence_chars: 100_000,
            ..Limits::default()
        };
        let found = violations_with(&diff_row(), &narr, &limits);
        assert_eq!(
            found,
            vec![Violation::InventedName {
                sentence: 0,
                token: long
            }]
        );
    }

    #[test]
    fn unicode_names_are_reported_whole() {
        let narr = narration(vec![sentence("Changed \u{00C9}cole here.", &["d1"])], &[]);
        assert_eq!(
            violations(&diff_row(), &narr),
            vec![Violation::InventedName {
                sentence: 0,
                token: "\u{00C9}cole".to_owned()
            }]
        );
    }

    #[test]
    fn number_scanner_compares_canonical_values() {
        let spellings = |text: &str| -> Vec<(String, String)> {
            let chars: Vec<char> = text.chars().collect();
            scan_numbers(&chars)
                .into_iter()
                .map(|n| (n.spelling, n.value))
                .collect()
        };
        assert_eq!(
            spellings("1,200"),
            vec![("1,200".to_owned(), "1200".to_owned())]
        );
        assert_eq!(
            spellings("1,20"),
            vec![
                ("1".to_owned(), "1".to_owned()),
                ("20".to_owned(), "20".to_owned())
            ]
        );
        assert_eq!(spellings("-3"), vec![("-3".to_owned(), "-3".to_owned())]);
        assert_eq!(
            spellings("2024-03"),
            vec![
                ("2024".to_owned(), "2024".to_owned()),
                ("03".to_owned(), "3".to_owned())
            ]
        );
        assert_eq!(
            spellings("3.50"),
            vec![("3.50".to_owned(), "3.5".to_owned())]
        );
        assert_eq!(spellings("-0.0"), vec![("-0.0".to_owned(), "0".to_owned())]);
    }

    #[test]
    fn deterministic_render_is_stable_and_names_every_fact() {
        let facts = vec![
            diff_row()[0].clone(),
            fact(
                "r1",
                "refund",
                &[("amount", Scalar::Int(13)), ("note", text("two\nlines"))],
            ),
        ];
        let first = render_deterministic(&facts);
        assert_eq!(first, render_deterministic(&facts));
        assert!(first.starts_with("deterministic"));
        assert!(first.contains("d1 [diff.change]"));
        assert!(first.contains("r1 [refund]"));
        assert_eq!(first.lines().count(), facts.len() + 1);
        assert!(first.lines().all(|line| !line.contains('\n')));
    }

    #[test]
    fn deterministic_render_of_no_facts_is_just_the_label() {
        let rendered = render_deterministic(&[]);
        assert_eq!(rendered.lines().count(), 1);
        assert!(rendered.starts_with("deterministic"));
    }

    // -----------------------------------------------------------------------
    // Issue #392: artifact extraction, grounded claim verification, redaction
    // -----------------------------------------------------------------------

    #[test]
    fn narration_schema_passes_strict_validation() {
        let schema = narration_schema_json();
        assert!(crate::model_schema::validate_schema_definition(&schema).is_ok());
    }

    #[test]
    fn plan_verified_narration_passes_and_carries_fingerprint() {
        let plan = json!({
            "protocol": "execute.explain/2",
            "program": "deploy.program",
            "steps": [
                {
                    "id": "write-cfg",
                    "line": 10,
                    "kind": "invoke",
                    "applet": "fs.write",
                    "path": "etc/app.conf",
                    "effects": ["fs.write"],
                    "writes": true,
                    "reads": false,
                    "network": false,
                    "irreversible_effects": []
                },
                {
                    "id": "drop-old",
                    "line": 12,
                    "kind": "invoke",
                    "applet": "db.drop",
                    "effects": ["db.drop"],
                    "writes": true,
                    "reads": false,
                    "network": true,
                    "irreversible_effects": ["db.drop"]
                }
            ],
            "summary": {
                "invocations": 2,
                "writes": 2,
                "reads": 0,
                "network": 1,
                "privileged": false,
                "irreversible_effects": ["db.drop"]
            }
        });
        let fp = "a1b2c3d4e5f60718293a4b5c";
        let artifact = NarrationArtifact::from_explain_plan(&plan, Some(fp));
        let narr = narration(
            vec![
                sentence(
                    "Plan has 2 steps with writes=2 and network=1.",
                    &["summary"],
                ),
                sentence(
                    "Step write-cfg calls fs.write on etc/app.conf.",
                    &["write-cfg"],
                ),
                sentence(
                    "Step drop-old runs irreversible effect db.drop.",
                    &["drop-old"],
                ),
            ],
            &[],
        );
        let out = narrate_or_fallback(&artifact, Some(&narr), false, &[]);
        assert!(out.is_verified());
        assert!(!out.is_approval_input());
        assert_eq!(out.fingerprint(), Some(fp));
        assert!(out.rendered().contains("verified narration (plan)"));
        assert!(out.rendered().contains(fp));
        assert!(out.rendered().contains("[drop-old]"));
    }

    #[test]
    fn plan_rejects_omitted_irreversible_step_and_falls_back() {
        let plan = json!({
            "protocol": "execute.explain/2",
            "program": "cleanup.program",
            "steps": [
                {
                    "id": "purge",
                    "line": 5,
                    "kind": "invoke",
                    "applet": "db.drop",
                    "effects": ["db.drop"],
                    "writes": true,
                    "irreversible_effects": ["db.drop"]
                }
            ],
            "summary": { "invocations": 1, "writes": 1, "irreversible_effects": ["db.drop"] }
        });
        let fp = "deadbeefcafebabe12345678";
        let artifact = NarrationArtifact::from_explain_plan(&plan, Some(fp));
        let narr = narration(vec![sentence("Plan has 1 step.", &["summary"])], &["purge"]);
        let out = narrate_or_fallback(&artifact, Some(&narr), false, &[]);
        assert!(out.is_deterministic());
        assert!(!out.is_approval_input());
        assert_eq!(out.fingerprint(), Some(fp));
        assert!(out.rendered().starts_with("deterministic narration (plan)"));
        assert!(out.rendered().contains(fp));
        match out {
            NarrationOutput::Deterministic {
                reason: FallbackReason::Rejected(vs),
                ..
            } => {
                assert!(vs.iter().any(|v| matches!(
                    v,
                    NarrationViolation::Rule(Violation::IrreversibleNotCited { id }) if id == "purge"
                )));
            }
            other => panic!("expected rejected fallback, got {other:?}"),
        }
    }

    #[test]
    fn plan_rejects_contradictory_no_writes_claim() {
        let plan = json!({
            "protocol": "execute.explain/2",
            "program": "write.program",
            "steps": [
                {
                    "id": "s1",
                    "line": 3,
                    "kind": "invoke",
                    "applet": "fs.write",
                    "path": "out/result.txt",
                    "effects": ["fs.write"],
                    "writes": true,
                    "network": true
                }
            ],
            "summary": { "invocations": 1, "writes": 1, "network": 1 }
        });
        let artifact = NarrationArtifact::from_explain_plan(&plan, None);
        let narr = narration(
            vec![sentence(
                "This plan has no writes and no network.",
                &["summary", "s1"],
            )],
            &[],
        );
        let errs = verify_narration(&artifact, &narr, &[]).unwrap_err();
        assert!(errs.iter().any(|v| matches!(
            v,
            NarrationViolation::ContradictoryClaim { claim, .. } if claim == "no writes"
        )));
        assert!(errs.iter().any(|v| matches!(
            v,
            NarrationViolation::ContradictoryClaim { claim, .. } if claim == "no network"
        )));
    }

    #[test]
    fn plan_rejects_fabricated_applet_effect_and_step_id() {
        let plan = json!({
            "protocol": "execute.explain/2",
            "program": "safe.program",
            "steps": [
                {
                    "id": "s1",
                    "line": 1,
                    "kind": "invoke",
                    "applet": "fs.read",
                    "path": "in/data.txt",
                    "effects": ["fs.read"],
                    "writes": false,
                    "reads": true
                }
            ],
            "summary": { "invocations": 1, "writes": 0, "reads": 1 }
        });
        let artifact = NarrationArtifact::from_explain_plan(&plan, None);
        let narr = narration(
            vec![sentence(
                "Step s9 runs net.fetch with effect db.drop.",
                &["s1"],
            )],
            &["summary"],
        );
        let errs = verify_narration(&artifact, &narr, &[]).unwrap_err();
        assert!(errs.iter().any(|v| matches!(
            v,
            NarrationViolation::FabricatedStepId { step_id, .. } if step_id == "s9"
        )));
        assert!(errs.iter().any(|v| matches!(
            v,
            NarrationViolation::FabricatedApplet { applet, .. } if applet == "net.fetch"
        )));
        assert!(errs.iter().any(|v| matches!(
            v,
            NarrationViolation::FabricatedEffect { effect, .. } if effect == "db.drop"
        )));
    }

    #[test]
    fn diff_reports_verify_and_reject_fabricated_claims() {
        let confirmed = json!({
            "protocol": "execute.what_if/2",
            "program": "deploy.program",
            "fingerprint": "111111111111abcdef000000",
            "plan": {
                "steps": [
                    { "id": "s1", "line": 1, "applet": "fs.read", "path": "a/in.txt" }
                ],
                "summary": { "writes": 0, "reads": 1 }
            },
            "settings": { "inputs": { "ENV": "staging" }, "cwd": "/work" }
        });
        let current = json!({
            "protocol": "execute.what_if/2",
            "program": "deploy.program",
            "fingerprint": "222222222222abcdef999999",
            "plan": {
                "steps": [
                    { "id": "s1", "line": 1, "applet": "fs.read", "path": "a/in.txt" },
                    { "id": "s2", "line": 2, "applet": "fs.write", "path": "b/out.txt", "writes": true }
                ],
                "summary": { "writes": 1, "reads": 1 }
            },
            "settings": { "inputs": { "ENV": "prod" }, "cwd": "/work" }
        });
        let artifact = NarrationArtifact::from_diff_reports(&confirmed, &current);
        let good = narration(
            vec![
                sentence("Diff has 1 added and 1 changed.", &["summary"]),
                sentence("Added step s2 calling fs.write on b/out.txt.", &["add-s2"]),
                sentence("Input changed from staging to prod.", &["input-ENV"]),
            ],
            &[],
        );
        let verified = verify_narration(&artifact, &good, &[]).expect("valid diff narration");
        assert_eq!(
            verified.fingerprint.as_deref(),
            Some("222222222222abcdef999999")
        );
        assert!(!verified.is_approval_input);

        let bad_fp = narration(
            vec![sentence(
                "Digest 999999999999deadbeef0000 has 1 added.",
                &["summary"],
            )],
            &["add-s2", "input-ENV"],
        );
        let errs = verify_narration(&artifact, &bad_fp, &[]).unwrap_err();
        assert!(errs
            .iter()
            .any(|v| matches!(v, NarrationViolation::FingerprintMismatch { .. })));
    }

    #[test]
    fn text_diff_extracts_files_hunks_and_counts() {
        let diff = "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,2 +1,3 @@
-let a = 1;
+let a = 2;
+let b = 3;
";
        let artifact = NarrationArtifact::from_text_diff(diff, Some("abc123def4560000"));
        let narr = narration(
            vec![
                sentence("Changed 1 file with 2 added and 1 removed.", &["summary"]),
                sentence("File src/lib.rs has 2 added and 1 removed.", &["file-1"]),
            ],
            &["hunk-1"],
        );
        let verified = verify_narration(&artifact, &narr, &[]).expect("valid text diff narration");
        assert_eq!(verified.omitted_count, 1);
        assert!(verified.rendered.contains("omitted: 1"));

        let contradictory = narration(
            vec![sentence("This diff has no writes.", &["summary"])],
            &["file-1", "hunk-1"],
        );
        let errs = verify_narration(&artifact, &contradictory, &[]).unwrap_err();
        assert!(errs.iter().any(|v| matches!(
            v,
            NarrationViolation::ContradictoryClaim { claim, .. } if claim == "no writes"
        )));
    }

    #[test]
    fn run_record_rejects_succeeded_when_exit_status_nonzero() {
        let record = json!({
            "protocol": "execute.show-run/1",
            "ok": false,
            "exit_status": 2,
            "error": "step failed",
            "plan_sha256": "fedcba987654321000112233",
            "steps": 1,
            "finished": true,
            "truncated": true,
            "audit_verified": false,
            "record_verified": false
        });
        let trace = "\
{\"event\":\"step\",\"id\":\"build\",\"index\":1,\"line\":4,\"applets\":[\"cmd.run\"],\"status\":2,\"failed\":true,\"wall_us\":5000,\"stdout\":{\"bytes\":0},\"stderr\":{\"bytes\":12,\"tail\":\"boom\"}}\n\
{\"event\":\"model_decision\",\"kind\":\"classify\",\"label\":\"retry\",\"confidence\":90,\"accepted\":true}\n";
        let artifact = NarrationArtifact::from_run_record_jsonl(&record, trace);

        let bad = narration(
            vec![
                sentence(
                    "Run succeeded with exit status 0 and audit verified.",
                    &["run"],
                ),
                sentence("Step build passed with status 0.", &["build"]),
            ],
            &["decision-2"],
        );
        let errs = verify_narration(&artifact, &bad, &[]).unwrap_err();
        assert!(errs.iter().any(|v| matches!(
            v,
            NarrationViolation::ContradictoryClaim { claim, .. } if claim == "succeeded"
        )));
        assert!(errs
            .iter()
            .any(|v| matches!(v, NarrationViolation::FabricatedStatus { status: 0, .. })));
        assert!(errs.iter().any(|v| matches!(
            v,
            NarrationViolation::ContradictoryClaim { claim, .. } if claim == "audit verified"
        )));

        let good = narration(
            vec![
                sentence("Run failed with exit status 2.", &["run"]),
                sentence("Step build failed with status 2: \"boom\".", &["build"]),
            ],
            &["decision-2"],
        );
        assert!(verify_narration(&artifact, &good, &[]).is_ok());
    }

    #[test]
    fn run_record_fallback_for_absent_and_offline_modes() {
        let record = json!({
            "protocol": "execute.show-run/1",
            "ok": true,
            "exit_status": 0,
            "plan_sha256": "00112233445566778899aabb",
            "steps": 1
        });
        let artifact = NarrationArtifact::from_run_record(&record, &[]);

        let absent = narrate_or_fallback(&artifact, None, false, &[]);
        assert!(absent.is_deterministic());
        assert!(matches!(
            absent,
            NarrationOutput::Deterministic {
                reason: FallbackReason::Absent,
                ..
            }
        ));
        assert!(absent.rendered().contains("00112233445566778899aabb"));
        assert!(absent.rendered().contains("ok (exit_status=0)"));

        let offline = narrate_or_fallback(&artifact, None, true, &[]);
        assert!(matches!(
            offline,
            NarrationOutput::Deterministic {
                reason: FallbackReason::Offline,
                ..
            }
        ));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn redaction_guard_prevents_secret_leaks_and_rejects_ungrounded_secrets() {
        let secret = "ghp_1234567890abcdefghijklmnop1234";
        let other_secret = "sk-abcdefghijklmnopqrstuvwxyz123456";
        let record = json!({
            "protocol": "execute.show-run/1",
            "ok": false,
            "exit_status": 1,
            "error": format!("auth failed using {secret}"),
            "plan_sha256": "aabbccddeeff001122334455",
            "steps": 1
        });
        let artifact = NarrationArtifact::from_run_record(&record, &[]);

        // Deterministic fallback must redact the secret.
        let det = render_deterministic_narration(&artifact, &["custom-literal-secret"]);
        assert!(!det.contains(secret));
        assert!(det.contains("<token-1>"));

        // Narration referencing the same secret is redacted and never leaks it.
        let echoing = narration(
            vec![sentence(
                &format!("Run failed with exit status 1 ({secret})."),
                &["run"],
            )],
            &[],
        );
        let verified = verify_narration(&artifact, &echoing, &[]).expect("same secret redacted");
        assert!(!verified.rendered.contains(secret));
        assert!(verified.rendered.contains("<token-1>"));
        assert!(verified.redaction_count > 0);

        // Narration introducing a secret NOT in any cited fact is rejected and never echoed.
        let leaked = narration(
            vec![sentence(
                &format!("Run failed with exit status 1 ({other_secret})."),
                &["run"],
            )],
            &[],
        );
        let errs = verify_narration(&artifact, &leaked, &[]).unwrap_err();
        assert!(errs
            .iter()
            .any(|v| matches!(v, NarrationViolation::FabricatedSecret { .. })));
        let rendered_errs = errs
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!rendered_errs.contains(other_secret));
    }

    #[test]
    fn caller_literal_redaction_works_in_deterministic_fallback() {
        let plan = json!({
            "protocol": "execute.explain/2",
            "program": "secret.program",
            "steps": [
                {
                    "id": "s1",
                    "line": 1,
                    "kind": "invoke",
                    "applet": "net.http",
                    "path": "my-super-secret-value/endpoint",
                    "effects": ["net.http"]
                }
            ],
            "summary": { "invocations": 1, "network": 1 }
        });
        let artifact = NarrationArtifact::from_explain_plan(&plan, None);
        let rendered = render_deterministic_narration(&artifact, &["my-super-secret-value"]);
        #[cfg(not(target_arch = "wasm32"))]
        {
            assert!(!rendered.contains("my-super-secret-value"));
            assert!(rendered.contains("<literal-1>"));
        }
        #[cfg(target_arch = "wasm32")]
        {
            assert!(!rendered.contains("my-super-secret-value"));
        }
    }

    #[test]
    fn negated_success_is_not_flagged_as_contradicting_failure() {
        let record = json!({
            "protocol": "execute.show-run/1",
            "ok": false,
            "exit_status": 1,
            "steps": 1
        });
        let artifact = NarrationArtifact::from_run_record(&record, &[]);
        let narr = narration(
            vec![sentence(
                "Run was not successful and exit status 1.",
                &["run"],
            )],
            &[],
        );
        assert!(verify_narration(&artifact, &narr, &[]).is_ok());
    }

    #[test]
    fn negated_failure_is_not_flagged_as_contradicting_success() {
        let record = json!({
            "protocol": "execute.show-run/1",
            "ok": true,
            "exit_status": 0,
            "steps": 1
        });
        let artifact = NarrationArtifact::from_run_record(&record, &[]);
        let narr = narration(
            vec![sentence("Run had no failure and exit status 0.", &["run"])],
            &[],
        );
        assert!(verify_narration(&artifact, &narr, &[]).is_ok());
    }

    #[test]
    fn malformed_trace_jsonl_line_is_recorded_not_dropped() {
        let record = json!({
            "protocol": "execute.show-run/1",
            "ok": true,
            "exit_status": 0,
            "steps": 0
        });
        let artifact = NarrationArtifact::from_run_record_jsonl(&record, "{not valid json\n");
        assert!(artifact
            .facts
            .iter()
            .any(|f| f.kind == "run.trace_error" && f.id == "trace-error-1"));
    }
}
