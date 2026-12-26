//! Desired-state reconciliation engine: observe, diff, apply only the
//! difference, then verify.
//!
//! `reconcile` is a pure sequencing function over operations the caller
//! injects as closures. Nothing here runs an applet, so every phase is tested
//! with fakes. The runtime decides how each operation maps to an applet call.

use super::{json_kind, validate_json_value, OutputType, ValueSchema};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Deepest object nesting the structural diff descends into. Below this depth
/// an object is compared as one value, so the walk always terminates.
pub const MAX_DIFF_DEPTH: usize = 128;

/// Error text reported by an injected operation.
pub type OperationResult<T> = Result<T, String>;

/// Injected observe: returns the current state.
pub type ObserveFn<'a> = dyn FnMut() -> OperationResult<Value> + 'a;
/// Injected diff: `(desired, observed)` to the planned difference. A null,
/// empty object or empty array means there is nothing to apply.
pub type DiffFn<'a> = dyn FnMut(&Value, &Value) -> OperationResult<Value> + 'a;
/// Injected apply: receives only the difference, never the full desired state.
pub type ApplyFn<'a> = dyn FnMut(&Value) -> OperationResult<()> + 'a;
/// Injected verify: receives the desired state and returns the state observed
/// after apply.
pub type VerifyFn<'a> = dyn FnMut(&Value) -> OperationResult<Value> + 'a;

/// The operations a reconciler supplies. `diff` and `verify` are optional:
/// without `diff` the structural diff is used, and without `verify` the engine
/// observes again after apply and diffs that.
pub struct Operations<'a> {
    pub observe: Box<ObserveFn<'a>>,
    pub diff: Option<Box<DiffFn<'a>>>,
    pub apply: Box<ApplyFn<'a>>,
    pub verify: Option<Box<VerifyFn<'a>>>,
}

/// The engine phase in which an operation failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Observe,
    Diff,
    Apply,
    /// The verify operation, or the observe that stands in for it.
    Verify,
}

impl fmt::Display for Phase {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Observe => "observe",
            Self::Diff => "diff",
            Self::Apply => "apply",
            Self::Verify => "verify",
        })
    }
}

/// The result of one reconciliation.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// The observed state already matched the desired state. Apply was not called.
    Unchanged { observed: Value },
    /// Apply ran with `diff`, and the state checked afterwards matches desired.
    Changed { diff: Value, observed: Value },
    /// Apply ran, but the state checked afterwards still differs from desired.
    VerificationFailed {
        desired: Value,
        observed: Value,
        remaining_diff: Value,
    },
    /// An operation failed in `phase`. Apply is never retried.
    Failed { phase: Phase, message: String },
}

/// Structured preview and digest summary for a reconciliation pass.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReconcilePreview {
    /// True when the observed state differs from the desired state (or changed on apply).
    pub would_change: bool,
    /// Structured difference between desired and observed state, or `Value::Null` when converged.
    pub diff: Value,
    /// Lowercase SHA-256 hex digest of canonicalized observed state.
    pub current_digest: String,
    /// Lowercase SHA-256 hex digest of canonicalized desired state.
    pub desired_digest: String,
    /// True when the observed (for preview) or verified (after apply) state matches desired state.
    pub verification_passed: bool,
}

impl Outcome {
    /// Build a [`ReconcilePreview`] summarizing this outcome relative to
    /// `desired` and the state observed before apply.
    pub fn to_preview(&self, desired: &Value, observed_before: &Value) -> ReconcilePreview {
        let current_digest = state_digest(observed_before);
        let desired_digest = state_digest(desired);
        match self {
            Self::Unchanged { .. } => ReconcilePreview {
                would_change: false,
                diff: Value::Null,
                current_digest,
                desired_digest,
                verification_passed: true,
            },
            Self::Changed { diff, .. } => ReconcilePreview {
                would_change: true,
                diff: diff.clone(),
                current_digest,
                desired_digest,
                verification_passed: true,
            },
            Self::VerificationFailed { remaining_diff, .. } => ReconcilePreview {
                would_change: true,
                diff: remaining_diff.clone(),
                current_digest,
                desired_digest,
                verification_passed: false,
            },
            Self::Failed { phase, .. } => ReconcilePreview {
                would_change: matches!(phase, Phase::Apply | Phase::Verify),
                diff: Value::Null,
                current_digest,
                desired_digest,
                verification_passed: false,
            },
        }
    }
}

/// Compute a deterministic lowercase SHA-256 hex digest of a JSON value.
/// Object keys are sorted recursively so equivalent objects hash identically.
pub fn state_digest(value: &Value) -> String {
    let canonical = canonicalize_json(value);
    let bytes = serde_json::to_vec(&canonical).unwrap_or_default();
    let digest = Sha256::digest(&bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn canonicalize_json(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|left, right| left.0.cmp(right.0));
            let mut sorted = Map::with_capacity(entries.len());
            for (key, item) in entries {
                sorted.insert(key.clone(), canonicalize_json(item));
            }
            Value::Object(sorted)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonicalize_json).collect()),
        other => other.clone(),
    }
}

/// Build a [`ReconcilePreview`] from `desired`, `observed`, and an optional
/// computed diff. Empty diffs (`null`, `{}`, `[]`) are treated as converged.
pub fn preview_with_diff(
    desired: &Value,
    observed: &Value,
    diff: Option<Value>,
) -> ReconcilePreview {
    let diff = diff.filter(|value| !is_empty_diff(value));
    let would_change = diff.is_some();
    ReconcilePreview {
        would_change,
        diff: diff.unwrap_or(Value::Null),
        current_digest: state_digest(observed),
        desired_digest: state_digest(desired),
        verification_passed: !would_change,
    }
}

/// Run `observe` and `diff` read-only (never calling `apply`) and return a
/// structured [`ReconcilePreview`].
pub fn preview(desired: &Value, mut ops: Operations<'_>) -> OperationResult<ReconcilePreview> {
    let observed = (ops.observe)()?;
    let diff = planned_change(desired, &observed, ops.diff.as_deref_mut())?;
    Ok(preview_with_diff(desired, &observed, diff))
}

/// Produce a unified diff of `before` to `after` with one hunk spanning the
/// lines that differ. Returns an empty string when `before == after`.
pub fn unified_text_diff(path: &str, before: &str, after: &str) -> String {
    if before == after {
        return String::new();
    }
    let old: Vec<&str> = before.split_inclusive('\n').collect();
    let new: Vec<&str> = after.split_inclusive('\n').collect();
    let prefix = old
        .iter()
        .zip(&new)
        .take_while(|(left, right)| left == right)
        .count();
    let suffix = old[prefix..]
        .iter()
        .rev()
        .zip(new[prefix..].iter().rev())
        .take_while(|(left, right)| left == right)
        .count();
    let old_changed = &old[prefix..old.len() - suffix];
    let new_changed = &new[prefix..new.len() - suffix];
    let old_start = if old_changed.is_empty() {
        prefix
    } else {
        prefix + 1
    };
    let new_start = if new_changed.is_empty() {
        prefix
    } else {
        prefix + 1
    };
    let mut out = format!(
        "--- {path}\n+++ {path}\n@@ -{old_start},{} +{new_start},{} @@\n",
        old_changed.len(),
        new_changed.len()
    );
    for piece in old_changed {
        push_diff_line(&mut out, '-', piece);
    }
    for piece in new_changed {
        push_diff_line(&mut out, '+', piece);
    }
    out
}

fn push_diff_line(out: &mut String, sign: char, piece: &str) {
    out.push(sign);
    out.push_str(piece);
    if !piece.ends_with('\n') {
        out.push_str("\n\\ No newline at end of file\n");
    }
}

/// Desired state for the reference file-content reconciler.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileContentDesired {
    pub path: String,
    pub content: String,
}

impl FileContentDesired {
    pub fn to_value(&self) -> Value {
        json!({
            "path": self.path,
            "exists": true,
            "content": self.content,
        })
    }
}

fn file_content_state_value(path: &str, observed: Option<&str>) -> Value {
    match observed {
        Some(content) => json!({
            "path": path,
            "exists": true,
            "content": content,
        }),
        None => json!({
            "path": path,
            "exists": false,
            "content": Value::Null,
        }),
    }
}

fn read_optional_utf8(path: &Path) -> OperationResult<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("reading {}: {error}", path.display())),
    }
}

fn write_file_atomic(path: &Path, content: &str) -> OperationResult<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)
            .map_err(|error| format!("creating parent directory {}: {error}", parent.display()))?;
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("reconcile");
    let id = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let temp_path = parent.join(format!(".{file_name}.reconcile-{pid}-{id}.tmp"));
    let write_result = (|| -> std::io::Result<()> {
        let mut file = fs::File::create(&temp_path)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp_path, path)?;
        Ok(())
    })();
    if let Err(error) = write_result {
        let _ = fs::remove_file(&temp_path);
        return Err(format!("writing {}: {error}", path.display()));
    }
    Ok(())
}

/// Compute the structured diff for a desired UTF-8 file against its optional
/// observed content. Returns `None` when the file already exists with exact
/// `desired_content`.
pub fn file_content_diff(
    path: &str,
    desired_content: &str,
    observed_content: Option<&str>,
) -> Option<Value> {
    if observed_content == Some(desired_content) {
        return None;
    }
    let before = observed_content.unwrap_or("");
    let unified = unified_text_diff(path, before, desired_content);
    let current_digest = state_digest(&file_content_state_value(path, observed_content));
    let desired_digest = state_digest(&file_content_state_value(path, Some(desired_content)));
    Some(json!({
        "path": path,
        "exists": observed_content.is_some(),
        "content": desired_content,
        "unified_diff": unified,
        "current_digest": current_digest,
        "desired_digest": desired_digest,
    }))
}

/// Preview reconciling `path` to `desired_content` without touching the disk.
pub fn preview_file_content(
    path: &Path,
    desired_content: &str,
) -> OperationResult<ReconcilePreview> {
    let display_path = path.to_string_lossy().into_owned();
    let observed_text = read_optional_utf8(path)?;
    let observed = file_content_state_value(&display_path, observed_text.as_deref());
    let desired = file_content_state_value(&display_path, Some(desired_content));
    let diff = file_content_diff(&display_path, desired_content, observed_text.as_deref());
    Ok(preview_with_diff(&desired, &observed, diff))
}

/// Reference file-content reconciler: observes `path`, diffs against
/// `desired_content`, atomically writes only when changed, and re-reads to
/// verify convergence.
pub fn reconcile_file_content(path: &Path, desired_content: &str) -> Outcome {
    let display_path = path.to_string_lossy().into_owned();
    let desired = file_content_state_value(&display_path, Some(desired_content));
    let obs_path = path.to_path_buf();
    let obs_display = display_path.clone();
    let diff_display = display_path;
    let diff_content = desired_content.to_owned();
    let apply_path = path.to_path_buf();
    reconcile(
        &desired,
        Operations {
            observe: Box::new(move || {
                let text = read_optional_utf8(&obs_path)?;
                Ok(file_content_state_value(&obs_display, text.as_deref()))
            }),
            diff: Some(Box::new(move |_desired: &Value, observed: &Value| {
                let observed_content =
                    if observed.get("exists").and_then(Value::as_bool) == Some(true) {
                        observed.get("content").and_then(Value::as_str)
                    } else {
                        None
                    };
                Ok(
                    file_content_diff(&diff_display, &diff_content, observed_content)
                        .unwrap_or_else(|| json!({})),
                )
            })),
            apply: Box::new(move |diff: &Value| {
                let content = diff
                    .get("content")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "file content reconciler diff missing content".to_owned())?;
                write_file_atomic(&apply_path, content)
            }),
            verify: None,
        },
    )
}

/// Desired enablement and active state for the reference systemd-unit reconciler.
/// Unspecified (`None`) fields are ignored during diff and verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemdUnitDesired {
    pub unit: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<String>,
}

impl SystemdUnitDesired {
    pub fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("unit".to_owned(), Value::String(self.unit.clone()));
        if let Some(enabled) = &self.enabled {
            map.insert("enabled".to_owned(), Value::String(enabled.clone()));
        }
        if let Some(active) = &self.active {
            map.insert("active".to_owned(), Value::String(active.clone()));
        }
        Value::Object(map)
    }
}

/// Observed enablement and active state of a systemd unit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemdUnitState {
    pub unit: String,
    pub enabled: String,
    pub active: String,
}

impl SystemdUnitState {
    pub fn to_value(&self) -> Value {
        json!({
            "unit": self.unit,
            "enabled": self.enabled,
            "active": self.active,
        })
    }
}

/// Compute the minimal ordered actions needed to move a systemd unit from
/// `observed` to `desired` (`stop` before disable/mask; enable before `start`).
pub fn systemd_unit_actions(
    desired: &SystemdUnitDesired,
    observed: &SystemdUnitState,
) -> Vec<String> {
    let mut actions = Vec::new();
    if let Some(wanted_active) = desired.active.as_deref() {
        if wanted_active == "inactive" && observed.active != "inactive" {
            actions.push("stop".to_owned());
        }
    }
    if let Some(wanted_enabled) = desired.enabled.as_deref() {
        if wanted_enabled != observed.enabled {
            match wanted_enabled {
                "enabled" => actions.push("enable".to_owned()),
                "disabled" => actions.push("disable".to_owned()),
                "masked" => actions.push("mask".to_owned()),
                other => actions.push(format!("set-enabled:{other}")),
            }
        }
    }
    if let Some(wanted_active) = desired.active.as_deref() {
        if wanted_active == "active" && observed.active != "active" {
            actions.push("start".to_owned());
        }
    }
    actions
}

/// Preview reconciling a systemd unit without invoking any mutating actions.
pub fn preview_systemd_unit(
    desired: &SystemdUnitDesired,
    mut observe: impl FnMut() -> OperationResult<SystemdUnitState>,
) -> OperationResult<ReconcilePreview> {
    let observed = observe()?;
    let actions = systemd_unit_actions(desired, &observed);
    let diff = (!actions.is_empty()).then(|| {
        json!({
            "unit": desired.unit,
            "actions": actions,
            "desired": desired.to_value(),
            "observed": observed.to_value(),
        })
    });
    Ok(preview_with_diff(
        &desired.to_value(),
        &observed.to_value(),
        diff,
    ))
}

/// Reference systemd-unit reconciler over injected `observe` and `apply_actions`
/// callbacks. Re-observes after apply to verify the unit reached desired state.
pub fn reconcile_systemd_unit(
    desired: &SystemdUnitDesired,
    mut observe: impl FnMut() -> OperationResult<SystemdUnitState>,
    mut apply_actions: impl FnMut(&str, &[String]) -> OperationResult<()>,
) -> Outcome {
    let desired_value = desired.to_value();
    let diff_desired = desired.clone();
    let apply_unit = desired.unit.clone();
    reconcile(
        &desired_value,
        Operations {
            observe: Box::new(move || observe().map(|state| state.to_value())),
            diff: Some(Box::new(move |_desired: &Value, observed: &Value| {
                let state: SystemdUnitState = serde_json::from_value(observed.clone())
                    .map_err(|error| format!("invalid systemd observed state: {error}"))?;
                let actions = systemd_unit_actions(&diff_desired, &state);
                if actions.is_empty() {
                    Ok(json!({}))
                } else {
                    Ok(json!({
                        "unit": diff_desired.unit,
                        "actions": actions,
                        "desired": diff_desired.to_value(),
                        "observed": observed,
                    }))
                }
            })),
            apply: Box::new(move |diff: &Value| {
                let actions: Vec<String> = diff
                    .get("actions")
                    .and_then(Value::as_array)
                    .ok_or_else(|| "systemd reconciler diff missing actions array".to_owned())?
                    .iter()
                    .map(|item| {
                        item.as_str()
                            .map(str::to_owned)
                            .ok_or_else(|| "systemd reconciler action must be a string".to_owned())
                    })
                    .collect::<OperationResult<Vec<_>>>()?;
                apply_actions(&apply_unit, &actions)
            }),
            verify: None,
        },
    )
}

/// Run one reconciliation of `desired` against the injected operations.
///
/// Observe the current state. Compute the difference. An empty difference ends
/// the run with `Unchanged`. Otherwise call apply once with the difference, then
/// verify. The remaining difference after verify decides between `Changed` and
/// `VerificationFailed`.
pub fn reconcile(desired: &Value, mut ops: Operations<'_>) -> Outcome {
    let observed = match (ops.observe)() {
        Ok(observed) => observed,
        Err(message) => return failed(Phase::Observe, message),
    };
    let planned = match planned_change(desired, &observed, ops.diff.as_deref_mut()) {
        Ok(planned) => planned,
        Err(message) => return failed(Phase::Diff, message),
    };
    let Some(diff) = planned else {
        return Outcome::Unchanged { observed };
    };
    if let Err(message) = (ops.apply)(&diff) {
        return failed(Phase::Apply, message);
    }
    let after = match ops.verify.as_mut() {
        Some(verify) => verify(desired),
        None => (ops.observe)(),
    };
    let observed_after = match after {
        Ok(observed) => observed,
        Err(message) => return failed(Phase::Verify, message),
    };
    match planned_change(desired, &observed_after, ops.diff.as_deref_mut()) {
        Ok(None) => Outcome::Changed {
            diff,
            observed: observed_after,
        },
        Ok(Some(remaining_diff)) => Outcome::VerificationFailed {
            desired: desired.clone(),
            observed: observed_after,
            remaining_diff,
        },
        Err(message) => failed(Phase::Diff, message),
    }
}

fn failed(phase: Phase, message: String) -> Outcome {
    Outcome::Failed { phase, message }
}

/// The difference of `observed` from `desired`, or `None` when there is none.
/// The injected diff decides when present; otherwise the structural diff does.
fn planned_change(
    desired: &Value,
    observed: &Value,
    diff: Option<&mut DiffFn<'_>>,
) -> OperationResult<Option<Value>> {
    match diff {
        Some(diff) => {
            let value = diff(desired, observed)?;
            Ok((!is_empty_diff(&value)).then_some(value))
        }
        None => Ok(structural_diff(desired, observed)),
    }
}

fn is_empty_diff(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Object(fields) => fields.is_empty(),
        Value::Array(items) => items.is_empty(),
        _ => false,
    }
}

/// The structural difference of `observed` from `desired`, or `None` when none.
///
/// The walk is partial: only keys that `desired` mentions are compared, so
/// observed state the desired state does not mention is never a difference.
/// Objects are compared key by key in sorted order. Arrays and scalars are
/// compared as whole values. A difference carries the desired value at the
/// point where it differs. A key missing from `observed` contributes its whole
/// desired value.
pub fn structural_diff(desired: &Value, observed: &Value) -> Option<Value> {
    diff_at(desired, observed, 0)
}

fn diff_at(desired: &Value, observed: &Value, depth: usize) -> Option<Value> {
    if depth >= MAX_DIFF_DEPTH {
        return (desired != observed).then(|| desired.clone());
    }
    match (desired, observed) {
        (Value::Object(wanted), Value::Object(seen)) => {
            let mut entries: Vec<(&String, &Value)> = wanted.iter().collect();
            entries.sort_by(|left, right| left.0.cmp(right.0));
            let mut changes = Map::new();
            for (key, wanted_value) in entries {
                let change = match seen.get(key) {
                    None => Some(wanted_value.clone()),
                    Some(seen_value) => diff_at(wanted_value, seen_value, depth + 1),
                };
                if let Some(change) = change {
                    changes.insert(key.clone(), change);
                }
            }
            if changes.is_empty() {
                None
            } else {
                Some(Value::Object(changes))
            }
        }
        _ => (desired != observed).then(|| desired.clone()),
    }
}

/// Schema-validated partial desired state synthesized from an untrusted patch
/// (for example, structured extraction from natural-language intent).
///
/// Only keys explicitly present in `patch` are listed in `managed_keys` and
/// reconciled; keys omitted from `patch` keep their values from
/// `current_state` in `desired` and are never wiped.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PartialDesiredState {
    /// Validated partial JSON patch produced from intent extraction.
    pub patch: Value,
    /// Desired full state formed by deep-merging `patch` into `current_state`
    /// without wiping omitted fields.
    pub desired: Value,
    /// Sorted dot-separated paths explicitly managed by `patch`.
    pub managed_keys: Vec<String>,
}

impl PartialDesiredState {
    /// Validate `candidate_patch` against `schema` and `protected_fields`, then
    /// deep-merge it into `current_state` without wiping omitted fields.
    pub fn merge(
        current_state: &Value,
        candidate_patch: &Value,
        schema: &ValueSchema,
        protected_fields: &[&str],
    ) -> OperationResult<Self> {
        schema
            .validate()
            .map_err(|error| format!("invalid state schema: {error}"))?;
        if schema.kind != OutputType::Record {
            return Err("partial desired-state synthesis requires a record schema".to_owned());
        }
        if !current_state.is_object() {
            return Err(format!(
                "expected JSON object for current state, got {}",
                json_kind(current_state)
            ));
        }
        if !candidate_patch.is_object() {
            return Err(format!(
                "expected JSON object for partial desired state, got {}",
                json_kind(candidate_patch)
            ));
        }

        let normalized_protected: Vec<&str> = protected_fields
            .iter()
            .map(|field| field.trim())
            .filter(|field| !field.is_empty())
            .collect();

        validate_partial_record(candidate_patch, schema, &normalized_protected, "", 0)?;

        let mut desired = current_state.clone();
        deep_merge_objects(&mut desired, candidate_patch, 0)?;

        validate_required_fields(&desired, schema, "", 0)?;

        let mut keys = BTreeSet::new();
        collect_managed_keys(candidate_patch, "", &mut keys, 0);

        Ok(Self {
            patch: candidate_patch.clone(),
            desired,
            managed_keys: keys.into_iter().collect(),
        })
    }
}

/// Lifecycle status of synthesizing a partial desired state from an untrusted
/// natural-language intent patch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SynthesisStatus {
    /// Validated, meets confidence threshold, and already matches current state.
    Ready,
    /// Requires explicit human confirmation before any apply step (either
    /// because `would_change == true` or because confidence fell below the
    /// minimum threshold).
    NeedsConfirmation,
    /// Refused due to invalid confidence bounds, invalid schema, protected
    /// field access, undeclared field, or schema violation.
    Rejected,
}

/// Read-only synthesis plan produced by [`synthesize_partial_desired_state`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IntentSynthesisPlan {
    pub status: SynthesisStatus,
    pub confidence: f64,
    pub min_confidence: f64,
    pub requires_confirmation: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmation_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partial: Option<PartialDesiredState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<ReconcilePreview>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

impl IntentSynthesisPlan {
    fn rejected(confidence: f64, min_confidence: f64, message: impl Into<String>) -> Self {
        Self {
            status: SynthesisStatus::Rejected,
            confidence,
            min_confidence,
            requires_confirmation: false,
            confirmation_fingerprint: None,
            partial: None,
            preview: None,
            errors: vec![message.into()],
        }
    }

    /// Return whether applying this plan is permitted given an optional
    /// confirmation fingerprint from the caller.
    pub fn can_apply(&self, confirmed_fingerprint: Option<&str>) -> bool {
        if self.status == SynthesisStatus::Rejected
            || self.partial.is_none()
            || self.preview.is_none()
        {
            return false;
        }
        if !self.requires_confirmation {
            return true;
        }
        matches!(
            (
                self.confirmation_fingerprint.as_deref(),
                confirmed_fingerprint
            ),
            (Some(expected), Some(actual)) if expected == actual
        )
    }

    /// Apply the synthesized partial desired state only if validation passed,
    /// confirmation matches when required, and the freshly observed state still
    /// matches the preview digest. Only managed keys in `partial.patch` are
    /// diffed, applied, and verified.
    pub fn apply_if_confirmed(
        &self,
        confirmed_fingerprint: Option<&str>,
        mut ops: Operations<'_>,
    ) -> Outcome {
        if self.status == SynthesisStatus::Rejected {
            let reason = if self.errors.is_empty() {
                "intent synthesis was rejected".to_owned()
            } else {
                self.errors.join("; ")
            };
            return failed(Phase::Diff, reason);
        }
        let (Some(partial), Some(plan_preview)) = (&self.partial, &self.preview) else {
            let reason = if self.errors.is_empty() {
                "no synthesized partial desired state available".to_owned()
            } else {
                self.errors.join("; ")
            };
            return failed(Phase::Diff, reason);
        };
        if !self.can_apply(confirmed_fingerprint) {
            return failed(
                Phase::Diff,
                "explicit confirmation fingerprint required before apply".to_owned(),
            );
        }
        let observed = match (ops.observe)() {
            Ok(observed) => observed,
            Err(message) => return failed(Phase::Observe, message),
        };
        if state_digest(&observed) != plan_preview.current_digest {
            return failed(
                Phase::Observe,
                "observed state changed since preview; confirmation fingerprint is stale"
                    .to_owned(),
            );
        }
        let planned = match planned_change(&partial.patch, &observed, ops.diff.as_deref_mut()) {
            Ok(planned) => planned,
            Err(message) => return failed(Phase::Diff, message),
        };
        let Some(diff) = planned else {
            return Outcome::Unchanged { observed };
        };
        if let Err(message) = (ops.apply)(&diff) {
            return failed(Phase::Apply, message);
        }
        let after = match ops.verify.as_mut() {
            Some(verify) => verify(&partial.patch),
            None => (ops.observe)(),
        };
        let observed_after = match after {
            Ok(observed) => observed,
            Err(message) => return failed(Phase::Verify, message),
        };
        match planned_change(&partial.patch, &observed_after, ops.diff.as_deref_mut()) {
            Ok(None) => Outcome::Changed {
                diff,
                observed: observed_after,
            },
            Ok(Some(remaining_diff)) => Outcome::VerificationFailed {
                desired: partial.patch.clone(),
                observed: observed_after,
                remaining_diff,
            },
            Err(message) => failed(Phase::Diff, message),
        }
    }
}

/// Validate an untrusted partial JSON patch against `schema`,
/// `protected_fields`, and `min_confidence`, merge it over `current_state`
/// without wiping omitted fields, and compute a read-only [`ReconcilePreview`].
///
/// This function never performs any mutating apply step. When `would_change` is
/// `true`, `requires_confirmation` is set and a deterministic SHA-256
/// `confirmation_fingerprint` is returned binding the observed state digest,
/// desired state digest, diff, and managed keys.
pub fn synthesize_partial_desired_state(
    current_state: &Value,
    candidate_patch: &Value,
    schema: &ValueSchema,
    protected_fields: &[&str],
    confidence: f64,
    min_confidence: f64,
) -> IntentSynthesisPlan {
    if !confidence.is_finite() || !(0.0..=1.0).contains(&confidence) {
        return IntentSynthesisPlan::rejected(
            confidence,
            min_confidence,
            format!("confidence must be a finite number in [0.0, 1.0], got {confidence}"),
        );
    }
    if !min_confidence.is_finite() || !(0.0..=1.0).contains(&min_confidence) {
        return IntentSynthesisPlan::rejected(
            confidence,
            min_confidence,
            format!("min_confidence must be a finite number in [0.0, 1.0], got {min_confidence}"),
        );
    }

    let partial = match PartialDesiredState::merge(
        current_state,
        candidate_patch,
        schema,
        protected_fields,
    ) {
        Ok(partial) => partial,
        Err(message) => return IntentSynthesisPlan::rejected(confidence, min_confidence, message),
    };

    if confidence < min_confidence {
        return IntentSynthesisPlan {
            status: SynthesisStatus::NeedsConfirmation,
            confidence,
            min_confidence,
            requires_confirmation: true,
            confirmation_fingerprint: None,
            partial: None,
            preview: None,
            errors: vec![format!(
                "confidence {confidence:.3} is below minimum threshold {min_confidence:.3}"
            )],
        };
    }

    let diff = structural_diff(&partial.patch, current_state);
    let preview = preview_with_diff(&partial.desired, current_state, diff);
    let requires_confirmation = preview.would_change;
    let confirmation_fingerprint = requires_confirmation.then(|| {
        state_digest(&json!({
            "current_digest": preview.current_digest,
            "desired_digest": preview.desired_digest,
            "diff": preview.diff,
            "managed_keys": partial.managed_keys,
        }))
    });
    let status = if requires_confirmation {
        SynthesisStatus::NeedsConfirmation
    } else {
        SynthesisStatus::Ready
    };

    IntentSynthesisPlan {
        status,
        confidence,
        min_confidence,
        requires_confirmation,
        confirmation_fingerprint,
        partial: Some(partial),
        preview: Some(preview),
        errors: Vec::new(),
    }
}

/// Closed [`ValueSchema`] describing a systemd unit's reconcilable state.
pub fn systemd_unit_state_schema() -> ValueSchema {
    let text_field = |enum_values: Option<Vec<&str>>| ValueSchema {
        kind: OutputType::Text,
        scalar_only: false,
        additional_properties: None,
        min_properties: None,
        max_properties: None,
        nonempty: true,
        nullable: false,
        items: None,
        min_items: None,
        fields: BTreeMap::new(),
        required: Vec::new(),
        enum_values: enum_values.map(|values| values.into_iter().map(str::to_owned).collect()),
        single_line: true,
        minimum: None,
        pattern: None,
    };

    let mut fields = BTreeMap::new();
    fields.insert("unit".to_owned(), text_field(None));
    fields.insert(
        "enabled".to_owned(),
        text_field(Some(vec!["enabled", "disabled", "masked"])),
    );
    fields.insert(
        "active".to_owned(),
        text_field(Some(vec!["active", "inactive"])),
    );

    ValueSchema {
        kind: OutputType::Record,
        scalar_only: false,
        additional_properties: None,
        min_properties: None,
        max_properties: None,
        nonempty: false,
        nullable: false,
        items: None,
        min_items: None,
        fields,
        required: vec!["unit".to_owned()],
        enum_values: None,
        single_line: false,
        minimum: None,
        pattern: None,
    }
}

/// Validate a partial JSON patch against [`systemd_unit_state_schema`] and
/// convert it into a [`SystemdUnitDesired`].
///
/// Omitted `enabled` / `active` fields become `None` so downstream
/// [`preview_systemd_unit`] and [`reconcile_systemd_unit`] leave them unmanaged.
/// Attempting to retarget `unit` to a different unit name is rejected.
pub fn systemd_desired_from_partial_json(
    current: &SystemdUnitState,
    candidate_patch: &Value,
    protected_fields: &[&str],
) -> OperationResult<SystemdUnitDesired> {
    let schema = systemd_unit_state_schema();
    let partial = PartialDesiredState::merge(
        &current.to_value(),
        candidate_patch,
        &schema,
        protected_fields,
    )?;
    let patch_obj = partial
        .patch
        .as_object()
        .ok_or_else(|| "expected JSON object for partial systemd desired state".to_owned())?;
    if let Some(target_unit) = patch_obj.get("unit").and_then(Value::as_str) {
        if target_unit != current.unit {
            return Err(format!(
                "partial systemd desired state cannot retarget unit from {:?} to {target_unit:?}",
                current.unit
            ));
        }
    }
    Ok(SystemdUnitDesired {
        unit: current.unit.clone(),
        enabled: patch_obj
            .get("enabled")
            .and_then(Value::as_str)
            .map(str::to_owned),
        active: patch_obj
            .get("active")
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

fn is_protected_field(path: &str, protected_fields: &[&str]) -> bool {
    protected_fields.iter().any(|rule| {
        if path == *rule || path.starts_with(&format!("{rule}.")) {
            return true;
        }
        if !rule.contains('.') {
            return path.split('.').any(|segment| segment == *rule);
        }
        false
    })
}

fn validate_partial_record(
    value: &Value,
    schema: &ValueSchema,
    protected_fields: &[&str],
    prefix: &str,
    depth: usize,
) -> OperationResult<()> {
    if depth >= MAX_DIFF_DEPTH {
        return Err(format!(
            "partial desired state exceeds maximum nesting depth {MAX_DIFF_DEPTH}"
        ));
    }
    let object = value.as_object().ok_or_else(|| {
        format!(
            "expected JSON object at {:?}, got {}",
            prefix,
            json_kind(value)
        )
    })?;
    for (key, item) in object {
        let path = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        if is_protected_field(&path, protected_fields) {
            return Err(format!(
                "protected field {path:?} cannot be modified by intent synthesis"
            ));
        }
        let field_schema = schema
            .fields
            .get(key)
            .or(schema.additional_properties.as_deref())
            .ok_or_else(|| format!("undeclared field {path:?}"))?;
        if field_schema.kind == OutputType::Record {
            if item.is_null() && field_schema.nullable {
                continue;
            }
            if !item.is_object() {
                return Err(format!(
                    "expected JSON object for field {path:?}, got {}",
                    json_kind(item)
                ));
            }
            validate_partial_record(item, field_schema, protected_fields, &path, depth + 1)?;
        } else {
            if field_schema.kind == OutputType::List && item.is_array() {
                // Ensure nested records inside replaced lists also cannot touch protected fields.
                validate_protected_in_value(item, protected_fields, &path, depth + 1)?;
            }
            validate_json_value(
                field_schema.kind,
                field_schema.additional_properties.as_deref(),
                field_schema.min_properties,
                field_schema.max_properties,
                field_schema.nonempty,
                field_schema.scalar_only,
                field_schema.items.as_deref(),
                &field_schema.fields,
                &field_schema.required,
                field_schema.enum_values.as_deref(),
                field_schema.single_line,
                field_schema.pattern,
                field_schema.nullable,
                field_schema.minimum.as_ref(),
                item,
            )
            .map_err(|error| format!("invalid field {path:?}: {error}"))?;
            validate_min_items_json(field_schema, item, &path)?;
        }
    }
    Ok(())
}

fn validate_protected_in_value(
    value: &Value,
    protected_fields: &[&str],
    prefix: &str,
    depth: usize,
) -> OperationResult<()> {
    if depth >= MAX_DIFF_DEPTH {
        return Err(format!(
            "partial desired state exceeds maximum nesting depth {MAX_DIFF_DEPTH}"
        ));
    }
    match value {
        Value::Object(map) => {
            for (key, item) in map {
                let path = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                if is_protected_field(&path, protected_fields) {
                    return Err(format!(
                        "protected field {path:?} cannot be modified by intent synthesis"
                    ));
                }
                validate_protected_in_value(item, protected_fields, &path, depth + 1)?;
            }
        }
        Value::Array(items) => {
            for item in items {
                validate_protected_in_value(item, protected_fields, prefix, depth + 1)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn validate_min_items_json(schema: &ValueSchema, value: &Value, path: &str) -> OperationResult<()> {
    if schema.nullable && value.is_null() {
        return Ok(());
    }
    match (schema.kind, value) {
        (OutputType::List, Value::Array(items)) => {
            if let Some(min_items) = schema.min_items {
                if items.len() < min_items {
                    return Err(format!(
                        "invalid field {path:?}: list requires at least {min_items} items, got {}",
                        items.len()
                    ));
                }
            }
            if let Some(item_schema) = schema.items.as_deref() {
                for (index, item) in items.iter().enumerate() {
                    let item_path = format!("{path}[{index}]");
                    validate_min_items_json(item_schema, item, &item_path)?;
                }
            }
        }
        (OutputType::Record, Value::Object(map)) => {
            for (key, item) in map {
                if let Some(field_schema) = schema
                    .fields
                    .get(key)
                    .or(schema.additional_properties.as_deref())
                {
                    let field_path = if path.is_empty() {
                        key.clone()
                    } else {
                        format!("{path}.{key}")
                    };
                    validate_min_items_json(field_schema, item, &field_path)?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn deep_merge_objects(target: &mut Value, patch: &Value, depth: usize) -> OperationResult<()> {
    if depth >= MAX_DIFF_DEPTH {
        return Err(format!(
            "partial desired state exceeds maximum nesting depth {MAX_DIFF_DEPTH}"
        ));
    }
    match (target, patch) {
        (Value::Object(target_map), Value::Object(patch_map)) => {
            for (key, patch_value) in patch_map {
                match target_map.get_mut(key) {
                    Some(existing) if existing.is_object() && patch_value.is_object() => {
                        deep_merge_objects(existing, patch_value, depth + 1)?;
                    }
                    _ => {
                        target_map.insert(key.clone(), patch_value.clone());
                    }
                }
            }
            Ok(())
        }
        (target, patch) => {
            *target = patch.clone();
            Ok(())
        }
    }
}

fn validate_required_fields(
    value: &Value,
    schema: &ValueSchema,
    prefix: &str,
    depth: usize,
) -> OperationResult<()> {
    if depth >= MAX_DIFF_DEPTH {
        return Ok(());
    }
    if schema.kind != OutputType::Record {
        return Ok(());
    }
    let Some(object) = value.as_object() else {
        return Ok(());
    };
    for name in &schema.required {
        if !object.contains_key(name) {
            let path = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}.{name}")
            };
            return Err(format!(
                "merged desired state is missing required field {path:?}"
            ));
        }
    }
    for (key, field_schema) in &schema.fields {
        if field_schema.kind == OutputType::Record {
            if let Some(child) = object.get(key) {
                let path = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                validate_required_fields(child, field_schema, &path, depth + 1)?;
            }
        }
    }
    Ok(())
}

fn collect_managed_keys(value: &Value, prefix: &str, out: &mut BTreeSet<String>, depth: usize) {
    if depth >= MAX_DIFF_DEPTH {
        if !prefix.is_empty() {
            out.insert(prefix.to_owned());
        }
        return;
    }
    if let Value::Object(map) = value {
        if map.is_empty() && !prefix.is_empty() {
            out.insert(prefix.to_owned());
            return;
        }
        for (key, item) in map {
            let path = if prefix.is_empty() {
                key.clone()
            } else {
                format!("{prefix}.{key}")
            };
            if item.is_object() {
                collect_managed_keys(item, &path, out, depth + 1);
            } else {
                out.insert(path);
            }
        }
    } else if !prefix.is_empty() {
        out.insert(prefix.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::{Cell, RefCell};

    /// Records each call in order, so tests can assert sequencing and inputs.
    #[derive(Default)]
    struct Calls(RefCell<Vec<String>>);

    impl Calls {
        fn record(&self, entry: String) {
            self.0.borrow_mut().push(entry);
        }

        fn names(&self) -> Vec<String> {
            self.0.borrow().clone()
        }
    }

    /// Writes a diff into a state value: objects merge key by key, anything
    /// else replaces the state.
    fn apply_diff(state: &mut Value, diff: &Value) {
        match (state, diff) {
            (Value::Object(state), Value::Object(diff)) => {
                for (key, value) in diff {
                    apply_diff(state.entry(key.clone()).or_insert(Value::Null), value);
                }
            }
            (state, diff) => *state = diff.clone(),
        }
    }

    /// Fake operations over one shared state. Observe reads it, apply merges the
    /// diff into it, verify reads it again.
    fn fake<'a>(state: &'a RefCell<Value>, calls: &'a Calls) -> Operations<'a> {
        Operations {
            observe: Box::new(move || {
                calls.record("observe".into());
                Ok(state.borrow().clone())
            }),
            diff: None,
            apply: Box::new(move |diff: &Value| {
                calls.record(format!("apply {diff}"));
                apply_diff(&mut state.borrow_mut(), diff);
                Ok(())
            }),
            verify: Some(Box::new(move |_desired: &Value| {
                calls.record("verify".into());
                Ok(state.borrow().clone())
            })),
        }
    }

    #[test]
    fn converged_state_calls_only_observe() {
        let state = RefCell::new(json!({"mode": "on", "volume": 80}));
        let calls = Calls::default();
        let outcome = reconcile(&json!({"mode": "on"}), fake(&state, &calls));
        assert_eq!(
            outcome,
            Outcome::Unchanged {
                observed: json!({"mode": "on", "volume": 80})
            }
        );
        assert_eq!(calls.names(), vec!["observe"]);
    }

    #[test]
    fn difference_calls_observe_apply_verify_in_order_and_reports_the_diff() {
        let state = RefCell::new(json!({"mode": "off"}));
        let calls = Calls::default();
        let outcome = reconcile(&json!({"mode": "on"}), fake(&state, &calls));
        assert_eq!(
            outcome,
            Outcome::Changed {
                diff: json!({"mode": "on"}),
                observed: json!({"mode": "on"}),
            }
        );
        assert_eq!(
            calls.names(),
            vec!["observe", r#"apply {"mode":"on"}"#, "verify"]
        );
    }

    #[test]
    fn verification_failure_reports_desired_observed_and_remaining_diff() {
        let state = RefCell::new(json!({"mode": "off"}));
        let calls = Calls::default();
        let mut ops = fake(&state, &calls);
        // Apply reports success but changes nothing, so verify still differs.
        ops.apply = Box::new(|diff: &Value| {
            calls.record(format!("apply {diff}"));
            Ok(())
        });
        let outcome = reconcile(&json!({"mode": "on"}), ops);
        assert_eq!(
            outcome,
            Outcome::VerificationFailed {
                desired: json!({"mode": "on"}),
                observed: json!({"mode": "off"}),
                remaining_diff: json!({"mode": "on"}),
            }
        );
        assert_eq!(
            calls.names(),
            vec!["observe", r#"apply {"mode":"on"}"#, "verify"]
        );
    }

    #[test]
    fn observe_error_stops_before_diff_and_apply() {
        let calls = Calls::default();
        let ops = Operations {
            observe: Box::new(|| Err("observe broke".to_string())),
            diff: None,
            apply: Box::new(|_: &Value| {
                calls.record("apply".into());
                Ok(())
            }),
            verify: None,
        };
        assert_eq!(
            reconcile(&json!({"mode": "on"}), ops),
            Outcome::Failed {
                phase: Phase::Observe,
                message: "observe broke".into(),
            }
        );
        assert!(calls.names().is_empty());
    }

    #[test]
    fn diff_error_stops_before_apply() {
        let calls = Calls::default();
        let ops = Operations {
            observe: Box::new(|| Ok(json!({"mode": "off"}))),
            diff: Some(Box::new(|_: &Value, _: &Value| {
                Err("diff broke".to_string())
            })),
            apply: Box::new(|_: &Value| {
                calls.record("apply".into());
                Ok(())
            }),
            verify: None,
        };
        assert_eq!(
            reconcile(&json!({"mode": "on"}), ops),
            Outcome::Failed {
                phase: Phase::Diff,
                message: "diff broke".into(),
            }
        );
        assert!(calls.names().is_empty());
    }

    #[test]
    fn apply_error_is_reported_and_verify_is_not_called() {
        let calls = Calls::default();
        let state = RefCell::new(json!({"mode": "off"}));
        let mut ops = fake(&state, &calls);
        ops.apply = Box::new(|diff: &Value| {
            calls.record(format!("apply {diff}"));
            Err("apply broke".to_string())
        });
        assert_eq!(
            reconcile(&json!({"mode": "on"}), ops),
            Outcome::Failed {
                phase: Phase::Apply,
                message: "apply broke".into(),
            }
        );
        assert_eq!(
            calls.names(),
            vec!["observe".to_string(), r#"apply {"mode":"on"}"#.to_string()]
        );
    }

    #[test]
    fn verify_error_is_reported_after_a_single_apply() {
        let calls = Calls::default();
        let state = RefCell::new(json!({"mode": "off"}));
        let mut ops = fake(&state, &calls);
        ops.verify = Some(Box::new(|_: &Value| Err("verify broke".to_string())));
        assert_eq!(
            reconcile(&json!({"mode": "on"}), ops),
            Outcome::Failed {
                phase: Phase::Verify,
                message: "verify broke".into(),
            }
        );
        let names = calls.names();
        assert_eq!(
            names
                .iter()
                .filter(|name| name.starts_with("apply"))
                .count(),
            1
        );
    }

    #[test]
    fn without_verify_the_engine_observes_again_and_diffs() {
        let observations = Cell::new(0_u32);
        let calls = Calls::default();
        let ops = Operations {
            observe: Box::new(|| {
                observations.set(observations.get() + 1);
                calls.record("observe".into());
                if observations.get() == 1 {
                    Ok(json!({"mode": "off"}))
                } else {
                    Err("second observe broke".to_string())
                }
            }),
            diff: None,
            apply: Box::new(|diff: &Value| {
                calls.record(format!("apply {diff}"));
                Ok(())
            }),
            verify: None,
        };
        assert_eq!(
            reconcile(&json!({"mode": "on"}), ops),
            Outcome::Failed {
                phase: Phase::Verify,
                message: "second observe broke".into(),
            }
        );
        assert_eq!(
            calls.names(),
            vec!["observe", r#"apply {"mode":"on"}"#, "observe"]
        );
    }

    #[test]
    fn partial_desired_state_ignores_unmentioned_keys() {
        let state = RefCell::new(json!({"mode": "on", "volume": 80, "extra": [1, 2]}));
        let calls = Calls::default();
        let outcome = reconcile(&json!({"mode": "on"}), fake(&state, &calls));
        assert!(matches!(outcome, Outcome::Unchanged { .. }));
        assert_eq!(calls.names(), vec!["observe"]);

        let calls = Calls::default();
        let outcome = reconcile(&json!({"mode": "off"}), fake(&state, &calls));
        assert_eq!(
            outcome,
            Outcome::Changed {
                diff: json!({"mode": "off"}),
                observed: json!({"mode": "off", "volume": 80, "extra": [1, 2]}),
            }
        );
    }

    #[test]
    fn a_second_run_after_a_successful_apply_applies_nothing() {
        let state = RefCell::new(json!({"mode": "off"}));
        let calls = Calls::default();
        let desired = json!({"mode": "on"});
        let first = reconcile(&desired, fake(&state, &calls));
        assert!(matches!(first, Outcome::Changed { .. }));
        let second = reconcile(&desired, fake(&state, &calls));
        assert!(matches!(second, Outcome::Unchanged { .. }));
        assert_eq!(
            calls.names(),
            vec!["observe", r#"apply {"mode":"on"}"#, "verify", "observe",]
        );
    }

    #[test]
    fn empty_injected_diff_skips_apply_even_when_structure_differs() {
        let calls = Calls::default();
        let ops = Operations {
            observe: Box::new(|| Ok(json!({"mode": "off"}))),
            diff: Some(Box::new(|_: &Value, _: &Value| Ok(json!({})))),
            apply: Box::new(|_: &Value| {
                calls.record("apply".into());
                Ok(())
            }),
            verify: None,
        };
        assert_eq!(
            reconcile(&json!({"mode": "on"}), ops),
            Outcome::Unchanged {
                observed: json!({"mode": "off"})
            }
        );
        assert!(calls.names().is_empty());
    }

    #[test]
    fn injected_diff_is_what_apply_receives() {
        let calls = Calls::default();
        let ops = Operations {
            observe: Box::new(|| Ok(json!({"mode": "off"}))),
            // Reports a difference until the custom key is present.
            diff: Some(Box::new(|_: &Value, observed: &Value| {
                if observed.get("custom").is_some() {
                    Ok(json!({}))
                } else {
                    Ok(json!({"custom": true}))
                }
            })),
            apply: Box::new(|diff: &Value| {
                calls.record(format!("apply {diff}"));
                Ok(())
            }),
            verify: Some(Box::new(|_: &Value| Ok(json!({"custom": true})))),
        };
        assert_eq!(
            reconcile(&json!({"mode": "on"}), ops),
            Outcome::Changed {
                diff: json!({"custom": true}),
                observed: json!({"custom": true}),
            }
        );
        assert_eq!(calls.names(), vec![r#"apply {"custom":true}"#.to_string()]);
    }

    #[test]
    fn structural_diff_is_recursive_over_objects_and_whole_for_arrays() {
        assert_eq!(
            structural_diff(
                &json!({"a": {"b": 2, "d": 1}}),
                &json!({"a": {"b": 1, "c": 9}})
            ),
            Some(json!({"a": {"b": 2, "d": 1}}))
        );
        assert_eq!(
            structural_diff(&json!({"a": {"b": 1}}), &json!({"a": {"b": 1, "c": 2}})),
            None
        );
        assert_eq!(
            structural_diff(&json!({"list": [1, 2]}), &json!({"list": [1, 2, 3]})),
            Some(json!({"list": [1, 2]}))
        );
        assert_eq!(
            structural_diff(&json!({"list": [1, 2]}), &json!({"list": [2, 1]})),
            Some(json!({"list": [1, 2]}))
        );
        assert_eq!(
            structural_diff(&json!({"x": null}), &json!({})),
            Some(json!({"x": null}))
        );
        assert_eq!(
            structural_diff(&json!({"a": {"x": 1}}), &json!({"a": 5})),
            Some(json!({"a": {"x": 1}}))
        );
    }

    #[test]
    fn structural_diff_is_deterministic_with_sorted_keys() {
        let diff = structural_diff(&json!({"b": 2, "a": 1, "c": 3}), &json!({})).unwrap();
        assert_eq!(
            serde_json::to_string(&diff).unwrap(),
            r#"{"a":1,"b":2,"c":3}"#
        );
    }

    #[test]
    fn structural_diff_bounds_depth_without_losing_differences() {
        let nest = |leaf: i64| {
            let mut value = json!(leaf);
            for _ in 0..(MAX_DIFF_DEPTH + 10) {
                value = json!({ "k": value });
            }
            value
        };
        assert_eq!(structural_diff(&nest(1), &nest(1)), None);
        assert!(structural_diff(&nest(1), &nest(2)).is_some());
    }
}
