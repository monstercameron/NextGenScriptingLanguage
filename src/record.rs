//! Opt-in run records: `execute run --record DIR` keeps a bounded, redacted account
//! of one finite run. `execute show-run DIR` summarises it, and `execute replay DIR`
//! reruns the program against it (see `replay`).
//!
//! Layout of a record directory:
//!
//! - `run.json`: protocol `execute.record/1`. Program hash, plan (explain text) and
//!   its hash, redacted inputs, timing, the final result and output hash, the
//!   limits that applied, the provenance (manifest fingerprint, working
//!   directory, and the identity of every observed executable) a repair or
//!   resume must still match, the policy in force (execution mode and each
//!   configured policy's version and content digest, never policy contents),
//!   the invocation (execute version, argv, working directory, policy file
//!   paths, approval set and reviewed fingerprint), and the bounded
//!   policy-decision audit: what effects were allowed or denied and why.
//!   `truncated` marks a record that kept hashes without bytes; repair and
//!   resume refuse such records, as they refuse a torn trace, a finished
//!   trace shorter than its step count, and an unfinished record with a
//!   nonzero step count, instead of re-running completed effects.
//!   `record_mac` is a keyed seal (HMAC under the per-user key, versioned by
//!   `record_seal_version`) over the run document, the recorded program
//!   copy, the trace and every kept blob, so editing any record file after
//!   the run breaks the seal. Each kept decision carries a link in a hash
//!   chain headed by `audit_head`, and the head plus the truncation
//!   accounting carry a keyed seal (`audit_mac`, an HMAC under the
//!   per-user key, versioned by `audit_seal_version`). The v2 audit seal
//!   also binds the record identity (`record_id`, the program and plan
//!   hashes) and the policy context, so copying an audit into another
//!   record — or editing the recorded policy, program or plan — breaks the
//!   seal. The retired v1 seal bound only the total, the flag and the head:
//!   it is still checked so old records stay readable, but a match is shown
//!   as an explicitly weak legacy seal and never as verified. `show-run` is
//!   warn-open: it always presents the record and labels anything short of
//!   fully verified seals as unsealed or untrusted, so a tampered record
//!   stays reviewable instead of hiding its own evidence. `audit_verified`
//!   covers the policy audit only; `record_verified` covers the whole
//!   record (run document, program copy, trace and blobs). The seals raise
//!   the bar to key holders, but a same-user forger with key access can
//!   still rewrite a record and reseal it, and key rotation is
//!   indistinguishable from tampering. Records sealed before the record
//!   seal stay readable through the older checks only.
//! - `program.program`: a copy of the program as it ran.
//! - `trace.jsonl`: one JSON object per applet group, in execution order, with the
//!   resolved argv, status, declared outcome, wall time, and the stdout and stderr
//!   byte counts, SHA-256 hashes and blob names. A `model_decision` event in the
//!   same file records one model call's decision (request hash, kind, chosen label
//!   or decision or score, confidence, accepted, minimum, transport, returned model
//!   and usage). It holds typed fields only, never input text, prompt or provider
//!   free text, and it is not a step: step counts skip it.
//! - `blobs/<sha256>`: the stdout and stderr bytes, content-addressed. Blobs are
//!   written after redaction, so the hash matches the stored bytes.
//!
//! Nothing is written unless a record directory is requested. The directory is
//! created private (mode 0700 on Unix, files 0600). Redaction covers every value
//! that the data-flow policy declares secret (see `security`). It is exact-value
//! redaction, not detection, so an undeclared secret is recorded as it was.

use crate::manifest::Registry;
use crate::runtime::observe::{
    stages_from_json, stages_to_json, InputKeyPolicy, Observer, RecordedStage, StepRequest,
    StepResult,
};
use crate::security::{self, PersistenceKind, SecretRedactor, SensitivitySet};
pub use crate::security::{register_sensitive_inputs, register_sensitive_program};
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value as Json};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
#[cfg(any(not(unix), test))]
use std::fs;
use std::fs::File;
#[cfg(all(not(unix), not(windows)))]
use std::fs::OpenOptions;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const PROTOCOL: &str = "execute.record/1";
pub const PROGRAM_FILE: &str = "program.program";
pub const RUN_FILE: &str = "run.json";
pub const TRACE_FILE: &str = "trace.jsonl";
pub const BLOB_DIR: &str = "blobs";
/// Total bytes of captured output kept across all blobs. Steps beyond this keep
/// their hashes and counts but no bytes, and the record is marked truncated.
pub const MAX_BLOB_BYTES: usize = 16 * 1024 * 1024;
/// Longest program copy a record will keep.
pub const MAX_PROGRAM_BYTES: usize = 1024 * 1024;
/// Longest explain text stored in the record.
pub const MAX_PLAN_BYTES: usize = 64 * 1024;
/// Stderr kept inline with each step, from its end.
pub const STDERR_TAIL_BYTES: usize = 2048;
/// Maximum trace size. Further steps are counted but not written after this bound.
pub const MAX_TRACE_BYTES: usize = 16 * 1024 * 1024;
const MAX_RUN_BYTES: usize = 1024 * 1024;
/// Largest executable hashed into the record's provenance. Larger files keep an
/// `oversize:<bytes>` marker instead of a content hash. The marker commits
/// only to the file's length, so two different files of the same length share
/// it: repair and resume never trust it and refuse instead (see
/// [`check_from_record_usable`]).
const MAX_EXECUTABLE_BYTES: usize = 64 * 1024 * 1024;
#[cfg(unix)]
static RECORD_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

pub fn sha256_hex(bytes: &[u8]) -> String {
    security::hex_encode(Sha256::digest(bytes).as_slice())
}

/// The final state of a recorded run, written to `run.json`.
#[derive(Debug, Clone)]
pub struct RunSummary {
    pub ok: bool,
    pub exit_status: Option<i32>,
    pub error: Option<String>,
    pub output: Vec<u8>,
}

/// Invocation provenance for a run record: where the policies were loaded
/// from, the program's positional arguments, the approval set and the
/// reviewed fingerprint. The CLI collects it; [`Recorder::start`] stores it
/// on the record beside the policy digests.
#[derive(Debug, Clone, Copy, Default)]
pub struct RecordProvenance<'a> {
    /// Where the capability policy was loaded from, if any.
    pub capability_policy_path: Option<&'a Path>,
    /// Where the data-flow policy was loaded from, if any.
    pub data_flow_policy_path: Option<&'a Path>,
    /// The program's positional arguments (`execute FILE ... -- ARGS`).
    pub program_arguments: &'a [String],
    /// Effect categories approved for this run, if any.
    pub allow: &'a [String],
    /// The reviewed `--what-if` fingerprint this run was bound to
    /// (`--confirm FINGERPRINT`), if any.
    pub what_if_fingerprint: Option<&'a str>,
}

/// What a record needs to know about a run before it starts.
pub struct RecordStart<'a> {
    pub directory: &'a Path,
    pub program_source: &'a [u8],
    pub plan: &'a str,
    /// Inputs as JSON; string values are redacted before they are stored.
    pub inputs: Json,
    pub registry: &'a Registry,
    /// The working directory the run executes in. It is pinned in the record's
    /// provenance so a resume elsewhere refuses rather than replaying the
    /// completed prefix under different file and executable resolution.
    pub working_directory: &'a Path,
    /// The per-user key that seals the policy-decision audit (`audit_mac`) and
    /// the whole record (`record_mac`). `None` writes an unsealed record:
    /// the hash chain is still checked, but `show-run` warns that the seals
    /// are missing. A key holder can always rewrite the record and reseal
    /// it, so the seals evidence naive edits and corruption, not a
    /// same-user forger with key access.
    pub audit_key: Option<[u8; crate::agent::what_if_key::KEY_BYTES]>,
    /// Where the capability policy was loaded from, if any. The record
    /// stores this path beside the policy digest so a reviewer can tell
    /// which file was in force; never policy contents.
    pub capability_policy_path: Option<&'a Path>,
    /// Where the data-flow policy was loaded from, if any.
    pub data_flow_policy_path: Option<&'a Path>,
    /// The program's positional arguments (`execute FILE ... -- ARGS`).
    pub program_arguments: &'a [String],
    /// Effect categories approved for this run, if any. Empty when no gate
    /// approved the run (the CLI only accepts `--allow` for `explain --json`).
    pub allow: &'a [String],
    /// The reviewed `--what-if` fingerprint this run was bound to
    /// (`--confirm FINGERPRINT`), if any. Null when the run was not reviewed.
    pub what_if_fingerprint: Option<&'a str>,
}

/// Identity of the applet manifests a record was taken under: every manifest
/// name with its binary and serialized body, hashed in name order. A resume
/// that resolves the same applet name to a different manifest refuses instead
/// of replaying stale blobs. This does not pin the bytes of the executables
/// themselves; those are pinned per observed binary by [`executable_identity`]
/// and checked alongside this fingerprint (see [`check_from_record_usable`]).
pub fn registry_fingerprint(registry: &Registry) -> Result<String> {
    let mut manifests = registry.manifests()?;
    manifests.sort_by(|left, right| left.name.cmp(&right.name));
    let mut hash = Sha256::new();
    hash.update(b"execute.record-provenance-v1");
    for manifest in manifests {
        hash.update(manifest.name.as_bytes());
        hash.update([0]);
        hash.update(manifest.binary.as_bytes());
        hash.update([0]);
        hash.update(serde_json::to_vec(manifest)?);
        hash.update([0]);
    }
    Ok(format!("{:x}", hash.finalize()))
}

/// Identity of one executable a record observed: the SHA-256 of the file its
/// binary string resolved to when the step ran, or a deterministic marker when
/// it resolved to nothing hashable. Resolution follows the same path the
/// runtime launches (`crate::runtime::binary_path` under the run's working
/// directory and current `PATH`), so a binary swapped behind an identical
/// manifest no longer matches: repair and resume refuse instead of replaying
/// stale blobs for different bytes. Markers are exact strings, so both sides
/// of the comparison must agree: `unresolved` (no executable at that name),
/// `unreadable` (not a regular readable file), or `oversize:<bytes>`.
/// An `oversize:<bytes>` marker commits only to the length, so it is never
/// trusted: even two equal markers refuse (see [`check_from_record_usable`]).
pub fn executable_identity(binary: &str, cwd: &Path) -> String {
    let path = match crate::runtime::binary_path(binary, cwd) {
        Ok(path) => path,
        Err(_) => return "unresolved".to_owned(),
    };
    let length = match std::fs::metadata(&path) {
        Ok(metadata) if metadata.is_file() => metadata.len(),
        _ => return "unreadable".to_owned(),
    };
    if length > MAX_EXECUTABLE_BYTES as u64 {
        return format!("oversize:{length}");
    }
    match std::fs::read(&path) {
        Ok(bytes) => format!("sha256:{}", sha256_hex(&bytes)),
        Err(_) => "unreadable".to_owned(),
    }
}

/// Whether an executable identity proves the file's bytes. Length-only
/// `oversize:<bytes>` markers never do: two different files of the same length
/// share one marker, so trusting equal markers would replay stale blobs for
/// different bytes. Only the byte hash (or a non-hashable marker that still
/// compares exactly) can pass; oversize always refuses on both sides of the
/// comparison, for both old and new records.
fn executable_identity_proves_bytes(identity: &str) -> bool {
    !identity.starts_with("oversize:")
}

/// The working directory as the record pins it: canonicalized when possible so
/// a symlinked alias of the same directory still matches.
fn pin_working_directory(directory: &Path) -> String {
    std::fs::canonicalize(directory)
        .unwrap_or_else(|_| directory.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

/// Writes one finite run's record. Install it with `runtime::observe::install`.
pub struct Recorder {
    #[cfg(not(unix))]
    directory: PathBuf,
    #[cfg(unix)]
    directory_handle: File,
    #[cfg(unix)]
    blobs_handle: File,
    redactor: Arc<SecretRedactor>,
    /// Consulted for the data-flow persistence policy before any output is kept.
    registry: Registry,
    /// Key for the audit and record seals, or `None` for an unsealed record.
    audit_key: Option<[u8; crate::agent::what_if_key::KEY_BYTES]>,
    /// Random per-record identity, covered by the audit seal so a copied
    /// audit does not verify in another record.
    record_id: String,
    /// SHA-256 of the redacted program bytes captured when the record
    /// started. It never changes afterwards, so editing `program.program`
    /// mid-run cannot move the recorded source hash; the mismatch is
    /// detected instead, by the program-copy check and the record seal.
    program_sha256: String,
    /// The invocation provenance published with every run document: execute
    /// version, argv, working directory, policy file paths, approval set
    /// and reviewed fingerprint.
    invocation: Json,
    started: Instant,
    started_unix_ms: u128,
    plan_sha256: String,
    plan_text: String,
    inputs: Json,
    /// Structural text redaction changed (program source or an input
    /// name), if any. Such a record must refuse replay rather than run a
    /// different program under redacted names.
    structural_redaction: Option<String>,
    declared_secret_names: Vec<String>,
    provenance_manifests: String,
    provenance_cwd: String,
    /// The directory executables resolved under when their identities were
    /// pinned: the run's working directory, kept so the check side resolves
    /// the same spellings (relative paths and `PATH` entries) the same way.
    resolve_cwd: PathBuf,
    state: Mutex<RecorderState>,
}

struct RecorderState {
    loop_limit: Option<usize>,
    loop_scope: Option<crate::runtime::LoopBudgetScope>,
    /// Lineage digest of the checkpoint this run executes under, if any. Set once the
    /// journal is open; a run without a checkpoint never sets it.
    checkpoint: Option<String>,
    /// Pinned (and redacted) path to the checkpoint directory for this run, if any.
    checkpoint_directory: Option<String>,
    /// Whether this record was created by resuming an existing checkpoint.
    resumed_from_checkpoint: Option<bool>,
    steps: usize,
    blob_bytes: usize,
    truncated: bool,
    trace: BufWriter<File>,
    trace_bytes: usize,
    trace_truncated: bool,
    blobs_written: BTreeSet<String>,
    /// Identity of every executable observed so far, by the binary string the
    /// step recorded. Pinned on first sight and published with the next run
    /// document, so even a run killed mid-way pins the binaries its trace
    /// already holds (up to the last fully persisted step).
    executables: BTreeMap<String, String>,
    /// Raw streamed stdout, in order, bounded by `MAX_BLOB_BYTES`. It is redacted
    /// as a whole when the record is finished, so a secret split across two
    /// streamed writes is still found.
    terminal: Vec<u8>,
    /// Union of the sensitivity labels of every observed step.
    labels: SensitivitySet,
    /// Whether any observed applet received declared secret environment.
    secret_environment: bool,
}

/// The plan as it is stored: redacted in full, then truncated, and hashed after
/// redaction. Redacting before truncation keeps a secret that straddles the limit
/// from surviving as a fragment, and hashing the redacted plan means the hash cannot
/// confirm a guess at a secret.
fn prepare_plan(redactor: &SecretRedactor, plan: &str) -> (String, String) {
    let redacted = redactor.redact_text(plan);
    let sha256 = sha256_hex(redacted.as_bytes());
    (truncate_text(&redacted, MAX_PLAN_BYTES), sha256)
}

/// How many of the in-memory policy decisions the run record keeps. Decisions
/// are safe by construction (bounded identifiers and canonical origins only, no
/// payloads or secrets), and the tail is kept so the most recent decision --
/// usually the one that failed the run -- survives. The lifetime total is
/// stored alongside, so a truncated audit is explicit rather than silent.
pub const MAX_AUDIT_DECISIONS: usize = crate::security::MAX_PERSISTED_DECISIONS;

/// Domain string for the audit hash chain. A head is only meaningful next to
/// the algorithm that made it; changing this string retires old heads.
const AUDIT_CHAIN_DOMAIN: &str = "execute.policy-audit/1";

/// Genesis head: the chain over zero persisted decisions. An empty audit
/// stores this head with a zero total.
fn audit_genesis() -> String {
    sha256_hex(AUDIT_CHAIN_DOMAIN.as_bytes())
}

fn push_audit_field(encoding: &mut Vec<u8>, text: &str) {
    encoding.extend_from_slice(&(text.len() as u64).to_le_bytes());
    encoding.extend_from_slice(text.as_bytes());
}

/// Length-prefixed encoding of one audit link: the previous head plus the
/// exact persisted fields of one decision, in a fixed order. Length prefixes
/// (not separators) keep the encoding injective whatever the field contents
/// hold. The link covers only the decision's own fields, never `audit_hash`
/// itself. Everything it covers is public by construction (bounded
/// identifiers, canonical origins, enum codes), so the chain hash cannot
/// confirm a guess at a secret.
fn audit_link_encoding(previous_head_hex: &str, decision: &Json) -> Vec<u8> {
    let mut encoding = Vec::new();
    push_audit_field(&mut encoding, previous_head_hex);
    push_audit_field(
        &mut encoding,
        &decision
            .get("sequence")
            .and_then(Json::as_u64)
            .map(|sequence| sequence.to_string())
            .unwrap_or_default(),
    );
    for name in ["subject", "action", "risk", "outcome", "reason"] {
        push_audit_field(
            &mut encoding,
            decision
                .get(name)
                .and_then(Json::as_str)
                .unwrap_or_default(),
        );
    }
    push_audit_field(
        &mut encoding,
        decision
            .get("scope_origin")
            .and_then(Json::as_str)
            .unwrap_or_default(),
    );
    encoding
}

/// Link one persisted decision onto the chain headed by `previous_head_hex`.
fn audit_link(previous_head_hex: &str, decision: &Json) -> String {
    sha256_hex(&audit_link_encoding(previous_head_hex, decision))
}

/// Domain string for the audit seal. A seal is only meaningful next to the
/// algorithm and fields it covers; changing this string retires old seals.
const AUDIT_SEAL_DOMAIN: &str = "execute.policy-audit-seal/2";

/// The retired v1 seal domain: total, flag and head only, with no record
/// binding. Records sealed before the record identity are still readable and
/// their chain is still checked, but they are never reported as verified: the
/// binding is weaker by construction (a copied audit verifies under it), so a
/// matching v1 seal is shown as an explicitly weak legacy seal, not as a v2
/// verification. New records never use this encoding.
const AUDIT_SEAL_DOMAIN_V1: &str = "execute.policy-audit-seal/1";

/// The values a v2 seal binds an audit to: the identity of this record (a
/// random per-record id plus the program and plan hashes) and the policy
/// context the decisions were made under (execution mode and each policy's
/// presence, version and digest). Everything covered is public by
/// construction (identifiers, hashes, counts, a flag, a chain hash), so the
/// seal cannot confirm a guess at a secret.
struct SealBinding<'a> {
    record_id: &'a str,
    program_sha256: &'a str,
    plan_sha256: &'a str,
    policy: &'a Json,
}

/// Length-prefixed encoding of the sealed values: the record identity, the
/// policy context, the lifetime total, the truncation flag, and the chain
/// head. The head transitively binds every kept decision, so sealing the head
/// seals the audit, and the identity and policy fields bind that audit to the
/// record and policy that produced it. Length prefixes (not separators) keep
/// the encoding injective whatever the field contents hold.
fn audit_seal_encoding(
    binding: &SealBinding,
    total: u64,
    truncated: bool,
    head_hex: &str,
) -> Vec<u8> {
    let mut encoding = Vec::new();
    push_audit_field(&mut encoding, AUDIT_SEAL_DOMAIN);
    push_audit_field(&mut encoding, binding.record_id);
    push_audit_field(&mut encoding, binding.program_sha256);
    push_audit_field(&mut encoding, binding.plan_sha256);
    push_audit_field(
        &mut encoding,
        binding
            .policy
            .get("execution_mode")
            .and_then(Json::as_str)
            .unwrap_or_default(),
    );
    for name in ["capability_policy", "data_flow_policy"] {
        let identity = binding.policy.get(name);
        push_audit_field(
            &mut encoding,
            identity
                .and_then(|identity| identity.get("status"))
                .and_then(Json::as_str)
                .unwrap_or_default(),
        );
        push_audit_field(
            &mut encoding,
            &identity
                .and_then(|identity| identity.get("version"))
                .and_then(Json::as_u64)
                .map(|version| version.to_string())
                .unwrap_or_default(),
        );
        push_audit_field(
            &mut encoding,
            identity
                .and_then(|identity| identity.get("sha256"))
                .and_then(Json::as_str)
                .unwrap_or_default(),
        );
    }
    push_audit_field(&mut encoding, &total.to_string());
    push_audit_field(
        &mut encoding,
        if truncated { "truncated" } else { "complete" },
    );
    push_audit_field(&mut encoding, head_hex);
    encoding
}

/// The retired v1 encoding: the lifetime total, the truncation flag, and the
/// chain head, with no record binding. Only the legacy-weak check for records
/// sealed before the record identity uses this; nothing new is sealed with it,
/// and a match never reports the audit as verified.
fn audit_seal_encoding_v1(total: u64, truncated: bool, head_hex: &str) -> Vec<u8> {
    let mut encoding = Vec::new();
    push_audit_field(&mut encoding, AUDIT_SEAL_DOMAIN_V1);
    push_audit_field(&mut encoding, &total.to_string());
    push_audit_field(
        &mut encoding,
        if truncated { "truncated" } else { "complete" },
    );
    push_audit_field(&mut encoding, head_hex);
    encoding
}

/// The keyed seal over a persisted audit: HMAC-SHA256 under the per-user key.
/// A same-user holder of the key can recompute this seal over a rewritten
/// audit, so it evidences edits made without the key (mistakes, corruption,
/// naive tampering), not a forger with key access.
fn audit_seal_hex(
    key: &[u8],
    binding: &SealBinding,
    total: u64,
    truncated: bool,
    head_hex: &str,
) -> String {
    security::hex_encode(&crate::agent::what_if_key::hmac_sha256(
        key,
        &audit_seal_encoding(binding, total, truncated, head_hex),
    ))
}

/// A seal under the retired v1 encoding, for verifying records sealed before
/// the record identity. Its binding is weaker by construction: it covers only
/// the total, the flag and the head, so a copied audit verifies under it.
fn audit_seal_hex_v1(key: &[u8], total: u64, truncated: bool, head_hex: &str) -> String {
    security::hex_encode(&crate::agent::what_if_key::hmac_sha256(
        key,
        &audit_seal_encoding_v1(total, truncated, head_hex),
    ))
}

/// Domain string for the whole-record seal. A seal is only meaningful next
/// to the algorithm and fields it covers; changing this string retires old
/// seals.
const RECORD_SEAL_DOMAIN: &str = "execute.record-seal/1";

/// Version of the whole-record seal written by new records.
const RECORD_SEAL_VERSION: u32 = 1;

fn push_bytes_field(encoding: &mut Vec<u8>, bytes: &[u8]) {
    encoding.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    encoding.extend_from_slice(bytes);
}

/// Length-prefixed encoding of everything the record seal binds: the run
/// document in canonical form, the recorded program bytes, the trace bytes,
/// and every kept blob by name and bytes, in name order. Length prefixes
/// (not separators) keep the encoding injective whatever the file contents
/// hold.
fn record_seal_encoding(
    canonical_run: &[u8],
    program_bytes: &[u8],
    trace_bytes: &[u8],
    blobs: &[(String, Vec<u8>)],
) -> Vec<u8> {
    let mut encoding = Vec::new();
    push_audit_field(&mut encoding, RECORD_SEAL_DOMAIN);
    push_bytes_field(&mut encoding, canonical_run);
    push_bytes_field(&mut encoding, program_bytes);
    push_bytes_field(&mut encoding, trace_bytes);
    encoding.extend_from_slice(&(blobs.len() as u64).to_le_bytes());
    for (name, bytes) in blobs {
        push_audit_field(&mut encoding, name);
        push_bytes_field(&mut encoding, bytes);
    }
    encoding
}

/// The keyed seal over a whole record: HMAC-SHA256 under the per-user key.
/// Like the audit seal it evidences edits made without the key, not a
/// same-user forger with key access.
fn record_seal_hex(
    key: &[u8],
    canonical_run: &[u8],
    program_bytes: &[u8],
    trace_bytes: &[u8],
    blobs: &[(String, Vec<u8>)],
) -> String {
    security::hex_encode(&crate::agent::what_if_key::hmac_sha256(
        key,
        &record_seal_encoding(canonical_run, program_bytes, trace_bytes, blobs),
    ))
}

/// Canonical bytes of a JSON value for the record seal: objects with keys
/// sorted, no whitespace. The recorder and the verifier both hash these
/// bytes, so an edit of any covered value breaks the seal whatever
/// pretty-printing the file on disk uses.
fn canonical_json(value: &Json) -> Vec<u8> {
    let mut out = Vec::new();
    write_canonical_json(value, &mut out);
    out
}

fn write_json_string(out: &mut Vec<u8>, text: &str) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    out.push(b'"');
    for byte in text.bytes() {
        match byte {
            b'"' => out.extend_from_slice(b"\\\""),
            b'\\' => out.extend_from_slice(b"\\\\"),
            0x08 => out.extend_from_slice(b"\\b"),
            0x0c => out.extend_from_slice(b"\\f"),
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b'\t' => out.extend_from_slice(b"\\t"),
            b @ 0x00..=0x1f => out.extend_from_slice(&[
                b'\\',
                b'u',
                b'0',
                b'0',
                HEX[(b >> 4) as usize],
                HEX[(b & 0x0f) as usize],
            ]),
            b => out.push(b),
        }
    }
    out.push(b'"');
}

fn write_canonical_json(value: &Json, out: &mut Vec<u8>) {
    match value {
        Json::Null => out.extend_from_slice(b"null"),
        Json::Bool(true) => out.extend_from_slice(b"true"),
        Json::Bool(false) => out.extend_from_slice(b"false"),
        Json::Number(number) => out.extend_from_slice(number.to_string().as_bytes()),
        Json::String(text) => write_json_string(out, text),
        Json::Array(items) => {
            out.push(b'[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(b',');
                }
                write_canonical_json(item, out);
            }
            out.push(b']');
        }
        Json::Object(fields) => {
            let mut keys: Vec<&String> = fields.keys().collect();
            keys.sort();
            out.push(b'{');
            for (index, key) in keys.iter().enumerate() {
                if index > 0 {
                    out.push(b',');
                }
                write_json_string(out, key);
                out.push(b':');
                write_canonical_json(&fields[*key], out);
            }
            out.push(b'}');
        }
    }
}

/// What verification of the whole-record seal concluded. `show-run` is
/// warn-open: every state is presented, and anything short of `Verified`
/// carries a warning plus a `record_error` in JSON output. Verification
/// covers the run document, the recorded program copy, the trace and every
/// kept blob:
///
/// Trust boundary: a same-user editor who also holds the per-user key can
/// rewrite the record files and reseal them, and key rotation is
/// indistinguishable from tampering. A seal stripped from the document
/// reads as a pre-seal legacy record and keeps only the older checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RecordVerification {
    /// No `record_mac` key at all: a record written before the record seal.
    Legacy,
    /// The seal cannot be checked: either the record was written without a
    /// key, or no key is available to check with. Shown with an "unsealed"
    /// warning.
    Unsealed { reason: &'static str },
    /// A covered file is missing or unreadable, the program copy no longer
    /// matches its recorded hash, or the seal does not match.
    Untrusted { error: String },
    /// The seal, the covered files and the program copy all check.
    Verified,
}

/// Verify a stored run document against the record files on disk: the
/// recorded program copy, the trace bytes, and every kept blob by name and
/// bytes.
fn verify_record_seal(
    run: &Json,
    program_bytes: &[u8],
    trace_bytes: &[u8],
    blobs: &[(String, Vec<u8>)],
    seal_key: &SealKey,
) -> RecordVerification {
    let Some(mac_value) = run.get("record_mac") else {
        return RecordVerification::Legacy;
    };
    let Some(stored) = mac_value.as_str() else {
        // Null (or another non-string): the record was written without a key.
        return RecordVerification::Unsealed {
            reason: "this record carries no record seal; it was recorded without a key, so edits after the run may not be detectable",
        };
    };
    if seal_key.is_malformed() {
        return RecordVerification::Untrusted {
            error: "the explicit record seal key has the wrong length, so the seal was not checked"
                .to_owned(),
        };
    }
    let Some(key) = seal_key.resolve() else {
        return RecordVerification::Unsealed {
            reason: "the per-user key is unavailable, so the record seal was not checked",
        };
    };
    // The program copy must still match the source hash captured at record
    // start: a mid-run edit is baked into the sealed bytes, so only this
    // binding still names the original source.
    if let Some(expected) = run
        .get("program")
        .and_then(|program| program.get("sha256"))
        .and_then(Json::as_str)
    {
        if sha256_hex(program_bytes) != expected {
            return RecordVerification::Untrusted {
                error: "the record program copy does not match its recorded source hash; the program was edited during or after the run"
                    .to_owned(),
            };
        }
    }
    let mut bare = run.clone();
    if let Some(fields) = bare.as_object_mut() {
        fields.remove("record_mac");
        fields.remove("record_seal_version");
    }
    let expected = record_seal_hex(
        &key,
        &canonical_json(&bare),
        program_bytes,
        trace_bytes,
        blobs,
    );
    if expected != stored {
        return RecordVerification::Untrusted {
            error: "the record seal does not match run.json, the recorded program, the trace and the kept blobs; the record was modified after the run, or sealed under a different key (key rotation is indistinguishable from tampering)"
                .to_owned(),
        };
    }
    RecordVerification::Verified
}

/// Refuse reuse of a sealed record whose whole-record seal does not verify.
/// Records without a seal predate it and keep the older checks only; a
/// present seal that cannot be checked (no key) also refuses, rather than
/// replaying effects that may have been rewritten.
fn check_record_seal_with_key(record: &StoredRecord, seal_key: &SealKey) -> Result<()> {
    if record.run.get("record_mac").is_none_or(Json::is_null) {
        return Ok(());
    }
    match record.record_integrity(seal_key) {
        RecordVerification::Verified | RecordVerification::Legacy => Ok(()),
        RecordVerification::Unsealed { reason } => bail!(
            "the record {} carries a record seal but {reason}; restore the key before reusing this record",
            record.directory.display()
        ),
        RecordVerification::Untrusted { error } => bail!(
            "the record {} failed its record-integrity check: {error}",
            record.directory.display()
        ),
    }
}

/// Refuse reuse of a sealed record whose whole-record seal does not verify,
/// against the per-user key from its usual location.
pub fn check_record_seal_for_reuse(record: &StoredRecord) -> Result<()> {
    check_record_seal_with_key(record, &SealKey::System)
}

/// The v2 seal binding read back from a stored record: the values the seal
/// must reproduce. `None` when a bound field is missing, which itself means
/// the record was edited after the run.
fn seal_binding<'a>(run: &'a Json, record_id: &'a str) -> Option<SealBinding<'a>> {
    Some(SealBinding {
        record_id,
        program_sha256: run.get("program")?.get("sha256")?.as_str()?,
        plan_sha256: run.get("plan")?.get("sha256")?.as_str()?,
        policy: run.get("policy")?,
    })
}

/// The policy in force for a run: the execution mode and, for each policy, its
/// presence plus the version and canonical content digest when configured.
/// Policy contents (grants, paths, origins or other policy material) are never
/// recorded; the digests are unsalted hashes, so they name the policy that
/// produced the allow/deny log without recording what it contains, but they
/// still confirm a guessed policy. Absence still tells a reviewer that no
/// confinement applied.
/// Whether a policy was configured for a run, carrying its version and
/// canonical content digest when available.
enum PolicyIdentity {
    Absent,
    Configured(Option<(u64, String)>),
}

fn policy_context_json(registry: &Registry) -> Json {
    let capability = if crate::capabilities::capability_policy_active(registry) {
        PolicyIdentity::Configured(
            registry
                .host_state::<Option<crate::capabilities::CapabilityPolicy>>()
                .as_ref()
                .as_ref()
                .map(|policy| (u64::from(policy.version), policy.canonical_digest())),
        )
    } else {
        PolicyIdentity::Absent
    };
    let data_flow_policy = registry.host_state::<security::DataFlowPolicy>();
    let data_flow = if data_flow_policy.is_active() {
        PolicyIdentity::Configured(Some((
            u64::from(crate::security::DATA_FLOW_POLICY_VERSION),
            data_flow_policy.canonical_digest(),
        )))
    } else {
        PolicyIdentity::Absent
    };
    json!({
        "execution_mode": crate::capabilities::execution_mode(registry).as_str(),
        "capability_policy": policy_identity_json(capability),
        "data_flow_policy": policy_identity_json(data_flow),
    })
}

/// The invocation a run record pins: what binary ran it, with what
/// arguments, and under what reviewed and configured provenance. Everything
/// here is public by construction (version, argument list, directory,
/// policy file paths, approval names, fingerprint), so it names the run's
/// context without recording policy contents or secrets.
fn invocation_json(provenance: RecordProvenance<'_>, pinned_cwd: &str) -> Json {
    let path_json = |path: Option<&Path>| match path {
        Some(path) => Json::String(path.to_string_lossy().into_owned()),
        None => Json::Null,
    };
    json!({
        "execute_version": env!("CARGO_PKG_VERSION"),
        "argv": provenance.program_arguments,
        "cwd": pinned_cwd,
        "capability_policy_path": path_json(provenance.capability_policy_path),
        "data_flow_policy_path": path_json(provenance.data_flow_policy_path),
        "allow": provenance.allow,
        "what_if_fingerprint": provenance
            .what_if_fingerprint
            .map(|fingerprint| Json::String(fingerprint.to_owned()))
            .unwrap_or(Json::Null),
    })
}

/// One policy's recorded identity: whether it was active, and the version and
/// content digest when it was. An absent policy carries nulls, so a reviewer
/// can distinguish "no policy" from "identity missing".
fn policy_identity_json(identity: PolicyIdentity) -> Json {
    match identity {
        PolicyIdentity::Configured(Some((version, sha256))) => json!({
            "status": "configured",
            "version": version,
            "sha256": sha256,
        }),
        PolicyIdentity::Configured(None) => json!({
            "status": "configured",
            "version": Json::Null,
            "sha256": Json::Null,
        }),
        PolicyIdentity::Absent => json!({
            "status": "absent",
            "version": Json::Null,
            "sha256": Json::Null,
        }),
    }
}

/// The bounded durable audit of policy/effect decisions: the most recent
/// decisions, each linked onto a hash chain, with the lifetime total, whether
/// the tail was cut, the head of the chain, and the keyed seal (`audit_mac`)
/// over the record identity, the policy context, the total, the truncation
/// flag and the head. The total comes from the recorder's counter, not the
/// bounded window, so it stays honest even after the window has dropped the
/// prefix. With no key the seal is JSON null and the record is unsealed.
fn decision_audit_json(
    registry: &Registry,
    audit_key: Option<&[u8]>,
    binding: &SealBinding,
) -> (Json, u64, bool, String, Json) {
    // The snapshot and the lifetime total come from one lock acquisition, so
    // the total can never run past the snapshot's own last sequence, even
    // while other threads are still recording. Snapshot order is already
    // sequence order — sequences are assigned under the queue lock, so the
    // queue the snapshot is cloned from is in sequence order, which is the
    // order verification checks — so no re-sort is needed here.
    let (decisions, total) = security::policy_decisions_with_total(registry);
    let start = decisions.len().saturating_sub(MAX_AUDIT_DECISIONS);
    let mut head = audit_genesis();
    let items = decisions[start..]
        .iter()
        .map(|decision| {
            let mut value = serde_json::to_value(decision).unwrap_or(Json::Null);
            head = audit_link(&head, &value);
            value["audit_hash"] = Json::String(head.clone());
            value
        })
        .collect::<Vec<_>>();
    let truncated = total > items.len() as u64;
    let seal = audit_key
        .map(|key| Json::String(audit_seal_hex(key, binding, total, truncated, &head)))
        .unwrap_or(Json::Null);
    (Json::Array(items), total, truncated, head, seal)
}

/// Which key `show-run` verifies the audit seal against.
#[derive(Debug, Clone, Copy)]
pub enum SealKey<'a> {
    /// Verify against this exact key. Tests use a fixed key so the seal check
    /// is deterministic; production code never embeds a key here. A key of
    /// the wrong length is a caller error: verification reports the audit
    /// untrusted instead of silently treating the seal as unchecked.
    Explicit(&'a [u8]),
    /// Verify against the per-user key from its usual location, if one exists.
    /// A missing key is not an error: the audit is shown unsealed instead.
    System,
    /// Never check the seal. The audit is shown unsealed at best.
    Unavailable,
}

impl SealKey<'_> {
    /// Whether this key can never verify anything because it has the wrong
    /// length. A malformed explicit key is reported as untrusted, not as
    /// unsealed: the audit may be fine, but nothing checked it.
    fn is_malformed(&self) -> bool {
        matches!(
            self,
            SealKey::Explicit(key) if key.len() != crate::agent::what_if_key::KEY_BYTES
        )
    }

    /// The key bytes to verify against, or `None` when there is nothing to
    /// check with. Reading the system key never creates one: a missing key
    /// means "cannot verify", not "mint a replacement".
    fn resolve(&self) -> Option<[u8; crate::agent::what_if_key::KEY_BYTES]> {
        match self {
            SealKey::Explicit(key) => {
                let mut fixed = [0u8; crate::agent::what_if_key::KEY_BYTES];
                if key.len() != fixed.len() {
                    return None;
                }
                fixed.copy_from_slice(key);
                Some(fixed)
            }
            SealKey::System => crate::agent::what_if_key::load_existing().ok(),
            SealKey::Unavailable => None,
        }
    }
}

/// What verification of a persisted decision audit concluded. `show-run` is
/// warn-open: every state is presented, and anything short of `Verified`
/// carries a warning plus an `audit_error` in JSON output. Hiding the steps,
/// the result and the policy on tamper would turn `show-run` into an oracle
/// that confirms a record is clean by refusing to show it; showing untrusted
/// data labeled as untrusted keeps the record reviewable.
#[derive(Debug, Clone, PartialEq, Eq)]
enum AuditVerification {
    /// No `decisions` key at all: a record written before the audit existed.
    PreAudit,
    /// Decisions with no chain head: written between the bounded audit and the
    /// chained audit. Shown, but explicitly not verified.
    UnchainedLegacy,
    /// The chain checks, but there is no usable seal: either the record
    /// predates the seal or no key is available to check it with. Shown with
    /// an "unsealed" warning.
    Unsealed {
        approved: usize,
        denied: usize,
        reason: &'static str,
    },
    /// A chain or seal check failed. The audit is shown anyway, labeled
    /// untrusted, with the first failing check as the error.
    Untrusted {
        approved: usize,
        denied: usize,
        error: String,
    },
    /// A chained audit whose links, order, count, truncation flag and keyed
    /// seal all check.
    Verified { approved: usize, denied: usize },
}

impl AuditVerification {
    fn counts(decisions: &[Json]) -> (usize, usize) {
        let mut approved = 0;
        let mut denied = 0;
        for decision in decisions {
            match decision.get("outcome").and_then(Json::as_str) {
                Some("approved") => approved += 1,
                Some("denied") => denied += 1,
                _ => {}
            }
        }
        (approved, denied)
    }

    fn untrusted(decisions: &[Json], error: String) -> Self {
        let (approved, denied) = Self::counts(decisions);
        AuditVerification::Untrusted {
            approved,
            denied,
            error,
        }
    }

    /// The machine-readable failure, if any, for `audit_error` JSON output.
    /// Every unverified state carries one: JSON consumers check
    /// `audit_verified`, and a null `audit_error` next to a false
    /// `audit_verified` would look like a missing field rather than a reason.
    fn error(&self) -> Option<&str> {
        match self {
            AuditVerification::PreAudit => {
                Some("this record predates the policy audit; no allow/deny log was kept")
            }
            AuditVerification::UnchainedLegacy => Some(
                "this decision audit predates chaining; edits after the run are not detectable",
            ),
            AuditVerification::Unsealed { reason, .. } => Some(reason),
            AuditVerification::Untrusted { error, .. } => Some(error),
            AuditVerification::Verified { .. } => None,
        }
    }
}

/// Verify the persisted decision audit in a `run.json` document.
///
/// The checks catch a decision edited in place (link mismatch), a decision
/// removed from the middle (sequence gap), a reordered audit (same sequences,
/// wrong order), a dropped prefix or suffix (first/last sequence against the
/// total), a truncation flag that disagrees with the total, an audit copied
/// from another record or policy (seal binding mismatch), a downgraded audit
/// with its record identity stripped (legacy-weak, never verified), and a
/// seal that does not match under the given key. Nothing here fails the
/// read: a failed check labels the audit untrusted or unsealed and the audit
/// is still shown, so a tampered record stays reviewable instead of hiding
/// its own evidence. Verification covers the policy audit only: the result,
/// steps, trace and blobs are shown as recorded and are never covered by the
/// seal.
///
/// Trust boundary: the chain is unanchored — it lives in the same file it
/// protects — and the seal is keyed under a per-user key that a same-user
/// editor can also read. Together they evidence edits made without recomputing
/// them (mistakes, corruption, naive tampering), not a same-user editor who
/// rewrites the decisions, the total, the head and the seal together
/// (threat-model A4). The seal raises the bar from "recompute hashes" to
/// "hold the key", and it still does not stop the key holder. The
/// whole-record seal (`record_mac`) evidences the same class of edits across
/// the run document, the program copy, the trace and the blobs; a forger
/// holding the key can reseal those too.
fn verify_decision_audit(run: &Json, seal_key: &SealKey) -> AuditVerification {
    let Some(decisions_value) = run.get("decisions") else {
        return AuditVerification::PreAudit;
    };
    let Some(decisions) = decisions_value.as_array() else {
        return AuditVerification::untrusted(
            &[],
            "policy audit is not an array; the record may have been modified after the run"
                .to_owned(),
        );
    };
    let Some(head) = run.get("audit_head").and_then(Json::as_str) else {
        return AuditVerification::UnchainedLegacy;
    };
    let untrusted = |message: String| AuditVerification::untrusted(decisions, message);
    let Some(total) = run.get("decision_count").and_then(Json::as_u64) else {
        return untrusted(
            "policy audit has no decision total; the record may have been modified after the run"
                .to_owned(),
        );
    };
    let Some(truncated) = run.get("decisions_truncated").and_then(Json::as_bool) else {
        return untrusted(
            "policy audit has no truncation flag; the record may have been modified after the run"
                .to_owned(),
        );
    };
    if decisions.len() > MAX_AUDIT_DECISIONS {
        return untrusted(format!(
            "policy audit keeps {} decisions, past the {MAX_AUDIT_DECISIONS}-decision bound; the record may have been modified after the run",
            decisions.len()
        ));
    }
    if truncated != (total > decisions.len() as u64) {
        return untrusted(format!(
            "policy audit truncation flag disagrees with its total ({total}) and kept decisions ({}); the record may have been modified after the run",
            decisions.len()
        ));
    }
    // The chain check below establishes the counts; the seal check after it
    // needs them even when the audit turns out unsealed rather than verified.
    let chained = verify_audit_chain(decisions, head, total);
    let (approved, denied) = AuditVerification::counts(decisions);
    let chain_error = chained.err();
    if let Some(error) = chain_error {
        return AuditVerification::Untrusted {
            approved,
            denied,
            error,
        };
    }
    let stored_seal = run.get("audit_mac").and_then(Json::as_str);
    let Some(stored_seal) = stored_seal else {
        return AuditVerification::Unsealed {
            approved,
            denied,
            reason: "this record carries no audit seal; it predates the seal or was recorded without a key",
        };
    };
    if seal_key.is_malformed() {
        return AuditVerification::untrusted(
            decisions,
            "the explicit audit seal key has the wrong length, so the seal was not checked".into(),
        );
    }
    let Some(key) = seal_key.resolve() else {
        return AuditVerification::Unsealed {
            approved,
            denied,
            reason: "the per-user key is unavailable, so the audit seal was not checked",
        };
    };
    // Records sealed before the record identity bind only the total, the
    // flag and the head: a copied audit still matches under that retired
    // encoding, so it is never reported as verified. Records with an identity
    // bind the record and its policy context too, so a transplant or a
    // policy, program or plan edit breaks the seal. A v2 mismatch is either
    // tampering or a different key (rotation has no key identifier, so the
    // two are indistinguishable here); a legacy mismatch is tampering or a
    // different key under the retired encoding.
    let record_id = run.get("record_id").and_then(Json::as_str);
    let Some(record_id) = record_id else {
        let expected_v1 = audit_seal_hex_v1(&key, total, truncated, head);
        if expected_v1 != stored_seal {
            return AuditVerification::Untrusted {
                approved,
                denied,
                error: "policy audit seal does not match its total, truncation flag and head under the retired v1 encoding; the audit was modified after the run or sealed under a different key"
                    .to_owned(),
            };
        }
        return AuditVerification::Unsealed {
            approved,
            denied,
            reason: "this record uses the retired v1 audit seal without record binding; its audit is shown as recorded but could have been copied from another record — re-record for a verifiable audit",
        };
    };
    let Some(binding) = seal_binding(run, record_id) else {
        return AuditVerification::untrusted(
            decisions,
            "policy audit has no program or policy binding to check its seal against; the record may have been modified after the run".into(),
        );
    };
    let expected = audit_seal_hex(&key, &binding, total, truncated, head);
    if expected != stored_seal {
        return AuditVerification::Untrusted {
            approved,
            denied,
            error: "policy audit seal does not match its record identity, policy context, total, truncation flag and head; the audit was transplanted from another record, modified after the run, or sealed under a different key (key rotation is indistinguishable from tampering)"
                .to_owned(),
        };
    }
    AuditVerification::Verified { approved, denied }
}

/// Check the hash chain, the sequence order and the truncation accounting of
/// an audit whose envelope (total, flag, bound) already parsed. Returns the
/// first failing check as an error string.
fn verify_audit_chain(decisions: &[Json], head: &str, total: u64) -> Result<(), String> {
    if decisions.is_empty() {
        if total != 0 {
            return Err(format!(
                "policy audit kept no decisions but claims a total of {total}; the record may have been modified after the run"
            ));
        }
        if head != audit_genesis() {
            return Err(
                "policy audit head does not match an empty audit; the record may have been modified after the run"
                    .to_owned(),
            );
        }
        return Ok(());
    }
    let sequences = decisions
        .iter()
        .map(|decision| decision.get("sequence").and_then(Json::as_u64))
        .collect::<Option<Vec<_>>>();
    let Some(sequences) = sequences else {
        return Err("policy audit has a decision without a sequence number; the record may have been modified after the run".to_owned());
    };
    let first_expected = total
        .checked_sub(decisions.len() as u64)
        .and_then(|first| first.checked_add(1));
    let Some(first_expected) = first_expected else {
        return Err(format!("policy audit total ({total}) is below its kept decisions ({}); the record may have been modified after the run", decisions.len()));
    };
    // Compare against the expected range directly instead of collecting it:
    // a sorted mismatch means a decision is missing, while an in-order
    // mismatch over the same set means the audit was reordered.
    if !sequences.iter().copied().eq(first_expected..=total) {
        let mut ordered = sequences.clone();
        ordered.sort_unstable();
        if !ordered.iter().copied().eq(first_expected..=total) {
            return Err(format!(
                "policy audit sequences run {first_expected}..={total} with a gap; a decision was removed after the run"
            ));
        }
        return Err(
            "policy audit decisions are out of sequence order; the audit was reordered after the run"
                .to_owned(),
        );
    }
    let mut running = audit_genesis();
    for decision in decisions {
        let sequence = decision.get("sequence").and_then(Json::as_u64).unwrap_or(0);
        let Some(stored) = decision.get("audit_hash").and_then(Json::as_str) else {
            return Err(format!("policy audit decision #{sequence} has no chain link; the record may have been modified after the run"));
        };
        running = audit_link(&running, decision);
        if stored != running {
            return Err(format!(
                "policy audit decision #{sequence} does not match its chain link; it was modified after the run"
            ));
        }
    }
    if head != running {
        return Err(
            "policy audit head does not match its decisions; the audit was modified after the run"
                .to_owned(),
        );
    }
    Ok(())
}

/// Whether the data-flow persistence policy lets output with these labels be kept
/// in a record. Output of an applet that receives declared secret environment is
/// never kept, whatever the policy says.
fn persistence_allowed(
    registry: &Registry,
    labels: &SensitivitySet,
    secret_environment: bool,
) -> bool {
    !secret_environment
        && security::authorize_persistence_set(
            registry,
            "workflow.record",
            PersistenceKind::Record,
            labels,
        )
        .is_ok()
}

/// Receives the checkpoint lineage digest of a journal, once the journal is open.
pub type CheckpointSink = Arc<dyn Fn(&str) -> Result<()> + Send + Sync>;

thread_local! {
    static CHECKPOINT_SINK: RefCell<Option<CheckpointSink>> = const { RefCell::new(None) };
}

/// Run `body` with `sink` installed on this thread. A checkpoint journal opened inside
/// `body` hands its lineage digest to `sink` before its run executes. The previous sink
/// is restored when `body` returns or unwinds.
pub fn with_checkpoint_sink<T>(sink: CheckpointSink, body: impl FnOnce() -> T) -> T {
    struct Restore(Option<CheckpointSink>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let previous = self.0.take();
            CHECKPOINT_SINK.with(|slot| *slot.borrow_mut() = previous);
        }
    }
    let previous = CHECKPOINT_SINK.with(|slot| slot.replace(Some(sink)));
    let _restore = Restore(previous);
    body()
}

/// Called by the checkpoint journal after it opens, with its lineage digest.
pub(crate) fn announce_checkpoint_open(digest: &str) -> Result<()> {
    let sink = CHECKPOINT_SINK.with(|slot| slot.borrow().clone());
    match sink {
        Some(sink) => sink(digest),
        None => Ok(()),
    }
}

#[cfg(test)]
thread_local! {
    /// Test seam for #740: the next `sync_completed_record` on this thread fails
    /// at the trace sync, before any finished marker is published.
    static INJECT_TRACE_SYNC_FAILURE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(all(test, unix))]
thread_local! {
    /// Test seam for #740: the next `sync_completed_record` on this thread fails
    /// at the blob directory sync, before any finished marker is published.
    static INJECT_BLOBS_DIR_SYNC_FAILURE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

impl Recorder {
    /// Create the record directory and store the program copy. Fails if the
    /// directory exists and is not empty, so a record is never mixed with another.
    pub fn start(start: RecordStart<'_>) -> Result<Self> {
        if start.program_source.len() > MAX_PROGRAM_BYTES {
            bail!("program is larger than the {MAX_PROGRAM_BYTES}-byte record limit");
        }
        #[cfg(unix)]
        let directory_handle = create_private_directory(start.directory)?;
        #[cfg(not(unix))]
        create_private_directory(start.directory)?;
        // Install all known masks before writing either the source copy or plan.
        let environment = std::env::vars_os().collect::<Vec<_>>();
        security::register_declared_environment_secrets(start.registry, &environment)
            .map_err(|error| anyhow!("registering declared secrets: {error}"))?;
        let redactor = security::secret_redactor(start.registry);
        let program_source = redactor.redact_bytes(start.program_source);
        let inputs = redact_json(&redactor, &start.inputs);
        let mut structural = Vec::new();
        if program_source.as_slice() != start.program_source {
            structural.push("the recorded program source");
        }
        if input_name_redacted(&redactor, &start.inputs) {
            structural.push("an input name");
        }
        let structural_redaction = (!structural.is_empty()).then(|| structural.join(" and "));
        #[cfg(unix)]
        write_private_at(&directory_handle, PROGRAM_FILE, &program_source)?;
        #[cfg(not(unix))]
        write_private(&start.directory.join(PROGRAM_FILE), &program_source)?;
        #[cfg(unix)]
        let trace = BufWriter::new(create_private_at(&directory_handle, TRACE_FILE)?);
        #[cfg(not(unix))]
        let trace = BufWriter::new(create_private(&start.directory.join(TRACE_FILE))?);
        #[cfg(unix)]
        let blobs_handle = create_private_subdirectory(&directory_handle, BLOB_DIR)?;
        #[cfg(not(unix))]
        create_private_directory(&start.directory.join(BLOB_DIR))?;
        let (plan_text, plan_sha256) = prepare_plan(&redactor, start.plan);
        let provenance_manifests = registry_fingerprint(start.registry)?;
        let provenance_cwd = pin_working_directory(start.working_directory);
        // The recorded source hash is captured here, from the redacted bytes
        // just written to `program.program`, and never recomputed: an edit of
        // the on-disk copy mid-run cannot move it.
        let program_sha256 = sha256_hex(&program_source);
        let invocation = invocation_json(
            RecordProvenance {
                capability_policy_path: start.capability_policy_path,
                data_flow_policy_path: start.data_flow_policy_path,
                program_arguments: start.program_arguments,
                allow: start.allow,
                what_if_fingerprint: start.what_if_fingerprint,
            },
            &provenance_cwd,
        );
        // The identity is random per record: uniqueness (not secrecy) is what
        // stops a copied audit from verifying elsewhere.
        let mut id_bytes = [0u8; 16];
        getrandom::fill(&mut id_bytes).context("generating the record identity")?;
        let record_id = security::hex_encode(&id_bytes);
        let recorder = Self {
            #[cfg(not(unix))]
            directory: start.directory.to_path_buf(),
            #[cfg(unix)]
            directory_handle,
            #[cfg(unix)]
            blobs_handle,
            registry: start.registry.clone(),
            audit_key: start.audit_key,
            record_id,
            program_sha256,
            invocation,
            started: Instant::now(),
            started_unix_ms: unix_ms(),
            plan_sha256,
            plan_text,
            inputs,
            structural_redaction,
            declared_secret_names: security::declared_secret_environment_names(start.registry),
            provenance_manifests,
            provenance_cwd,
            resolve_cwd: start.working_directory.to_path_buf(),
            redactor,
            state: Mutex::new(RecorderState {
                loop_limit: None,
                loop_scope: None,
                checkpoint: None,
                checkpoint_directory: None,
                resumed_from_checkpoint: None,
                steps: 0,
                blob_bytes: 0,
                truncated: false,
                trace,
                trace_bytes: 0,
                trace_truncated: false,
                blobs_written: BTreeSet::new(),
                executables: BTreeMap::new(),
                terminal: Vec::new(),
                labels: SensitivitySet::empty(),
                secret_environment: false,
            }),
        };
        recorder.write_run_document(false, None)?;
        Ok(recorder)
    }

    /// Record the execution limit before running so replay can use the same cap.
    pub fn set_loop_budget(
        &self,
        limit: usize,
        scope: crate::runtime::LoopBudgetScope,
    ) -> Result<()> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.loop_limit = Some(limit);
        state.loop_scope = Some(scope);
        self.write_run_document_locked(&mut state, false, None)
    }

    /// Record the lineage digest of the checkpoint this run executes under. Set once the
    /// journal is open, and rewritten into `run.json` the same way as the loop budget.
    /// A run without a checkpoint never calls it, so its header has no such field.
    pub fn set_checkpoint(&self, digest: &str) -> Result<()> {
        if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            bail!("a checkpoint lineage digest is 64 hexadecimal characters");
        }
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.checkpoint = Some(digest.to_owned());
        self.write_run_document_locked(&mut state, false, None)
    }

    /// Record the pinned path of the checkpoint directory this run executes
    /// under (#544). Redacted before storage; omitted when unset so records
    /// without checkpoint metadata keep their exact schema shape.
    pub fn set_checkpoint_directory(&self, directory: &Path) -> Result<()> {
        let pinned = pin_working_directory(directory);
        let redacted = self.redactor.redact_text(&pinned);
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.checkpoint_directory = Some(redacted);
        self.write_run_document_locked(&mut state, false, None)
    }

    /// Mark whether this record resumes an existing checkpoint (#544). Only
    /// written when `true`, so initial and non-checkpointed records keep their
    /// exact schema shape.
    pub fn set_resumed_from_checkpoint(&self, resumed: bool) -> Result<()> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.resumed_from_checkpoint = resumed.then_some(true);
        self.write_run_document_locked(&mut state, false, None)
    }

    /// Write `run.json` for a finished run. Call after the run, whatever its result.
    pub fn finish(&self, summary: &RunSummary) -> Result<()> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.trace.flush()?;
        self.write_run_document_locked(&mut state, true, Some(summary))
    }

    fn write_run_document(&self, finished: bool, summary: Option<&RunSummary>) -> Result<()> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        self.write_run_document_locked(&mut state, finished, summary)
    }

    fn write_run_document_locked(
        &self,
        state: &mut RecorderState,
        finished: bool,
        summary: Option<&RunSummary>,
    ) -> Result<()> {
        let output = if let Some(summary) = summary {
            let output_bytes = self.redactor.redact_bytes(&summary.output);
            let persist =
                persistence_allowed(&self.registry, &state.labels, state.secret_environment);
            self.blob(state, &output_bytes, persist)?
        } else {
            Json::Null
        };
        let terminal = if let Some(summary) = summary {
            let mut raw_terminal = state.terminal.clone();
            raw_terminal.extend_from_slice(&summary.output);
            let bytes = self.redactor.redact_bytes(&raw_terminal);
            let persist =
                persistence_allowed(&self.registry, &state.labels, state.secret_environment);
            self.blob(state, &bytes, persist)?
        } else {
            Json::Null
        };
        let error = summary.and_then(|summary| {
            summary
                .error
                .as_ref()
                .map(|error| self.redactor.redact_text(error))
        });
        // Snapshot after the persistence checks above, so the record's own
        // persistence decisions are part of the audit too.
        let policy = policy_context_json(&self.registry);
        // The program hash is the one captured at record start, never a
        // re-read of the on-disk copy: see `Recorder::start`.
        let binding = SealBinding {
            record_id: self.record_id.as_str(),
            program_sha256: self.program_sha256.as_str(),
            plan_sha256: self.plan_sha256.as_str(),
            policy: &policy,
        };
        let (decisions, decision_count, decisions_truncated, audit_head, audit_mac) =
            decision_audit_json(
                &self.registry,
                self.audit_key.as_ref().map(|key| &key[..]),
                &binding,
            );
        let mut document = json!({
            "protocol": PROTOCOL,
            "finished": finished,
            "record_id": self.record_id,
            "program": {
                "file": PROGRAM_FILE,
                "sha256": self.program_sha256,
            },
            "plan": {
                "sha256": self.plan_sha256,
                "text": self.plan_text,
            },
            "inputs": self.inputs,
            "started_unix_ms": self.started_unix_ms,
            "wall_ms": self.started.elapsed().as_millis() as u64,
            // A step count is only meaningful once the run is done: the
            // recorder publishes `run.json` before and during the run too (so
            // a killed run leaves executable provenance behind), and those
            // interim documents always count zero. Any unfinished document
            // with a nonzero count was therefore edited after the run, and
            // `check_from_record_usable` refuses it.
            "steps": if finished { state.steps } else { 0 },
            "result": {
                "ok": summary.map(|summary| summary.ok),
                "exit_status": summary.and_then(|summary| summary.exit_status),
                "error": error,
                "output": output,
            },
            "terminal": terminal,
            "truncated": state.truncated,
            "policy": policy,
            "invocation": self.invocation,
            "decisions": decisions,
            "decision_count": decision_count,
            "decisions_truncated": decisions_truncated,
            "audit_head": audit_head,
            "audit_mac": audit_mac,
            "audit_seal_version": 2,
            "limits": {
                "loop_iterations_max": state.loop_limit,
                "loop_iterations_scope": state.loop_scope.map(|scope| match scope {
                    crate::runtime::LoopBudgetScope::PerLoop => "per_loop",
                    crate::runtime::LoopBudgetScope::LegacySharedRun => "legacy_shared_run",
                }),
                "blob_bytes_max": MAX_BLOB_BYTES,
                "blob_bytes_used": state.blob_bytes,
                "stderr_tail_bytes": STDERR_TAIL_BYTES,
            },
            "redaction": {
                "declared_secret_names": self.declared_secret_names,
                "structural_redaction": self.structural_redaction,
            },
            "provenance": {
                "manifests_sha256": self.provenance_manifests,
                "cwd": self.provenance_cwd,
                "executables": state.executables,
            },
        });
        // Present only for a checkpointed run, so every other record keeps its exact bytes.
        if let Some(digest) = &state.checkpoint {
            document["checkpoint"] = json!(digest);
        }
        if let Some(directory) = &state.checkpoint_directory {
            document["checkpoint_directory"] = json!(directory);
        }
        if state.resumed_from_checkpoint == Some(true) {
            document["resumed_from_checkpoint"] = json!(true);
        }
        // Seal the whole record after every other field is set: the seal
        // covers the run document itself plus the recorded program copy, the
        // trace and every kept blob, so any post-run edit breaks it.
        let record_mac = self.record_mac_for(state, &document)?;
        document["record_mac"] = record_mac;
        document["record_seal_version"] = json!(RECORD_SEAL_VERSION);
        let text = serde_json::to_string_pretty(&document)?;
        if finished {
            self.sync_completed_record(state)?;
        }
        #[cfg(unix)]
        atomic_write_private_at(&self.directory_handle, RUN_FILE, text.as_bytes())?;
        #[cfg(not(unix))]
        atomic_write_private(&self.directory.join(RUN_FILE), text.as_bytes())?;
        Ok(())
    }

    /// Make the trace and the blob directory entries durable before a finished
    /// `run.json` is published, so a power loss cannot leave the finished
    /// marker ahead of the trace lines and blob names it counts. Each blob file
    /// is already synced when written. On Unix a sync failure is an error, so
    /// the run is not reported as completed. Windows cannot fsync a directory
    /// handle and NTFS journals directory entries, so there only the trace
    /// file is synced.
    fn sync_completed_record(&self, state: &mut RecorderState) -> Result<()> {
        state.trace.flush()?;
        #[cfg(test)]
        {
            if INJECT_TRACE_SYNC_FAILURE.with(|flag| flag.replace(false)) {
                bail!("injected trace sync failure");
            }
        }
        #[cfg(feature = "failpoints")]
        crate::failpoint::hit("record.finish.trace_sync").context("syncing record trace")?;
        state
            .trace
            .get_ref()
            .sync_all()
            .context("syncing record trace")?;
        #[cfg(unix)]
        {
            #[cfg(test)]
            {
                if INJECT_BLOBS_DIR_SYNC_FAILURE.with(|flag| flag.replace(false)) {
                    bail!("injected blob directory sync failure");
                }
            }
            #[cfg(feature = "failpoints")]
            crate::failpoint::hit("record.finish.blobs_dir_sync")
                .context("syncing record blob directory")?;
            self.blobs_handle
                .sync_all()
                .context("syncing record blob directory")?;
        }
        Ok(())
    }

    fn read_program(&self) -> Result<Vec<u8>> {
        #[cfg(unix)]
        {
            read_regular_no_follow_at(&self.directory_handle, PROGRAM_FILE)
                .context("reading recorded program")
        }
        #[cfg(not(unix))]
        {
            fs::read(self.directory.join(PROGRAM_FILE)).context("reading recorded program")
        }
    }

    /// Seal the run document just built: HMAC-SHA256 under the per-user key
    /// over the canonical document plus the live program, trace and blob
    /// bytes. With no key the seal is JSON null and the record is unsealed.
    /// A same-user holder of the key can recompute this seal over rewritten
    /// files, so it evidences edits made without the key, not a forger with
    /// key access.
    fn record_mac_for(&self, state: &mut RecorderState, document: &Json) -> Result<Json> {
        let Some(key) = self.audit_key.as_ref().map(|key| &key[..]) else {
            return Ok(Json::Null);
        };
        let mut bare = document.clone();
        if let Some(fields) = bare.as_object_mut() {
            fields.remove("record_mac");
            fields.remove("record_seal_version");
        }
        // Flush the trace before hashing what is on disk: the seal must bind
        // the bytes a later read sees, not what is still buffered.
        state.trace.flush()?;
        let program_bytes = self.read_program()?;
        let trace_bytes = self.read_trace_bytes()?;
        let blobs = self.read_sealed_blobs(state)?;
        Ok(Json::String(record_seal_hex(
            key,
            &canonical_json(&bare),
            &program_bytes,
            &trace_bytes,
            &blobs,
        )))
    }

    fn read_trace_bytes(&self) -> Result<Vec<u8>> {
        #[cfg(unix)]
        {
            read_regular_no_follow_at(&self.directory_handle, TRACE_FILE)
                .context("reading recorded trace")
        }
        #[cfg(not(unix))]
        {
            read_regular_no_follow(&self.directory.join(TRACE_FILE))
                .context("reading recorded trace")
        }
    }

    /// The blobs the seal binds, in name order: every blob stored so far with
    /// its current bytes, named as the trace and run document reference them
    /// (`blobs/<sha256>`). An added, removed or rewritten blob changes this
    /// list and breaks the seal.
    fn read_sealed_blobs(&self, state: &RecorderState) -> Result<Vec<(String, Vec<u8>)>> {
        let mut blobs = Vec::new();
        for name in &state.blobs_written {
            #[cfg(unix)]
            let bytes = read_regular_no_follow_at(&self.blobs_handle, name)
                .with_context(|| format!("reading recorded blob {name}"))?;
            #[cfg(not(unix))]
            let bytes = read_regular_no_follow(&self.directory.join(BLOB_DIR).join(name))
                .with_context(|| format!("reading recorded blob {name}"))?;
            blobs.push((format!("{BLOB_DIR}/{name}"), bytes));
        }
        Ok(blobs)
    }

    /// Store bytes as a content-addressed blob and describe them. `bytes` must
    /// already be redacted, so the hash is of the stored content. When persistence is
    /// not allowed, only the count is kept: no bytes and no hash, since a hash of
    /// withheld content would confirm guesses about it. Past the budget, the
    /// description keeps the hash and count but names no blob.
    fn blob(&self, state: &mut RecorderState, bytes: &[u8], persist: bool) -> Result<Json> {
        if !persist {
            return Ok(json!({
                "bytes": bytes.len(),
                "blob": null,
                "withheld": "policy",
                "truncated": false,
            }));
        }
        let hash = sha256_hex(bytes);
        // A blob already stored under this hash adds no bytes, so it is always
        // referenced; only new unique data is charged against the budget.
        let already_stored = state.blobs_written.contains(&hash);
        let within_budget = state.blob_bytes.saturating_add(bytes.len()) <= MAX_BLOB_BYTES;
        if !already_stored && !within_budget {
            state.truncated = true;
            return Ok(json!({
                "bytes": bytes.len(),
                "sha256": hash,
                "blob": null,
                "truncated": true,
            }));
        }
        if state.blobs_written.insert(hash.clone()) {
            #[cfg(unix)]
            write_private_at(&self.blobs_handle, &hash, bytes)?;
            #[cfg(not(unix))]
            write_private(&self.directory.join(BLOB_DIR).join(&hash), bytes)?;
            state.blob_bytes += bytes.len();
        }
        Ok(json!({
            "bytes": bytes.len(),
            "sha256": hash,
            "blob": format!("{BLOB_DIR}/{hash}"),
            "truncated": false,
        }))
    }
}

impl Observer for Recorder {
    fn replay(&self, _request: &StepRequest) -> Result<Option<StepResult>> {
        Ok(None)
    }

    fn input_key_policy(&self) -> InputKeyPolicy {
        InputKeyPolicy::CreateIfMissing
    }

    fn finished(&self, request: &StepRequest, wall: Duration, result: &StepResult) -> Result<()> {
        // Redact each buffer in full before it is hashed, tailed or stored.
        let stdout = self.redactor.redact_bytes(&result.stdout);
        let stderr = self.redactor.redact_bytes(&result.stderr);
        let argv = request
            .argv
            .iter()
            .map(|argv| {
                argv.iter()
                    .map(|argument| self.redactor.redact_text(argument))
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let was_truncated = state.truncated;
        let index = state.steps;
        state.steps += 1;
        state.labels.extend(&result.sensitivity);
        state.secret_environment |= result.secret_environment;
        // Pin the identity of every newly seen executable now, and publish it
        // with the next run document below. A run killed after this step then
        // still pins the binaries its trace already holds.
        let mut publish = false;
        for binary in &request.binaries {
            if !state.executables.contains_key(binary) {
                let identity = executable_identity(binary, &self.resolve_cwd);
                state.executables.insert(binary.clone(), identity);
                publish = true;
            }
        }
        if state.trace_truncated || state.trace_bytes >= MAX_TRACE_BYTES {
            state.trace_truncated = true;
            state.truncated = true;
            // A run killed after outgrowing its bounds must refuse repair and
            // resume: publish the truncation now so the stale interim document
            // cannot pass as a clean interruption.
            if !was_truncated || publish {
                self.write_run_document_locked(&mut state, false, None)?;
            }
            return Ok(());
        }
        let persist = persistence_allowed(
            &self.registry,
            &result.sensitivity,
            result.secret_environment,
        );
        let stdout = self.blob(&mut state, &stdout, persist)?;
        let stderr_tail = if persist {
            String::from_utf8_lossy(&tail(&stderr, STDERR_TAIL_BYTES)).into_owned()
        } else {
            String::new()
        };
        let stderr = self.blob(&mut state, &stderr, persist)?;
        let outcome = match &result.outcome {
            Some(outcome) => json!({
                "name": outcome.name,
                "kind": serde_json::to_value(outcome.kind)?,
                "certainty": serde_json::to_value(outcome.effect_certainty)?,
            }),
            None => Json::Null,
        };
        let entry = json!({
            "event": "step",
            "id": crate::runtime::current_step_id().map(|id| id.to_string()),
            "index": index,
            "t_ms": self.started.elapsed().as_millis() as u64,
            "line": request.line,
            "applets": request.applets,
            "binaries": request.binaries,
            "argv": argv,
            "input_digest": request.input_digest,
            "status": result.status,
            "signal": result.signal,
            "stages": result.stages.as_deref().map(stages_to_json),
            "failed_stage": result.failed_stage,
            "outcome": outcome,
            "failed": result.failed,
            "wall_us": wall.as_micros() as u64,
            "stdout": stdout,
            "stderr": {
                "bytes": stderr["bytes"],
                "sha256": stderr["sha256"],
                "blob": stderr["blob"],
                "truncated": stderr["truncated"],
                "withheld": stderr.get("withheld").cloned().unwrap_or(Json::Null),
                "tail": stderr_tail,
            },
        });
        let line = serde_json::to_vec(&entry)?;
        let line_len = line.len().saturating_add(1);
        if state.trace_bytes.saturating_add(line_len) <= MAX_TRACE_BYTES {
            let mut line = line;
            line.push(b'\n');
            state.trace.write_all(&line)?;
            state.trace_bytes += line_len;
            state.trace.flush()?;
        } else {
            state.trace_truncated = true;
            state.truncated = true;
        }
        if let Some(mut event) =
            model_decision_for_step(&request.applets, &request.argv, &result.stdout)
        {
            if event.get("applet").is_some() {
                event["latency_ms"] = json!(wall.as_millis() as u64);
            }
            self.append_model_decision_locked(&mut state, &event)?;
        }
        // Publish newly pinned executables — and a freshly hit size bound — so
        // a run killed after this step still pins what it ran and cannot pass
        // a truncated trace as a clean interruption. Steady-state steps write
        // nothing beyond the trace line.
        if publish || (!was_truncated && state.truncated) {
            self.write_run_document_locked(&mut state, false, None)?;
        }
        Ok(())
    }

    fn suppresses_writes(&self, _line: usize) -> bool {
        false
    }

    fn terminal_output(&self, bytes: &[u8]) {
        // Kept raw here and redacted as a whole in `finish`.
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.terminal.len().saturating_add(bytes.len()) <= MAX_BLOB_BYTES {
            state.terminal.extend_from_slice(bytes);
        } else {
            state.truncated = true;
        }
    }
}

/// A recorded applet group, as read back from `trace.jsonl`.
#[derive(Debug, Clone)]
pub struct StoredStep {
    pub index: usize,
    pub line: usize,
    pub applets: Vec<String>,
    pub binaries: Vec<String>,
    pub argv: Vec<Vec<String>>,
    /// Keyed digest of the group's input, `<key check>:<digest>`. `None` for records
    /// written before input digests, and for groups whose input was not in memory.
    pub input_digest: Option<String>,
    pub status: Option<i32>,
    /// The signal that ended the failing stage. `None` for exits, and for records
    /// written before signals were kept, which read as not recorded.
    pub signal: Option<i32>,
    /// Per-stage results in pipeline order. `None` for records written before stage
    /// metadata, which read as not recorded.
    pub stages: Option<Vec<RecordedStage>>,
    /// Index of the failing stage within the group. `None` when nothing failed or the
    /// record does not say.
    pub failed_stage: Option<usize>,
    pub outcome: Option<Json>,
    /// The group ended as a typed failure, which stops the program unless caught.
    pub failed: bool,
    pub wall_us: u64,
    pub stdout: Json,
    pub stderr: Json,
}

/// A record directory opened for reading.
pub struct StoredRecord {
    pub directory: PathBuf,
    program_directory: PathBuf,
    #[cfg(unix)]
    _directory_handle: File,
    #[cfg(unix)]
    blobs_handle: Option<File>,
    pub run: Json,
    pub steps: Vec<StoredStep>,
    /// The trace ended mid-line: the run died while a step line was being
    /// written, so the last step may have run without being recorded.
    /// Repair and resume refuse such records; `show-run` still opens them.
    pub torn_trace: bool,
    /// A finished, untruncated run whose trace holds a different number of
    /// steps than `run.steps`. Such a record lost trace data after its final
    /// marker was published, so its completed prefix is unproven. `show-run`
    /// still opens it; repair and resume refuse it.
    pub trace_count_mismatch: bool,
    /// The `model_decision` events in the trace, in order, as written. They are
    /// not steps: they never count toward `steps` or the step-count checks.
    pub model_decisions: Vec<Json>,
}

/// Refuse a repair or resume from a record that cannot prove its completed
/// prefix. A truncated record (`run.truncated`, or a finished run whose trace
/// holds fewer steps than `run.steps`) silently shortens the prefix and would
/// re-run completed effects. An unfinished record with a nonzero `run.steps`
/// is refused for the same reason: the recorder only writes a step count when
/// a run finishes, so the count is stale evidence of editing after the run
/// (usually a finished record flipped to unfinished alongside deleted trace
/// lines). A torn trace (the run died mid-line) may have a completed step
/// with no trace entry at all. A record whose manifest, executable, or
/// working-directory provenance no longer matches resolves applets, files and
/// executables differently than the recorded run did, so replaying its blobs
/// would answer a different program. Records without provenance predate it and
/// are refused with a re-record hint. An executable larger than the
/// 64 MiB identity limit is refused on either side of the comparison — even
/// when the recorded and current markers are equal — because equal lengths
/// do not prove equal bytes. A sealed record whose record seal does not
/// verify was modified after the run and is refused last, after the older
/// specific checks, so those keep their precise errors.
///
/// What this still does not cover: a same-user editor holding the per-user
/// key can rewrite the record files and reseal them; a seal stripped from
/// the document reads as a pre-seal legacy record and keeps only the older
/// checks; key rotation is indistinguishable from tampering. Only reuse
/// records written on this machine by a run you trust, from a directory
/// only you can write.
/// Refuse replay of a record whose structural text was redacted. The
/// stored bytes stay redacted (a matching secret is never written back),
/// so replaying would parse altered source or bind inputs under altered
/// names. Records written before the flag are also refused when an
/// input name carries the redaction marker, which no input identifier
/// can contain.
pub fn check_replayable_after_redaction(record: &StoredRecord) -> Result<()> {
    let flagged = &record.run["redaction"]["structural_redaction"];
    let marker_name = record.run["inputs"]
        .as_object()
        .is_some_and(|fields| fields.keys().any(|key| key.contains("[REDACTED]")));
    if flagged.is_null() && !marker_name {
        return Ok(());
    }
    let what = flagged.as_str().unwrap_or("an input name");
    bail!(
        "the record {} cannot be replayed: redaction changed {what}, so replay would run a different program than the recorded one; re-record with a secret that does not match an input name or program text",
        record.directory.display()
    )
}

pub fn check_from_record_usable(
    record: &StoredRecord,
    registry: &Registry,
    working_directory: &Path,
) -> Result<()> {
    check_from_record_usable_with_key(record, registry, working_directory, &SealKey::System)
}

/// [`check_from_record_usable`] with an explicit seal key. Unit and
/// integration tests pass [`SealKey::Explicit`] so the seal check does not
/// depend on ambient user state; reuse gates pass [`SealKey::System`].
pub fn check_from_record_usable_with_key(
    record: &StoredRecord,
    registry: &Registry,
    working_directory: &Path,
    seal_key: &SealKey,
) -> Result<()> {
    check_replayable_after_redaction(record)?;
    // The program copy is content-addressed by run.json: a record whose
    // copy no longer matches its hash was edited after the run, so its
    // line numbers no longer bound any program. Records written before
    // the hash was kept have no expected value and skip the check. This
    // refusal lives here rather than in `StoredRecord::open` so warn-open
    // `show-run` can still present an edited record as untrusted.
    if let Some(expected) = record.run["program"]["sha256"].as_str() {
        let program_bytes = record.program_source()?;
        if sha256_hex(&program_bytes) != expected {
            bail!(
                "the record {} program copy does not match its recorded hash; the record was edited after the run",
                record.directory.display()
            );
        }
    }
    if record.run["truncated"].as_bool().unwrap_or(false) {
        bail!(
            "the record {} is truncated: it kept hashes but not bytes for some steps, so the completed prefix cannot be replayed; re-run the repaired program without --from-record",
            record.directory.display()
        );
    }
    if record.torn_trace {
        bail!(
            "the record {} ends mid-line: the run died while writing the trace, so a completed step may have no entry; re-run the repaired program without --from-record",
            record.directory.display()
        );
    }
    if record.run["finished"].as_bool() == Some(true)
        && record.run["steps"].as_u64() != Some(record.steps.len() as u64)
    {
        bail!(
            "the record {} trace holds {} steps but run.json counts {}; the trace is incomplete, so the completed prefix cannot be trusted; re-run the repaired program without --from-record",
            record.directory.display(),
            record.steps.len(),
            record.run["steps"]
        );
    }
    if record.run["finished"].as_bool() != Some(true) {
        bail!(
            "the record {} claims an unfinished run but counts {} steps; the recorder only writes a step count when a run finishes, so this record was edited after the run and its completed prefix cannot be trusted; re-run the repaired program without --from-record",
            record.directory.display(),
            record.run["steps"]
        );
    }
    let Some(expected_manifests) = record.run["provenance"]["manifests_sha256"].as_str() else {
        bail!(
            "the record {} has no manifest provenance; re-record it with this build, then repair and resume from the new record",
            record.directory.display()
        );
    };
    let actual_manifests = registry_fingerprint(registry)?;
    if actual_manifests != expected_manifests {
        bail!(
            "the applet manifests changed since the record {} was written; replaying its blobs would answer a different program; re-record, then repair and resume from the new record",
            record.directory.display()
        );
    }
    if let Some(recorded_cwd) = record.run["provenance"]["cwd"].as_str() {
        if !recorded_cwd.is_empty() {
            let current = std::fs::canonicalize(working_directory)
                .unwrap_or_else(|_| working_directory.to_path_buf())
                .to_string_lossy()
                .into_owned();
            let canonical_recorded = std::fs::canonicalize(recorded_cwd)
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_else(|_| recorded_cwd.to_owned());
            if current != recorded_cwd && current != canonical_recorded {
                bail!(
                    "the record {} was taken in a different working directory; replaying its blobs would resolve files and executables differently; re-record there or move the work back",
                    record.directory.display()
                );
            }
        }
    }
    let Some(recorded_executables) = record.run["provenance"]["executables"].as_object() else {
        bail!(
            "the record {} has no executable provenance; re-record it with this build, then repair and resume from the new record",
            record.directory.display()
        );
    };
    for (binary, expected) in recorded_executables {
        let Some(expected) = expected.as_str() else {
            bail!(
                "the record {} pins executable {binary:?} to no identity; the record was edited after the run; re-record it, then repair and resume from the new record",
                record.directory.display()
            );
        };
        // Length-only markers never prove the bytes: two different files of
        // the same length share one `oversize:<bytes>` marker, so even equal
        // markers refuse. Re-recording cannot help (the same large file would
        // pin the same untrusted marker), so resume the repaired program
        // without `--from-record` instead.
        let actual = executable_identity(binary, working_directory);
        if !executable_identity_proves_bytes(expected) || !executable_identity_proves_bytes(&actual)
        {
            bail!(
                "the executable for {binary:?} is larger than the {MAX_EXECUTABLE_BYTES}-byte record identity limit, so the record {} cannot prove its bytes; re-run the repaired program without --from-record",
                record.directory.display()
            );
        }
        if actual != expected {
            bail!(
                "the executable for {binary:?} changed since the record {} was written; replaying its blobs would answer a different program; re-record, then repair and resume from the new record",
                record.directory.display()
            );
        }
    }
    // Last, after the older specific checks: a sealed record edited after
    // the run in a way those checks cannot see is refused here instead.
    check_record_seal_with_key(record, seal_key)?;
    Ok(())
}

impl StoredRecord {
    pub fn open(directory: &Path) -> Result<Self> {
        #[cfg(unix)]
        let (directory_handle, program_directory) =
            crate::runtime::checkpoint::open_pinned_directory_with_path(directory)?;
        #[cfg(not(unix))]
        let program_directory = fs::canonicalize(directory)
            .with_context(|| format!("resolving record directory {}", directory.display()))?;
        #[cfg(unix)]
        let blobs_handle = match open_private_subdirectory(&directory_handle, BLOB_DIR) {
            Ok(handle) => Some(handle),
            Err(error)
                if error.chain().any(|cause| {
                    cause
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
                }) =>
            {
                None
            }
            Err(error) => return Err(error),
        };
        #[cfg(unix)]
        let run_bytes = read_regular_no_follow_at(&directory_handle, RUN_FILE)
            .with_context(|| format!("{} is not a run record", directory.display()))?;
        #[cfg(not(unix))]
        let run_bytes = read_regular_no_follow(&directory.join(RUN_FILE))
            .with_context(|| format!("{} is not a run record", directory.display()))?;
        let run: Json = serde_json::from_slice(&run_bytes).context("run.json is not valid JSON")?;
        if run["protocol"] != PROTOCOL {
            bail!("unsupported record protocol {}", run["protocol"]);
        }
        #[cfg(unix)]
        let trace_bytes = read_regular_no_follow_at(&directory_handle, TRACE_FILE)
            .context("reading trace.jsonl")?;
        #[cfg(not(unix))]
        let trace_bytes =
            read_regular_no_follow(&directory.join(TRACE_FILE)).context("reading trace.jsonl")?;
        let trace = String::from_utf8(trace_bytes).context("reading trace.jsonl")?;
        let trace_line_count = trace.lines().count();
        let has_torn_final_line = run["finished"] == false && !trace.ends_with('\n');
        let mut steps = Vec::new();
        let mut model_decisions = Vec::new();
        let mut torn_trace = false;
        for (number, line) in trace.lines().enumerate() {
            if line.len() > MAX_TRACE_BYTES {
                bail!(
                    "trace.jsonl line {} exceeds the {MAX_TRACE_BYTES}-byte record trace limit",
                    number + 1
                );
            }
            let value: Json = match serde_json::from_str(line) {
                Ok(value) => value,
                Err(_) if number + 1 == trace_line_count && has_torn_final_line => {
                    // The run died mid-line: a completed step may have no trace
                    // entry. The prefix is unprovable, so repair and resume
                    // refuse this record while `show-run` still opens it.
                    torn_trace = true;
                    break;
                }
                Err(error) => {
                    return Err(error).with_context(|| format!("trace.jsonl line {}", number + 1));
                }
            };
            if value["event"] == MODEL_DECISION_EVENT {
                model_decisions.push(value);
                continue;
            }
            if value["event"] != "step" {
                continue;
            }
            // Validate the descriptor shapes before cloning them into the
            // retained step: a size-compliant trace can otherwise put a
            // densely packed JSON tree where the writer only ever emits a
            // small scalar descriptor, amplifying allocation on open.
            steps.push(stored_step(&value, number + 1)?);
        }
        // `run.steps` is kept exactly as written: the recorder only writes a
        // step count when a run finishes, so an unfinished document with a
        // nonzero count is stale evidence of editing after the run (usually a
        // finished record flipped to unfinished alongside deleted trace
        // lines). Normalizing the count here would destroy that evidence and
        // let the forgery pass as an interruption, so repair and resume check
        // the written value instead.
        // The program copy is not hash-checked here: `show-run` is warn-open
        // and must still present an edited record (labeled untrusted), while
        // repair and resume refuse it in `check_from_record_usable`.
        // A finished, untruncated run must hold exactly the steps it counts.
        // A truncated record keeps no trace line for steps past its bounds,
        // so it is excluded here and refused by its own check.
        let trace_count_mismatch = run["finished"].as_bool() == Some(true)
            && !run["truncated"].as_bool().unwrap_or(false)
            && run["steps"].as_u64() != Some(steps.len() as u64);
        Ok(Self {
            directory: directory.to_path_buf(),
            program_directory,
            #[cfg(unix)]
            _directory_handle: directory_handle,
            #[cfg(unix)]
            blobs_handle,
            run,
            steps,
            torn_trace,
            trace_count_mismatch,
            model_decisions,
        })
    }

    /// Read the `model_decision` events in the trace, in order, as written
    /// (#373). They are not steps: they never count toward `steps` or the
    /// step-count checks.
    pub fn model_decision_events(&self) -> Result<Vec<Json>> {
        self.trace_events_of_kind(MODEL_DECISION_EVENT)
    }

    /// Read the `log` events in the trace, in order, as written. They are not
    /// steps: they never count toward `steps` or the step-count checks.
    pub fn log_events(&self) -> Result<Vec<Json>> {
        self.trace_events_of_kind(LOG_EVENT)
    }

    /// Read the `resolution` events in the trace, in order, as written (#536).
    /// They are not steps: they never count toward `steps` or the step-count
    /// checks.
    pub fn resolution_events(&self) -> Result<Vec<Json>> {
        self.trace_events_of_kind(RESOLUTION_EVENT)
    }

    /// Read the `checkpoint_reused` events in the trace, in order, as written
    /// (#544). They are not steps: they never count toward `steps` or the
    /// step-count checks.
    pub fn checkpoint_reused_events(&self) -> Result<Vec<Json>> {
        self.trace_events_of_kind(CHECKPOINT_REUSED_EVENT)
    }

    /// Read the `control_session` events in the trace, in order, as written
    /// (#544). They are not steps: they never count toward `steps` or the
    /// step-count checks.
    pub fn control_session_events(&self) -> Result<Vec<Json>> {
        self.trace_events_of_kind(CONTROL_SESSION_EVENT)
    }

    fn trace_events_of_kind(&self, kind: &str) -> Result<Vec<Json>> {
        #[cfg(unix)]
        let trace_bytes = read_regular_no_follow_at(&self._directory_handle, TRACE_FILE)
            .context("reading trace.jsonl")?;
        #[cfg(not(unix))]
        let trace_bytes = read_regular_no_follow(&self.directory.join(TRACE_FILE))
            .context("reading trace.jsonl")?;
        let trace = String::from_utf8(trace_bytes).context("reading trace.jsonl")?;
        let trace_line_count = trace.lines().count();
        let has_torn_final_line = self.run["finished"] == false && !trace.ends_with('\n');
        let mut events = Vec::new();
        for (number, line) in trace.lines().enumerate() {
            if line.len() > MAX_TRACE_BYTES {
                bail!(
                    "trace.jsonl line {} exceeds the {MAX_TRACE_BYTES}-byte record trace limit",
                    number + 1
                );
            }
            let value: Json = match serde_json::from_str(line) {
                Ok(value) => value,
                Err(_) if number + 1 == trace_line_count && has_torn_final_line => break,
                Err(error) => {
                    return Err(error).with_context(|| format!("trace.jsonl line {}", number + 1));
                }
            };
            if value["event"] == kind {
                events.push(value);
            }
        }
        Ok(events)
    }

    /// Return the canonical source identity captured when this record directory
    /// was opened. The path is for parsing and location defaults; source bytes are
    /// always read through the retained directory handle on Unix.
    pub fn program_path(&self) -> PathBuf {
        self.program_directory.join(PROGRAM_FILE)
    }

    /// Read the stored program from the directory handle retained by this record.
    pub fn program_source(&self) -> Result<Vec<u8>> {
        #[cfg(unix)]
        {
            read_regular_no_follow_at(&self._directory_handle, PROGRAM_FILE)
                .context("reading recorded program")
        }
        #[cfg(not(unix))]
        {
            read_regular_no_follow(&self.directory.join(PROGRAM_FILE))
                .context("reading recorded program")
        }
    }

    /// Verify the whole-record seal against the files on disk: the recorded
    /// program copy, the trace bytes, and every kept blob. Warn-open callers
    /// (`show-run`) present every state; reuse gates refuse anything short
    /// of verified (see `check_record_seal_for_reuse`).
    pub(crate) fn record_integrity(&self, seal_key: &SealKey) -> RecordVerification {
        if self.run.get("record_mac").is_none() {
            return RecordVerification::Legacy;
        }
        let program_bytes = match self.program_source() {
            Ok(bytes) => bytes,
            Err(error) => {
                return RecordVerification::Untrusted {
                    error: format!(
                        "the record program copy cannot be read ({error:#}); the record was modified after the run"
                    ),
                };
            }
        };
        let trace_bytes = match self.trace_bytes() {
            Ok(bytes) => bytes,
            Err(error) => {
                return RecordVerification::Untrusted {
                    error: format!(
                        "the record trace cannot be read ({error:#}); the record was modified after the run"
                    ),
                };
            }
        };
        let mut blobs = Vec::new();
        for (name, descriptor) in self.sealed_blob_descriptors() {
            match self.blob(&descriptor) {
                Ok(bytes) => blobs.push((name, bytes)),
                Err(error) => {
                    return RecordVerification::Untrusted {
                        error: format!(
                            "recorded blob {name} cannot be read ({error:#}); the record was modified after the run"
                        ),
                    };
                }
            }
        }
        verify_record_seal(&self.run, &program_bytes, &trace_bytes, &blobs, seal_key)
    }

    fn trace_bytes(&self) -> Result<Vec<u8>> {
        #[cfg(unix)]
        {
            read_regular_no_follow_at(&self._directory_handle, TRACE_FILE)
                .context("reading recorded trace")
        }
        #[cfg(not(unix))]
        {
            read_regular_no_follow(&self.directory.join(TRACE_FILE))
                .context("reading recorded trace")
        }
    }

    /// Blobs the record seal binds, mapped from name (`blobs/<sha256>`) to the
    /// first stored descriptor referencing that blob, in name order. Withheld
    /// and truncated outputs keep no blob and are skipped. An unreferenced file
    /// is inert — nothing reads it — so only referenced blobs are bound.
    fn sealed_blob_descriptors(&self) -> BTreeMap<String, Json> {
        let mut blobs = BTreeMap::new();
        let mut descriptors = Vec::with_capacity(self.steps.len() * 2 + 2);
        for step in &self.steps {
            descriptors.push(&step.stdout);
            descriptors.push(&step.stderr);
        }
        descriptors.push(&self.run["result"]["output"]);
        descriptors.push(&self.run["terminal"]);
        for descriptor in descriptors {
            if let Some(name) = descriptor.get("blob").and_then(Json::as_str) {
                blobs
                    .entry(name.to_owned())
                    .or_insert_with(|| descriptor.clone());
            }
        }
        blobs
    }

    /// Read a stored blob and check its hash. A missing or truncated blob is an error.
    pub fn blob(&self, description: &Json) -> Result<Vec<u8>> {
        let Some(name) = description["blob"].as_str() else {
            if description["withheld"] == "policy" {
                bail!(
                    "this output was withheld from the record by the data-flow persistence policy"
                );
            }
            bail!("the record kept no bytes for this output (the record was truncated)");
        };
        let expected = description["sha256"].as_str().unwrap_or_default();
        // The name comes from record JSON, which may have been edited. Only the writer's
        // own `blobs/<sha256>` names are read, so no path can leave the record.
        #[cfg(unix)]
        let Some(blob_name) = validated_blob_digest(name) else {
            bail!("recorded blob name {name:?} is not a blob of this record");
        };
        #[cfg(not(unix))]
        if validated_blob_digest(name).is_none() {
            bail!("recorded blob name {name:?} is not a blob of this record");
        }
        #[cfg(unix)]
        let blobs_handle = self
            .blobs_handle
            .as_ref()
            .context("record blob directory is missing")?;
        #[cfg(unix)]
        let bytes = read_regular_no_follow_at(blobs_handle, blob_name)
            .with_context(|| format!("reading recorded blob {name}"))?;
        #[cfg(not(unix))]
        let bytes = read_regular_no_follow(&self.directory.join(name))
            .with_context(|| format!("reading recorded blob {name}"))?;
        if sha256_hex(&bytes) != expected {
            bail!("recorded blob {name} does not match its hash");
        }
        Ok(bytes)
    }
}

/// Validate a trace `stdout`/`stderr` value against the blob-descriptor
/// shape the recorder writes, and only then clone it for retention. A
/// missing descriptor (older or hand-written traces) stays `Null`. Every
/// present field must be the scalar the writer emits, and a declared
/// `bytes` size past [`MAX_BLOB_BYTES`] is refused, so the retained value
/// is always a small bounded object rather than an arbitrary JSON tree.
/// One recorded applet group from its trace line (`line_number` is 1-based, for
/// errors). The signal, failed-stage and stage keys were added later: a line that
/// lacks them reads as not recorded, which replay reports rather than guessing.
fn stored_step(value: &Json, line_number: usize) -> Result<StoredStep> {
    let stdout = bounded_blob_descriptor(&value["stdout"], "stdout", line_number)?;
    let stderr = bounded_blob_descriptor(&value["stderr"], "stderr", line_number)?;
    Ok(StoredStep {
        index: value["index"].as_u64().unwrap_or(0) as usize,
        line: value["line"].as_u64().unwrap_or(0) as usize,
        applets: strings(&value["applets"]),
        binaries: strings(&value["binaries"]),
        argv: value["argv"]
            .as_array()
            .map(|items| items.iter().map(strings).collect())
            .unwrap_or_default(),
        input_digest: value["input_digest"].as_str().map(str::to_owned),
        status: value["status"].as_i64().map(|code| code as i32),
        signal: value["signal"].as_i64().map(|signal| signal as i32),
        stages: stages_from_json(&value["stages"]),
        failed_stage: value["failed_stage"].as_u64().map(|index| index as usize),
        outcome: (!value["outcome"].is_null()).then(|| value["outcome"].clone()),
        wall_us: value["wall_us"].as_u64().unwrap_or(0),
        stdout,
        stderr,
        failed: value["failed"].as_bool().unwrap_or(false),
    })
}

fn bounded_blob_descriptor(value: &Json, field: &str, line_number: usize) -> Result<Json> {
    if value.is_null() {
        return Ok(Json::Null);
    }
    let Some(fields) = value.as_object() else {
        bail!("trace.jsonl line {line_number}: {field} is not a blob descriptor");
    };
    for (key, item) in fields {
        let valid = match key.as_str() {
            "bytes" => match item.as_u64() {
                Some(bytes) if bytes > MAX_BLOB_BYTES as u64 => {
                    bail!(
                        "trace.jsonl line {line_number}: {field} declares {bytes} bytes, which exceeds the {MAX_BLOB_BYTES}-byte record blob limit"
                    );
                }
                Some(_) => true,
                None => item.is_null(),
            },
            "sha256" => {
                item.is_null()
                    || item.as_str().is_some_and(|digest| {
                        digest.len() == 64
                            && digest
                                .bytes()
                                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                    })
            }
            "blob" => item.is_null() || item.as_str().is_some_and(valid_blob_name),
            "truncated" => item.is_null() || item.is_boolean(),
            "withheld" | "tail" => item.is_null() || item.is_string(),
            _ => false,
        };
        if !valid {
            bail!(
                "trace.jsonl line {line_number}: {field} is not a blob descriptor (invalid {key:?} field)"
            );
        }
    }
    Ok(value.clone())
}

/// Extract the 64-character lowercase hex digest from a `blobs/<sha256>` name.
fn validated_blob_digest(name: &str) -> Option<&str> {
    name.strip_prefix(BLOB_DIR)
        .and_then(|rest| rest.strip_prefix('/'))
        .filter(|digest| {
            digest.len() == 64
                && digest
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })
}

/// Whether a stored blob name is exactly the writer's `blobs/<64 lowercase hex>` form.
fn valid_blob_name(name: &str) -> bool {
    validated_blob_digest(name).is_some()
}

/// Read a record file without following a link in its final component, and require a
/// regular file. A record is read from its own directory, so a link planted there must
/// not redirect the read elsewhere.
#[cfg(any(not(unix), test))]
fn read_regular_no_follow(path: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // O_NONBLOCK keeps a FIFO from stalling the open; the regular-file check rejects it.
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    #[cfg(windows)]
    if crate::platform::windows::is_reparse(&metadata) {
        return Err(std::io::Error::other(format!(
            "{} is a link, not a record file",
            path.display()
        )));
    }
    if !metadata.is_file() {
        return Err(std::io::Error::other(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    let limit = match path.file_name().and_then(|name| name.to_str()) {
        Some(RUN_FILE) => MAX_RUN_BYTES,
        Some(TRACE_FILE) => MAX_TRACE_BYTES,
        Some(PROGRAM_FILE) => MAX_PROGRAM_BYTES,
        _ => MAX_BLOB_BYTES,
    };
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "{} exceeds the {limit}-byte record file limit",
                path.display()
            ),
        ));
    }
    Ok(bytes)
}

#[cfg(unix)]
fn create_private_at(directory: &File, name: &str) -> Result<File> {
    crate::runtime::checkpoint::open_child_at(
        directory,
        std::ffi::OsStr::new(name),
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
        0o600,
    )
    .with_context(|| format!("creating record file {name}"))
}

#[cfg(unix)]
fn write_private_at(directory: &File, name: &str, bytes: &[u8]) -> Result<()> {
    let mut file = create_private_at(directory, name)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

#[cfg(unix)]
fn create_private_subdirectory(directory: &File, name: &str) -> Result<File> {
    let name_c = std::ffi::CString::new(name.as_bytes())?;
    // SAFETY: directory is a live descriptor and name is a fixed single component.
    if unsafe {
        libc::mkdirat(
            std::os::fd::AsRawFd::as_raw_fd(directory),
            name_c.as_ptr(),
            0o700,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error()).context("creating record blob directory");
    }
    open_private_subdirectory(directory, name)
}

#[cfg(unix)]
fn open_private_subdirectory(directory: &File, name: &str) -> Result<File> {
    crate::runtime::checkpoint::open_child_at(
        directory,
        std::ffi::OsStr::new(name),
        libc::O_RDONLY | libc::O_DIRECTORY,
        0,
    )
    .with_context(|| format!("opening record subdirectory {name}"))
}

#[cfg(unix)]
fn read_regular_no_follow_at(directory: &File, name: &str) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let file = crate::runtime::checkpoint::open_child_at(
        directory,
        std::ffi::OsStr::new(name),
        libc::O_RDONLY | libc::O_NONBLOCK,
        0,
    )?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other(format!(
            "{name} is not a regular record file"
        )));
    }
    let limit = match name {
        RUN_FILE => MAX_RUN_BYTES,
        TRACE_FILE => MAX_TRACE_BYTES,
        PROGRAM_FILE => MAX_PROGRAM_BYTES,
        _ => MAX_BLOB_BYTES,
    };
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{name} exceeds the {limit}-byte record file limit"),
        ));
    }
    Ok(bytes)
}

#[cfg(unix)]
fn atomic_write_private_at(directory: &File, name: &str, bytes: &[u8]) -> Result<()> {
    if bytes.len() > MAX_RUN_BYTES {
        bail!("run.json exceeds the {MAX_RUN_BYTES}-byte record file limit");
    }
    for _ in 0..100 {
        let sequence = RECORD_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temporary = format!(".{name}-{}-{sequence}.tmp", std::process::id());
        let mut file = match create_private_at(directory, &temporary) {
            Ok(file) => file,
            Err(error)
                if error.chain().any(|cause| {
                    cause
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|e| e.kind() == std::io::ErrorKind::AlreadyExists)
                }) =>
            {
                continue;
            }
            Err(error) => return Err(error),
        };
        if let Err(error) = file.write_all(bytes).and_then(|()| file.sync_all()) {
            drop(file);
            crate::runtime::checkpoint::unlink_at(directory, std::ffi::OsStr::new(&temporary));
            return Err(error).context("writing record temporary file");
        }
        drop(file);
        crate::runtime::checkpoint::rename_at(
            directory,
            std::ffi::OsStr::new(&temporary),
            std::ffi::OsStr::new(name),
        )
        .context("publishing record file")?;
        directory.sync_all()?;
        return Ok(());
    }
    bail!("could not allocate a private record temporary file")
}

fn strings(value: &Json) -> Vec<String> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(Json::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// A short summary of a record for `show-run`, as text or as JSON. The audit
/// seal is verified against the per-user key from its usual location; a
/// missing key shows the audit unsealed rather than failing the read.
pub fn show_run(directory: &Path, as_json: bool) -> Result<String> {
    show_run_with_key(directory, as_json, SealKey::System)
}

/// [`show_run`] with an explicit seal key. Unit and integration tests pass
/// [`SealKey::Explicit`] so the seal check does not depend on ambient user
/// state; callers without a key pass [`SealKey::Unavailable`].
pub fn show_run_with_key(directory: &Path, as_json: bool, seal_key: SealKey<'_>) -> Result<String> {
    let record = StoredRecord::open(directory)?;
    let failed = record
        .steps
        .iter()
        .find(|step| step_failed(step))
        .map(step_summary);
    let mut slowest = record.steps.iter().collect::<Vec<_>>();
    slowest.sort_by(|left, right| {
        right
            .wall_us
            .cmp(&left.wall_us)
            .then(left.index.cmp(&right.index))
    });
    let slowest = slowest
        .into_iter()
        .take(5)
        .map(step_summary)
        .collect::<Vec<_>>();
    let ok = record.run["result"]["ok"].as_bool().unwrap_or(false);
    let decisions = record
        .run
        .get("decisions")
        .and_then(Json::as_array)
        .cloned()
        .unwrap_or_default();
    let decision_count = record
        .run
        .get("decision_count")
        .and_then(Json::as_u64)
        .unwrap_or(decisions.len() as u64);
    let decisions_truncated = record
        .run
        .get("decisions_truncated")
        .and_then(Json::as_bool)
        .unwrap_or(false);
    // Verify before presenting. Anything short of verified is still shown,
    // labeled: unsealed or untrusted data with a warning is reviewable, while
    // refusing to show it would hide the record's own evidence of tampering.
    let audit = verify_decision_audit(&record.run, &seal_key);
    let audit_verified = matches!(audit, AuditVerification::Verified { .. });
    let audit_error: Json = audit
        .error()
        .map(|error| Json::String(error.to_owned()))
        .unwrap_or(Json::Null);
    let integrity = record.record_integrity(&seal_key);
    let record_verified = matches!(integrity, RecordVerification::Verified);
    let record_error: Json = match &integrity {
        RecordVerification::Verified => Json::Null,
        RecordVerification::Legacy => Json::String(
            "this record predates the record seal; edits after the run are not detectable"
                .to_owned(),
        ),
        RecordVerification::Unsealed { reason } => Json::String((*reason).to_owned()),
        RecordVerification::Untrusted { error } => Json::String(error.clone()),
    };
    // Shown only for a checkpointed run: records without one keep their exact output.
    let checkpoint = record
        .run
        .get("checkpoint")
        .and_then(Json::as_str)
        .map(str::to_owned);
    let checkpoint_directory = record
        .run
        .get("checkpoint_directory")
        .and_then(Json::as_str)
        .map(str::to_owned);
    let resumed_from_checkpoint = record
        .run
        .get("resumed_from_checkpoint")
        .and_then(Json::as_bool)
        .filter(|resumed| *resumed);
    let resolutions = record.resolution_events()?;
    let checkpoint_reused = record.checkpoint_reused_events()?;
    let control_sessions = record.control_session_events()?;
    if as_json {
        let mut document = json!({
            "protocol": "execute.show-run/1",
            "ok": ok,
            "exit_status": record.run["result"]["exit_status"],
            "error": record.run["result"]["error"],
            "record_id": record.run.get("record_id").cloned().unwrap_or(Json::Null),
            "program_sha256": record.run["program"]["sha256"],
            "plan_sha256": record.run["plan"]["sha256"],
            "steps": record.steps.len(),
            "finished": record.run["finished"],
            "truncated": record.run["truncated"],
            "failed_step": failed,
            "slowest_steps": slowest,
            "model_decisions": record.model_decisions,
            "policy": record.run.get("policy").cloned().unwrap_or(Json::Null),
            "invocation": record.run.get("invocation").cloned().unwrap_or(Json::Null),
            "decisions": decisions,
            "decision_count": decision_count,
            "decisions_truncated": decisions_truncated,
            "audit_head": record.run.get("audit_head").cloned().unwrap_or(Json::Null),
            "audit_mac": record.run.get("audit_mac").cloned().unwrap_or(Json::Null),
            "audit_verified": audit_verified,
            "audit_error": audit_error,
            "audit_scope": "policy-decisions-only",
            "record_mac": record.run.get("record_mac").cloned().unwrap_or(Json::Null),
            "record_verified": record_verified,
            "record_error": record_error,
        });
        if let Some(digest) = &checkpoint {
            document["checkpoint"] = json!(digest);
        }
        if let Some(dir) = &checkpoint_directory {
            document["checkpoint_directory"] = json!(dir);
        }
        if resumed_from_checkpoint == Some(true) {
            document["resumed_from_checkpoint"] = json!(true);
        }
        // Omit `resolutions` when empty so records without resolutions keep
        // conforming to `docs/schemas/show-run.v1.schema.json`.
        if !resolutions.is_empty() {
            document["resolutions"] = Json::Array(resolutions);
        }
        if !checkpoint_reused.is_empty() {
            document["checkpoint_reused"] = Json::Array(checkpoint_reused);
        }
        if !control_sessions.is_empty() {
            document["control_sessions"] = Json::Array(control_sessions);
        }
        return Ok(
            crate::terminal_text::escape_json_for_terminal(&serde_json::to_string_pretty(
                &document,
            )?) + "\n",
        );
    }
    let mut text = String::new();
    text.push_str(&format!(
        "record {}\nresult: {}\n",
        directory.display(),
        if ok { "ok" } else { "failed" }
    ));
    if let Some(digest) = &checkpoint {
        text.push_str(&format!("checkpoint lineage: {digest}\n"));
    }
    if let Some(dir) = &checkpoint_directory {
        text.push_str(&format!(
            "checkpoint directory: {}\n",
            crate::terminal_text::escape_terminal_field(dir)
        ));
    }
    if resumed_from_checkpoint == Some(true) {
        text.push_str("resumed from checkpoint: true\n");
    }
    // The record seal covers the run document, the recorded program copy,
    // the trace and every kept blob; the audit seal covers policy
    // decisions, record identity and policy context.
    text.push_str(
        "trust scope: the record seal covers run.json, the recorded program, the trace and every kept blob; the audit seal covers policy decisions, record identity and policy context\n",
    );
    if let Some(error) = record.run["result"]["error"].as_str() {
        text.push_str(&format!("error: {error}\n"));
    }
    text.push_str(&format!("steps: {}\n", record.steps.len()));
    match &failed {
        Some(step) => text.push_str(&format!(
            "failed step: #{} line {} {} status {}\n  outcome: {}\n  stderr tail: {}\n",
            step["index"],
            step["line"],
            step["applets"],
            step["status"],
            step["outcome"],
            step["stderr_tail"].as_str().unwrap_or("")
        )),
        None => text.push_str("failed step: none\n"),
    }
    text.push_str("slowest steps:\n");
    for step in &slowest {
        text.push_str(&format!(
            "  #{} line {} {} {} us\n",
            step["index"], step["line"], step["applets"], step["wall_us"]
        ));
    }
    text.push_str(&model_decisions_text(&record.model_decisions));
    text.push_str(&resolutions_text(&resolutions));
    text.push_str(&checkpoint_reused_text(&checkpoint_reused));
    text.push_str(&control_sessions_text(&control_sessions));
    text.push_str(&policy_summary_text(&record.run));
    // The record warning comes first: it qualifies the whole record,
    // including the audit below it.
    match &integrity {
        RecordVerification::Verified => {}
        RecordVerification::Legacy => {
            text.push_str(
                "warning: this record predates the record seal; edits after the run are not detectable (re-record for a verifiable record)\n",
            );
        }
        RecordVerification::Unsealed { reason } => {
            text.push_str(&format!(
                "warning: the record is unsealed ({reason}); it is shown as recorded, but edits after the run may not be detectable\n"
            ));
        }
        RecordVerification::Untrusted { error } => {
            text.push_str(&format!(
                "warning: the record failed verification ({error}); everything below is untrusted\n"
            ));
        }
    }
    // The audit warning comes before the decisions it qualifies: steps and
    // decisions printed first would read as fact on a tampered record.
    match &audit {
        AuditVerification::PreAudit => {
            text.push_str(
                "warning: this record predates the policy audit; no allow/deny log was kept\n",
            );
        }
        AuditVerification::UnchainedLegacy => {
            text.push_str(
                "warning: this decision audit predates chaining; edits after the run are not detectable (re-record for a verifiable audit)\n",
            );
        }
        AuditVerification::Unsealed { reason, .. } => {
            text.push_str(&format!(
                "warning: the policy audit is unsealed ({reason}); it is shown as recorded, but edits after the run may not be detectable\n",
            ));
        }
        AuditVerification::Untrusted { error, .. } => {
            text.push_str(&format!(
                "warning: the policy audit failed verification ({error}); the decisions below are untrusted\n",
            ));
        }
        AuditVerification::Verified { .. } => {}
    }
    text.push_str(&decisions_summary_text(
        &decisions,
        decision_count,
        decisions_truncated,
    ));
    if record.run["truncated"].as_bool().unwrap_or(false) {
        text.push_str(
            "note: the record reached a size limit; some trace or output data was not kept\n",
        );
    }
    if record.run["finished"] == false {
        text.push_str(
            "note: the recorded run did not finish; the trace may end at the last completed step\n",
        );
    }
    Ok(text)
}

/// One line naming the policy in force. Records written before the audit say so
/// instead of implying confinement that was never checked.
fn policy_summary_text(run: &Json) -> String {
    let Some(policy) = run.get("policy") else {
        return "policy: unknown (record predates policy audit)\n".to_owned();
    };
    let mode = policy
        .get("execution_mode")
        .and_then(Json::as_str)
        .unwrap_or("unknown");
    let (capability, capability_detail) = policy_identity_text(policy.get("capability_policy"));
    let (data_flow, data_flow_detail) = policy_identity_text(policy.get("data_flow_policy"));
    let mut line = format!(
        "policy: execution_mode={mode} capability_policy={capability}{capability_detail} data_flow_policy={data_flow}{data_flow_detail}"
    );
    if mode == "trusted" && capability == "absent" && data_flow == "absent" {
        line.push_str(" (no confinement: no policy was active)");
    }
    line.push('\n');
    line
}

/// The text form of one recorded policy identity: its status plus, when
/// configured, the version and content digest that name which policy ran.
/// Records written before identities carry a bare presence string; those read
/// back unchanged.
fn policy_identity_text(identity: Option<&Json>) -> (&str, String) {
    let Some(identity) = identity else {
        return ("unknown", String::new());
    };
    if let Some(status) = identity.as_str() {
        return (status, String::new());
    }
    let status = identity
        .get("status")
        .and_then(Json::as_str)
        .unwrap_or("unknown");
    if status != "configured" {
        return (status, String::new());
    }
    let version = identity
        .get("version")
        .and_then(Json::as_u64)
        .map(|version| version.to_string())
        .unwrap_or_else(|| "?".to_owned());
    let digest = identity.get("sha256").and_then(Json::as_str).unwrap_or("?");
    (status, format!(" version={version} sha256={digest}"))
}

/// The durable policy-decision audit for `show-run`. Decisions carry bounded
/// identifiers and canonical origins only, so they are safe to print.
fn decisions_summary_text(decisions: &[Json], total: u64, truncated: bool) -> String {
    if decisions.is_empty() && total == 0 {
        return "policy decisions: none recorded\n".to_owned();
    }
    let approved = decisions
        .iter()
        .filter(|decision| decision.get("outcome").and_then(Json::as_str) == Some("approved"))
        .count();
    let denied = decisions
        .iter()
        .filter(|decision| decision.get("outcome").and_then(Json::as_str) == Some("denied"))
        .count();
    let mut text = format!(
        "policy decisions: {} recorded ({} approved, {} denied)\n",
        decisions.len(),
        approved,
        denied
    );
    if truncated {
        text.push_str(&format!(
            "note: the audit kept the most recent {} of {total} decisions\n",
            decisions.len()
        ));
    }
    for decision in decisions {
        let sequence = decision
            .get("sequence")
            .and_then(Json::as_u64)
            .map(|sequence| sequence.to_string())
            .unwrap_or_else(|| "?".to_owned());
        let subject = decision
            .get("subject")
            .and_then(Json::as_str)
            .unwrap_or("unknown");
        let action = decision
            .get("action")
            .and_then(Json::as_str)
            .unwrap_or("unknown");
        let outcome = decision
            .get("outcome")
            .and_then(Json::as_str)
            .unwrap_or("unknown");
        let reason = decision
            .get("reason")
            .and_then(Json::as_str)
            .unwrap_or("unknown");
        let risk = decision
            .get("risk")
            .and_then(Json::as_str)
            .unwrap_or("unknown");
        let scope = decision
            .get("scope_origin")
            .and_then(Json::as_str)
            .map(|origin| format!(" scope={origin}"))
            .unwrap_or_default();
        text.push_str(&format!(
            "  #{sequence} {subject} {action}{scope} {outcome} ({reason}) risk={risk}\n"
        ));
    }
    text
}

/// Whether a recorded step ended the run's progress: a typed failure or a
/// non-success outcome or status. Shared by `show-run` and resume-from-record,
/// so both agree on which step failed.
pub fn step_failed(step: &StoredStep) -> bool {
    step.failed
        || match &step.outcome {
            Some(outcome) => outcome["kind"] != "success",
            None => step.status != Some(0),
        }
}

fn step_summary(step: &StoredStep) -> Json {
    json!({
        "index": step.index,
        "line": step.line,
        "applets": step.applets,
        "status": step.status,
        "outcome": step.outcome.as_ref().map(|outcome| outcome["name"].clone()),
        "kind": step.outcome.as_ref().map(|outcome| outcome["kind"].clone()),
        "certainty": step.outcome.as_ref().map(|outcome| outcome["certainty"].clone()),
        "wall_us": step.wall_us,
        "stderr_tail": step.stderr["tail"].clone(),
    })
}

/// Whether redaction would change a top-level input name. Only these
/// keys are structural: replay reads them as the program's input names.
/// Keys nested inside an input value are data and stay redacted as data.
fn input_name_redacted(redactor: &SecretRedactor, inputs: &Json) -> bool {
    inputs.as_object().is_some_and(|fields| {
        fields
            .keys()
            .any(|key| redactor.redact_text(key).as_str() != key)
    })
}

fn redact_json(redactor: &SecretRedactor, value: &Json) -> Json {
    match value {
        Json::String(text) => Json::String(redactor.redact_text(text)),
        Json::Array(items) => Json::Array(
            items
                .iter()
                .map(|item| redact_json(redactor, item))
                .collect(),
        ),
        Json::Object(fields) => Json::Object(
            fields
                .iter()
                .map(|(key, item)| (redactor.redact_text(key), redact_json(redactor, item)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Input values for a record. A sensitive input (an environment value by default, or
/// a secret prompt answer) is withheld: the record keeps a marker in its place, so the
/// value is never written to disk.
pub fn inputs_json_for(
    inputs: &BTreeMap<String, crate::ast::Value>,
    declarations: &[crate::ast::InputDeclaration],
) -> Json {
    let secret: std::collections::BTreeSet<&str> = declarations
        .iter()
        .filter(|d| crate::ast::is_sensitive(d))
        .map(|d| d.name.as_str())
        .collect();
    let mut json = inputs_json(inputs);
    if let Json::Object(fields) = &mut json {
        for name in secret {
            if fields.contains_key(name) {
                fields.insert(name.to_owned(), serde_json::json!({ "withheld": "secret" }));
            }
        }
    }
    json
}

/// Input values as JSON for a record, from the run's named inputs.
pub fn inputs_json(inputs: &BTreeMap<String, crate::ast::Value>) -> Json {
    Json::Object(
        inputs
            .iter()
            .map(|(name, value)| {
                (
                    name.clone(),
                    serde_json::to_value(value).unwrap_or(Json::Null),
                )
            })
            .collect(),
    )
}

fn tail(bytes: &[u8], limit: usize) -> Vec<u8> {
    let start = bytes.len().saturating_sub(limit);
    bytes[start..].to_vec()
}

fn truncate_text(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

fn unix_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0)
}

/// Create a directory that only the owner can read, or confirm an empty one.
#[cfg(unix)]
fn create_private_directory(path: &Path) -> Result<File> {
    let (directory, _created) =
        crate::runtime::checkpoint::open_or_create_directory_tree(path, "record", true, 0o700)?
            .context("creating record directory")?;
    if !crate::runtime::checkpoint::pinned_directory_names(&directory)?.is_empty() {
        bail!(
            "record directory {} is not empty; choose a new directory",
            path.display()
        );
    }
    Ok(directory)
}

#[cfg(not(unix))]
fn create_private_directory(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if !metadata.is_dir() || metadata.file_type().is_symlink() {
                bail!("{} exists and is not a real directory", path.display());
            }
            if fs::read_dir(path)?.next().is_some() {
                bail!(
                    "record directory {} is not empty; choose a new directory",
                    path.display()
                );
            }
            #[cfg(windows)]
            crate::platform::windows::restrict_directory(path).with_context(|| {
                format!(
                    "restricting record directory {} to the current user",
                    path.display()
                )
            })?;
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(path)
                    .with_context(|| format!("creating record directory {}", path.display()))?;
            }
            #[cfg(not(unix))]
            fs::create_dir_all(path)
                .with_context(|| format!("creating record directory {}", path.display()))?;
            #[cfg(windows)]
            crate::platform::windows::restrict_directory(path).with_context(|| {
                format!(
                    "restricting record directory {} to the current user",
                    path.display()
                )
            })?;
            Ok(())
        }
        Err(error) => {
            Err(error).with_context(|| format!("checking record directory {}", path.display()))
        }
    }
}

#[cfg(not(unix))]
fn create_private(path: &Path) -> Result<File> {
    #[cfg(windows)]
    {
        crate::platform::windows::create_private_file(path)
    }
    #[cfg(not(windows))]
    {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        options
            .open(path)
            .with_context(|| format!("creating {}", path.display()))
    }
}

#[cfg(not(unix))]
fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = create_private(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

#[cfg(not(unix))]
fn atomic_write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    if bytes.len() > MAX_RUN_BYTES {
        bail!("run.json exceeds the {MAX_RUN_BYTES}-byte record file limit");
    }
    let temporary = path.with_extension("json.tmp");
    write_private(&temporary, bytes)?;
    fs::rename(&temporary, path)
        .with_context(|| format!("replacing record file {}", path.display()))?;
    #[cfg(unix)]
    File::open(path.parent().unwrap_or_else(|| Path::new(".")))?.sync_all()?;
    Ok(())
}

/// The trace event kind a model decision is written under. Readers that count
/// steps skip it, and `show-run` lists it.
pub const MODEL_DECISION_EVENT: &str = "model_decision";
/// The trace event kind a structured log entry is written under (#357).
/// Readers that count steps skip it.
pub const LOG_EVENT: &str = "log";
/// The trace event kind an operator checkpoint resolution is written under
/// (#536). Readers that count steps skip it, and `show-run` lists it.
pub const RESOLUTION_EVENT: &str = "resolution";
/// The trace event kind a skipped/reused checkpoint node is written under
/// (#544). Readers that count steps skip it, and `show-run` lists it.
pub const CHECKPOINT_REUSED_EVENT: &str = "checkpoint_reused";
/// The trace event kind a live-control session attach/lifecycle note is
/// written under (#544). Readers that count steps skip it, and `show-run`
/// lists it.
pub const CONTROL_SESSION_EVENT: &str = "control_session";
/// Domain string for the model request hash. Changing it retires old hashes.
const MODEL_REQUEST_DOMAIN: &str = "execute.model-request/1";
/// Longest returned model id a decision event keeps.
const MAX_MODEL_ID_BYTES: usize = 128;

/// The request parameters of one model call that a decision event is about.
/// The input text, the prompt and the provider's free text are deliberately
/// absent: the hash and the event are built from this struct alone, so none of
/// them can reach the record through it.
pub struct ModelDecisionRequest<'a> {
    /// `classify`, `judge` or `score`.
    pub kind: &'a str,
    /// The model id the caller asked for.
    pub model: &'a str,
    /// The classify label set. Empty for judge and score.
    pub labels: &'a [String],
    /// The score rubric levels, in order. Empty for classify and judge.
    pub levels: &'a [String],
    /// The percent threshold `accepted` is computed against.
    pub minimum: u8,
}

/// SHA-256 of the canonical semantic request: kind, model, the label set
/// (sorted, so order is not significant), the rubric levels (in order) and the
/// minimum. Calls that differ only in input text or prompt hash the same.
pub fn model_request_sha256(request: &ModelDecisionRequest) -> String {
    let mut labels = request
        .labels
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    labels.sort_unstable();
    let canonical = json!({
        "domain": MODEL_REQUEST_DOMAIN,
        "kind": request.kind,
        "model": request.model,
        "labels": labels,
        "levels": request.levels,
        "minimum": request.minimum,
    });
    sha256_hex(&canonical_json(&canonical))
}

/// Build the `model_decision` event for one `execute.model/1` result, or `None`
/// when the result is not a jev classify, judge or score answer of this request.
///
/// Every event field is a typed read of one result field, never a copy of the
/// result object, so the provider's free text, the input text and the prompt
/// cannot reach the event. A classify event carries the chosen label and the
/// size of the label set, never the set itself. A result that lacks a field,
/// names an unknown kind or transport, or whose `accepted` disagrees with its
/// confidence and the request minimum yields no event rather than a partial one.
pub fn model_decision_event(result: &Json, request: &ModelDecisionRequest) -> Option<Json> {
    if result.get("protocol")?.as_str()? != "execute.model/1"
        || result.get("provider")?.as_str()? != "jev"
    {
        return None;
    }
    let kind = result.get("kind")?.as_str()?;
    if kind != request.kind {
        return None;
    }
    let transport = result.get("transport")?.as_str()?;
    if !matches!(transport, "fixture" | "https" | "http_loopback") {
        return None;
    }
    let model = result.get("model")?.as_str()?;
    if !bounded_model_id(model) {
        return None;
    }
    let usage = result.get("usage")?;
    let usage = json!({
        "input_tokens": usage.get("input_tokens")?.as_u64()?,
        "output_tokens": usage.get("output_tokens")?.as_u64()?,
        "total_tokens": usage.get("total_tokens")?.as_u64()?,
    });
    let confidence_percent = u8::try_from(result.get("confidence_percent")?.as_u64()?).ok()?;
    let accepted = result.get("accepted")?.as_bool()?;
    if confidence_percent > 100 || accepted != (confidence_percent >= request.minimum) {
        return None;
    }
    let mut event = json!({
        "event": MODEL_DECISION_EVENT,
        "kind": kind,
        "request_sha256": model_request_sha256(request),
        "confidence_percent": confidence_percent,
        "accepted": accepted,
        "minimum": request.minimum,
        "transport": transport,
        "model": model,
        "usage": usage,
    });
    match kind {
        "classify" => {
            let label = result.get("label")?.as_str()?;
            if !request.labels.iter().any(|candidate| candidate == label) {
                return None;
            }
            event["label"] = json!(label);
            event["label_count"] = json!(request.labels.len());
        }
        "judge" => event["decision"] = json!(result.get("decision")?.as_bool()?),
        "score" => {
            let score = result.get("score")?.as_f64()?;
            let top = request.levels.len().checked_sub(1)? as f64;
            if !score.is_finite() || !(0.0..=top).contains(&score) {
                return None;
            }
            event["score"] = json!(score);
        }
        _ => return None,
    }
    Some(event)
}

/// A returned model id is short and made of identifier characters, so it can
/// never carry free text through this field.
fn bounded_model_id(model: &str) -> bool {
    !model.is_empty()
        && model.len() <= MAX_MODEL_ID_BYTES
        && model
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-._:/@+".contains(&byte))
}

/// The request parameters of one model call, read from its resolved argument
/// vector. Only the fields the decision event is checked against are kept.
#[derive(Default)]
struct ModelCallArguments {
    model: String,
    labels: Vec<String>,
    levels: Vec<String>,
    minimum: u8,
}

/// Read the classify, judge or score request parameters from one call's argv.
/// Flags that take one value are skipped by position, so a question that looks
/// like a flag is never read as one. A list runs until the next `--` token,
/// which labels and levels cannot begin with. `None` when a value is missing or
/// the minimum is not a percentage.
fn model_call_arguments(call: &[String]) -> Option<ModelCallArguments> {
    let mut parsed = ModelCallArguments::default();
    let mut index = 0;
    while let Some(token) = call.get(index) {
        index += 1;
        match token.as_str() {
            "--labels" | "--levels" | "--act-on" => {
                let mut items = Vec::new();
                while let Some(item) = call.get(index).filter(|item| !item.starts_with("--")) {
                    items.push(item.clone());
                    index += 1;
                }
                if token == "--labels" {
                    parsed.labels = items;
                } else if token == "--levels" {
                    parsed.levels = items;
                }
            }
            "--criteria" => {
                let value = call.get(index)?;
                index += 1;
                let object: Json = serde_json::from_str(value).ok()?;
                parsed.labels = object.as_object()?.keys().cloned().collect();
            }
            "--minimum" => {
                let value = call.get(index)?;
                index += 1;
                parsed.minimum = value.parse::<u8>().ok().filter(|minimum| *minimum <= 100)?;
            }
            "--model" => {
                parsed.model = call.get(index)?.clone();
                index += 1;
            }
            "--question" | "--instruction" | "--provider" | "--api" | "--api-key-env"
            | "--fixture" | "--env-file" | "--timeout-ms" | "--max-bytes" | "--max-tokens"
            | "--temperature" | "--effort" | "--endpoint" | "--schema" | "--questions" => {
                index += 1
            }
            _ => {}
        }
    }
    Some(parsed)
}

/// Build the `model_decision` event for a `jev.ask`, `llm.ask`, or `llm.extract`
/// `execute.model/1` result, or `None` when the result does not match the
/// expected provider, kind, transport, bounded model id, and typed usage.
/// Prompt, instruction, answers, generated text, and extracted values are never
/// copied into the event.
fn generation_model_decision_event(
    applet: &str,
    expected_provider: &str,
    result: &Json,
    request: &ModelDecisionRequest,
) -> Option<Json> {
    if result.get("protocol")?.as_str()? != "execute.model/1"
        || result.get("provider")?.as_str()? != expected_provider
    {
        return None;
    }
    let kind = result.get("kind")?.as_str()?;
    if kind != request.kind {
        return None;
    }
    let transport = result.get("transport")?.as_str()?;
    if !matches!(transport, "fixture" | "https" | "http_loopback") {
        return None;
    }
    let model = result.get("model")?.as_str()?;
    if !bounded_model_id(model) {
        return None;
    }
    let usage = result.get("usage")?;
    let input_tokens = usage.get("input_tokens")?.as_u64()?;
    let output_tokens = usage.get("output_tokens")?.as_u64()?;
    let total_tokens = usage.get("total_tokens")?.as_u64()?;
    let usage = json!({
        "input_tokens": input_tokens,
        "output_tokens": output_tokens,
        "total_tokens": total_tokens,
    });
    Some(json!({
        "event": MODEL_DECISION_EVENT,
        "applet": applet,
        "kind": kind,
        "operation": kind,
        "request_sha256": model_request_sha256(request),
        "transport": transport,
        "fixture_used": transport == "fixture",
        "model": model,
        "model_id": model,
        "usage": usage,
        "tokens": total_tokens,
    }))
}

/// The `model_decision` event for a step, or `None` when the step is not a
/// single jev or llm model call whose stdout is its result. A pipeline's
/// stdout is its last stage's, so only a one-call group qualifies.
fn model_decision_for_step(
    applets: &[String],
    argv: &[Vec<String>],
    stdout: &[u8],
) -> Option<Json> {
    let [applet] = applets else { return None };
    let [call] = argv else { return None };
    if stdout.len() > MAX_BLOB_BYTES {
        return None;
    }
    let result: Json = serde_json::from_slice(stdout).ok()?;
    let arguments = model_call_arguments(call)?;
    enum ModelCallKind {
        Classify(&'static str),
        Generate(&'static str, &'static str),
    }
    let call_kind = match applet.as_str() {
        "jev.classify" => ModelCallKind::Classify("classify"),
        "jev.judge" => ModelCallKind::Classify("judge"),
        "jev.score" => ModelCallKind::Classify("score"),
        "jev.ask" => ModelCallKind::Generate("jev", "ask"),
        "llm.ask" => ModelCallKind::Generate("openai", "generate"),
        "llm.extract" => ModelCallKind::Generate("openai", "extract"),
        _ => return None,
    };
    match call_kind {
        ModelCallKind::Classify(kind) => model_decision_event(
            &result,
            &ModelDecisionRequest {
                kind,
                model: &arguments.model,
                labels: &arguments.labels,
                levels: &arguments.levels,
                minimum: arguments.minimum,
            },
        ),
        ModelCallKind::Generate(provider, kind) => generation_model_decision_event(
            applet,
            provider,
            &result,
            &ModelDecisionRequest {
                kind,
                model: &arguments.model,
                labels: &[],
                levels: &[],
                minimum: 0,
            },
        ),
    }
}

impl Recorder {
    /// Append one `model_decision` event to the trace, in order with the steps.
    /// It is not a step: it never moves the step count, and the record seal
    /// covers its bytes with the rest of the trace. The label and the model id
    /// go through the same redactor as argv before they are written. Bounds
    /// match step lines: past the trace limit the event is dropped and the
    /// record is marked truncated.
    pub fn record_model_decision(&self, event: &Json) -> Result<()> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        self.append_model_decision_locked(&mut state, event)
    }

    /// The locked form of `record_model_decision`, used by the step observer so
    /// the decision lands directly after its step line.
    fn append_model_decision_locked(&self, state: &mut RecorderState, event: &Json) -> Result<()> {
        if event.get("event").and_then(Json::as_str) != Some(MODEL_DECISION_EVENT) {
            bail!("only a model_decision event can be recorded as one");
        }
        let mut redacted = event.clone();
        for field in [
            "applet",
            "model",
            "model_id",
            "operation",
            "label",
            "decision",
            "endpoint",
            "reason",
        ] {
            if let Some(text) = event.get(field).and_then(Json::as_str) {
                redacted[field] = Json::String(self.redactor.redact_text(text));
            }
        }
        let mut line = serde_json::to_vec(&redacted)?;
        line.push(b'\n');
        if state.trace_truncated || state.trace_bytes.saturating_add(line.len()) > MAX_TRACE_BYTES {
            state.trace_truncated = true;
            state.truncated = true;
            return Ok(());
        }
        state.trace.write_all(&line)?;
        state.trace_bytes += line.len();
        state.trace.flush()?;
        Ok(())
    }

    /// Append one structured `log` event to the trace, in order with the steps
    /// (#357). It is not a step: it never moves the step count, and the record
    /// seal covers its bytes with the rest of the trace. `message`, `step_id`,
    /// and every string value inside `fields` go through the same redactor as
    /// argv before they are written. Bounds match step lines: past the trace
    /// limit the event is dropped and the record is marked truncated.
    pub fn record_log_event(&self, event: &Json) -> Result<()> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if event.get("event").and_then(Json::as_str) != Some(LOG_EVENT) {
            bail!("only a log event can be recorded as one");
        }
        let mut redacted = event.clone();
        for field in ["message", "step_id"] {
            if let Some(text) = event.get(field).and_then(Json::as_str) {
                redacted[field] = Json::String(self.redactor.redact_text(text));
            }
        }
        if let Some(fields) = redacted.get_mut("fields").and_then(Json::as_object_mut) {
            for value in fields.values_mut() {
                if let Some(text) = value.as_str() {
                    *value = Json::String(self.redactor.redact_text(text));
                }
            }
        }
        let mut line = serde_json::to_vec(&redacted)?;
        line.push(b'\n');
        if state.trace_truncated || state.trace_bytes.saturating_add(line.len()) > MAX_TRACE_BYTES {
            state.trace_truncated = true;
            state.truncated = true;
            return Ok(());
        }
        state.trace.write_all(&line)?;
        state.trace_bytes += line.len();
        state.trace.flush()?;
        Ok(())
    }

    /// Append one structured `resolution` event to the trace, in order with the
    /// steps (#536). It is not a step: it never moves the step count, and the
    /// record seal covers its bytes with the rest of the trace. `node_id`,
    /// `reason`, `operator`, and `fingerprint` go through the same redactor as
    /// argv before they are written. Bounds match step lines: past the trace
    /// limit the event is dropped and the record is marked truncated.
    pub fn record_resolution(&self, event: &Json) -> Result<()> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if event.get("event").and_then(Json::as_str) != Some(RESOLUTION_EVENT) {
            bail!("only a resolution event can be recorded as one");
        }
        let mut redacted = event.clone();
        for field in ["node_id", "reason", "operator", "fingerprint"] {
            if let Some(text) = event.get(field).and_then(Json::as_str) {
                redacted[field] = Json::String(self.redactor.redact_text(text));
            }
        }
        self.append_trace_event_locked(&mut state, &redacted)
    }

    /// Append one structured `checkpoint_reused` event to the trace (#544). It
    /// is not a step: it never moves the step count, and the record seal covers
    /// its bytes with the rest of the trace. `fingerprint` and `step_id` go
    /// through the secret redactor before they are written.
    pub fn record_checkpoint_reused(&self, event: &Json) -> Result<()> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if event.get("event").and_then(Json::as_str) != Some(CHECKPOINT_REUSED_EVENT) {
            bail!("only a checkpoint_reused event can be recorded as one");
        }
        let mut redacted = event.clone();
        for field in ["fingerprint", "step_id"] {
            if let Some(text) = event.get(field).and_then(Json::as_str) {
                redacted[field] = Json::String(self.redactor.redact_text(text));
            }
        }
        self.append_trace_event_locked(&mut state, &redacted)
    }

    /// Append one structured `control_session` event to the trace (#544). It is
    /// not a step: it never moves the step count, and the record seal covers
    /// its bytes with the rest of the trace. `socket` and `detail` go through
    /// the secret redactor before they are written.
    pub fn record_control_session(&self, event: &Json) -> Result<()> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if event.get("event").and_then(Json::as_str) != Some(CONTROL_SESSION_EVENT) {
            bail!("only a control_session event can be recorded as one");
        }
        let mut redacted = event.clone();
        for field in ["socket", "detail"] {
            if let Some(text) = event.get(field).and_then(Json::as_str) {
                redacted[field] = Json::String(self.redactor.redact_text(text));
            }
        }
        self.append_trace_event_locked(&mut state, &redacted)
    }

    fn append_trace_event_locked(&self, state: &mut RecorderState, event: &Json) -> Result<()> {
        let mut line = serde_json::to_vec(event)?;
        line.push(b'\n');
        if state.trace_truncated || state.trace_bytes.saturating_add(line.len()) > MAX_TRACE_BYTES {
            state.trace_truncated = true;
            state.truncated = true;
            return Ok(());
        }
        state.trace.write_all(&line)?;
        state.trace_bytes += line.len();
        state.trace.flush()?;
        Ok(())
    }

    /// Read any operator resolution records from a checkpoint directory and
    /// append each one to the trace as a structured `resolution` event (#536).
    /// Returns the number of records read from the checkpoint.
    pub fn record_checkpoint_resolutions(
        &self,
        checkpoint_dir: &Path,
        max_output_bytes: usize,
    ) -> Result<usize> {
        let records = crate::runtime::checkpoint::resolutions::read_resolutions(
            checkpoint_dir,
            max_output_bytes,
        )?;
        for record in &records {
            let event = record.trace_event_value()?;
            self.record_resolution(&event)?;
        }
        Ok(records.len())
    }

    /// Read already-committed nodes from a checkpoint directory and append one
    /// `checkpoint_reused` event per node to the trace (#544). Call before a
    /// resumed run starts executing so the trace captures the exact prefix
    /// reused from the checkpoint journal. Returns the number of events written.
    pub fn record_checkpoint_reused_nodes(&self, checkpoint_dir: &Path) -> Result<usize> {
        let nodes = read_checkpoint_completed_nodes(checkpoint_dir)?;
        for node in &nodes {
            self.record_checkpoint_reused(node)?;
        }
        Ok(nodes.len())
    }
}

/// Build a structured `resolution` trace event (#536) for one operator
/// checkpoint decision. Callers pass the result to
/// [`Recorder::record_resolution`], which redacts `node_id`, `reason`,
/// `operator`, and `fingerprint` before writing to `trace.jsonl`.
pub fn resolution_event(
    node_id: &str,
    element: Option<usize>,
    outcome: &str,
    reason: &str,
    operator: &str,
    timestamp: u64,
    fingerprint: Option<&str>,
) -> Result<Json> {
    if node_id.is_empty() {
        bail!("resolution event requires a non-empty node_id");
    }
    if !matches!(outcome, "committed" | "retry") {
        bail!("invalid resolution event outcome {outcome:?}");
    }
    if operator.trim().is_empty() {
        bail!("resolution event requires a non-empty operator");
    }
    let mut event = json!({
        "event": RESOLUTION_EVENT,
        "node_id": node_id,
        "outcome": outcome,
        "reason": reason,
        "operator": operator,
        "timestamp": timestamp,
        "fingerprint": fingerprint,
    });
    if let Some(index) = element {
        event["element"] = json!(index);
    }
    Ok(event)
}

/// Build a structured `checkpoint_reused` trace event (#544) for one node
/// already committed in the checkpoint journal and skipped/reused on resume.
/// Callers pass the result to [`Recorder::record_checkpoint_reused`], which
/// redacts `fingerprint` and `step_id` before writing to `trace.jsonl`.
pub fn checkpoint_reused_event(
    fingerprint: &str,
    start: usize,
    end: usize,
    step_id: Option<&str>,
    line: Option<usize>,
) -> Result<Json> {
    if fingerprint.is_empty() {
        bail!("checkpoint_reused event requires a non-empty fingerprint");
    }
    if start >= end {
        bail!("checkpoint_reused event requires start < end (got {start}..{end})");
    }
    let mut event = json!({
        "event": CHECKPOINT_REUSED_EVENT,
        "fingerprint": fingerprint,
        "start": start,
        "end": end,
    });
    if let Some(step_id) = step_id {
        event["step_id"] = json!(step_id);
    }
    if let Some(line) = line {
        event["line"] = json!(line);
    }
    Ok(event)
}

/// Build a structured `control_session` trace event (#544) describing a
/// live-control session attached to a recorded run. Callers pass the result to
/// [`Recorder::record_control_session`], which redacts `socket` and `detail`
/// before writing to `trace.jsonl`.
pub fn control_session_event(
    phase: &str,
    socket: Option<&str>,
    breakpoints: &[usize],
    detail: Option<&str>,
) -> Result<Json> {
    if !matches!(
        phase,
        "attached" | "configured" | "paused" | "stepped" | "resumed" | "detached"
    ) {
        bail!("invalid control_session event phase {phase:?}");
    }
    let mut event = json!({
        "event": CONTROL_SESSION_EVENT,
        "phase": phase,
        "breakpoints": breakpoints,
    });
    if let Some(socket) = socket {
        event["socket"] = json!(socket);
    }
    if let Some(detail) = detail {
        event["detail"] = json!(detail);
    }
    Ok(event)
}

/// Read completed nodes from a checkpoint directory's `journal.json` (inline
/// legacy arrays or v3+ `completed.jsonl` log) and convert each node into a
/// `checkpoint_reused` trace event (#544).
fn read_checkpoint_completed_nodes(checkpoint_dir: &Path) -> Result<Vec<Json>> {
    #[cfg(unix)]
    let (journal_bytes, pinned_dir) = {
        let dir = crate::runtime::checkpoint::open_pinned_directory(checkpoint_dir).with_context(
            || format!("opening checkpoint directory {}", checkpoint_dir.display()),
        )?;
        let bytes = read_regular_no_follow_at(&dir, "journal.json").with_context(|| {
            format!("reading checkpoint journal in {}", checkpoint_dir.display())
        })?;
        (bytes, dir)
    };
    #[cfg(not(unix))]
    let journal_bytes = read_regular_no_follow(&checkpoint_dir.join("journal.json"))
        .with_context(|| format!("reading checkpoint journal in {}", checkpoint_dir.display()))?;
    let journal: Json = serde_json::from_slice(&journal_bytes)
        .context("checkpoint journal.json is not valid JSON")?;
    let data = journal
        .get("data")
        .and_then(Json::as_object)
        .ok_or_else(|| anyhow!("checkpoint journal has no data object"))?;

    let raw_nodes: Vec<Json> = if let Some(inline) = data.get("completed").and_then(Json::as_array)
    {
        inline.clone()
    } else {
        let count = data
            .get("completed_count")
            .and_then(Json::as_u64)
            .ok_or_else(|| anyhow!("checkpoint journal has no completed count"))?;
        if count == 0 {
            return Ok(Vec::new());
        }
        let count = usize::try_from(count).context("checkpoint completed count overflows usize")?;
        #[cfg(unix)]
        let file = crate::runtime::checkpoint::open_regular_at(
            &pinned_dir,
            "completed.jsonl",
            "checkpoint completed log",
            false,
        )
        .context("opening checkpoint completed.jsonl")?;
        #[cfg(not(unix))]
        let file = {
            let log_path = checkpoint_dir.join("completed.jsonl");
            let metadata = std::fs::symlink_metadata(&log_path)
                .context("inspecting checkpoint completed.jsonl")?;
            if !metadata.is_file() || metadata.file_type().is_symlink() {
                bail!("checkpoint completed.jsonl is not a regular file");
            }
            File::open(&log_path).context("opening checkpoint completed.jsonl")?
        };
        let mut reader = std::io::BufReader::new(file);
        let mut nodes = Vec::with_capacity(count.min(4096));
        let mut line = Vec::new();
        for _ in 0..count {
            line.clear();
            let read = crate::runtime::checkpoint::read_bounded_line(
                &mut reader,
                &mut line,
                MAX_TRACE_BYTES,
            )
            .context("reading checkpoint completed.jsonl")?;
            if read == 0 || line.last() != Some(&b'\n') {
                bail!("checkpoint completed log is shorter than its journal records");
            }
            line.pop();
            let node: Json = serde_json::from_slice(&line)
                .context("checkpoint completed.jsonl contains malformed JSON")?;
            nodes.push(node);
        }
        nodes
    };

    let mut events = Vec::with_capacity(raw_nodes.len());
    for node in &raw_nodes {
        let fingerprint = node
            .get("fingerprint")
            .and_then(Json::as_str)
            .ok_or_else(|| anyhow!("checkpoint completed node is missing fingerprint"))?;
        let start = node
            .get("start")
            .and_then(Json::as_u64)
            .ok_or_else(|| anyhow!("checkpoint completed node is missing start index"))?;
        let end = node
            .get("end")
            .and_then(Json::as_u64)
            .ok_or_else(|| anyhow!("checkpoint completed node is missing end index"))?;
        let start =
            usize::try_from(start).context("checkpoint node start index overflows usize")?;
        let end = usize::try_from(end).context("checkpoint node end index overflows usize")?;
        let step_id = node.get("step_id").and_then(Json::as_str);
        let line = match node.get("line").and_then(Json::as_u64) {
            Some(line) => {
                Some(usize::try_from(line).context("checkpoint node line overflows usize")?)
            }
            None => None,
        };
        events.push(checkpoint_reused_event(
            fingerprint,
            start,
            end,
            step_id,
            line,
        )?);
    }
    Ok(events)
}

/// Build a structured `log` trace event (#357) with level, message, optional
/// step id, and optional string fields. Callers pass the result to
/// [`Recorder::record_log_event`], which redacts message, step id, and field
/// values before writing to `trace.jsonl`.
pub fn log_event(
    level: &str,
    message: &str,
    step_id: Option<&str>,
    fields: Option<&BTreeMap<String, String>>,
) -> Result<Json> {
    if !matches!(
        level,
        "emerg" | "alert" | "crit" | "err" | "warning" | "notice" | "info" | "debug" | "progress"
    ) {
        bail!("invalid log event level {level:?}");
    }
    let mut field_map = serde_json::Map::new();
    if let Some(entries) = fields {
        for (name, value) in entries {
            field_map.insert(name.clone(), Json::String(value.clone()));
        }
    }
    Ok(json!({
        "event": LOG_EVENT,
        "level": level,
        "message": message,
        "step_id": step_id,
        "fields": field_map,
    }))
}

/// The model decisions section of `show-run`, one line per decision. Empty for
/// a record that holds none, so records without model calls print as before.
fn model_decisions_text(decisions: &[Json]) -> String {
    if decisions.is_empty() {
        return String::new();
    }
    fn field(value: Option<&Json>) -> String {
        match value {
            Some(Json::String(text)) => crate::terminal_text::escape_terminal_field(text),
            Some(other) => other.to_string(),
            None => "unknown".to_owned(),
        }
    }
    let mut text = format!("model decisions: {}\n", decisions.len());
    for (ordinal, decision) in decisions.iter().enumerate() {
        let has_label = decision.get("label").is_some();
        let has_decision = decision.get("decision").is_some();
        let has_score = decision.get("score").is_some();
        if has_label || has_decision || has_score {
            let chosen = if has_label {
                if decision.get("label_count").is_some() {
                    format!(
                        "label {} of {} labels",
                        field(decision.get("label")),
                        field(decision.get("label_count"))
                    )
                } else {
                    format!("label {}", field(decision.get("label")))
                }
            } else if has_decision {
                format!("decision {}", field(decision.get("decision")))
            } else {
                format!("score {}", field(decision.get("score")))
            };
            let mut line = format!(
                "  decision {} of {}: {}; kind {}, confidence {}% against minimum {}, accepted {}; transport {}, model {}, total tokens {}; request {}",
                ordinal + 1,
                decisions.len(),
                chosen,
                field(decision.get("kind").or_else(|| decision.get("operation"))),
                field(decision.get("confidence_percent")),
                field(decision.get("minimum")),
                field(decision.get("accepted")),
                field(decision.get("transport")),
                field(decision.get("model").or_else(|| decision.get("model_id"))),
                field(
                    decision
                        .get("usage")
                        .and_then(|usage| usage.get("total_tokens"))
                        .or_else(|| decision.get("tokens"))
                ),
                field(decision.get("request_sha256")),
            );
            if let Some(fixture_used) = decision.get("fixture_used").and_then(Json::as_bool) {
                line.push_str(&format!("; fixture {fixture_used}"));
            }
            if let Some(latency_ms) = decision.get("latency_ms").and_then(Json::as_u64) {
                line.push_str(&format!("; latency {latency_ms} ms"));
            }
            if let Some(applet) = decision.get("applet").and_then(Json::as_str) {
                line.push_str(&format!(
                    "; applet {}",
                    crate::terminal_text::escape_terminal_field(applet)
                ));
            }
            line.push('\n');
            text.push_str(&line);
        } else {
            let mut line = format!(
                "  decision {} of {}: applet {}; operation {}, model {}, transport {}, total tokens {}; request {}",
                ordinal + 1,
                decisions.len(),
                field(
                    decision
                        .get("applet")
                        .or_else(|| decision.get("operation"))
                        .or_else(|| decision.get("kind"))
                ),
                field(decision.get("operation").or_else(|| decision.get("kind"))),
                field(decision.get("model_id").or_else(|| decision.get("model"))),
                field(decision.get("transport")),
                field(
                    decision
                        .get("tokens")
                        .or_else(|| decision.get("usage").and_then(|usage| usage.get("total_tokens")))
                ),
                field(decision.get("request_sha256")),
            );
            if let Some(accepted) = decision.get("accepted").and_then(Json::as_bool) {
                line.push_str(&format!("; accepted {accepted}"));
            }
            if let Some(fixture_used) = decision.get("fixture_used").and_then(Json::as_bool) {
                line.push_str(&format!("; fixture {fixture_used}"));
            }
            if let Some(latency_ms) = decision.get("latency_ms").and_then(Json::as_u64) {
                line.push_str(&format!("; latency {latency_ms} ms"));
            }
            line.push('\n');
            text.push_str(&line);
        }
    }
    text
}

/// The operator resolutions section of `show-run`, one line per resolution.
/// Empty for a record that holds none, so records without resolutions print as
/// before.
fn resolutions_text(resolutions: &[Json]) -> String {
    if resolutions.is_empty() {
        return String::new();
    }
    fn field(value: Option<&Json>) -> String {
        match value {
            Some(Json::String(text)) => crate::terminal_text::escape_terminal_field(text),
            Some(other) => other.to_string(),
            None => "unknown".to_owned(),
        }
    }
    let mut text = format!("resolutions: {}\n", resolutions.len());
    for resolution in resolutions {
        let element = resolution
            .get("element")
            .and_then(Json::as_u64)
            .map_or(String::new(), |index| format!(" element={index}"));
        let fingerprint =
            resolution
                .get("fingerprint")
                .and_then(Json::as_str)
                .map_or(String::new(), |fp| {
                    format!(
                        " fingerprint={}",
                        crate::terminal_text::escape_terminal_field(fp)
                    )
                });
        text.push_str(&format!(
            "  {} node={}{} operator={} timestamp={}{} reason={}\n",
            field(resolution.get("outcome")),
            field(resolution.get("node_id")),
            element,
            field(resolution.get("operator")),
            field(resolution.get("timestamp")),
            fingerprint,
            field(resolution.get("reason")),
        ));
    }
    text
}

/// The reused checkpoint nodes section of `show-run`, one line per skipped
/// node (#544). Empty for a record that holds none.
fn checkpoint_reused_text(events: &[Json]) -> String {
    if events.is_empty() {
        return String::new();
    }
    fn field(value: Option<&Json>) -> String {
        match value {
            Some(Json::String(text)) => crate::terminal_text::escape_terminal_field(text),
            Some(other) => other.to_string(),
            None => "unknown".to_owned(),
        }
    }
    let mut text = format!("checkpoint reused: {}\n", events.len());
    for event in events {
        let step_id = event
            .get("step_id")
            .and_then(Json::as_str)
            .map_or(String::new(), |id| {
                format!(
                    " step_id={}",
                    crate::terminal_text::escape_terminal_field(id)
                )
            });
        let line = event
            .get("line")
            .and_then(Json::as_u64)
            .map_or(String::new(), |line| format!(" line={line}"));
        text.push_str(&format!(
            "  steps={}..{}{}{} fingerprint={}\n",
            field(event.get("start")),
            field(event.get("end")),
            step_id,
            line,
            field(event.get("fingerprint")),
        ));
    }
    text
}

/// The live-control session events section of `show-run` (#544). Empty for a
/// record that holds none.
fn control_sessions_text(events: &[Json]) -> String {
    if events.is_empty() {
        return String::new();
    }
    fn field(value: Option<&Json>) -> String {
        match value {
            Some(Json::String(text)) => crate::terminal_text::escape_terminal_field(text),
            Some(other) => other.to_string(),
            None => "unknown".to_owned(),
        }
    }
    let mut text = format!("control sessions: {}\n", events.len());
    for event in events {
        let socket = event
            .get("socket")
            .and_then(Json::as_str)
            .map_or(String::new(), |socket| {
                format!(
                    " socket={}",
                    crate::terminal_text::escape_terminal_field(socket)
                )
            });
        let detail = event
            .get("detail")
            .and_then(Json::as_str)
            .map_or(String::new(), |detail| {
                format!(
                    " detail={}",
                    crate::terminal_text::escape_terminal_field(detail)
                )
            });
        let breakpoints = event
            .get("breakpoints")
            .and_then(Json::as_array)
            .map(|items| {
                let list = items
                    .iter()
                    .filter_map(Json::as_u64)
                    .map(|line| line.to_string())
                    .collect::<Vec<_>>()
                    .join(",");
                if list.is_empty() {
                    String::new()
                } else {
                    format!(" breakpoints=[{list}]")
                }
            })
            .unwrap_or_default();
        text.push_str(&format!(
            "  {}{}{}{}\n",
            field(event.get("phase")),
            socket,
            breakpoints,
            detail,
        ));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn record_start_validation_identity_rejects_parent_swap_before_pin() {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().join("parent");
        let directory = parent.join("record");
        fs::create_dir_all(&directory).unwrap();
        let expected = create_private_directory(&directory)
            .unwrap()
            .metadata()
            .unwrap();
        let displaced = temp.path().join("displaced-parent");
        fs::rename(&parent, &displaced).unwrap();
        fs::create_dir_all(&directory).unwrap();

        assert!(
            crate::runtime::checkpoint::open_pinned_directory_expected(&directory, &expected,)
                .is_err()
        );
        assert!(displaced.join("record").is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn record_file_publication_stays_in_pinned_directory_after_parent_swap() {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().join("parent");
        let directory = parent.join("record");
        fs::create_dir_all(&directory).unwrap();
        let pinned = crate::runtime::checkpoint::open_pinned_directory(&directory).unwrap();
        let displaced = temp.path().join("displaced-parent");
        fs::rename(&parent, &displaced).unwrap();
        fs::create_dir_all(&directory).unwrap();

        atomic_write_private_at(&pinned, RUN_FILE, b"pinned record").unwrap();

        assert_eq!(
            fs::read(displaced.join("record").join(RUN_FILE)).unwrap(),
            b"pinned record"
        );
        assert!(!directory.join(RUN_FILE).exists());
    }

    #[cfg(windows)]
    #[test]
    fn windows_record_directory_and_files_have_protected_owner_only_dacl() {
        let temp = tempfile::tempdir().unwrap();

        let directory = temp.path().join("record");
        create_private_directory(&directory).unwrap();
        let metadata = fs::symlink_metadata(&directory).unwrap();
        crate::security::verify_private_checkpoint_directory(&directory, &metadata)
            .expect("new record directory must have a protected owner-only DACL");

        let existing = temp.path().join("existing");
        fs::create_dir_all(&existing).unwrap();
        create_private_directory(&existing).unwrap();
        let metadata = fs::symlink_metadata(&existing).unwrap();
        crate::security::verify_private_checkpoint_directory(&existing, &metadata)
            .expect("existing empty record directory must be restricted to the owner");

        let blobs = directory.join(BLOB_DIR);
        create_private_directory(&blobs).unwrap();
        let metadata = fs::symlink_metadata(&blobs).unwrap();
        crate::security::verify_private_checkpoint_directory(&blobs, &metadata)
            .expect("record blob directory must have a protected owner-only DACL");

        let trace_path = directory.join(TRACE_FILE);
        drop(create_private(&trace_path).unwrap());
        crate::security::open_private_file(&trace_path)
            .expect("record file must have a protected owner-only DACL");

        let run_path = directory.join(RUN_FILE);
        atomic_write_private(&run_path, b"{}").unwrap();
        crate::security::open_private_file(&run_path)
            .expect("atomically replaced record file must have a protected owner-only DACL");
    }

    #[test]
    fn long_plans_are_cut_on_a_character_boundary() {
        let text = "é".repeat(10);
        let cut = truncate_text(&text, 5);
        assert_eq!(cut, "éé");
    }

    #[test]
    fn tails_keep_the_end_of_stderr() {
        assert_eq!(tail(b"abcdef", 3), b"def".to_vec());
        assert_eq!(tail(b"ab", 3), b"ab".to_vec());
    }

    #[test]
    fn oversize_executables_share_one_length_marker_and_never_prove_bytes() {
        use std::io::{Seek, SeekFrom, Write};
        let directory = tempfile::tempdir().unwrap();
        // Sparse files: the length without 64 MiB of I/O.
        let large = MAX_EXECUTABLE_BYTES as u64 + 1;
        let first = directory.path().join("tool-a.bin");
        let second = directory.path().join("tool-b.bin");
        for (path, byte) in [(&first, b"A"), (&second, b"B")] {
            let mut file = fs::OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .open(path)
                .unwrap();
            file.set_len(large).unwrap();
            file.seek(SeekFrom::Start(0)).unwrap();
            file.write_all(byte).unwrap();
            file.seek(SeekFrom::Start(large - 1)).unwrap();
            file.write_all(byte).unwrap();
        }
        // `executable_identity` follows runtime launch resolution, which
        // requires the executable bit on Unix. Fresh files are not
        // executable, so mark the fixtures; Windows treats every file as
        // executable and needs nothing here.
        #[cfg(unix)]
        for path in [&first, &second] {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = fs::metadata(path).unwrap().permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(path, permissions).unwrap();
        }
        let cwd = directory.path();
        let a = executable_identity(&first.to_string_lossy(), cwd);
        let b = executable_identity(&second.to_string_lossy(), cwd);
        // Same length, different bytes: one shared marker. A length-only
        // comparison accepts this pair, so the check must refuse it instead.
        assert_eq!(a, format!("oversize:{large}"));
        assert_eq!(a, b);
        assert!(!executable_identity_proves_bytes(&a));
        assert!(!executable_identity_proves_bytes(&b));
        // Small files still pin their bytes.
        let small = directory.path().join("tool-small.bin");
        fs::write(&small, b"bytes").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = fs::metadata(&small).unwrap().permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(&small, permissions).unwrap();
        }
        let pinned = executable_identity(&small.to_string_lossy(), cwd);
        assert!(pinned.starts_with("sha256:"), "{pinned}");
        assert!(executable_identity_proves_bytes(&pinned));
    }

    #[test]
    fn redaction_applies_to_keys_and_values() {
        let redactor = SecretRedactor::default();
        redactor
            .register(b"hunter2", &std::sync::atomic::AtomicBool::new(false), None)
            .unwrap();
        let value = json!({"hunter2": ["x hunter2 y"]});
        let redacted = redact_json(&redactor, &value);
        let text = redacted.to_string();
        assert!(!text.contains("hunter2"), "{text}");
    }

    #[test]
    fn secret_matching_an_input_name_keeps_other_names_and_refuses_replay() {
        // A declared secret whose value equals a public input identifier
        // must not be written back in cleartext to keep replay working.
        // The record stays redacted and replay refuses it with the reason.
        let directory = tempfile::tempdir().unwrap();
        let registry = Registry::default();
        security::secret_redactor(&registry)
            .register(
                b"DEPLOY_ENV",
                &std::sync::atomic::AtomicBool::new(false),
                None,
            )
            .unwrap();
        let recorder = Recorder::start(RecordStart {
            directory: directory.path(),
            program_source: b"input DEPLOY_ENV\nrun text.concat with parts []",
            plan: "plan",
            inputs: json!({"DEPLOY_ENV": "prod", "REGION": "eu"}),
            registry: &registry,
            working_directory: directory.path(),
            audit_key: None,
            capability_policy_path: None,
            data_flow_policy_path: None,
            program_arguments: &[],
            allow: &[],
            what_if_fingerprint: None,
        })
        .unwrap();
        drop(recorder);
        let record = StoredRecord::open(directory.path()).unwrap();
        // Non-colliding structural input names survive unchanged.
        assert_eq!(record.run["inputs"]["REGION"], "eu");
        // The colliding secret bytes appear nowhere replay reads.
        assert!(
            !record.run["inputs"].to_string().contains("DEPLOY_ENV"),
            "{}",
            record.run["inputs"]
        );
        assert!(!String::from_utf8_lossy(&record.program_source().unwrap()).contains("DEPLOY_ENV"));
        let structural = record.run["redaction"]["structural_redaction"]
            .as_str()
            .expect("structural redaction is recorded");
        assert!(structural.contains("input name"), "{structural}");
        assert!(structural.contains("program source"), "{structural}");
        let error = crate::replay::recorded_inputs(&record).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("cannot be replayed"), "{message}");
        assert!(message.contains("redaction changed"), "{message}");
        assert!(
            message.contains(&record.directory.display().to_string()),
            "{message}"
        );
    }

    #[test]
    fn registering_a_secret_structured_value_covers_object_keys() {
        let registry = Registry::default();
        let key = "CANARY-PRIVATE-KEY-315";
        let value = crate::ast::Value::Record(BTreeMap::from([(
            key.to_owned(),
            crate::ast::Value::String("public value".into()),
        )]));
        security::register_sensitive_value(
            &registry,
            &value,
            &std::sync::atomic::AtomicBool::new(false),
            None,
        )
        .unwrap();
        let serialized = json!({(key): "public value"});
        let redacted = redact_json(&security::secret_redactor(&registry), &serialized);
        assert!(!redacted.to_string().contains(key));
    }

    #[test]
    fn a_secret_straddling_the_plan_limit_never_survives_truncation() {
        let redactor = SecretRedactor::default();
        let secret = "SECRET-straddle-value-9731";
        redactor
            .register(
                secret.as_bytes(),
                &std::sync::atomic::AtomicBool::new(false),
                None,
            )
            .unwrap();
        // Truncating first would keep "SECRET-str" as an unredactable fragment.
        let plan = format!("{}{secret}tail", "x".repeat(MAX_PLAN_BYTES - 10));
        let (stored, _) = prepare_plan(&redactor, &plan);
        assert!(stored.len() <= MAX_PLAN_BYTES);
        assert!(
            !stored.contains("SECRET"),
            "a fragment of the secret survived"
        );
        assert!(
            !stored.contains("straddle"),
            "a fragment of the secret survived"
        );
    }

    #[test]
    fn the_plan_hash_is_over_the_redacted_plan_not_the_raw_plan() {
        let redactor = SecretRedactor::default();
        let secret = "SECRET-confirmation-value-5521";
        redactor
            .register(
                secret.as_bytes(),
                &std::sync::atomic::AtomicBool::new(false),
                None,
            )
            .unwrap();
        let plan = format!("run printf with message \"{secret}\"\n");
        let (stored, sha256) = prepare_plan(&redactor, &plan);
        assert_ne!(
            sha256,
            sha256_hex(plan.as_bytes()),
            "the raw plan's hash leaks a guess"
        );
        assert_eq!(sha256, sha256_hex(stored.as_bytes()));
    }

    #[test]
    fn persistence_policy_withholds_unknown_labels_and_secret_environment() {
        let registry = Registry::default();
        let _ = registry
            .set_host_state(security::DataFlowPolicy::from_json(br#"{"version":1}"#).unwrap());
        let public = SensitivitySet::from_label(crate::contracts::Sensitivity::Public);
        let unknown = SensitivitySet::from_label(crate::contracts::Sensitivity::Unknown);
        assert!(persistence_allowed(&registry, &public, false));
        assert!(!persistence_allowed(&registry, &unknown, false));
        assert!(
            !persistence_allowed(&registry, &public, true),
            "declared secret environment is never persisted"
        );
    }
}

#[cfg(test)]
mod blob_name_tests {
    use super::valid_blob_name;

    #[test]
    fn only_the_writers_blob_names_are_accepted() {
        let digest = "a".repeat(64);
        assert!(valid_blob_name(&format!("blobs/{digest}")));
        assert!(valid_blob_name(&format!(
            "blobs/{}",
            "0123456789abcdef".repeat(4)
        )));
        for name in [
            "",
            "blobs/",
            "blobs",
            "../blobs/x",
            "/etc/passwd",
            "blobs/../run.json",
            "blobs/../../etc/passwd",
            "blobs/A",
            "blobs/ABCDEF",
            "run.json",
        ] {
            assert!(!valid_blob_name(name), "{name:?} was accepted");
        }
        assert!(!valid_blob_name(&format!("blobs/{}", "a".repeat(63))));
        assert!(!valid_blob_name(&format!("blobs/{}", "a".repeat(65))));
        assert!(!valid_blob_name(&format!(
            "blobs/{}/{}",
            "a".repeat(32),
            "b".repeat(31)
        )));
    }
}

#[cfg(all(test, windows))]
mod no_follow_windows_tests {
    #[test]
    fn record_reads_refuse_a_reparse_point_in_the_final_component() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("target.json"), b"secret").unwrap();
        if std::os::windows::fs::symlink_file(
            directory.path().join("target.json"),
            directory.path().join("run.json"),
        )
        .is_err()
        {
            // Creating a file symlink needs a privilege this host may not grant.
            return;
        }
        assert!(super::read_regular_no_follow(&directory.path().join("run.json")).is_err());
        std::fs::write(directory.path().join("plain.json"), b"ok").unwrap();
        assert_eq!(
            super::read_regular_no_follow(&directory.path().join("plain.json")).unwrap(),
            b"ok"
        );
    }
}

#[cfg(all(test, unix))]
mod no_follow_tests {
    #[test]
    fn record_reads_refuse_a_link_in_the_final_component() {
        use std::os::unix::fs::symlink;
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("target.json"), b"secret").unwrap();
        symlink(
            directory.path().join("target.json"),
            directory.path().join("run.json"),
        )
        .unwrap();
        assert!(super::read_regular_no_follow(&directory.path().join("run.json")).is_err());
        std::fs::write(directory.path().join("plain.json"), b"ok").unwrap();
        assert_eq!(
            super::read_regular_no_follow(&directory.path().join("plain.json")).unwrap(),
            b"ok"
        );
    }
}

#[cfg(test)]
mod bounded_record_tests {
    use super::{
        read_regular_no_follow, RecordStart, Recorder, StoredRecord, MAX_BLOB_BYTES,
        MAX_TRACE_BYTES,
    };
    use serde_json::json;

    #[test]
    fn record_reader_rejects_oversized_trace_with_a_size_error() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(super::TRACE_FILE);
        std::fs::write(&path, vec![b'x'; MAX_TRACE_BYTES + 1]).unwrap();
        let error = read_regular_no_follow(&path).unwrap_err();
        assert!(error.to_string().contains("record file limit"));
    }

    #[test]
    fn record_open_refuses_adversarial_blob_descriptors_before_cloning_them() {
        // Size-compliant with the trace file limit, but `stdout` holds a
        // densely packed array instead of the small descriptor the writer
        // emits: retaining or cloning it would amplify allocation far past
        // the file size.
        for (stdout, expected) in [
            (
                format!("[{}0]", "0,".repeat(10_000)),
                "not a blob descriptor",
            ),
            (
                format!(
                    "{{\"bytes\":{},\"sha256\":\"{}\",\"blob\":null,\"truncated\":true}}",
                    MAX_BLOB_BYTES + 1,
                    "a".repeat(64)
                ),
                "exceeds",
            ),
        ] {
            let directory = tempfile::tempdir().unwrap();
            std::fs::write(
                directory.path().join(super::RUN_FILE),
                br#"{"protocol":"execute.record/1","finished":true,"steps":1}"#,
            )
            .unwrap();
            std::fs::write(
                directory.path().join(super::TRACE_FILE),
                format!(
                    "{{\"event\":\"step\",\"index\":0,\"line\":1,\"applets\":[],\"binaries\":[],\"argv\":[],\"status\":0,\"wall_us\":1,\"failed\":false,\"stdout\":{stdout},\"stderr\":{{\"bytes\":0,\"blob\":null,\"truncated\":false}}}}\n"
                ),
            )
            .unwrap();
            let error = StoredRecord::open(directory.path())
                .err()
                .expect("adversarial descriptor must be refused");
            assert!(format!("{error:#}").contains("stdout"), "{error:#}");
            assert!(format!("{error:#}").contains(expected), "{error:#}");
        }
    }

    #[test]
    fn old_and_new_step_lines_both_load_with_their_failure_metadata() {
        let blob = r#"{"bytes":0,"blob":null,"truncated":false}"#;
        // A line from before signal and stage metadata: the keys are absent.
        let old = format!(
            r#"{{"event":"step","index":0,"line":1,"applets":["sh"],"binaries":["sh"],"argv":[["sh"]],"status":null,"outcome":null,"failed":true,"wall_us":1,"stdout":{blob},"stderr":{blob}}}"#
        );
        let new = format!(
            r#"{{"event":"step","index":1,"line":1,"applets":["sh","sh"],"binaries":["sh","sh"],"argv":[["sh"],["sh"]],"status":null,"signal":15,"failed_stage":0,"stages":[{{"line":1,"applet":"sh","state":"signaled","status":null,"signal":15,"broken_pipe":false}},{{"line":1,"applet":"sh","state":"not_started","status":null,"signal":null,"broken_pipe":false}}],"outcome":null,"failed":true,"wall_us":1,"stdout":{blob},"stderr":{blob}}}"#
        );
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join(super::RUN_FILE),
            br#"{"protocol":"execute.record/1","finished":true,"steps":2}"#,
        )
        .unwrap();
        std::fs::write(
            directory.path().join(super::TRACE_FILE),
            format!("{old}\n{new}\n"),
        )
        .unwrap();
        let record = StoredRecord::open(directory.path()).unwrap();
        let [old_step, new_step] = record.steps.as_slice() else {
            panic!("both lines should load as steps");
        };
        // The old line loads as not recorded: no signal, no stages, no failed stage.
        assert!(old_step.failed);
        assert_eq!((old_step.status, old_step.signal), (None, None));
        assert_eq!(old_step.failed_stage, None);
        assert!(old_step.stages.is_none());
        // The new line keeps the signal, the failed stage and every stage.
        assert_eq!(new_step.signal, Some(15));
        assert_eq!(new_step.failed_stage, Some(0));
        let stages = new_step.stages.as_ref().expect("stages were recorded");
        assert_eq!(stages.len(), 2);
        assert_eq!(
            (stages[0].applet.as_str(), stages[0].signal),
            ("sh", Some(15))
        );
        assert_eq!(stages[1].status, None);
    }

    #[test]
    fn repeated_stored_blob_is_referenced_without_a_second_budget_charge() {
        // Two identical 9 MiB outputs total 18 MiB, past the 16 MiB unique
        // budget. The second must reference the stored blob, not truncate.
        let directory = tempfile::tempdir().unwrap();
        let registry = crate::manifest::Registry::default();
        let recorder = Recorder::start(RecordStart {
            directory: directory.path(),
            program_source: b"run text.concat with parts []",
            plan: "plan",
            inputs: json!({}),
            registry: &registry,
            working_directory: directory.path(),
            audit_key: None,
            capability_policy_path: None,
            data_flow_policy_path: None,
            program_arguments: &[],
            allow: &[],
            what_if_fingerprint: None,
        })
        .unwrap();
        let payload = vec![b'a'; 9 * 1024 * 1024];
        let mut state = recorder.state.lock().unwrap();
        let first = recorder.blob(&mut state, &payload, true).unwrap();
        let second = recorder.blob(&mut state, &payload, true).unwrap();
        assert_eq!(first["truncated"], false);
        assert_eq!(second["truncated"], false);
        assert!(second["blob"].is_string(), "{second}");
        assert_eq!(second["blob"], first["blob"]);
        assert_eq!(second["sha256"], first["sha256"]);
        assert_eq!(state.blob_bytes, payload.len());
        assert!(!state.truncated);
        // A new unique blob that would exceed the budget is still withheld.
        let other = vec![b'b'; 9 * 1024 * 1024];
        let third = recorder.blob(&mut state, &other, true).unwrap();
        assert_eq!(third["truncated"], true);
        assert!(third["blob"].is_null(), "{third}");
        assert!(state.truncated);
        drop(state);
        // The reused descriptor still names readable, unchanged stored bytes.
        let stored_name = first["sha256"].as_str().unwrap();
        let stored =
            std::fs::read(directory.path().join(super::BLOB_DIR).join(stored_name)).unwrap();
        assert_eq!(stored, payload);
    }

    #[test]
    fn incomplete_record_opens_but_marks_a_torn_final_trace_line() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join(super::RUN_FILE),
            br#"{"protocol":"execute.record/1","finished":false,"steps":1}"#,
        )
        .unwrap();
        std::fs::write(
            directory.path().join(super::TRACE_FILE),
            b"{\"event\":\"step\",\"index\":0,\"line\":1,\"applets\":[],\"binaries\":[],\"argv\":[],\"status\":0,\"wall_us\":1,\"failed\":false}\n{\"event\":",
        )
        .unwrap();
        let record = StoredRecord::open(directory.path()).unwrap();
        assert_eq!(record.steps.len(), 1);
        assert_eq!(record.run["finished"], false);
        // The torn tail is kept out of the steps, but the record remembers it
        // so repair and resume can refuse the unprovable prefix.
        assert!(record.torn_trace);
        let summary = super::show_run(directory.path(), false).unwrap();
        assert!(summary.contains("recorded run did not finish"));
        let error = super::check_from_record_usable(
            &record,
            &crate::manifest::Registry::default(),
            directory.path(),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("ends mid-line"), "{error:#}");
    }

    #[test]
    fn edited_program_copy_opens_but_from_record_use_refuses_it() {
        // Warn-open `show-run` must still open an edited record so it can
        // present it as untrusted; the repair/resume gate refuses it.
        let directory = tempfile::tempdir().unwrap();
        let registry = crate::manifest::Registry::default();
        let recorder = Recorder::start(RecordStart {
            directory: directory.path(),
            program_source: b"run text.concat with parts []",
            plan: "plan",
            inputs: json!({}),
            registry: &registry,
            working_directory: directory.path(),
            audit_key: None,
            capability_policy_path: None,
            data_flow_policy_path: None,
            program_arguments: &[],
            allow: &[],
            what_if_fingerprint: None,
        })
        .unwrap();
        drop(recorder);
        std::fs::write(
            directory.path().join(super::PROGRAM_FILE),
            b"run text.concat with parts [] # edited",
        )
        .unwrap();
        let record = StoredRecord::open(directory.path()).unwrap();
        let error =
            super::check_from_record_usable(&record, &registry, directory.path()).unwrap_err();
        assert!(
            format!("{error:#}").contains("does not match its recorded hash"),
            "{error:#}"
        );
    }

    #[test]
    fn recorder_publishes_an_incomplete_run_document_at_start() {
        let directory = tempfile::tempdir().unwrap();
        let registry = crate::manifest::Registry::default();
        let recorder = Recorder::start(RecordStart {
            directory: directory.path(),
            program_source: b"run text.concat with parts []",
            plan: "plan",
            inputs: json!({}),
            registry: &registry,
            working_directory: directory.path(),
            audit_key: None,
            capability_policy_path: None,
            data_flow_policy_path: None,
            program_arguments: &[],
            allow: &[],
            what_if_fingerprint: None,
        })
        .unwrap();
        drop(recorder);
        let record = StoredRecord::open(directory.path()).unwrap();
        assert_eq!(record.run["finished"], false);
        assert_eq!(record.run["steps"], 0);
        assert!(!record.torn_trace);
    }

    #[test]
    fn zero_step_unfinished_record_is_refused_for_from_record_use() {
        // A clean, zero-step trace does not prove the first step never
        // started: the recorder writes a step only after it finishes, so an
        // in-flight effect may be unrecorded. Resume must refuse the
        // unfinished record instead of running that step again.
        let directory = tempfile::tempdir().unwrap();
        let registry = crate::manifest::Registry::default();
        let recorder = Recorder::start(RecordStart {
            directory: directory.path(),
            program_source: b"run text.concat with parts []",
            plan: "plan",
            inputs: json!({}),
            registry: &registry,
            working_directory: directory.path(),
            audit_key: None,
            capability_policy_path: None,
            data_flow_policy_path: None,
            program_arguments: &[],
            allow: &[],
            what_if_fingerprint: None,
        })
        .unwrap();
        drop(recorder);
        let record = StoredRecord::open(directory.path()).unwrap();
        assert_eq!(record.run["finished"], false);
        assert_eq!(record.run["steps"], 0);
        assert!(record.steps.is_empty());
        assert!(!record.torn_trace);
        let error =
            super::check_from_record_usable(&record, &registry, directory.path()).unwrap_err();
        assert!(
            format!("{error:#}").contains("claims an unfinished run"),
            "{error:#}"
        );
    }
}

#[cfg(test)]
mod policy_audit_tests {
    use super::{
        show_run, show_run_with_key, RecordStart, Recorder, RunSummary, SealKey, StoredRecord,
        MAX_AUDIT_DECISIONS, MAX_RUN_BYTES,
    };
    use crate::security::{self, PolicyDecisionOutcome, PolicyDecisionReason, PolicyRisk};
    use serde_json::{json, Value};

    /// The fixed seal key for audit tests, so the seal check never depends on
    /// ambient user state. Production code never embeds a key like this.
    static TEST_AUDIT_KEY: [u8; 32] = [0x51; 32];

    fn test_seal() -> SealKey<'static> {
        SealKey::Explicit(&TEST_AUDIT_KEY)
    }

    fn finished_recorder(directory: &tempfile::TempDir, registry: &crate::manifest::Registry) {
        let recorder = Recorder::start(RecordStart {
            directory: directory.path(),
            program_source: b"run text.concat with parts []",
            plan: "plan",
            inputs: json!({}),
            registry,
            audit_key: Some(TEST_AUDIT_KEY),
            capability_policy_path: None,
            data_flow_policy_path: None,
            program_arguments: &[],
            allow: &[],
            what_if_fingerprint: None,
            working_directory: directory.path(),
        })
        .unwrap();
        recorder
            .finish(&RunSummary {
                ok: true,
                exit_status: Some(0),
                error: None,
                output: Vec::new(),
            })
            .unwrap();
    }

    fn run_document(directory: &tempfile::TempDir) -> Value {
        let bytes = std::fs::read(directory.path().join(super::RUN_FILE)).unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    use crate::record::{
        model_decision_event, model_decision_for_step, model_request_sha256, ModelDecisionRequest,
        RecordVerification,
    };

    fn model_labels(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    fn model_request<'a>(labels: &'a [String], minimum: u8) -> ModelDecisionRequest<'a> {
        ModelDecisionRequest {
            kind: "classify",
            model: "jev-classifier-1",
            labels,
            levels: &[],
            minimum,
        }
    }

    /// A classify answer shaped like `execute.model/1` output from models.rs.
    fn classify_result() -> Value {
        json!({
            "protocol": "execute.model/1",
            "provider": "jev",
            "model": "jev-classifier-1",
            "kind": "classify",
            "transport": "fixture",
            "usage": {"input_tokens": 120, "output_tokens": 4, "total_tokens": 124},
            "label": "refund",
            "confidence_percent": 91,
            "accepted": true,
        })
    }

    fn with_field(mut value: Value, key: &str, replacement: Value) -> Value {
        value[key] = replacement;
        value
    }

    fn without_field(mut value: Value, key: &str) -> Value {
        if let Some(fields) = value.as_object_mut() {
            fields.remove(key);
        }
        value
    }

    fn sorted_keys(value: &Value) -> Vec<String> {
        let mut keys = value
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        keys.sort();
        keys
    }

    fn start_model_recorder(
        directory: &tempfile::TempDir,
        registry: &crate::manifest::Registry,
    ) -> Recorder {
        Recorder::start(RecordStart {
            directory: directory.path(),
            program_source: b"run text.concat with parts []",
            plan: "plan",
            inputs: json!({}),
            registry,
            audit_key: Some(TEST_AUDIT_KEY),
            capability_policy_path: None,
            data_flow_policy_path: None,
            program_arguments: &[],
            allow: &[],
            what_if_fingerprint: None,
            working_directory: directory.path(),
        })
        .unwrap()
    }

    fn finish_model_recorder(recorder: &Recorder) {
        recorder
            .finish(&RunSummary {
                ok: true,
                exit_status: Some(0),
                error: None,
                output: Vec::new(),
            })
            .unwrap();
    }

    #[test]
    fn model_decision_for_step_reads_the_call_argv_and_only_a_one_call_result() {
        let applets = vec!["jev.classify".to_string()];
        // The question is a value that looks like a flag: it must not be read as one.
        let call: Vec<String> = [
            "execute-model",
            "classify",
            "--provider",
            "jev",
            "--model",
            "jev-classifier-1",
            "--question",
            "--labels",
            "--labels",
            "refund",
            "billing",
            "other",
            "--minimum",
            "80",
        ]
        .iter()
        .map(|argument| argument.to_string())
        .collect();
        let stdout = serde_json::to_vec(&classify_result()).unwrap();
        let event =
            model_decision_for_step(&applets, std::slice::from_ref(&call), &stdout).unwrap();
        assert_eq!(event["label_count"], 3);
        assert_eq!(event["minimum"], 80);
        assert_eq!(event["accepted"], true);
        assert_eq!(event["model"], "jev-classifier-1");

        let pipeline = vec!["jev.classify".to_string(), "printf".to_string()];
        assert!(
            model_decision_for_step(&pipeline, &[call.clone(), call.clone()], &stdout).is_none()
        );
        let mismatch = serde_json::to_vec(&json!({
            "protocol": "execute.model/1",
            "provider": "jev",
            "model": "jev-classifier-1",
            "kind": "classify",
            "transport": "fixture",
            "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2},
            "label": "refund",
            "confidence_percent": 91,
            "accepted": true,
        }))
        .unwrap();
        let mut stricter = call.clone();
        let minimum = stricter.len() - 1;
        stricter[minimum] = "95".to_string();
        assert!(
            model_decision_for_step(&applets, std::slice::from_ref(&stricter), &mismatch).is_none()
        );
        assert!(
            model_decision_for_step(&applets, std::slice::from_ref(&call), b"not json").is_none()
        );
    }

    #[test]
    fn model_decision_for_a_classify_result_has_exactly_the_specified_keys() {
        let labels = model_labels(&["refund", "billing", "other"]);
        let event = model_decision_event(&classify_result(), &model_request(&labels, 80)).unwrap();
        assert_eq!(
            sorted_keys(&event),
            [
                "accepted",
                "confidence_percent",
                "event",
                "kind",
                "label",
                "label_count",
                "minimum",
                "model",
                "request_sha256",
                "transport",
                "usage",
            ]
        );
        assert_eq!(event["event"], "model_decision");
        assert_eq!(event["kind"], "classify");
        assert_eq!(event["label"], "refund");
        assert_eq!(event["label_count"], 3);
        assert_eq!(event["confidence_percent"], 91);
        assert_eq!(event["accepted"], true);
        assert_eq!(event["minimum"], 80);
        assert_eq!(event["transport"], "fixture");
        assert_eq!(event["model"], "jev-classifier-1");
        assert_eq!(
            event["usage"],
            json!({"input_tokens": 120, "output_tokens": 4, "total_tokens": 124})
        );
        assert_eq!(event["request_sha256"].as_str().unwrap().len(), 64);
    }

    #[test]
    fn model_decision_judge_and_score_carry_their_own_value_key() {
        let judge = json!({
            "protocol": "execute.model/1", "provider": "jev", "model": "m", "kind": "judge",
            "transport": "https", "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2},
            "decision": true, "confidence_percent": 85, "accepted": true,
        });
        let judge_request = ModelDecisionRequest {
            kind: "judge",
            model: "m",
            labels: &[],
            levels: &[],
            minimum: 80,
        };
        let event = model_decision_event(&judge, &judge_request).unwrap();
        assert_eq!(event["decision"], true);
        assert!(event.get("label").is_none() && event.get("label_count").is_none());

        let levels = model_labels(&["low", "mid", "high"]);
        let score = json!({
            "protocol": "execute.model/1", "provider": "jev", "model": "m", "kind": "score",
            "transport": "http_loopback", "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2},
            "score": 1.5, "confidence_percent": 70, "accepted": false,
        });
        let score_request = ModelDecisionRequest {
            kind: "score",
            model: "m",
            labels: &[],
            levels: &levels,
            minimum: 80,
        };
        let event = model_decision_event(&score, &score_request).unwrap();
        assert_eq!(event["score"], 1.5);
        assert_eq!(event["transport"], "http_loopback");
        let out_of_rubric = with_field(score, "score", json!(3));
        assert!(model_decision_event(&out_of_rubric, &score_request).is_none());
    }

    #[test]
    fn model_decision_bytes_never_carry_input_text_prompt_or_provider_free_text() {
        const INPUT: &str = "SENTINEL-INPUT-TEXT-7f3a";
        const PROMPT: &str = "SENTINEL-PROMPT-QUESTION-9b1c";
        const FREE_TEXT: &str = "SENTINEL-PROVIDER-FREE-TEXT-2d8e";
        // A reply carrying everything a whole-object copy would pick up.
        let mut result = classify_result();
        result["state"] = json!({"text": INPUT});
        result["question"] = json!(PROMPT);
        result["reasoning"] = json!(FREE_TEXT);
        let labels = model_labels(&["refund", "billing"]);
        let event = model_decision_event(&result, &model_request(&labels, 80)).unwrap();
        let bytes = serde_json::to_vec(&event).unwrap();
        for marker in [INPUT, PROMPT, FREE_TEXT] {
            assert!(
                !bytes
                    .windows(marker.len())
                    .any(|window| window == marker.as_bytes()),
                "event bytes carry {marker}"
            );
        }

        // The same event, written through a real recorder, leaves the markers
        // out of the trace file too.
        let directory = tempfile::tempdir().unwrap();
        let registry = crate::manifest::Registry::default();
        let recorder = start_model_recorder(&directory, &registry);
        recorder.record_model_decision(&event).unwrap();
        finish_model_recorder(&recorder);
        let trace = std::fs::read(directory.path().join(super::TRACE_FILE)).unwrap();
        for marker in [INPUT, PROMPT, FREE_TEXT] {
            assert!(
                !trace
                    .windows(marker.len())
                    .any(|window| window == marker.as_bytes()),
                "trace carries {marker}"
            );
        }
        assert!(String::from_utf8_lossy(&trace).contains("\"event\":\"model_decision\""));
    }

    #[test]
    fn model_request_hash_ignores_input_and_follows_label_set_and_minimum() {
        let labels = model_labels(&["refund", "billing", "other"]);
        let base = model_request_sha256(&model_request(&labels, 80));
        // `ModelDecisionRequest` has no input or prompt field, so two calls that
        // differ only in those are the same request by construction.
        assert_eq!(base, model_request_sha256(&model_request(&labels, 80)));
        let reordered = model_labels(&["other", "refund", "billing"]);
        assert_eq!(
            base,
            model_request_sha256(&model_request(&reordered, 80)),
            "label order is not part of the set"
        );
        let smaller = model_labels(&["refund", "billing"]);
        assert_ne!(base, model_request_sha256(&model_request(&smaller, 80)));
        assert_ne!(base, model_request_sha256(&model_request(&labels, 81)));
        let other_model = ModelDecisionRequest {
            model: "jev-classifier-2",
            ..model_request(&labels, 80)
        };
        assert_ne!(base, model_request_sha256(&other_model));
    }

    #[test]
    fn unknown_or_inconsistent_results_yield_no_event_at_all() {
        let labels = model_labels(&["refund", "billing"]);
        let request = model_request(&labels, 80);
        assert!(model_decision_event(&classify_result(), &request).is_some());
        let usage_missing_total = with_field(
            classify_result(),
            "usage",
            json!({"input_tokens": 1, "output_tokens": 2}),
        );
        let ask_shaped = json!({
            "protocol": "execute.model/1", "provider": "jev", "model": "m", "kind": "classify",
            "transport": "fixture", "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2},
            "answers": {"q": {"type": "choice", "choice": "refund"}},
        });
        let cases = [
            ("no accepted", without_field(classify_result(), "accepted")),
            ("no usage", without_field(classify_result(), "usage")),
            ("usage without total", usage_missing_total),
            (
                "no transport",
                without_field(classify_result(), "transport"),
            ),
            (
                "unknown transport",
                with_field(classify_result(), "transport", json!("carrier_pigeon")),
            ),
            (
                "other kind",
                with_field(classify_result(), "kind", json!("judge")),
            ),
            (
                "other provider",
                with_field(classify_result(), "provider", json!("openai")),
            ),
            (
                "other protocol",
                with_field(classify_result(), "protocol", json!("execute.model/2")),
            ),
            (
                "label outside the set",
                with_field(classify_result(), "label", json!("unlisted")),
            ),
            (
                "accepted against minimum",
                with_field(classify_result(), "confidence_percent", json!(79)),
            ),
            (
                "confidence over 100",
                with_field(classify_result(), "confidence_percent", json!(101)),
            ),
            (
                "bad model id",
                with_field(classify_result(), "model", json!("two words")),
            ),
            (
                "empty model id",
                with_field(classify_result(), "model", json!("")),
            ),
            ("ask shape without a label", ask_shaped),
        ];
        for (name, result) in cases {
            assert!(
                model_decision_event(&result, &request).is_none(),
                "{name} produced an event"
            );
        }
        let not_a_classify_result = without_field(classify_result(), "label");
        assert!(model_decision_event(&not_a_classify_result, &request).is_none());
    }

    #[test]
    fn model_decision_is_not_a_step_is_sealed_and_show_run_lists_it() {
        let directory = tempfile::tempdir().unwrap();
        let registry = crate::manifest::Registry::default();
        let labels = model_labels(&["refund", "billing"]);
        let event = model_decision_event(&classify_result(), &model_request(&labels, 80)).unwrap();
        let recorder = start_model_recorder(&directory, &registry);
        recorder.record_model_decision(&event).unwrap();
        finish_model_recorder(&recorder);

        let record = StoredRecord::open(directory.path()).unwrap();
        assert!(record.steps.is_empty());
        assert_eq!(record.run["steps"], 0);
        assert!(!record.trace_count_mismatch);
        assert_eq!(record.model_decisions.len(), 1);
        assert_eq!(record.model_decisions[0]["label"], "refund");
        assert_eq!(
            record.record_integrity(&test_seal()),
            RecordVerification::Verified
        );

        let text = show_run_with_key(directory.path(), false, test_seal()).unwrap();
        assert!(text.contains("model decisions: 1"), "{text}");
        assert!(text.contains("label refund of 2 labels"), "{text}");
        let document: Value =
            serde_json::from_str(&show_run_with_key(directory.path(), true, test_seal()).unwrap())
                .unwrap();
        assert_eq!(document["model_decisions"][0]["label"], "refund");
        assert_eq!(document["steps"], 0);

        // The trace is covered by the record seal: editing the event breaks it.
        let trace_path = directory.path().join(super::TRACE_FILE);
        let trace = std::fs::read_to_string(&trace_path).unwrap();
        std::fs::write(&trace_path, trace.replace("\"refund\"", "\"billing\"")).unwrap();
        let edited = StoredRecord::open(directory.path()).unwrap();
        assert!(matches!(
            edited.record_integrity(&test_seal()),
            RecordVerification::Untrusted { .. }
        ));
    }

    /// Simulates a finished marker that survived a crash ahead of its trace:
    /// the document counts a step the trace file never received.
    #[test]
    fn finished_record_whose_trace_lacks_counted_steps_is_flagged() {
        let directory = tempfile::tempdir().unwrap();
        let registry = crate::manifest::Registry::default();
        finished_recorder(&directory, &registry);
        let consistent = StoredRecord::open(directory.path()).unwrap();
        assert!(!consistent.trace_count_mismatch);

        let mut document = run_document(&directory);
        document["steps"] = json!(1);
        std::fs::write(
            directory.path().join(super::RUN_FILE),
            serde_json::to_vec(&document).unwrap(),
        )
        .unwrap();
        let record = StoredRecord::open(directory.path()).unwrap();
        assert!(record.trace_count_mismatch);
        let error = super::check_from_record_usable_with_key(
            &record,
            &crate::manifest::Registry::default(),
            directory.path(),
            &test_seal(),
        )
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("trace holds 0 steps"),
            "{error:#}"
        );

        // An explicitly truncated record keeps its own refusal and is not
        // reported as a trace mismatch.
        document["truncated"] = json!(true);
        std::fs::write(
            directory.path().join(super::RUN_FILE),
            serde_json::to_vec(&document).unwrap(),
        )
        .unwrap();
        let truncated = StoredRecord::open(directory.path()).unwrap();
        assert!(!truncated.trace_count_mismatch);
    }

    /// #740: a finished marker must never be published ahead of the trace data
    /// it counts. An injected failure at the completed-record trace sync must
    /// fail `finish` and leave `run.json` unfinished, and a retry must publish.
    #[test]
    fn failed_trace_sync_keeps_finished_marker_unpublished() {
        let directory = tempfile::tempdir().unwrap();
        let registry = crate::manifest::Registry::default();
        let recorder = Recorder::start(RecordStart {
            directory: directory.path(),
            program_source: b"run text.concat with parts []",
            plan: "plan",
            inputs: json!({}),
            registry: &registry,
            audit_key: Some(TEST_AUDIT_KEY),
            capability_policy_path: None,
            data_flow_policy_path: None,
            program_arguments: &[],
            allow: &[],
            what_if_fingerprint: None,
            working_directory: directory.path(),
        })
        .unwrap();
        let summary = RunSummary {
            ok: true,
            exit_status: Some(0),
            error: None,
            output: Vec::new(),
        };

        super::INJECT_TRACE_SYNC_FAILURE.with(|flag| flag.set(true));
        let error = recorder.finish(&summary).unwrap_err();
        assert!(
            format!("{error:#}").contains("injected trace sync failure"),
            "{error:#}"
        );
        assert_ne!(run_document(&directory)["finished"], json!(true));

        recorder.finish(&summary).unwrap();
        assert_eq!(run_document(&directory)["finished"], json!(true));
        let record = StoredRecord::open(directory.path()).unwrap();
        assert!(!record.trace_count_mismatch);
    }

    /// #740: a finished marker must never be published ahead of the blob
    /// directory entries it references. An injected failure at the
    /// completed-record blob directory sync must fail `finish` and leave
    /// `run.json` unfinished while the synced blob file is already present,
    /// and a retry must publish a verified record.
    #[cfg(unix)]
    #[test]
    fn failed_blob_dir_sync_keeps_finished_marker_unpublished() {
        let directory = tempfile::tempdir().unwrap();
        let registry = crate::manifest::Registry::default();
        let recorder = Recorder::start(RecordStart {
            directory: directory.path(),
            program_source: b"run text.concat with parts []",
            plan: "plan",
            inputs: json!({}),
            registry: &registry,
            audit_key: Some(TEST_AUDIT_KEY),
            capability_policy_path: None,
            data_flow_policy_path: None,
            program_arguments: &[],
            allow: &[],
            what_if_fingerprint: None,
            working_directory: directory.path(),
        })
        .unwrap();
        let payload = b"blob durability payload";
        let expected_blob = directory
            .path()
            .join(super::BLOB_DIR)
            .join(super::sha256_hex(payload));
        let summary = RunSummary {
            ok: true,
            exit_status: Some(0),
            error: None,
            output: payload.to_vec(),
        };

        super::INJECT_BLOBS_DIR_SYNC_FAILURE.with(|flag| flag.set(true));
        let error = recorder.finish(&summary).unwrap_err();
        assert!(
            format!("{error:#}").contains("injected blob directory sync failure"),
            "{error:#}"
        );
        assert!(expected_blob.exists());
        assert_ne!(run_document(&directory)["finished"], json!(true));

        recorder.finish(&summary).unwrap();
        assert_eq!(run_document(&directory)["finished"], json!(true));
        let record = StoredRecord::open(directory.path()).unwrap();
        assert!(!record.trace_count_mismatch);
        assert_eq!(
            record.blob(&record.run["result"]["output"]).unwrap(),
            payload
        );
        assert_eq!(
            record.record_integrity(&test_seal()),
            super::RecordVerification::Verified
        );
    }

    #[test]
    fn no_policy_run_records_absent_confinement_baseline() {
        let directory = tempfile::tempdir().unwrap();
        let registry = crate::manifest::Registry::default();
        finished_recorder(&directory, &registry);

        let document = run_document(&directory);
        assert_eq!(document["policy"]["execution_mode"], "trusted");
        for name in ["capability_policy", "data_flow_policy"] {
            assert_eq!(document["policy"][name]["status"], "absent", "{name}");
            assert_eq!(document["policy"][name]["version"], Value::Null, "{name}");
            assert_eq!(document["policy"][name]["sha256"], Value::Null, "{name}");
        }
        // The policy context names presence plus one-way digests, never
        // contents: no paths, grants, origins or other policy material may
        // reach the record.
        let policy = document["policy"].as_object().unwrap();
        assert_eq!(policy.len(), 3, "{policy:?}");
        assert!(policy["execution_mode"].is_string(), "{policy:?}");
        for name in ["capability_policy", "data_flow_policy"] {
            let identity = policy[name].as_object().unwrap();
            assert_eq!(identity.len(), 3, "{identity:?}");
            assert!(identity["status"].is_string(), "{identity:?}");
        }
        // The only decisions are the record's own persistence checks; the
        // baseline above is what states that no confinement applied.
        let decisions = document["decisions"].as_array().unwrap();
        assert!(!decisions.is_empty());
        assert_eq!(
            document["decision_count"].as_u64().unwrap(),
            decisions.len() as u64
        );
        assert_eq!(document["decisions_truncated"], false);
        // The baseline audit is chained: every kept decision links into the
        // stored head.
        assert!(
            document["audit_head"]
                .as_str()
                .is_some_and(|head| !head.is_empty()),
            "{document}"
        );
        for decision in decisions {
            assert!(
                decision["audit_hash"]
                    .as_str()
                    .is_some_and(|link| !link.is_empty()),
                "{decision}"
            );
        }

        let text = show_run_with_key(directory.path(), false, test_seal()).unwrap();
        assert!(
            text.contains("no confinement: no policy was active"),
            "{text}"
        );
        assert!(!text.contains("warning"), "{text}");

        let report: Value =
            serde_json::from_str(&show_run_with_key(directory.path(), true, test_seal()).unwrap())
                .unwrap();
        assert_eq!(report["policy"]["execution_mode"], "trusted");
        assert_eq!(report["audit_verified"], true);
        assert_eq!(report["audit_error"], Value::Null);
        assert_eq!(report["audit_head"], document["audit_head"]);
        assert_eq!(report["audit_mac"], document["audit_mac"]);
        assert!(
            report["audit_mac"]
                .as_str()
                .is_some_and(|seal| seal.len() == 64),
            "{report}"
        );
    }

    #[test]
    fn denied_effect_decision_is_persisted_to_the_run_record() {
        let directory = tempfile::tempdir().unwrap();
        let registry = crate::manifest::Registry::default();
        let recorder = Recorder::start(RecordStart {
            directory: directory.path(),
            program_source: b"run text.concat with parts []",
            plan: "plan",
            inputs: json!({}),
            registry: &registry,
            audit_key: Some(TEST_AUDIT_KEY),
            capability_policy_path: None,
            data_flow_policy_path: None,
            program_arguments: &[],
            allow: &[],
            what_if_fingerprint: None,
            working_directory: directory.path(),
        })
        .unwrap();
        security::record_policy_decision(
            &registry,
            "audit.denied",
            "capability:network.connect",
            None,
            PolicyRisk::High,
            PolicyDecisionOutcome::Denied,
            PolicyDecisionReason::CapabilityNotGranted,
        );
        security::record_policy_decision(
            &registry,
            "audit.allowed",
            "effect:text.transform",
            None,
            PolicyRisk::Low,
            PolicyDecisionOutcome::Approved,
            PolicyDecisionReason::PolicyMatched,
        );
        recorder
            .finish(&RunSummary {
                ok: false,
                exit_status: Some(1),
                error: Some("capability policy denies network".to_owned()),
                output: Vec::new(),
            })
            .unwrap();

        let document = run_document(&directory);
        let decisions = document["decisions"].as_array().unwrap();
        let denied = decisions
            .iter()
            .find(|decision| decision["subject"] == "audit.denied")
            .expect("the denied effect is in the persisted log");
        assert_eq!(denied["outcome"], "denied");
        assert_eq!(denied["reason"], "capability_not_granted");
        assert_eq!(denied["action"], "capability:network.connect");
        assert_eq!(denied["risk"], "high");
        assert!(
            document["decision_count"].as_u64().unwrap() >= decisions.len() as u64,
            "{document}"
        );

        let text = show_run_with_key(directory.path(), false, test_seal()).unwrap();
        assert!(text.contains("1 denied"), "{text}");
        assert!(text.contains("audit.denied"), "{text}");
        assert!(text.contains("capability_not_granted"), "{text}");

        let report: Value =
            serde_json::from_str(&show_run_with_key(directory.path(), true, test_seal()).unwrap())
                .unwrap();
        assert!(report["decisions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|decision| {
                decision["subject"] == "audit.denied" && decision["outcome"] == "denied"
            }));
        // The persisted audit verifies: links, order, count and seal all check.
        assert_eq!(report["audit_verified"], true);
        assert_eq!(report["audit_error"], Value::Null);
    }

    #[test]
    fn persisted_audit_is_bounded_and_marks_truncation() {
        let directory = tempfile::tempdir().unwrap();
        let registry = crate::manifest::Registry::default();
        let recorder = Recorder::start(RecordStart {
            directory: directory.path(),
            program_source: b"run text.concat with parts []",
            plan: "plan",
            inputs: json!({}),
            registry: &registry,
            audit_key: Some(TEST_AUDIT_KEY),
            capability_policy_path: None,
            data_flow_policy_path: None,
            program_arguments: &[],
            allow: &[],
            what_if_fingerprint: None,
            working_directory: directory.path(),
        })
        .unwrap();
        for _ in 0..MAX_AUDIT_DECISIONS + 10 {
            security::record_policy_decision(
                &registry,
                "audit.noise",
                "effect:text.transform",
                None,
                PolicyRisk::Low,
                PolicyDecisionOutcome::Approved,
                PolicyDecisionReason::PolicyMatched,
            );
        }
        recorder
            .finish(&RunSummary {
                ok: true,
                exit_status: Some(0),
                error: None,
                output: Vec::new(),
            })
            .unwrap();

        let total = security::policy_decision_total(&registry);
        let document = run_document(&directory);
        let decisions = document["decisions"].as_array().unwrap();
        assert_eq!(decisions.len(), MAX_AUDIT_DECISIONS);
        assert_eq!(document["decision_count"].as_u64().unwrap(), total);
        assert_eq!(document["decisions_truncated"], true);
        // The tail is kept: the newest sequence numbers survive.
        let first = decisions.first().unwrap()["sequence"].as_u64().unwrap();
        let last = decisions.last().unwrap()["sequence"].as_u64().unwrap();
        assert!(last > first);
        assert_eq!(last, total);
        assert_eq!(first, total - MAX_AUDIT_DECISIONS as u64 + 1);
        // The bounded audit keeps run.json within its size limit.
        let bytes = std::fs::read(directory.path().join(super::RUN_FILE)).unwrap();
        assert!(bytes.len() < MAX_RUN_BYTES, "{}", bytes.len());

        let text = show_run_with_key(directory.path(), false, test_seal()).unwrap();
        assert!(text.contains("most recent"), "{text}");

        // A genuinely truncated audit still verifies: the total accounts for
        // the dropped prefix, and the seal covers the truncated accounting.
        let report: Value =
            serde_json::from_str(&show_run_with_key(directory.path(), true, test_seal()).unwrap())
                .unwrap();
        assert_eq!(report["audit_verified"], true);
        assert_eq!(report["decision_count"], total);
    }

    #[test]
    fn decision_identifiers_cannot_carry_secret_text_into_the_record() {
        let directory = tempfile::tempdir().unwrap();
        let registry = crate::manifest::Registry::default();
        let canary = "CANARY-AUDIT-SECRET-99173";
        let recorder = Recorder::start(RecordStart {
            directory: directory.path(),
            program_source: b"run text.concat with parts []",
            plan: "plan",
            inputs: json!({}),
            registry: &registry,
            audit_key: Some(TEST_AUDIT_KEY),
            capability_policy_path: None,
            data_flow_policy_path: None,
            program_arguments: &[],
            allow: &[],
            what_if_fingerprint: None,
            working_directory: directory.path(),
        })
        .unwrap();
        security::record_policy_decision(
            &registry,
            &format!("{canary} with spaces"),
            &format!("{canary} action"),
            None,
            PolicyRisk::High,
            PolicyDecisionOutcome::Denied,
            PolicyDecisionReason::MissingGrant,
        );
        recorder
            .finish(&RunSummary {
                ok: false,
                exit_status: None,
                error: Some("denied".to_owned()),
                output: Vec::new(),
            })
            .unwrap();

        for (name, bytes) in [
            (
                super::RUN_FILE,
                std::fs::read(directory.path().join(super::RUN_FILE)).unwrap(),
            ),
            (
                super::TRACE_FILE,
                std::fs::read(directory.path().join(super::TRACE_FILE)).unwrap(),
            ),
        ] {
            assert!(
                !String::from_utf8_lossy(&bytes).contains(canary),
                "{name} carries the secret"
            );
        }
        let record = StoredRecord::open(directory.path()).unwrap();
        assert_eq!(record.run["decisions"][0]["subject"], "unknown");
        // Scrubbing happens before chaining, so the audit over the scrubbed
        // identifiers still verifies.
        let report: Value =
            serde_json::from_str(&show_run_with_key(directory.path(), true, test_seal()).unwrap())
                .unwrap();
        assert_eq!(report["audit_verified"], true);
    }

    #[test]
    fn show_run_reads_records_written_before_the_audit() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join(super::RUN_FILE),
            br#"{"protocol":"execute.record/1","finished":true,"steps":0,"result":{"ok":true}}"#,
        )
        .unwrap();
        std::fs::write(directory.path().join(super::TRACE_FILE), b"").unwrap();

        let text = show_run(directory.path(), false).unwrap();
        assert!(text.contains("record predates policy audit"), "{text}");
        assert!(text.contains("policy decisions: none recorded"), "{text}");

        let report: Value =
            serde_json::from_str(&show_run(directory.path(), true).unwrap()).unwrap();
        assert_eq!(report["policy"], Value::Null);
        assert_eq!(report["decisions"], json!([]));
        assert_eq!(report["decision_count"], 0);
        assert_eq!(report["decisions_truncated"], false);
        // Legacy states are unverified with a machine-readable reason, so JSON
        // consumers never see a false `audit_verified` next to a null error.
        assert_eq!(report["audit_verified"], false);
        assert!(
            report["audit_error"]
                .as_str()
                .is_some_and(|error| error.contains("predates the policy audit")),
            "{report}"
        );
    }

    /// A record shaped like the first bounded audit (decisions but no chain)
    /// stays readable, but `show-run` labels it unverified instead of implying
    /// checks that never ran.
    #[test]
    fn show_run_labels_an_unchained_audit_unverified() {
        let directory = tempfile::tempdir().unwrap();
        let registry = crate::manifest::Registry::default();
        finished_recorder(&directory, &registry);

        let mut document = run_document(&directory);
        for decision in document["decisions"].as_array_mut().unwrap() {
            decision.as_object_mut().unwrap().remove("audit_hash");
        }
        document.as_object_mut().unwrap().remove("audit_head");
        std::fs::write(
            directory.path().join(super::RUN_FILE),
            serde_json::to_string_pretty(&document).unwrap(),
        )
        .unwrap();

        // Without any key the legacy audit is still readable; the seal path is
        // irrelevant because there is no chain to seal.
        let text = show_run_with_key(directory.path(), false, SealKey::Unavailable).unwrap();
        assert!(text.contains("predates chaining"), "{text}");

        let report: Value = serde_json::from_str(
            &show_run_with_key(directory.path(), true, SealKey::Unavailable).unwrap(),
        )
        .unwrap();
        assert_eq!(report["audit_verified"], false);
        assert_eq!(report["audit_head"], Value::Null);
        assert!(
            report["audit_error"]
                .as_str()
                .is_some_and(|error| error.contains("predates chaining")),
            "{report}"
        );
        assert!(!report["decisions"].as_array().unwrap().is_empty());
    }

    /// Build a finished record with two caller decisions plus the record's
    /// own persistence checks, then hand back its parsed `run.json`.
    fn audited_document(directory: &tempfile::TempDir) -> Value {
        let registry = crate::manifest::Registry::default();
        let recorder = Recorder::start(RecordStart {
            directory: directory.path(),
            program_source: b"run text.concat with parts []",
            plan: "plan",
            inputs: json!({}),
            registry: &registry,
            audit_key: Some(TEST_AUDIT_KEY),
            capability_policy_path: None,
            data_flow_policy_path: None,
            program_arguments: &[],
            allow: &[],
            what_if_fingerprint: None,
            working_directory: directory.path(),
        })
        .unwrap();
        for (subject, outcome, reason) in [
            (
                "audit.first",
                PolicyDecisionOutcome::Approved,
                PolicyDecisionReason::PolicyMatched,
            ),
            (
                "audit.second",
                PolicyDecisionOutcome::Denied,
                PolicyDecisionReason::CapabilityNotGranted,
            ),
        ] {
            security::record_policy_decision(
                &registry,
                subject,
                "effect:text.transform",
                None,
                PolicyRisk::Low,
                outcome,
                reason,
            );
        }
        recorder
            .finish(&RunSummary {
                ok: true,
                exit_status: Some(0),
                error: None,
                output: Vec::new(),
            })
            .unwrap();
        run_document(directory)
    }

    fn rewrite_run_document(directory: &tempfile::TempDir, document: &Value) {
        std::fs::write(
            directory.path().join(super::RUN_FILE),
            serde_json::to_string_pretty(document).unwrap(),
        )
        .unwrap();
    }

    /// Show a record after tampering: warn-open means both renderings succeed
    /// and carry the failure label instead of hiding the audit.
    fn warn_open_output(directory: &tempfile::TempDir) -> (String, Value) {
        let text = show_run_with_key(directory.path(), false, test_seal()).unwrap();
        let report: Value =
            serde_json::from_str(&show_run_with_key(directory.path(), true, test_seal()).unwrap())
                .unwrap();
        (text, report)
    }

    /// The warn-open contract every tamper shape must keep: the audit is still
    /// shown, it is labeled untrusted in both renderings, and the tampered
    /// content stays visible for review instead of being hidden.
    fn assert_untrusted_shown(text: &str, report: &Value, fragment: &str) {
        assert!(text.contains("warning"), "{text}");
        assert!(text.contains("untrusted"), "{text}");
        assert_eq!(report["audit_verified"], false);
        assert!(
            report["audit_error"]
                .as_str()
                .is_some_and(|error| error.contains(fragment)),
            "{report}"
        );
        assert!(
            !report["decisions"].as_array().unwrap().is_empty(),
            "a tampered audit must stay reviewable: {report}"
        );
    }

    #[test]
    fn edited_decision_breaks_its_chain_link() {
        let directory = tempfile::tempdir().unwrap();
        let mut document = audited_document(&directory);
        let flipped = if document["decisions"][0]["outcome"] == "approved" {
            "denied"
        } else {
            "approved"
        };
        document["decisions"][0]["outcome"] = json!(flipped);
        rewrite_run_document(&directory, &document);

        let (text, report) = warn_open_output(&directory);
        assert_untrusted_shown(&text, &report, "modified");
        // The edit itself stays visible instead of being hidden.
        assert_eq!(report["decisions"][0]["outcome"], flipped);
    }

    #[test]
    fn deleted_decision_leaves_a_sequence_gap() {
        let directory = tempfile::tempdir().unwrap();
        let mut document = audited_document(&directory);
        let kept = document["decisions"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
            .filter(|(index, _)| *index != 1)
            .map(|(_, decision)| decision.clone())
            .collect::<Vec<_>>();
        document["decisions"] = Value::Array(kept.clone());
        // Repair the accounting so the sequence gap is what fails.
        document["decision_count"] = json!(kept.len());
        rewrite_run_document(&directory, &document);

        let (text, report) = warn_open_output(&directory);
        assert_untrusted_shown(&text, &report, "removed");
    }

    #[test]
    fn dropped_suffix_with_a_fixed_total_still_fails_on_the_head() {
        let directory = tempfile::tempdir().unwrap();
        let mut document = audited_document(&directory);
        let mut kept = document["decisions"].as_array().unwrap().clone();
        kept.pop();
        document["decisions"] = Value::Array(kept.clone());
        // Repair the accounting so only the head still binds the dropped tail.
        document["decision_count"] = json!(kept.len());
        document["decisions_truncated"] = json!(false);
        rewrite_run_document(&directory, &document);

        let (text, report) = warn_open_output(&directory);
        assert_untrusted_shown(&text, &report, "head");
    }

    #[test]
    fn rewritten_head_is_shown_as_untrusted() {
        let directory = tempfile::tempdir().unwrap();
        let mut document = audited_document(&directory);
        document["audit_head"] = json!("0".repeat(64));
        rewrite_run_document(&directory, &document);

        let (text, report) = warn_open_output(&directory);
        assert_untrusted_shown(&text, &report, "head");
    }

    #[test]
    fn reordered_decisions_are_shown_as_untrusted() {
        let directory = tempfile::tempdir().unwrap();
        let mut document = audited_document(&directory);
        document["decisions"].as_array_mut().unwrap().swap(0, 1);
        rewrite_run_document(&directory, &document);

        let (text, report) = warn_open_output(&directory);
        assert_untrusted_shown(&text, &report, "reordered");
    }

    #[test]
    fn truncation_flag_that_disagrees_with_the_total_is_shown_as_untrusted() {
        let directory = tempfile::tempdir().unwrap();
        let mut document = audited_document(&directory);
        // More decisions are kept than the flag admits: flip the flag while
        // the total still exceeds the kept decisions.
        let kept_len = document["decisions"].as_array().unwrap().len();
        document["decision_count"] = json!(kept_len + 5);
        document["decisions_truncated"] = json!(false);
        rewrite_run_document(&directory, &document);

        let (text, report) = warn_open_output(&directory);
        assert_untrusted_shown(&text, &report, "truncation flag");
    }

    #[test]
    fn record_without_a_key_is_shown_unsealed() {
        let directory = tempfile::tempdir().unwrap();
        let registry = crate::manifest::Registry::default();
        let recorder = Recorder::start(RecordStart {
            directory: directory.path(),
            program_source: b"run text.concat with parts []",
            plan: "plan",
            inputs: json!({}),
            registry: &registry,
            audit_key: None,
            capability_policy_path: None,
            data_flow_policy_path: None,
            program_arguments: &[],
            allow: &[],
            what_if_fingerprint: None,
            working_directory: directory.path(),
        })
        .unwrap();
        recorder
            .finish(&RunSummary {
                ok: true,
                exit_status: Some(0),
                error: None,
                output: Vec::new(),
            })
            .unwrap();

        let document = run_document(&directory);
        assert_eq!(document["audit_mac"], Value::Null);
        let text = show_run_with_key(directory.path(), false, test_seal()).unwrap();
        assert!(text.contains("warning"), "{text}");
        assert!(text.contains("unsealed"), "{text}");
        let report: Value =
            serde_json::from_str(&show_run_with_key(directory.path(), true, test_seal()).unwrap())
                .unwrap();
        assert_eq!(report["audit_verified"], false);
        assert!(
            report["audit_error"]
                .as_str()
                .is_some_and(|error| error.contains("no audit seal")),
            "{report}"
        );
        assert!(
            !report["decisions"].as_array().unwrap().is_empty(),
            "{report}"
        );
    }

    #[test]
    fn sealed_record_without_a_key_is_shown_unsealed() {
        let directory = tempfile::tempdir().unwrap();
        audited_document(&directory);

        let text = show_run_with_key(directory.path(), false, SealKey::Unavailable).unwrap();
        assert!(text.contains("unsealed"), "{text}");
        let report: Value = serde_json::from_str(
            &show_run_with_key(directory.path(), true, SealKey::Unavailable).unwrap(),
        )
        .unwrap();
        assert_eq!(report["audit_verified"], false);
        assert!(
            report["audit_error"]
                .as_str()
                .is_some_and(|error| error.contains("key is unavailable")),
            "{report}"
        );
    }

    #[test]
    fn seal_under_a_different_key_is_shown_as_untrusted() {
        let directory = tempfile::tempdir().unwrap();
        audited_document(&directory);
        let other_key = [0x33; 32];

        let text =
            show_run_with_key(directory.path(), false, SealKey::Explicit(&other_key)).unwrap();
        assert!(text.contains("untrusted"), "{text}");
        let report: Value = serde_json::from_str(
            &show_run_with_key(directory.path(), true, SealKey::Explicit(&other_key)).unwrap(),
        )
        .unwrap();
        assert_eq!(report["audit_verified"], false);
        assert!(
            report["audit_error"]
                .as_str()
                .is_some_and(|error| error.contains("seal")),
            "{report}"
        );
    }

    /// Copying one record's audit into another record must not verify: the
    /// seal binds the record identity and policy context, not just the total,
    /// the flag and the head.
    #[test]
    fn transplanted_audit_from_another_record_does_not_verify() {
        let source = tempfile::tempdir().unwrap();
        let source_document = audited_document(&source);

        // The target ran a different program, so its identity differs even
        // though the transplanted chain is internally consistent.
        let target = tempfile::tempdir().unwrap();
        let registry = crate::manifest::Registry::default();
        let recorder = Recorder::start(RecordStart {
            directory: target.path(),
            program_source: b"run text.concat with parts [\"other\"]",
            plan: "plan",
            inputs: json!({}),
            registry: &registry,
            audit_key: Some(TEST_AUDIT_KEY),
            capability_policy_path: None,
            data_flow_policy_path: None,
            program_arguments: &[],
            allow: &[],
            what_if_fingerprint: None,
            working_directory: target.path(),
        })
        .unwrap();
        recorder
            .finish(&RunSummary {
                ok: true,
                exit_status: Some(0),
                error: None,
                output: Vec::new(),
            })
            .unwrap();
        let mut target_document = run_document(&target);
        for name in [
            "decisions",
            "audit_head",
            "decision_count",
            "decisions_truncated",
            "audit_mac",
        ] {
            target_document[name] = source_document[name].clone();
        }
        rewrite_run_document(&target, &target_document);

        let (text, report) = warn_open_output(&target);
        assert_untrusted_shown(&text, &report, "record identity");
    }

    /// Editing the recorded policy identity breaks the seal even though the
    /// chain over the decisions is untouched.
    #[test]
    fn edited_policy_identity_breaks_the_seal() {
        let directory = tempfile::tempdir().unwrap();
        let mut document = audited_document(&directory);
        document["policy"]["execution_mode"] = json!("untrusted");
        rewrite_run_document(&directory, &document);

        let (text, report) = warn_open_output(&directory);
        assert_untrusted_shown(&text, &report, "policy context");
    }

    /// Editing the recorded program hash breaks the seal even though the
    /// chain over the decisions is untouched.
    #[test]
    fn edited_program_identity_breaks_the_seal() {
        let directory = tempfile::tempdir().unwrap();
        let mut document = audited_document(&directory);
        document["program"]["sha256"] = json!("f".repeat(64));
        rewrite_run_document(&directory, &document);

        let (text, report) = warn_open_output(&directory);
        assert_untrusted_shown(&text, &report, "record identity");
    }

    /// A wrong-length explicit key is a caller error: the audit is reported
    /// untrusted, never silently unsealed.
    #[test]
    fn malformed_explicit_key_is_untrusted_not_unsealed() {
        let directory = tempfile::tempdir().unwrap();
        audited_document(&directory);
        let short = [0x51; 3];

        let text = show_run_with_key(directory.path(), false, SealKey::Explicit(&short)).unwrap();
        assert!(text.contains("untrusted"), "{text}");
        assert!(!text.contains("unsealed"), "{text}");

        let report: Value = serde_json::from_str(
            &show_run_with_key(directory.path(), true, SealKey::Explicit(&short)).unwrap(),
        )
        .unwrap();
        assert_eq!(report["audit_verified"], false);
        assert!(
            report["audit_error"]
                .as_str()
                .is_some_and(|error| error.contains("wrong length")),
            "{report}"
        );
    }

    /// Policy material — grants, paths, origins, environment allowlists —
    /// never reaches the record, even under a configured policy. The audit
    /// still verifies, bound to the recorded policy identity.
    #[test]
    fn configured_policy_material_never_reaches_the_record() {
        use crate::capabilities::{AppletGrant, CapabilityPolicy, FilesystemGrant};
        use std::collections::{BTreeMap, BTreeSet};

        let directory = tempfile::tempdir().unwrap();
        let registry = crate::manifest::Registry::default();
        let mut applets = BTreeMap::new();
        applets.insert(
            "canary-applet".to_owned(),
            AppletGrant {
                capabilities: BTreeSet::from([
                    "network.connect".to_owned(),
                    "filesystem.read".to_owned(),
                ]),
                binary_sha256: None,
                environment: BTreeSet::from(["CANARY_ENV_ALLOW".to_owned()]),
                filesystem: FilesystemGrant {
                    read: vec![std::path::PathBuf::from("/canary/grant-path")],
                    write: Vec::new(),
                },
                network: true,
                network_origins: BTreeSet::from(["https://canary-origin.example".to_owned()]),
                sandbox_required: false,
                resource_limits: None,
            },
        );
        registry.set_host_state(Some(CapabilityPolicy {
            version: crate::capabilities::CAPABILITY_POLICY_VERSION,
            applets,
            host: None,
            host_environment: BTreeSet::from(["CANARY_HOST_ENV".to_owned()]),
            deny_privileged: false,
            allow_wrappers: BTreeSet::new(),
        }));
        finished_recorder(&directory, &registry);

        let bytes = std::fs::read(directory.path().join(super::RUN_FILE)).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        for forbidden in [
            "CANARY",
            "canary",
            "applets",
            "network_origins",
            "host_environment",
        ] {
            assert!(
                !text.contains(forbidden),
                "run.json carries policy material {forbidden:?}"
            );
        }
        let document: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(document["policy"]["execution_mode"], "untrusted");
        assert_eq!(
            document["policy"]["capability_policy"]["status"],
            "configured"
        );

        let report: Value =
            serde_json::from_str(&show_run_with_key(directory.path(), true, test_seal()).unwrap())
                .unwrap();
        assert_eq!(report["audit_verified"], true);
        assert_eq!(report["audit_error"], Value::Null);
    }

    /// A key holder can rewrite the audit and reseal it, and `show-run` cannot
    /// tell. This test pins that limitation: the seals raise the bar to key
    /// holders, they do not stop them. A forger holding the key reforges the
    /// record seal over the rewritten files too.
    #[test]
    fn key_holder_rewrite_and_reseal_verifies() {
        let directory = tempfile::tempdir().unwrap();
        let mut document = audited_document(&directory);
        // Flip an outcome the way a forger would, then redo exactly what the
        // recorder does: relink the chain over the forged decisions and seal
        // the forged head under the same key.
        let flipped = if document["decisions"][0]["outcome"] == "approved" {
            "denied"
        } else {
            "approved"
        };
        document["decisions"][0]["outcome"] = json!(flipped);
        let total = document["decision_count"].as_u64().unwrap();
        let truncated = document["decisions_truncated"].as_bool().unwrap();
        let mut head = super::audit_genesis();
        for decision in document["decisions"].as_array_mut().unwrap() {
            head = super::audit_link(&head, decision);
            decision["audit_hash"] = json!(head.clone());
        }
        document["audit_head"] = json!(head.clone());
        // A key holder reforges exactly what the recorder seals: the forged
        // head bound to the same record identity and policy context.
        let seal = {
            let binding = super::SealBinding {
                record_id: document["record_id"]
                    .as_str()
                    .expect("a sealed record carries its identity"),
                program_sha256: document["program"]["sha256"]
                    .as_str()
                    .expect("a sealed record carries its program hash"),
                plan_sha256: document["plan"]["sha256"]
                    .as_str()
                    .expect("a sealed record carries its plan hash"),
                policy: &document["policy"],
            };
            super::audit_seal_hex(&TEST_AUDIT_KEY, &binding, total, truncated, &head)
        };
        document["audit_mac"] = json!(seal);
        // The forged run document breaks the record seal too, so the forger
        // holding the key reforges it as well: canonicalize the forged
        // document and seal it over the untouched program, trace and blobs,
        // exactly as the recorder does.
        let record_seal = {
            let mut bare = document.clone();
            let fields = bare.as_object_mut().expect("a run document is an object");
            fields.remove("record_mac");
            fields.remove("record_seal_version");
            let program_bytes = std::fs::read(directory.path().join(super::PROGRAM_FILE)).unwrap();
            let trace_bytes = std::fs::read(directory.path().join(super::TRACE_FILE)).unwrap();
            let mut seen = std::collections::BTreeSet::new();
            for pointer in [&document["result"]["output"], &document["terminal"]] {
                if let Some(name) = pointer.get("blob").and_then(Value::as_str) {
                    seen.insert(name.to_owned());
                }
            }
            let mut blobs = Vec::new();
            for name in seen {
                let bytes = std::fs::read(directory.path().join(&name)).unwrap();
                blobs.push((name, bytes));
            }
            super::record_seal_hex(
                &TEST_AUDIT_KEY,
                &super::canonical_json(&bare),
                &program_bytes,
                &trace_bytes,
                &blobs,
            )
        };
        document["record_mac"] = json!(record_seal);
        rewrite_run_document(&directory, &document);

        let text = show_run_with_key(directory.path(), false, test_seal()).unwrap();
        assert!(!text.contains("warning"), "{text}");
        let report: Value =
            serde_json::from_str(&show_run_with_key(directory.path(), true, test_seal()).unwrap())
                .unwrap();
        assert_eq!(report["audit_verified"], true);
        assert_eq!(report["record_verified"], true);
        assert_eq!(report["record_error"], Value::Null);
        assert_eq!(report["decisions"][0]["outcome"], flipped);
    }

    /// Downgrade: stripping `record_id` and resealing under the retired v1
    /// encoding must never verify as v2. The audit stays readable but is
    /// explicitly weak, so a copied v1 audit cannot pass as a bound seal.
    /// The same edit breaks the record seal, which binds the record
    /// identity: the record is untrusted even though the audit downgrade is
    /// only legacy-weak.
    #[test]
    fn stripped_record_id_with_v1_seal_is_legacy_weak_not_verified() {
        let directory = tempfile::tempdir().unwrap();
        let mut document = audited_document(&directory);
        let total = document["decision_count"].as_u64().unwrap();
        let truncated = document["decisions_truncated"].as_bool().unwrap();
        let head = document["audit_head"].as_str().unwrap().to_owned();
        document.as_object_mut().unwrap().remove("record_id");
        document["audit_mac"] = json!(super::audit_seal_hex_v1(
            &TEST_AUDIT_KEY,
            total,
            truncated,
            &head
        ));
        rewrite_run_document(&directory, &document);

        let (text, report) = warn_open_output(&directory);
        assert_eq!(report["audit_verified"], false);
        assert!(
            report["audit_error"]
                .as_str()
                .is_some_and(|error| error.contains("retired v1")),
            "{report}"
        );
        assert!(text.contains("unsealed"), "{text}");
        assert!(text.contains("could have been copied"), "{text}");
        assert_eq!(report["record_verified"], false);
        assert!(
            report["record_error"]
                .as_str()
                .is_some_and(|error| error.contains("record seal does not match")),
            "{report}"
        );
        assert!(text.contains("record failed verification"), "{text}");
    }

    /// A legacy audit whose v1 seal does not match is tampering or a wrong
    /// key under the retired encoding — never a v2 record-identity failure.
    #[test]
    fn legacy_seal_mismatch_is_untrusted_without_record_identity() {
        let directory = tempfile::tempdir().unwrap();
        let mut document = audited_document(&directory);
        document.as_object_mut().unwrap().remove("record_id");
        document["audit_mac"] = json!("0".repeat(64));
        rewrite_run_document(&directory, &document);

        let (text, report) = warn_open_output(&directory);
        assert_untrusted_shown(&text, &report, "retired v1");
        assert!(
            !report["audit_error"]
                .as_str()
                .unwrap_or_default()
                .contains("record identity"),
            "{report}"
        );
    }

    /// Rotation and tampering stay indistinguishable under v2, and that limit
    /// is stated: a wrong key reports the rotation ambiguity, never the
    /// legacy-weak wording.
    #[test]
    fn wrong_key_reports_rotation_ambiguity_distinct_from_legacy() {
        let directory = tempfile::tempdir().unwrap();
        audited_document(&directory);
        let other_key = [0x44; 32];

        let report: Value = serde_json::from_str(
            &show_run_with_key(directory.path(), true, SealKey::Explicit(&other_key)).unwrap(),
        )
        .unwrap();
        assert_eq!(report["audit_verified"], false);
        let error = report["audit_error"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        assert!(error.contains("different key"), "{report}");
        assert!(error.contains("indistinguishable"), "{report}");
        assert!(!error.contains("retired v1"), "{report}");
    }

    /// Displayed trust scope: the record seal covers the whole record while
    /// the audit seal covers policy decisions only.
    #[test]
    fn verified_output_names_record_and_audit_scope() {
        let directory = tempfile::tempdir().unwrap();
        let document = audited_document(&directory);
        assert_eq!(document["audit_seal_version"], json!(2));
        assert_eq!(document["record_seal_version"], json!(1));

        let text = show_run_with_key(directory.path(), false, test_seal()).unwrap();
        assert!(text.contains("trust scope"), "{text}");
        assert!(text.contains("record seal"), "{text}");
        assert!(text.contains("policy decisions"), "{text}");

        let report: Value =
            serde_json::from_str(&show_run_with_key(directory.path(), true, test_seal()).unwrap())
                .unwrap();
        assert_eq!(report["audit_verified"], true);
        assert_eq!(report["audit_scope"], "policy-decisions-only");
        assert_eq!(report["record_verified"], true);
        assert_eq!(report["record_error"], Value::Null);
    }

    #[test]
    fn edited_result_keeps_audit_verified_but_breaks_the_record_seal() {
        let directory = tempfile::tempdir().unwrap();
        let mut document = audited_document(&directory);
        document["result"]["ok"] = json!(false);
        document["result"]["error"] = json!("forged failure");
        rewrite_run_document(&directory, &document);

        let text = show_run_with_key(directory.path(), false, test_seal()).unwrap();
        assert!(text.contains("trust scope"), "{text}");
        assert!(text.contains("record failed verification"), "{text}");
        let report: Value =
            serde_json::from_str(&show_run_with_key(directory.path(), true, test_seal()).unwrap())
                .unwrap();
        // The audit seal never covered the result, so the audit still
        // verifies — while the forged result breaks the record seal instead,
        // and `show-run` labels the record untrusted.
        assert_eq!(report["audit_verified"], true);
        assert_eq!(report["record_verified"], false);
        assert!(
            report["record_error"]
                .as_str()
                .is_some_and(|error| error.contains("modified after the run")),
            "{report}"
        );
        assert_eq!(report["ok"], json!(false));
        assert_eq!(report["error"], json!("forged failure"));
        assert_eq!(report["audit_scope"], "policy-decisions-only");
        assert_eq!(report["decisions"], document["decisions"]);
    }

    /// The run document states the policy and mode in force plus the
    /// invocation that produced it, so a reviewer can tell what ran under
    /// what confinement. Policy contents never reach the record: paths name
    /// the files, digests name their content.
    #[test]
    fn run_document_states_policy_mode_and_invocation_provenance() {
        let directory = tempfile::tempdir().unwrap();
        let registry = crate::manifest::Registry::default();
        let arguments = vec!["--".to_owned(), "positional".to_owned()];
        let approvals: Vec<String> = Vec::new();
        let recorder = Recorder::start(RecordStart {
            directory: directory.path(),
            program_source: b"run text.concat with parts []",
            plan: "plan",
            inputs: json!({}),
            registry: &registry,
            working_directory: directory.path(),
            audit_key: Some(TEST_AUDIT_KEY),
            capability_policy_path: Some(std::path::Path::new("policies/capability.json")),
            data_flow_policy_path: Some(std::path::Path::new("policies/data-flow.json")),
            program_arguments: &arguments,
            allow: &approvals,
            what_if_fingerprint: Some("reviewed-fingerprint"),
        })
        .unwrap();
        recorder
            .finish(&RunSummary {
                ok: true,
                exit_status: Some(0),
                error: None,
                output: Vec::new(),
            })
            .unwrap();

        let document = run_document(&directory);
        assert_eq!(document["policy"]["execution_mode"], "trusted");
        assert_eq!(document["policy"]["capability_policy"]["status"], "absent");
        let invocation = &document["invocation"];
        assert_eq!(
            invocation["execute_version"],
            env!("CARGO_PKG_VERSION"),
            "{invocation}"
        );
        assert_eq!(
            invocation["argv"],
            json!(["--", "positional"]),
            "{invocation}"
        );
        assert!(
            invocation["cwd"]
                .as_str()
                .is_some_and(|cwd| !cwd.is_empty()),
            "{invocation}"
        );
        assert_eq!(
            invocation["capability_policy_path"], "policies/capability.json",
            "{invocation}"
        );
        assert_eq!(
            invocation["data_flow_policy_path"], "policies/data-flow.json",
            "{invocation}"
        );
        assert_eq!(invocation["allow"], json!([]), "{invocation}");
        assert_eq!(
            invocation["what_if_fingerprint"], "reviewed-fingerprint",
            "{invocation}"
        );
        assert!(
            document["record_mac"]
                .as_str()
                .is_some_and(|seal| seal.len() == 64),
            "{document}"
        );

        let report: Value =
            serde_json::from_str(&show_run_with_key(directory.path(), true, test_seal()).unwrap())
                .unwrap();
        assert_eq!(report["record_verified"], true);
        assert_eq!(report["record_error"], Value::Null);
        assert_eq!(report["invocation"], *invocation);
    }

    /// The recorded source hash is captured at record start: editing the
    /// on-disk copy mid-run cannot move it, and the mismatch is detected by
    /// both `show-run` and the reuse gate.
    #[test]
    fn recorded_source_hash_survives_a_mid_run_program_edit() {
        let directory = tempfile::tempdir().unwrap();
        let registry = crate::manifest::Registry::default();
        let original = b"run text.concat with parts []";
        let recorder = Recorder::start(RecordStart {
            directory: directory.path(),
            program_source: original,
            plan: "plan",
            inputs: json!({}),
            registry: &registry,
            working_directory: directory.path(),
            audit_key: Some(TEST_AUDIT_KEY),
            capability_policy_path: None,
            data_flow_policy_path: None,
            program_arguments: &[],
            allow: &[],
            what_if_fingerprint: None,
        })
        .unwrap();
        // An edit of the editable on-disk copy mid-run, before the run ends.
        std::fs::write(
            directory.path().join(super::PROGRAM_FILE),
            b"run text.concat with parts [\"edited\"]",
        )
        .unwrap();
        recorder
            .finish(&RunSummary {
                ok: true,
                exit_status: Some(0),
                error: None,
                output: Vec::new(),
            })
            .unwrap();

        let document = run_document(&directory);
        assert_eq!(
            document["program"]["sha256"],
            super::sha256_hex(original),
            "the recorded hash still names the start bytes, not the edit"
        );

        let report: Value =
            serde_json::from_str(&show_run_with_key(directory.path(), true, test_seal()).unwrap())
                .unwrap();
        assert_eq!(report["record_verified"], false);
        assert!(
            report["record_error"]
                .as_str()
                .is_some_and(|error| error.contains("does not match its recorded source hash")),
            "{report}"
        );

        let record = StoredRecord::open(directory.path()).unwrap();
        let error = super::check_from_record_usable_with_key(
            &record,
            &registry,
            directory.path(),
            &test_seal(),
        )
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("does not match its recorded hash"),
            "{error:#}"
        );
    }

    /// Editing any record file after the run breaks the record seal:
    /// `show-run` reports the tamper for run.json, the recorded program
    /// copy, the trace and the kept blobs alike, and the reuse gate refuses
    /// the record.
    #[test]
    fn edited_record_files_are_shown_as_untrusted_and_refused_for_reuse() {
        for kind in ["run", "program", "trace", "blob", "blob-deleted"] {
            let directory = tempfile::tempdir().unwrap();
            audited_document(&directory);
            match kind {
                "run" => {
                    let mut document = run_document(&directory);
                    document["result"]["ok"] = json!(false);
                    rewrite_run_document(&directory, &document);
                }
                "program" => {
                    std::fs::write(
                        directory.path().join(super::PROGRAM_FILE),
                        b"run text.concat with parts [\"tampered\"]",
                    )
                    .unwrap();
                }
                "trace" => {
                    use std::io::Write;
                    let mut trace = std::fs::OpenOptions::new()
                        .append(true)
                        .open(directory.path().join(super::TRACE_FILE))
                        .unwrap();
                    writeln!(trace, "{{\"event\":\"tampered\"}}").unwrap();
                }
                "blob" => {
                    let document = run_document(&directory);
                    let name = document["result"]["output"]["blob"]
                        .as_str()
                        .expect("the record keeps an output blob")
                        .to_owned();
                    std::fs::write(directory.path().join(name), b"tampered").unwrap();
                }
                "blob-deleted" => {
                    let document = run_document(&directory);
                    let name = document["result"]["output"]["blob"]
                        .as_str()
                        .expect("the record keeps an output blob")
                        .to_owned();
                    std::fs::remove_file(directory.path().join(name)).unwrap();
                }
                _ => unreachable!("a tampered record file"),
            }

            let text = show_run_with_key(directory.path(), false, test_seal()).unwrap();
            assert!(
                text.contains("record failed verification"),
                "{kind}: {text}"
            );
            let report: Value = serde_json::from_str(
                &show_run_with_key(directory.path(), true, test_seal()).unwrap(),
            )
            .unwrap();
            assert_eq!(report["record_verified"], false, "{kind}");
            assert!(
                report["record_error"].as_str().is_some_and(|error| {
                    error.contains("modified after the run")
                        || error.contains("does not match its recorded source hash")
                }),
                "{kind}: {report}"
            );

            let record = StoredRecord::open(directory.path()).unwrap();
            let error = super::check_from_record_usable_with_key(
                &record,
                &crate::manifest::Registry::default(),
                directory.path(),
                &test_seal(),
            )
            .unwrap_err();
            let message = format!("{error:#}");
            // A rewritten program copy trips the older program-hash check
            // first; every other edit trips the record-integrity check.
            assert!(
                message.contains("record-integrity")
                    || message.contains("does not match its recorded hash"),
                "{kind}: {message}"
            );
        }
    }

    /// A sealed record passes the reuse gate, and a record without a seal
    /// keeps the older checks only: pre-seal records stay usable.
    #[test]
    fn sealed_record_passes_the_reuse_gate_and_legacy_records_keep_old_checks() {
        let directory = tempfile::tempdir().unwrap();
        let registry = crate::manifest::Registry::default();
        audited_document(&directory);
        let record = StoredRecord::open(directory.path()).unwrap();
        super::check_from_record_usable_with_key(
            &record,
            &registry,
            directory.path(),
            &test_seal(),
        )
        .expect("a sealed record verifies against its key");

        let mut document = run_document(&directory);
        document.as_object_mut().unwrap().remove("record_mac");
        document
            .as_object_mut()
            .unwrap()
            .remove("record_seal_version");
        rewrite_run_document(&directory, &document);
        let legacy = StoredRecord::open(directory.path()).unwrap();
        super::check_from_record_usable_with_key(
            &legacy,
            &registry,
            directory.path(),
            &test_seal(),
        )
        .expect("a pre-seal record keeps the older checks");
        let report: Value =
            serde_json::from_str(&show_run_with_key(directory.path(), true, test_seal()).unwrap())
                .unwrap();
        assert_eq!(report["record_verified"], false);
        assert!(
            report["record_error"]
                .as_str()
                .is_some_and(|error| error.contains("predates the record seal")),
            "{report}"
        );
    }

    /// A malformed ambient allowlist denies before any child exists, and that
    /// denial is persisted in a real run record. The raw value never reaches
    /// the record: the canary proves the audit names the denial without
    /// carrying the malformed material.
    ///
    /// The malformed value travels in an exact child test process only; the
    /// parent never mutates its own process environment, so parallel tests
    /// cannot observe the canary.
    #[test]
    fn malformed_allowlist_denial_is_persisted_to_the_run_record() {
        const CHILD_SENTINEL: &str = "NGSL_MALFORMED_ALLOWLIST_CHILD";
        const MALFORMED_ALLOWLIST: &str = "CANARY MALFORMED,ALLOWLIST";
        if std::env::var_os(CHILD_SENTINEL).is_none() {
            let exe = std::env::current_exe().expect("current test executable");
            let output = std::process::Command::new(exe)
                .arg("--exact")
                .arg(
                    "record::policy_audit_tests::malformed_allowlist_denial_is_persisted_to_the_run_record",
                )
                .env(CHILD_SENTINEL, "1")
                .env("EXECUTE_CHILD_ENV_ALLOW", MALFORMED_ALLOWLIST)
                .output()
                .expect("spawn exact child test process");
            assert!(
                output.status.success(),
                "child test failed: stdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let registry = crate::manifest::Registry::default();
        let recorder = Recorder::start(RecordStart {
            directory: directory.path(),
            program_source: b"run text.concat with parts []",
            plan: "plan",
            inputs: json!({}),
            registry: &registry,
            audit_key: Some(TEST_AUDIT_KEY),
            capability_policy_path: None,
            data_flow_policy_path: None,
            program_arguments: &[],
            allow: &[],
            what_if_fingerprint: None,
            working_directory: directory.path(),
        })
        .unwrap();
        // The space makes the entry invalid; the loader-sensitive prefix
        // would also fail. Either way the parser reports a generic reason
        // without echoing the value.
        let error =
            crate::capabilities::effective_environment(&registry, "audit.allowlist").unwrap_err();
        assert!(
            error.to_string().contains("invalid or loader-sensitive"),
            "{error:?}"
        );
        assert!(!error.to_string().contains("CANARY"), "{error:?}");
        recorder
            .finish(&RunSummary {
                ok: false,
                exit_status: Some(1),
                error: Some("capability policy denies environment".to_owned()),
                output: Vec::new(),
            })
            .unwrap();

        let bytes = std::fs::read(directory.path().join(super::RUN_FILE)).unwrap();
        assert!(
            !String::from_utf8_lossy(&bytes).contains("CANARY"),
            "the malformed allowlist value reached the record"
        );
        let document = run_document(&directory);
        let decisions = document["decisions"].as_array().unwrap();
        let denied = decisions
            .iter()
            .find(|decision| {
                decision["subject"] == "audit.allowlist" && decision["action"] == "environment.read"
            })
            .expect("the malformed allowlist denial is in the persisted log");
        assert_eq!(denied["outcome"], "denied");
        assert_eq!(denied["reason"], "capability_not_granted");
        assert_eq!(denied["risk"], "high");
        assert_eq!(document["decisions_truncated"], false);

        let report: Value =
            serde_json::from_str(&show_run_with_key(directory.path(), true, test_seal()).unwrap())
                .unwrap();
        assert_eq!(report["audit_verified"], true);
        assert_eq!(report["audit_error"], Value::Null);
        assert!(
            report["decisions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|decision| {
                    decision["subject"] == "audit.allowlist"
                        && decision["outcome"] == "denied"
                        && decision["reason"] == "capability_not_granted"
                }),
            "{report}"
        );
    }

    /// An invalid capability policy denies before any grant is consulted, and
    /// that denial is persisted in a real run record. The validation detail
    /// stays in the returned error while the audit keeps only the denial
    /// outcome, so policy material never reaches the record.
    #[test]
    fn invalid_policy_denial_is_persisted_to_the_run_record() {
        use std::collections::{BTreeMap, BTreeSet};

        let directory = tempfile::tempdir().unwrap();
        let registry = crate::manifest::Registry::default();
        registry.set_host_state(Some(crate::capabilities::CapabilityPolicy {
            version: crate::capabilities::CAPABILITY_POLICY_VERSION,
            applets: BTreeMap::new(),
            host: None,
            host_environment: BTreeSet::from(["CANARY_INVALID_HOST_ENV!".to_owned()]),
            deny_privileged: false,
            allow_wrappers: BTreeSet::new(),
        }));
        let recorder = Recorder::start(RecordStart {
            directory: directory.path(),
            program_source: b"run text.concat with parts []",
            plan: "plan",
            inputs: json!({}),
            registry: &registry,
            audit_key: Some(TEST_AUDIT_KEY),
            capability_policy_path: None,
            data_flow_policy_path: None,
            program_arguments: &[],
            allow: &[],
            what_if_fingerprint: None,
            working_directory: directory.path(),
        })
        .unwrap();
        let error = crate::capabilities::authorize_environment_variable(
            &registry,
            "audit.probe",
            "SOME_VAR",
        )
        .unwrap_err();
        assert!(error.to_string().contains("host_environment"), "{error:?}");
        assert!(!error.to_string().contains("CANARY"), "{error:?}");
        recorder
            .finish(&RunSummary {
                ok: false,
                exit_status: Some(1),
                error: Some("capability policy is invalid".to_owned()),
                output: Vec::new(),
            })
            .unwrap();

        let bytes = std::fs::read(directory.path().join(super::RUN_FILE)).unwrap();
        assert!(
            !String::from_utf8_lossy(&bytes).contains("CANARY"),
            "invalid policy material reached the record"
        );
        let document = run_document(&directory);
        let decisions = document["decisions"].as_array().unwrap();
        let denied = decisions
            .iter()
            .find(|decision| {
                decision["subject"] == "audit.probe" && decision["action"] == "environment.read"
            })
            .expect("the invalid-policy denial is in the persisted log");
        assert_eq!(denied["outcome"], "denied");
        assert_eq!(denied["reason"], "missing_grant");
        assert_eq!(denied["risk"], "high");

        let report: Value =
            serde_json::from_str(&show_run_with_key(directory.path(), true, test_seal()).unwrap())
                .unwrap();
        assert_eq!(report["audit_verified"], true);
        assert_eq!(report["audit_error"], Value::Null);
    }

    /// Pushing past the in-memory window still persists an honest bounded
    /// audit: the newest decisions survive, the lifetime total accounts for
    /// the dropped prefix, and the truncated chain still verifies.
    #[test]
    fn persisted_audit_over_in_memory_overflow_keeps_newest_and_verifies() {
        let directory = tempfile::tempdir().unwrap();
        let registry = crate::manifest::Registry::default();
        let recorder = Recorder::start(RecordStart {
            directory: directory.path(),
            program_source: b"run text.concat with parts []",
            plan: "plan",
            inputs: json!({}),
            registry: &registry,
            audit_key: Some(TEST_AUDIT_KEY),
            capability_policy_path: None,
            data_flow_policy_path: None,
            program_arguments: &[],
            allow: &[],
            what_if_fingerprint: None,
            working_directory: directory.path(),
        })
        .unwrap();
        // Six times the persisted bound also exceeds the larger in-memory
        // window, so the dropped prefix spans both bounds.
        for _ in 0..MAX_AUDIT_DECISIONS * 6 {
            security::record_policy_decision(
                &registry,
                "audit.noise",
                "effect:text.transform",
                None,
                PolicyRisk::Low,
                PolicyDecisionOutcome::Approved,
                PolicyDecisionReason::PolicyMatched,
            );
        }
        recorder
            .finish(&RunSummary {
                ok: true,
                exit_status: Some(0),
                error: None,
                output: Vec::new(),
            })
            .unwrap();

        let total = security::policy_decision_total(&registry);
        assert!(
            total >= (MAX_AUDIT_DECISIONS * 6) as u64,
            "the lifetime total must count every push, got {total}"
        );
        let document = run_document(&directory);
        let decisions = document["decisions"].as_array().unwrap();
        assert_eq!(decisions.len(), MAX_AUDIT_DECISIONS);
        assert_eq!(document["decision_count"].as_u64().unwrap(), total);
        assert_eq!(document["decisions_truncated"], true);
        let first = decisions.first().unwrap()["sequence"].as_u64().unwrap();
        let last = decisions.last().unwrap()["sequence"].as_u64().unwrap();
        assert_eq!(
            last, total,
            "the persisted tail must end at the lifetime total"
        );
        assert_eq!(
            first,
            total - MAX_AUDIT_DECISIONS as u64 + 1,
            "the persisted tail must be the newest decisions"
        );
        for window in decisions.windows(2) {
            assert_eq!(
                window[1]["sequence"].as_u64().unwrap(),
                window[0]["sequence"].as_u64().unwrap() + 1,
                "the persisted tail must stay contiguous"
            );
        }
        let bytes = std::fs::read(directory.path().join(super::RUN_FILE)).unwrap();
        assert!(bytes.len() < MAX_RUN_BYTES, "{}", bytes.len());

        let report: Value =
            serde_json::from_str(&show_run_with_key(directory.path(), true, test_seal()).unwrap())
                .unwrap();
        assert_eq!(report["audit_verified"], true);
        assert_eq!(report["decision_count"], total);
    }

    fn checkpoint_digest() -> String {
        "a".repeat(64)
    }

    #[test]
    fn records_without_a_checkpoint_have_no_checkpoint_field_or_line() {
        let directory = tempfile::tempdir().unwrap();
        let registry = crate::manifest::Registry::default();
        let recorder = start_model_recorder(&directory, &registry);
        finish_model_recorder(&recorder);
        assert!(run_document(&directory).get("checkpoint").is_none());
        let text = show_run_with_key(directory.path(), false, test_seal()).unwrap();
        assert!(!text.contains("checkpoint lineage"), "{text}");
        let report: Value =
            serde_json::from_str(&show_run_with_key(directory.path(), true, test_seal()).unwrap())
                .unwrap();
        assert!(report.get("checkpoint").is_none());
    }

    #[test]
    fn checkpoint_digest_is_sealed_and_shown_once_set() {
        let directory = tempfile::tempdir().unwrap();
        let registry = crate::manifest::Registry::default();
        let recorder = start_model_recorder(&directory, &registry);
        recorder.set_checkpoint(&checkpoint_digest()).unwrap();
        finish_model_recorder(&recorder);
        assert_eq!(run_document(&directory)["checkpoint"], checkpoint_digest());
        let text = show_run_with_key(directory.path(), false, test_seal()).unwrap();
        assert!(
            text.contains(&format!("checkpoint lineage: {}", checkpoint_digest())),
            "{text}"
        );
        let report: Value =
            serde_json::from_str(&show_run_with_key(directory.path(), true, test_seal()).unwrap())
                .unwrap();
        assert_eq!(report["checkpoint"], checkpoint_digest());
        let stored = StoredRecord::open(directory.path()).unwrap();
        assert!(matches!(
            stored.record_integrity(&test_seal()),
            RecordVerification::Verified
        ));
        // The digest is inside the sealed document, so changing it after the run breaks the seal.
        let mut edited = run_document(&directory);
        edited["checkpoint"] = json!("b".repeat(64));
        std::fs::write(
            directory.path().join(super::RUN_FILE),
            serde_json::to_string_pretty(&edited).unwrap(),
        )
        .unwrap();
        let stored = StoredRecord::open(directory.path()).unwrap();
        assert!(matches!(
            stored.record_integrity(&test_seal()),
            RecordVerification::Untrusted { .. }
        ));
    }

    #[test]
    fn checkpoint_digest_must_be_64_hex_characters() {
        let directory = tempfile::tempdir().unwrap();
        let registry = crate::manifest::Registry::default();
        let recorder = start_model_recorder(&directory, &registry);
        assert!(recorder.set_checkpoint("not-a-digest").is_err());
        assert!(recorder.set_checkpoint(&"g".repeat(64)).is_err());
        finish_model_recorder(&recorder);
        assert!(run_document(&directory).get("checkpoint").is_none());
    }
}
