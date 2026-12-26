//! Installation and desktop-session checks behind `execute doctor` (#424).
//!
//! Every check reads its facts through [`Environment`], so the tests run against a
//! fake and never touch the real machine. [`SystemEnvironment`] is the only
//! implementation that reads the process environment, the file system, PATH or a
//! helper binary.
//!
//! Where each requirement comes from:
//! - Helpers: `src/runtime.rs` (`bundled_helper`) looks for `execute-applet` and
//!   `execute-model` beside the running executable (`.exe` on Windows), refuses a
//!   symbolic link, and runs `<name> --version`, which must print `<name> <version>`
//!   exactly (`verify_helper_version_handshake`).
//! - Manifests: `src/main.rs` (`manifest_candidates`) looks in `<install>/manifests` and
//!   `<install>/share/execute/manifests`, where `<install>` is the parent of the
//!   executable's directory. `src/bundled_manifests.rs` (`directory_matches`) loads a
//!   directory from the compiled-in index only when its JSON names match the index.
//!   Without a directory `Registry::default()` is empty (`src/manifest.rs`), so no
//!   applet resolves.
//! - Home: `src/home.rs` (`expand_home_path`) reads HOME, then USERPROFILE.
//! - State: `src/agent/what_if_key.rs` (`key_path`) is the only state location in the
//!   code: `LOCALAPPDATA\execute` on Windows, otherwise `$XDG_STATE_HOME` (absolute) or
//!   `$HOME/.local/state`, then `execute`.
//! - Cache: there is no default cache location; `--cache-dir` names one per run.
//! - Desktop: `src/desktop.rs` (`verified_xdg_runtime_directory`) requires an absolute
//!   `XDG_RUNTIME_DIR`. The Hyprland event socket is
//!   `$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/.socket2.sock`
//!   (`docs/applet-contracts.md`). No code reads `WAYLAND_DISPLAY`, so that check is
//!   advisory.

use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;

/// Protocol id of the `--json` rendering, in the `execute.<name>/<n>` house style.
pub const PROTOCOL: &str = "execute.doctor/1";
/// Protocol id of dry-run recovery ranking JSON output (#390).
pub const RECOVERY_PROTOCOL: &str = "execute.doctor.recovery/1";
/// Stable check id for dry-run recovery ranking diagnostics (#390).
pub const RECOVERY_DRY_RUN_ID: &str = "recovery.dry-run";

pub use crate::model_schema::recovery::{
    rank_recovery_actions, redact_failure_context, ActionReversibility, BlastRadius, Decider,
    EvaluatedFaultHint, EvidenceBundle, ExcludedAction, ExclusionReason, FailureContext, FaultHint,
    IncidentState, RankedActionScore, RankingReason, RankingStatus, Reason, RecoveryActionSpec,
    RecoveryRankingDecision, RecoveryRankingPolicy, RefusedAdvisoryAction, ScoreBreakdown,
    TriedAction, DEFAULT_FAULT_HINT_MINIMUM_CONFIDENCE, DEFAULT_MINIMUM_CONFIDENCE, ESCALATE,
    EVENT_LIMIT, FAILED_ACTION_LIMIT, STDERR_TAIL_LIMIT,
};

/// Helper binaries the runtime looks for beside the running executable:
/// (check id, title, binary name without `.exe`, trust check id, trust check title).
const HELPERS: [(&str, &str, &str, &str, &str); 2] = [
    (
        "helpers.execute-applet",
        "Helper binary execute-applet",
        "execute-applet",
        "helpers.execute-applet.trust",
        "Helper trust execute-applet",
    ),
    (
        "helpers.execute-model",
        "Helper binary execute-model",
        "execute-model",
        "helpers.execute-model.trust",
        "Helper trust execute-model",
    ),
];

const BUNDLED_INDEX_ID: &str = "manifests.bundled-index";
const MANIFEST_DIR_ID: &str = "manifests.directory";
const HOME_ID: &str = "dirs.home";
const STATE_ID: &str = "dirs.state";
const CACHE_ID: &str = "dirs.cache";
const XDG_RUNTIME_ID: &str = "desktop.xdg-runtime-dir";
const XDG_PRIVATE_ID: &str = "desktop.xdg-runtime-dir.private";
const HYPRLAND_ID: &str = "desktop.hyprland-signature";
const WAYLAND_ID: &str = "desktop.wayland-display";
const FEATURES_ID: &str = "build.features";

/// How many differing manifest names a detail line lists before it only counts the rest.
const LISTED_NAMES: usize = 10;

const INSTALL_REMEDY: &str = "reinstall so execute, execute-model and execute-applet sit in one directory at the same version (docs/releases.md)";
const MANIFEST_REMEDY: &str = "install manifests/ beside bin/ or under share/execute/ (docs/releases.md); without it no applet resolves";

/// Outcome of one check. `Skipped` means the check does not apply here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Ok,
    Warn,
    Fail,
    Skipped,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Status::Ok => "ok",
            Status::Warn => "warn",
            Status::Fail => "fail",
            Status::Skipped => "skipped",
        }
    }
}

/// One verified fact about the installation or the desktop session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Check {
    pub id: &'static str,
    pub title: &'static str,
    pub status: Status,
    /// One line describing what was found.
    pub detail: String,
    /// One line saying what to do, present for problems only.
    pub remedy: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    Linux,
    MacOs,
    Windows,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileKind {
    Missing,
    File,
    Directory,
    Symlink,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirState {
    Writable,
    /// Does not exist yet, and its nearest existing parent is writable.
    Absent,
    NotWritable,
    NotADirectory,
}

/// Every fact the checks read. Only [`SystemEnvironment`] touches the real machine.
pub trait Environment {
    fn platform(&self) -> Platform;
    /// The version this build reports; helper binaries must report the same one.
    fn build_version(&self) -> &str;
    /// The raw value of an environment variable, empty values included.
    fn env_var(&self, name: &str) -> Option<String>;
    /// The running executable, the anchor for helpers and manifests.
    fn current_exe(&self) -> Option<PathBuf>;
    /// The kind of entry at `path`, without following a final symbolic link.
    fn file_kind(&self, path: &Path) -> Result<FileKind, String>;
    /// Whether a directory can be written, or whether it would be created there.
    fn dir_state(&self, path: &Path) -> DirState;
    /// Entry names in a directory.
    fn list_names(&self, dir: &Path) -> Result<Vec<String>, String>;
    /// Runs `<helper> --version` and returns its trimmed standard output.
    fn helper_version(&self, helper: &Path) -> Result<String, String>;
    /// The first executable of that name on PATH.
    fn find_on_path(&self, binary: &str) -> Option<PathBuf>;
    /// File names of the manifests compiled into this binary.
    fn bundled_manifest_files(&self) -> Result<Vec<String>, String>;
    /// File name and SHA-256 (lowercase hex) of each manifest compiled into this binary.
    fn bundled_manifest_digests(&self) -> Result<Vec<(String, String)>, String>;
    /// SHA-256 (lowercase hex) of the bytes of a file, computed as the registry
    /// fingerprints a loaded manifest.
    fn file_digest(&self, path: &Path) -> Result<String, String>;
    /// Whether the helper passes the same gate the runtime applies before running it
    /// (`src/runtime.rs`, `bundled_helper`). `name` labels the refusal.
    fn helper_trust(&self, helper: &Path, name: &str) -> Result<(), String>;
    /// The effective user id of this process, when the platform has one.
    fn current_uid(&self) -> Option<u32>;
    /// The owner user id and permission bits (`mode & 0o777`) of a path, without
    /// following a final symbolic link.
    fn unix_owner_and_mode(&self, path: &Path) -> Result<(u32, u32), String>;
}

/// The real machine: process environment, file system, PATH and helper processes.
pub struct SystemEnvironment;

impl Environment for SystemEnvironment {
    fn platform(&self) -> Platform {
        if cfg!(target_os = "linux") {
            Platform::Linux
        } else if cfg!(target_os = "macos") {
            Platform::MacOs
        } else if cfg!(windows) {
            Platform::Windows
        } else {
            Platform::Other
        }
    }

    fn build_version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    fn env_var(&self, name: &str) -> Option<String> {
        std::env::var_os(name).map(|value| value.to_string_lossy().into_owned())
    }

    fn current_exe(&self) -> Option<PathBuf> {
        std::env::current_exe().ok()
    }

    fn file_kind(&self, path: &Path) -> Result<FileKind, String> {
        match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.file_type().is_symlink() => Ok(FileKind::Symlink),
            Ok(metadata) if metadata.is_dir() => Ok(FileKind::Directory),
            Ok(_) => Ok(FileKind::File),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(FileKind::Missing),
            Err(error) => Err(error.to_string()),
        }
    }

    /// Writability is probed by creating and removing a small file, because the
    /// permission bits alone do not answer for ACLs or read-only mounts.
    fn dir_state(&self, path: &Path) -> DirState {
        match fs::metadata(path) {
            Ok(metadata) if metadata.is_dir() => {
                if probe_writable(path) {
                    DirState::Writable
                } else {
                    DirState::NotWritable
                }
            }
            Ok(_) => DirState::NotADirectory,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let existing = path
                    .ancestors()
                    .skip(1)
                    .find(|candidate| candidate.exists());
                match existing {
                    Some(parent) if parent.is_dir() && probe_writable(parent) => DirState::Absent,
                    _ => DirState::NotWritable,
                }
            }
            Err(_) => DirState::NotWritable,
        }
    }

    fn list_names(&self, dir: &Path) -> Result<Vec<String>, String> {
        let mut names = Vec::new();
        for entry in fs::read_dir(dir).map_err(|error| error.to_string())? {
            let entry = entry.map_err(|error| error.to_string())?;
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
        Ok(names)
    }

    fn helper_version(&self, helper: &Path) -> Result<String, String> {
        let output = std::process::Command::new(helper)
            .arg("--version")
            .stdin(Stdio::null())
            .output()
            .map_err(|error| error.to_string())?;
        if !output.status.success() {
            return Err(format!("exited with {}", output.status));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    fn find_on_path(&self, binary: &str) -> Option<PathBuf> {
        let path = std::env::var_os("PATH")?;
        let suffixes: &[&str] = if cfg!(windows) { &["", ".exe"] } else { &[""] };
        std::env::split_paths(&path)
            .flat_map(|dir| {
                suffixes
                    .iter()
                    .map(move |suffix| dir.join(format!("{binary}{suffix}")))
            })
            .find(|candidate| candidate.is_file())
    }

    fn bundled_manifest_files(&self) -> Result<Vec<String>, String> {
        let index = crate::bundled_manifests::index().map_err(|error| format!("{error:#}"))?;
        Ok(index
            .entries()
            .iter()
            .map(|entry| entry.file().to_owned())
            .collect())
    }

    fn bundled_manifest_digests(&self) -> Result<Vec<(String, String)>, String> {
        let index = crate::bundled_manifests::index().map_err(|error| format!("{error:#}"))?;
        Ok(index
            .entries()
            .iter()
            .map(|entry| (entry.file().to_owned(), entry.sha256().to_owned()))
            .collect())
    }

    fn file_digest(&self, path: &Path) -> Result<String, String> {
        let mut file = fs::File::open(path).map_err(|error| error.to_string())?;
        let size = file.metadata().map_err(|error| error.to_string())?.len();
        let digest = crate::manifest::fingerprint_exact(&mut file, size)
            .map_err(|error| error.to_string())?;
        Ok(digest.iter().map(|byte| format!("{byte:02x}")).collect())
    }

    fn helper_trust(&self, helper: &Path, name: &str) -> Result<(), String> {
        let label = format!("bundled {name} helper");
        let metadata = crate::security::verify_trusted_input_file(helper, &label)
            .map_err(|error| format!("{error:#}"))?;
        if !metadata.is_file() || !crate::platform::executable(&metadata) {
            return Err(format!("{} is not an executable file", helper.display()));
        }
        let recorded = crate::security::recorded_bundled_helper_sha256(helper)
            .map_err(|error| format!("{error:#}"))?;
        crate::security::verify_bundled_helper(helper, recorded.as_deref())
            .map_err(|error| format!("{error:#}"))
    }

    fn current_uid(&self) -> Option<u32> {
        #[cfg(unix)]
        {
            Some(crate::platform::unix_ffi::effective_uid())
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    fn unix_owner_and_mode(&self, path: &Path) -> Result<(u32, u32), String> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let metadata = fs::symlink_metadata(path).map_err(|error| error.to_string())?;
            Ok((metadata.uid(), metadata.mode() & 0o777))
        }
        #[cfg(not(unix))]
        {
            Err(format!(
                "owner and mode are not checked on this platform: {}",
                path.display()
            ))
        }
    }
}

fn probe_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".execute-doctor-probe-{}", std::process::id()));
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// Run every check in a fixed order. Stable ids make the output safe to script against.
pub fn run_checks(env: &dyn Environment) -> Vec<Check> {
    let mut checks = Vec::new();
    for (id, title, name, trust_id, trust_title) in HELPERS {
        checks.extend(check_helper(
            env,
            (id, title, name),
            (trust_id, trust_title),
        ));
    }
    checks.push(check_bundled_index(env));
    checks.push(check_manifest_dir(env));
    checks.push(check_home(env));
    checks.push(check_state(env));
    checks.push(check(
        CACHE_ID,
        "Cache directory",
        Status::Skipped,
        "no default cache directory; run and resume take --cache-dir",
        None,
    ));
    checks.extend(desktop_checks(env));
    checks.push(check_build_features());
    checks
}

/// True when any check failed. Warnings and skipped checks do not fail the run.
pub fn has_failures(checks: &[Check]) -> bool {
    checks.iter().any(|check| check.status == Status::Fail)
}

/// The stable `--json` rendering, protocol [`PROTOCOL`].
pub fn render_json(checks: &[Check], build_version: &str) -> Value {
    let count = |status: Status| checks.iter().filter(|check| check.status == status).count();
    json!({
        "protocol": PROTOCOL,
        "execute_version": build_version,
        "ok": !has_failures(checks),
        "counts": {
            "ok": count(Status::Ok),
            "warn": count(Status::Warn),
            "fail": count(Status::Fail),
            "skipped": count(Status::Skipped),
        },
        "checks": checks.iter().map(|check| json!({
            "id": check.id,
            "title": check.title,
            "status": check.status.label(),
            "detail": check.detail,
            "remedy": check.remedy,
        })).collect::<Vec<_>>(),
    })
}

/// The plain text rendering: one line per check, a `fix:` line under each problem.
pub fn render_text(checks: &[Check]) -> String {
    let mut out = String::new();
    for check in checks {
        let tag = format!("[{}]", check.status.label());
        let _ = writeln!(
            out,
            "{tag:<10}{} ({}): {}",
            check.title, check.id, check.detail
        );
        if let Some(remedy) = &check.remedy {
            let _ = writeln!(out, "          fix: {remedy}");
        }
    }
    let count = |status: Status| checks.iter().filter(|check| check.status == status).count();
    let _ = writeln!(
        out,
        "{} failed, {} warnings, {} skipped, {} ok",
        count(Status::Fail),
        count(Status::Warn),
        count(Status::Skipped),
        count(Status::Ok)
    );
    out
}

/// Evaluate a recovery ranking policy in dry-run mode (#390) without mutating
/// incident state or affecting the default `run_checks` installation report.
pub fn run_recovery_dry_run(
    policy: &RecoveryRankingPolicy,
    failure_context: &FailureContext,
    fault_hint: Option<&FaultHint>,
) -> RecoveryRankingDecision {
    let mut decision = rank_recovery_actions(policy, failure_context, fault_hint);
    decision.dry_run = true;
    decision
}

/// Build a single doctor [`Check`] describing the dry-run recovery ranking
/// outcome for operator review (#390). Raw secrets are never included.
pub fn recovery_dry_run_check(
    policy: &RecoveryRankingPolicy,
    failure_context: &FailureContext,
    fault_hint: Option<&FaultHint>,
) -> Check {
    let decision = run_recovery_dry_run(policy, failure_context, fault_hint);
    recovery_decision_to_check(&decision)
}

fn recovery_decision_to_check(decision: &RecoveryRankingDecision) -> Check {
    let title = "Recovery ranking dry-run";
    let decider = match decision.decided_by {
        Decider::Policy => "policy",
        Decider::Model => "model",
    };
    let evidence_prefix = decision
        .evidence_sha256
        .as_deref()
        .map(|hash| hash.get(..12).unwrap_or(hash))
        .unwrap_or("none");

    match decision.status {
        RankingStatus::SkippedOnSuccess => check(
            RECOVERY_DRY_RUN_ID,
            title,
            Status::Skipped,
            "no fault present; ranking skipped on success path",
            None,
        ),
        RankingStatus::TableMatched => check(
            RECOVERY_DRY_RUN_ID,
            title,
            Status::Ok,
            format!(
                "dry-run would run `{}` via table row {} (decided_by={decider}, reason={})",
                decision.selected_action.as_deref().unwrap_or(ESCALATE),
                decision.table_row.unwrap_or(0),
                decision.reason.as_str(),
            ),
            None,
        ),
        RankingStatus::Ranked => {
            let action = decision.selected_action.as_deref().unwrap_or(ESCALATE);
            let confidence = decision
                .confidence
                .map(|value| format!("{value}%"))
                .unwrap_or_else(|| "deterministic".to_owned());
            let score = decision
                .ranked
                .iter()
                .find(|entry| entry.action == action)
                .map(|entry| entry.score.total_score)
                .unwrap_or(0);
            check(
                RECOVERY_DRY_RUN_ID,
                title,
                Status::Ok,
                format!(
                    "dry-run would run `{action}` (decided_by={decider}, reason={}, score={score}, confidence={confidence}, redactions={}, evidence={evidence_prefix})",
                    decision.reason.as_str(),
                    decision.redaction_count,
                ),
                None,
            )
        }
        RankingStatus::Escalated => {
            let refused = decision
                .refused_advisory_action
                .as_ref()
                .map(|entry| format!(", refused=`{}`", entry.action))
                .unwrap_or_default();
            check(
                RECOVERY_DRY_RUN_ID,
                title,
                Status::Warn,
                format!(
                    "dry-run would escalate (decided_by={decider}, reason={}{refused}, redactions={}, evidence={evidence_prefix})",
                    decision.reason.as_str(),
                    decision.redaction_count,
                ),
                Some("review the fault evidence and declared reversible recovery actions before retrying"),
            )
        }
        RankingStatus::UnmatchedFail => check(
            RECOVERY_DRY_RUN_ID,
            title,
            Status::Warn,
            "no recovery row matched and unmatched=fail stops the run unchanged",
            Some("add a matching recovery row or set unmatched to rank or escalate"),
        ),
    }
}

/// Stable JSON rendering of a dry-run recovery ranking report (#390).
pub fn render_recovery_dry_run_json(
    policy: &RecoveryRankingPolicy,
    failure_context: &FailureContext,
    fault_hint: Option<&FaultHint>,
) -> Value {
    let decision = run_recovery_dry_run(policy, failure_context, fault_hint);
    let summary_check = recovery_decision_to_check(&decision);
    json!({
        "protocol": RECOVERY_PROTOCOL,
        "dry_run": true,
        "check": {
            "id": summary_check.id,
            "title": summary_check.title,
            "status": summary_check.status.label(),
            "detail": summary_check.detail,
            "remedy": summary_check.remedy,
        },
        "decision": decision,
    })
}

/// Human-readable dry-run report for operator triage (#390).
pub fn render_recovery_dry_run_text(
    policy: &RecoveryRankingPolicy,
    failure_context: &FailureContext,
    fault_hint: Option<&FaultHint>,
) -> String {
    let decision = run_recovery_dry_run(policy, failure_context, fault_hint);
    let summary_check = recovery_decision_to_check(&decision);
    let mut out = String::new();
    let tag = format!("[{}]", summary_check.status.label());
    let _ = writeln!(
        out,
        "{tag:<10}{} ({}): {}",
        summary_check.title, summary_check.id, summary_check.detail
    );
    if let Some(remedy) = &summary_check.remedy {
        let _ = writeln!(out, "          fix: {remedy}");
    }
    if let Some(hash) = &decision.evidence_sha256 {
        let _ = writeln!(out, "          evidence_sha256: {hash}");
    }
    if !decision.eligible_labels.is_empty() {
        let _ = writeln!(
            out,
            "          eligible_labels: {}",
            decision.eligible_labels.join(", ")
        );
    }
    if let Some(hint) = &decision.fault_hint {
        let _ = writeln!(
            out,
            "          fault_hint: code={} confidence={} accepted={}",
            hint.code.as_str(),
            hint.confidence,
            hint.accepted
        );
    }
    for entry in &decision.ranked {
        let _ = writeln!(
            out,
            "          candidate `{}`: total={} (rev={} pre={} blast={} penalty={}) radius={}",
            entry.action,
            entry.score.total_score,
            entry.score.reversibility_score,
            entry.score.precondition_score,
            entry.score.blast_radius_score,
            entry.score.tried_penalty,
            entry.blast_radius.as_str(),
        );
    }
    for excluded in &decision.excluded_actions {
        let _ = writeln!(
            out,
            "          excluded `{}`: {}",
            excluded.action,
            excluded.reason.as_str()
        );
    }
    out
}

fn check(
    id: &'static str,
    title: &'static str,
    status: Status,
    detail: impl Into<String>,
    remedy: Option<&str>,
) -> Check {
    Check {
        id,
        title,
        status,
        detail: one_line(detail.into()),
        remedy: remedy.map(|text| one_line(text.to_owned())),
    }
}

/// Keeps every detail and remedy on one line, whatever a child process printed.
fn one_line(text: String) -> String {
    text.replace(['\r', '\n'], " ")
}

fn var(env: &dyn Environment, name: &str) -> Option<String> {
    env.env_var(name).filter(|value| !value.is_empty())
}

/// The directories the runtime looks in for helpers and manifests, in the order
/// `src/main.rs` searches them.
fn manifest_candidates(env: &dyn Environment) -> Option<[PathBuf; 2]> {
    let exe = env.current_exe()?;
    let install_root = exe.parent()?.parent()?;
    Some([
        install_root.join("manifests"),
        install_root.join("share").join("execute").join("manifests"),
    ])
}

/// The version check and the trust check for one helper, in that order. The trust
/// gate decides first: `--version` runs only on a helper that passes it, because
/// the runtime refuses to run any other.
fn check_helper(
    env: &dyn Environment,
    (id, title, name): (&'static str, &'static str, &str),
    (trust_id, trust_title): (&'static str, &'static str),
) -> Vec<Check> {
    let path = match locate_helper(env, id, title, name) {
        Ok(path) => path,
        Err(located) => {
            let not_checked = format!("not checked; see {id}");
            return vec![
                located,
                check(trust_id, trust_title, Status::Skipped, not_checked, None),
            ];
        }
    };
    let file_name = path.file_name().map_or_else(
        || name.to_owned(),
        |file| file.to_string_lossy().into_owned(),
    );
    let dir = path.parent().map_or_else(
        || path.display().to_string(),
        |dir| dir.display().to_string(),
    );
    match env.helper_trust(&path, name) {
        Ok(()) => vec![
            helper_version_check(env, (id, title, name), &path, &file_name),
            check(
                trust_id,
                trust_title,
                Status::Ok,
                format!("{file_name} passes the trusted-input gate"),
                None,
            ),
        ],
        Err(error) => {
            let remedy = format!(
                "reinstall {name} from this release and remove write access for other users from {dir} and its parent directories; the runtime refuses the helper until then"
            );
            vec![
                check(
                    id,
                    title,
                    Status::Skipped,
                    format!("{file_name} is refused by the trusted-input gate, so --version was not run"),
                    None,
                ),
                check(
                    trust_id,
                    trust_title,
                    Status::Fail,
                    format!("{file_name} is refused by the trusted-input gate: {error}"),
                    Some(remedy.as_str()),
                ),
            ]
        }
    }
}

/// Finds the helper beside the running executable and proves it is a regular file.
/// A missing, linked or directory entry is returned as the failing check.
fn locate_helper(
    env: &dyn Environment,
    id: &'static str,
    title: &'static str,
    name: &str,
) -> Result<PathBuf, Check> {
    let file_name = if env.platform() == Platform::Windows {
        format!("{name}.exe")
    } else {
        name.to_owned()
    };
    let Some(dir) = env
        .current_exe()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
    else {
        return Err(check(
            id,
            title,
            Status::Fail,
            "cannot locate the running executable",
            Some("run execute from its installed bin directory"),
        ));
    };
    let path = dir.join(&file_name);
    match env.file_kind(&path) {
        Ok(FileKind::File) => Ok(path),
        Ok(FileKind::Missing) => Err(check(
            id,
            title,
            Status::Fail,
            format!(
                "{file_name} is not beside the executable in {}",
                dir.display()
            ),
            Some(INSTALL_REMEDY),
        )),
        Ok(FileKind::Symlink) => Err(check(
            id,
            title,
            Status::Fail,
            format!("{file_name} is a symbolic link; the runtime refuses links"),
            Some("replace the link with the real binary"),
        )),
        Ok(FileKind::Directory) => Err(check(
            id,
            title,
            Status::Fail,
            format!("{file_name} is a directory, not a binary"),
            Some(INSTALL_REMEDY),
        )),
        Err(error) => Err(check(
            id,
            title,
            Status::Fail,
            format!("cannot inspect {file_name}: {error}"),
            Some(INSTALL_REMEDY),
        )),
    }
}

fn helper_version_check(
    env: &dyn Environment,
    (id, title, name): (&'static str, &'static str, &str),
    path: &Path,
    file_name: &str,
) -> Check {
    let expected = format!("{name} {}", env.build_version());
    match env.helper_version(path) {
        Ok(reported) if reported == expected => check(
            id,
            title,
            Status::Ok,
            format!("{file_name} reports `{expected}`"),
            None,
        ),
        Ok(reported) => check(
            id,
            title,
            Status::Fail,
            format!("{file_name} reports `{reported}`, expected `{expected}`"),
            Some("rebuild or reinstall all three binaries from the same version"),
        ),
        Err(error) => check(
            id,
            title,
            Status::Fail,
            format!("{file_name} did not answer --version: {error}"),
            Some(INSTALL_REMEDY),
        ),
    }
}

fn check_bundled_index(env: &dyn Environment) -> Check {
    match env.bundled_manifest_files() {
        Err(error) => check(
            BUNDLED_INDEX_ID,
            "Bundled manifest index",
            Status::Fail,
            format!("the index compiled into this binary did not load: {error}"),
            Some("rebuild the binary; the index is part of it"),
        ),
        Ok(files) if files.is_empty() => check(
            BUNDLED_INDEX_ID,
            "Bundled manifest index",
            Status::Fail,
            "the index compiled into this binary lists no manifests",
            Some("rebuild the binary; the index is part of it"),
        ),
        Ok(files) => check(
            BUNDLED_INDEX_ID,
            "Bundled manifest index",
            Status::Ok,
            format!("{} bundled manifests indexed", files.len()),
            None,
        ),
    }
}

fn check_manifest_dir(env: &dyn Environment) -> Check {
    let title = "Manifest directory";
    let Some(candidates) = manifest_candidates(env) else {
        return check(
            MANIFEST_DIR_ID,
            title,
            Status::Fail,
            "cannot locate the running executable",
            Some("run execute from its installed bin directory"),
        );
    };
    let Some(root) = candidates.iter().find(|candidate| {
        matches!(
            env.file_kind(candidate),
            Ok(FileKind::Directory | FileKind::Symlink)
        )
    }) else {
        let searched = candidates
            .iter()
            .map(|candidate| candidate.display().to_string())
            .collect::<Vec<_>>()
            .join(" or ");
        return check(
            MANIFEST_DIR_ID,
            title,
            Status::Fail,
            format!("no manifest directory; looked in {searched}"),
            Some(MANIFEST_REMEDY),
        );
    };
    let actual: BTreeSet<String> = match env.list_names(root) {
        Ok(names) => names
            .into_iter()
            .filter(|name| name.ends_with(".json"))
            .collect(),
        Err(error) => {
            return check(
                MANIFEST_DIR_ID,
                title,
                Status::Fail,
                format!("cannot read {}: {error}", root.display()),
                Some("give this user read access to the manifest directory"),
            );
        }
    };
    let expected: BTreeSet<String> = match env.bundled_manifest_files() {
        Ok(files) => files.into_iter().collect(),
        Err(_) => {
            return check(
                MANIFEST_DIR_ID,
                title,
                Status::Skipped,
                "the bundled index did not load (see manifests.bundled-index)",
                None,
            );
        }
    };
    let missing: Vec<&String> = expected.difference(&actual).collect();
    let extra: Vec<&String> = actual.difference(&expected).collect();
    if let Some(first) = missing.first() {
        check(
            MANIFEST_DIR_ID,
            title,
            Status::Fail,
            format!(
                "{} lacks {} bundled manifest(s), first {first}",
                root.display(),
                missing.len()
            ),
            Some("restore the missing manifests from the release (docs/releases.md)"),
        )
    } else if let Some(first) = extra.first() {
        check(
            MANIFEST_DIR_ID,
            title,
            Status::Warn,
            format!(
                "{} has {} manifest(s) the bundled index does not list, first {first}",
                root.display(),
                extra.len()
            ),
            Some("remove the extra files; the directory then matches the bundled index"),
        )
    } else {
        let digests = match env.bundled_manifest_digests() {
            Ok(digests) => digests,
            Err(_) => {
                return check(
                    MANIFEST_DIR_ID,
                    title,
                    Status::Skipped,
                    "the bundled index did not load (see manifests.bundled-index)",
                    None,
                );
            }
        };
        let differing = differing_manifests(env, root, &digests);
        if differing.is_empty() {
            check(
                MANIFEST_DIR_ID,
                title,
                Status::Ok,
                format!(
                    "{} holds the {} bundled manifests",
                    root.display(),
                    expected.len()
                ),
                None,
            )
        } else {
            check(
                MANIFEST_DIR_ID,
                title,
                Status::Fail,
                format!(
                    "{} has {} manifest(s) whose bytes differ from the bundled index: {}",
                    root.display(),
                    differing.len(),
                    listed_names(&differing)
                ),
                Some("restore the listed manifests from the release (docs/releases.md); this binary runs only the bytes it was built with"),
            )
        }
    }
}

/// Names of the bundled manifests whose bytes in `root` do not hash to the indexed
/// SHA-256, in name order. A file that cannot be read counts as differing.
fn differing_manifests(
    env: &dyn Environment,
    root: &Path,
    digests: &[(String, String)],
) -> Vec<String> {
    let mut differing: Vec<String> = digests
        .iter()
        .filter(|(name, digest)| {
            !matches!(
                env.file_digest(&root.join(name)),
                Ok(actual) if actual == *digest
            )
        })
        .map(|(name, _)| name.clone())
        .collect();
    differing.sort();
    differing
}

/// The first [`LISTED_NAMES`] names, then a count of the rest.
fn listed_names(names: &[String]) -> String {
    let shown = names
        .iter()
        .take(LISTED_NAMES)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if names.len() > LISTED_NAMES {
        format!("{shown} and {} more", names.len() - LISTED_NAMES)
    } else {
        shown
    }
}

fn check_home(env: &dyn Environment) -> Check {
    let Some(home) = var(env, "HOME").or_else(|| var(env, "USERPROFILE")) else {
        return check(
            HOME_ID,
            "Home directory",
            Status::Fail,
            "neither HOME nor USERPROFILE is set, so ~ paths cannot expand",
            Some("set HOME to this user's home directory"),
        );
    };
    dir_check(
        env,
        HOME_ID,
        "Home directory",
        Path::new(&home),
        "give this user write access to the home directory, or set HOME to one that is writable",
    )
}

/// The state directory, resolved the way `src/agent/what_if_key.rs` resolves it.
fn state_dir(env: &dyn Environment) -> Result<PathBuf, String> {
    if env.platform() == Platform::Windows {
        let base = var(env, "LOCALAPPDATA").ok_or("LOCALAPPDATA is not set")?;
        return Ok(PathBuf::from(base).join("execute"));
    }
    let base = match var(env, "XDG_STATE_HOME") {
        Some(path) if path.starts_with('/') => PathBuf::from(path),
        _ => {
            let home = var(env, "HOME").ok_or("HOME is not set")?;
            PathBuf::from(home).join(".local").join("state")
        }
    };
    Ok(base.join("execute"))
}

fn check_state(env: &dyn Environment) -> Check {
    let remedy = "give this user write access to the state directory, or point XDG_STATE_HOME (LOCALAPPDATA on Windows) at a writable location";
    match state_dir(env) {
        Ok(path) => dir_check(env, STATE_ID, "State directory", &path, remedy),
        Err(error) => check(
            STATE_ID,
            "State directory",
            Status::Fail,
            format!("the state directory does not resolve: {error}"),
            Some("set HOME (or LOCALAPPDATA on Windows) so the state directory resolves"),
        ),
    }
}

fn dir_check(
    env: &dyn Environment,
    id: &'static str,
    title: &'static str,
    path: &Path,
    remedy: &str,
) -> Check {
    match env.dir_state(path) {
        DirState::Writable => check(
            id,
            title,
            Status::Ok,
            format!("{} is writable", path.display()),
            None,
        ),
        DirState::Absent => check(
            id,
            title,
            Status::Ok,
            format!(
                "{} does not exist yet; its parent is writable",
                path.display()
            ),
            None,
        ),
        DirState::NotWritable => check(
            id,
            title,
            Status::Fail,
            format!("{} is not writable", path.display()),
            Some(remedy),
        ),
        DirState::NotADirectory => check(
            id,
            title,
            Status::Fail,
            format!("{} is not a directory", path.display()),
            Some(remedy),
        ),
    }
}

/// The desktop-session checks, decided from environment variables only. They do not
/// inspect the runtime directory's owner or mode, which `src/desktop.rs` enforces
/// when a program starts.
fn desktop_checks(env: &dyn Environment) -> Vec<Check> {
    if env.platform() != Platform::Linux {
        let detail = "desktop session checks apply to Linux only";
        return vec![
            check(
                XDG_RUNTIME_ID,
                "XDG_RUNTIME_DIR",
                Status::Skipped,
                detail,
                None,
            ),
            check_xdg_private(env),
            check(
                HYPRLAND_ID,
                "Hyprland session",
                Status::Skipped,
                detail,
                None,
            ),
            check(WAYLAND_ID, "Wayland display", Status::Skipped, detail, None),
        ];
    }
    let xdg = match var(env, "XDG_RUNTIME_DIR") {
        None => check(
            XDG_RUNTIME_ID,
            "XDG_RUNTIME_DIR",
            Status::Fail,
            "XDG_RUNTIME_DIR is not set",
            Some("log in through systemd-logind or another session manager that sets it"),
        ),
        Some(path) if !path.starts_with('/') => check(
            XDG_RUNTIME_ID,
            "XDG_RUNTIME_DIR",
            Status::Fail,
            format!("XDG_RUNTIME_DIR is `{path}`, not an absolute path"),
            Some("set XDG_RUNTIME_DIR to an absolute private directory such as /run/user/<uid>"),
        ),
        Some(path) => check(
            XDG_RUNTIME_ID,
            "XDG_RUNTIME_DIR",
            Status::Ok,
            format!("XDG_RUNTIME_DIR is {path} (owner and mode not inspected)"),
            None,
        ),
    };
    let hyprland = match var(env, "HYPRLAND_INSTANCE_SIGNATURE") {
        None => check(
            HYPRLAND_ID,
            "Hyprland session",
            Status::Warn,
            "HYPRLAND_INSTANCE_SIGNATURE is not set, so this is not a Hyprland session",
            Some("run from a Hyprland session; hypr.* applets need it"),
        ),
        Some(signature) => check(
            HYPRLAND_ID,
            "Hyprland session",
            Status::Ok,
            format!("HYPRLAND_INSTANCE_SIGNATURE is set; its event socket is $XDG_RUNTIME_DIR/hypr/{signature}/.socket2.sock"),
            None,
        ),
    };
    let wayland = match var(env, "WAYLAND_DISPLAY") {
        None => check(
            WAYLAND_ID,
            "Wayland display",
            Status::Warn,
            "WAYLAND_DISPLAY is not set, so no Wayland compositor is advertised",
            Some("start the session from Wayland; this check is advisory"),
        ),
        Some(display) => check(
            WAYLAND_ID,
            "Wayland display",
            Status::Ok,
            format!("WAYLAND_DISPLAY is {display}"),
            None,
        ),
    };
    vec![xdg, check_xdg_private(env), hyprland, wayland]
}

/// The XDG Base Directory rule for `XDG_RUNTIME_DIR` (the specification requires a
/// directory owned by the user with mode 0700), checked on Unix. The runtime's own
/// check is `verified_xdg_runtime_directory` in `src/desktop.rs`. Each violation is
/// reported with its own remedy. Other platforms skip it.
fn check_xdg_private(env: &dyn Environment) -> Check {
    let title = "XDG_RUNTIME_DIR owner and mode";
    if !matches!(env.platform(), Platform::Linux | Platform::MacOs) {
        return check(
            XDG_PRIVATE_ID,
            title,
            Status::Skipped,
            "owner and mode rules apply to Unix only",
            None,
        );
    }
    let Some(configured) = var(env, "XDG_RUNTIME_DIR") else {
        return check(
            XDG_PRIVATE_ID,
            title,
            Status::Skipped,
            "XDG_RUNTIME_DIR is not set; see desktop.xdg-runtime-dir",
            None,
        );
    };
    if !configured.starts_with('/') {
        return check(
            XDG_PRIVATE_ID,
            title,
            Status::Skipped,
            "XDG_RUNTIME_DIR is not absolute; see desktop.xdg-runtime-dir",
            None,
        );
    }
    let Some(uid) = env.current_uid() else {
        return check(
            XDG_PRIVATE_ID,
            title,
            Status::Skipped,
            "the current user id is not available on this platform",
            None,
        );
    };
    let path = PathBuf::from(&configured);
    let shown = path.display();
    // Each violation: (what is wrong, what to do about it).
    let mut violations: Vec<(String, String)> = Vec::new();
    match env.file_kind(&path) {
        Ok(FileKind::Directory) => match env.unix_owner_and_mode(&path) {
            Ok((owner, mode)) => {
                if owner != uid {
                    violations.push((
                        format!("{shown} is owned by uid {owner}, not uid {uid}"),
                        format!("make this user own {shown} (or log in again so the session manager creates it)"),
                    ));
                }
                if mode != 0o700 {
                    violations.push((
                        format!("{shown} has mode {mode:04o}, not 0700"),
                        format!("run chmod 0700 on {shown}"),
                    ));
                }
            }
            Err(error) => violations.push((
                format!("cannot read the owner and mode of {shown}: {error}"),
                format!("give this user access to {shown}, or log in again so the session manager creates it"),
            )),
        },
        Ok(FileKind::Missing) => violations.push((
            format!("{shown} does not exist"),
            format!("log in again so the session manager creates {shown}, or create it with mode 0700 owned by this user"),
        )),
        Ok(FileKind::Symlink) => violations.push((
            format!("{shown} is a symbolic link, not a directory"),
            "replace the link with a real directory owned by this user with mode 0700".to_owned(),
        )),
        Ok(FileKind::File) => violations.push((
            format!("{shown} is a file, not a directory"),
            "remove the file and create a directory owned by this user with mode 0700 in its place".to_owned(),
        )),
        Err(error) => violations.push((
            format!("cannot inspect {shown}: {error}"),
            format!("give this user access to the parent of {shown}"),
        )),
    }
    if violations.is_empty() {
        return check(
            XDG_PRIVATE_ID,
            title,
            Status::Ok,
            format!("{shown} is a directory owned by this user with mode 0700"),
            None,
        );
    }
    let detail = violations
        .iter()
        .map(|(detail, _)| detail.as_str())
        .collect::<Vec<_>>()
        .join("; ");
    let remedy = violations
        .iter()
        .map(|(_, remedy)| remedy.as_str())
        .collect::<Vec<_>>()
        .join("; ");
    check(
        XDG_PRIVATE_ID,
        title,
        Status::Fail,
        detail,
        Some(remedy.as_str()),
    )
}

/// Names the Cargo features this binary was built with. Informational: always `ok`,
/// so a user can see why a command is unavailable. The list follows the `[features]`
/// table in `Cargo.toml`, without `default`, which only selects the others.
fn check_build_features() -> Check {
    let enabled = enabled_features();
    let detail = if enabled.is_empty() {
        "no optional features enabled".to_owned()
    } else {
        format!("built with {}", enabled.join(", "))
    };
    check(FEATURES_ID, "Build features", Status::Ok, detail, None)
}

fn enabled_features() -> Vec<&'static str> {
    let flags: [(&'static str, bool); 17] = [
        ("full", cfg!(feature = "full")),
        ("graph", cfg!(feature = "graph")),
        ("screens", cfg!(feature = "screens")),
        ("records", cfg!(feature = "records")),
        ("tooling", cfg!(feature = "tooling")),
        ("module-tools", cfg!(feature = "module-tools")),
        ("agent-advisory", cfg!(feature = "agent-advisory")),
        ("tui", cfg!(feature = "tui")),
        ("live", cfg!(feature = "live")),
        ("lsp", cfg!(feature = "lsp")),
        ("model", cfg!(feature = "model")),
        ("remote", cfg!(feature = "remote")),
        ("desktop", cfg!(feature = "desktop")),
        ("dap", cfg!(feature = "dap")),
        ("failpoints", cfg!(feature = "failpoints")),
        ("fuzzing", cfg!(feature = "fuzzing")),
        ("test-fixtures", cfg!(feature = "test-fixtures")),
    ];
    flags
        .into_iter()
        .filter(|(_, on)| *on)
        .map(|(name, _)| name)
        .collect()
}

// ---------------------------------------------------------------------------
// Extended injectable probe environment and full #424 diagnostics
// ---------------------------------------------------------------------------

pub const HELPER_APPLET_SIDECAR_ID: &str = "helpers.execute-applet.sha256";
pub const HELPER_MODEL_SIDECAR_ID: &str = "helpers.execute-model.sha256";
pub const MANIFEST_DIR_TRUST_ID: &str = "manifests.directory.trust";
pub const STATE_PERMS_ID: &str = "dirs.state.permissions";
pub const CACHE_PERMS_ID: &str = "dirs.cache.permissions";
pub const HYPRLAND_SOCKET_ID: &str = "desktop.hyprland-socket";
pub const SYSTEMD_USER_ID: &str = "desktop.systemd-user";
pub const QUICKSHELL_ID: &str = "desktop.quickshell";
pub const PRIVILEGE_TOOLS_ID: &str = "session.privilege-tools";
pub const DAEMON_SOCKET_ID: &str = "daemon.socket";
pub const MODEL_RUNTIME_ID: &str = "model.runtime";

/// Aggregate status of a doctor report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverallStatus {
    Ok,
    Warn,
    Fail,
}

impl OverallStatus {
    pub fn label(self) -> &'static str {
        match self {
            OverallStatus::Ok => "ok",
            OverallStatus::Warn => "warn",
            OverallStatus::Fail => "fail",
        }
    }
}

/// Honest readiness status for optional subsystems (such as the model runtime)
/// that may be degraded or absent on headless hosts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadinessState {
    Ready,
    Degraded,
    Unavailable,
}

impl ReadinessState {
    pub fn label(self) -> &'static str {
        match self {
            ReadinessState::Ready => "ready",
            ReadinessState::Degraded => "degraded",
            ReadinessState::Unavailable => "unavailable",
        }
    }
}

/// Captured output of a read-only command probe.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandOutcome {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Outcome of probing a local IPC socket or session manager.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SocketProbe {
    /// Socket or service answered a probe cleanly.
    Reachable(String),
    /// Socket or service is not present (graceful warning on headless hosts).
    Unavailable(String),
    /// Socket exists or service responded with an error / stale state.
    Failed(String),
}

/// Options controlling the full [`run_checks_with_env`] pass.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DoctorOptions {
    /// Treat warnings as failures for `overall` and exit codes (`--strict`).
    pub strict: bool,
    /// Optional explicit cache directory to verify (`--cache-dir`).
    pub cache_dir: Option<PathBuf>,
    /// Optional manifest directory override (`--manifest-dir`).
    pub manifest_dir: Option<PathBuf>,
    /// Optional daemon socket path override (`--daemon-socket`).
    pub daemon_socket: Option<PathBuf>,
}

/// Structured result of [`run_checks_with_env`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DoctorReport {
    pub protocol: &'static str,
    pub execute_version: String,
    pub strict: bool,
    pub overall: OverallStatus,
    pub checks: Vec<Check>,
}

impl DoctorReport {
    /// Returns `0` for `ok`/`warn` and `1` for `fail` (`warn` becomes `fail` when `strict` is set).
    pub fn exit_code(&self) -> i32 {
        exit_code(&self.checks, self.strict)
    }

    /// True when the report fails under its `strict` setting.
    pub fn has_failures(&self) -> bool {
        self.overall == OverallStatus::Fail
    }

    /// Render this report as protocol `execute.doctor/1` JSON with `overall` and `remediation`.
    pub fn render_json(&self) -> Value {
        render_report_json(&self.checks, &self.execute_version, self.strict)
    }

    /// Render this report as plain text with status tags and `fix:` hints.
    pub fn render_text(&self) -> String {
        render_report_text(&self.checks, self.strict)
    }
}

/// Injectable probe environment for deterministic, side-effect-free doctor testing (#424).
///
/// Extends [`Environment`] with default no-op implementations for sidecar reads,
/// Unix socket probes, read-only command probes, privilege-tool lookups, and
/// model runtime readiness checks.
pub trait DoctorProbeEnv: Environment {
    /// Read a small UTF-8 text file such as a `.sha256` sidecar.
    fn read_text_file(&self, path: &Path) -> Result<String, String> {
        let _ = path;
        Err("file not found".to_owned())
    }

    /// Whether `path` is a Unix domain socket.
    fn is_socket(&self, path: &Path) -> bool {
        let _ = path;
        false
    }

    /// Probe a Hyprland session socket (`$XDG_RUNTIME_DIR/hypr/$SIG/.socket2.sock`).
    fn probe_hyprland_socket(&self, socket_path: &Path) -> SocketProbe {
        let _ = socket_path;
        SocketProbe::Unavailable("socket probe not configured".to_owned())
    }

    /// Probe the systemd user manager (`$XDG_RUNTIME_DIR/bus` / `systemctl --user`).
    fn probe_systemd_user(&self) -> SocketProbe {
        SocketProbe::Unavailable("systemd user probe not configured".to_owned())
    }

    /// Run a read-only command probe (such as `quickshell --version`).
    fn run_command(&self, binary: &str, args: &[&str]) -> Result<CommandOutcome, String> {
        let _ = (binary, args);
        Err("command probe not configured".to_owned())
    }

    /// Probe the optional `execute` daemon socket.
    fn probe_daemon_socket(&self, socket_path: &Path) -> SocketProbe {
        let _ = socket_path;
        SocketProbe::Unavailable("daemon socket probe not configured".to_owned())
    }

    /// Probe model runtime readiness without making network mutations.
    fn probe_model_runtime(&self) -> (ReadinessState, String) {
        (
            ReadinessState::Unavailable,
            "model runtime probe not configured".to_owned(),
        )
    }

    /// Check whether a privilege or session tool (`pkexec`, `sudo`, `loginctl`) is available.
    fn probe_tool(&self, binary: &str) -> Option<PathBuf> {
        self.find_on_path(binary)
    }
}

/// Real host implementation of [`DoctorProbeEnv`].
pub struct SystemDoctorProbeEnv;

impl Environment for SystemDoctorProbeEnv {
    fn platform(&self) -> Platform {
        SystemEnvironment.platform()
    }

    fn build_version(&self) -> &str {
        SystemEnvironment.build_version()
    }

    fn env_var(&self, name: &str) -> Option<String> {
        SystemEnvironment.env_var(name)
    }

    fn current_exe(&self) -> Option<PathBuf> {
        SystemEnvironment.current_exe()
    }

    fn file_kind(&self, path: &Path) -> Result<FileKind, String> {
        SystemEnvironment.file_kind(path)
    }

    fn dir_state(&self, path: &Path) -> DirState {
        SystemEnvironment.dir_state(path)
    }

    fn list_names(&self, dir: &Path) -> Result<Vec<String>, String> {
        SystemEnvironment.list_names(dir)
    }

    fn helper_version(&self, helper: &Path) -> Result<String, String> {
        SystemEnvironment.helper_version(helper)
    }

    fn find_on_path(&self, binary: &str) -> Option<PathBuf> {
        SystemEnvironment.find_on_path(binary)
    }

    fn bundled_manifest_files(&self) -> Result<Vec<String>, String> {
        SystemEnvironment.bundled_manifest_files()
    }

    fn bundled_manifest_digests(&self) -> Result<Vec<(String, String)>, String> {
        SystemEnvironment.bundled_manifest_digests()
    }

    fn file_digest(&self, path: &Path) -> Result<String, String> {
        SystemEnvironment.file_digest(path)
    }

    fn helper_trust(&self, helper: &Path, name: &str) -> Result<(), String> {
        SystemEnvironment.helper_trust(helper, name)
    }

    fn current_uid(&self) -> Option<u32> {
        SystemEnvironment.current_uid()
    }

    fn unix_owner_and_mode(&self, path: &Path) -> Result<(u32, u32), String> {
        SystemEnvironment.unix_owner_and_mode(path)
    }
}

impl DoctorProbeEnv for SystemDoctorProbeEnv {
    fn read_text_file(&self, path: &Path) -> Result<String, String> {
        fs::read_to_string(path).map_err(|error| error.to_string())
    }

    fn is_socket(&self, path: &Path) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileTypeExt;
            fs::symlink_metadata(path)
                .map(|metadata| metadata.file_type().is_socket())
                .unwrap_or(false)
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            false
        }
    }

    fn probe_hyprland_socket(&self, socket_path: &Path) -> SocketProbe {
        probe_unix_socket(socket_path)
    }

    fn probe_systemd_user(&self) -> SocketProbe {
        #[cfg(unix)]
        {
            let bus_exists = self
                .env_var("XDG_RUNTIME_DIR")
                .filter(|value| value.starts_with('/'))
                .map(|dir| PathBuf::from(dir).join("bus"))
                .is_some_and(|bus| self.is_socket(&bus));
            match self.run_command("systemctl", &["--user", "is-system-running"]) {
                Ok(outcome) if outcome.success => {
                    let state = first_line(&outcome.stdout).unwrap_or("running");
                    SocketProbe::Reachable(format!("user manager is {state}"))
                }
                Ok(outcome) => {
                    let state = first_line(&outcome.stdout)
                        .or_else(|| first_line(&outcome.stderr))
                        .unwrap_or("unavailable");
                    if state.eq_ignore_ascii_case("degraded") {
                        SocketProbe::Failed("user manager is degraded".to_owned())
                    } else if bus_exists {
                        SocketProbe::Unavailable(format!(
                            "D-Bus socket exists but systemctl --user reported: {state}"
                        ))
                    } else {
                        SocketProbe::Unavailable(format!("user manager unavailable: {state}"))
                    }
                }
                Err(error) if bus_exists => SocketProbe::Unavailable(format!(
                    "D-Bus socket exists but systemctl could not be run: {error}"
                )),
                Err(error) => {
                    SocketProbe::Unavailable(format!("systemctl --user unavailable: {error}"))
                }
            }
        }
        #[cfg(not(unix))]
        {
            SocketProbe::Unavailable("systemd user manager applies to Linux only".to_owned())
        }
    }

    fn run_command(&self, binary: &str, args: &[&str]) -> Result<CommandOutcome, String> {
        let output = std::process::Command::new(binary)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .map_err(|error| error.to_string())?;
        Ok(CommandOutcome {
            success: output.status.success(),
            stdout: String::from_utf8_lossy(&output.stdout).trim().to_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        })
    }

    fn probe_daemon_socket(&self, socket_path: &Path) -> SocketProbe {
        probe_unix_socket(socket_path)
    }

    fn probe_model_runtime(&self) -> (ReadinessState, String) {
        if var(self, "EXECUTE_MODEL_FIXTURES").is_some() {
            return (
                ReadinessState::Ready,
                "EXECUTE_MODEL_FIXTURES is configured".to_owned(),
            );
        }
        let helper_name = if self.platform() == Platform::Windows {
            "execute-model.exe"
        } else {
            "execute-model"
        };
        let Some(helper_path) = self
            .current_exe()
            .and_then(|exe| exe.parent().map(|dir| dir.join(helper_name)))
        else {
            return (
                ReadinessState::Unavailable,
                "cannot locate execute-model beside the running executable".to_owned(),
            );
        };
        match self.file_kind(&helper_path) {
            Ok(FileKind::File) => {}
            Ok(FileKind::Missing) => {
                return (
                    ReadinessState::Unavailable,
                    format!("{helper_name} is not installed beside execute"),
                );
            }
            Ok(kind) => {
                return (
                    ReadinessState::Degraded,
                    format!("{helper_name} has unexpected entry kind {kind:?}"),
                );
            }
            Err(error) => {
                return (
                    ReadinessState::Unavailable,
                    format!("cannot inspect {helper_name}: {error}"),
                );
            }
        }
        if let Err(error) = self.helper_trust(&helper_path, "execute-model") {
            return (
                ReadinessState::Degraded,
                format!("{helper_name} refused by trust gate: {error}"),
            );
        }
        if var(self, "EXECUTE_MODEL_ENDPOINT").is_some() {
            (
                ReadinessState::Ready,
                format!("{helper_name} passes trust gate and EXECUTE_MODEL_ENDPOINT is set"),
            )
        } else {
            (
                ReadinessState::Degraded,
                format!("{helper_name} is installed, but EXECUTE_MODEL_ENDPOINT is not set"),
            )
        }
    }
}

fn probe_unix_socket(socket_path: &Path) -> SocketProbe {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        use std::os::unix::net::UnixStream;

        let metadata = match fs::symlink_metadata(socket_path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return SocketProbe::Unavailable("socket does not exist".to_owned());
            }
            Err(error) => return SocketProbe::Failed(format!("cannot stat socket: {error}")),
        };
        if !metadata.file_type().is_socket() {
            return SocketProbe::Failed("path exists but is not a Unix socket".to_owned());
        }
        match UnixStream::connect(socket_path) {
            Ok(_stream) => SocketProbe::Reachable("accepted connection".to_owned()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                SocketProbe::Unavailable("socket disappeared before connect".to_owned())
            }
            Err(error) => SocketProbe::Failed(format!("connect failed: {error}")),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = socket_path;
        SocketProbe::Unavailable(
            "Unix domain sockets are not supported on this platform".to_owned(),
        )
    }
}

fn first_line(text: &str) -> Option<&str> {
    text.lines().map(str::trim).find(|line| !line.is_empty())
}

/// Compute the aggregate report status. When `strict` is true, any warning becomes a failure.
pub fn overall_status(checks: &[Check], strict: bool) -> OverallStatus {
    if checks.iter().any(|check| check.status == Status::Fail) {
        OverallStatus::Fail
    } else if checks.iter().any(|check| check.status == Status::Warn) {
        if strict {
            OverallStatus::Fail
        } else {
            OverallStatus::Warn
        }
    } else {
        OverallStatus::Ok
    }
}

/// Exit code helper: `0` for `ok`/`warn`, `1` for `fail` (and `warn` when `strict` is true).
pub fn exit_code(checks: &[Check], strict: bool) -> i32 {
    if overall_status(checks, strict) == OverallStatus::Fail {
        1
    } else {
        0
    }
}

/// Parse extended `execute doctor` arguments (`--json`, `--strict`, `--cache-dir`,
/// `--manifest-dir`, `--daemon-socket`).
pub fn parse_doctor_args(arguments: &[String]) -> Result<(bool, DoctorOptions), String> {
    let mut json = false;
    let mut options = DoctorOptions::default();
    let mut index = 0usize;
    while index < arguments.len() {
        match arguments[index].as_str() {
            "--json" => json = true,
            "--strict" => options.strict = true,
            "--cache-dir" => {
                index += 1;
                let value = arguments
                    .get(index)
                    .ok_or_else(|| "--cache-dir requires a directory".to_owned())?;
                options.cache_dir = Some(PathBuf::from(value));
            }
            "--manifest-dir" => {
                index += 1;
                let value = arguments
                    .get(index)
                    .ok_or_else(|| "--manifest-dir requires a directory".to_owned())?;
                options.manifest_dir = Some(PathBuf::from(value));
            }
            "--daemon-socket" => {
                index += 1;
                let value = arguments
                    .get(index)
                    .ok_or_else(|| "--daemon-socket requires a path".to_owned())?;
                options.daemon_socket = Some(PathBuf::from(value));
            }
            other => {
                return Err(format!(
                    "unknown argument `{other}`; usage: execute doctor [--json] [--strict] [--cache-dir DIR] [--manifest-dir DIR] [--daemon-socket PATH]"
                ));
            }
        }
        index += 1;
    }
    Ok((json, options))
}

/// Run the full installation and desktop-session suite (#424) against an injectable
/// [`DoctorProbeEnv`]. Leaves [`run_checks`] untouched for `doctor.v1` schema compatibility.
pub fn run_checks_with_env(env: &dyn DoctorProbeEnv, options: &DoctorOptions) -> DoctorReport {
    let mut checks = Vec::new();
    for (index, (id, title, name, trust_id, trust_title)) in HELPERS.into_iter().enumerate() {
        checks.extend(check_helper(
            env,
            (id, title, name),
            (trust_id, trust_title),
        ));
        let (sidecar_id, sidecar_title) = if index == 0 {
            (
                HELPER_APPLET_SIDECAR_ID,
                "Helper sidecar execute-applet.sha256",
            )
        } else {
            (
                HELPER_MODEL_SIDECAR_ID,
                "Helper sidecar execute-model.sha256",
            )
        };
        checks.push(check_helper_sidecar(
            env,
            (id, title, name),
            (sidecar_id, sidecar_title),
        ));
    }
    checks.push(check_bundled_index(env));
    let (manifest_check, resolved_manifest_root) =
        check_manifest_dir_with_override(env, options.manifest_dir.as_deref());
    checks.push(manifest_check);
    checks.push(check_manifest_dir_trust(
        env,
        resolved_manifest_root.as_deref(),
    ));
    checks.push(check_home(env));
    let resolved_state = state_dir(env).ok();
    checks.push(check_state(env));
    checks.push(check_dir_permissions(
        env,
        STATE_PERMS_ID,
        "State directory permissions",
        resolved_state.as_deref(),
        "state directory did not resolve; see dirs.state",
    ));
    match options.cache_dir.as_deref() {
        Some(cache_dir) => {
            checks.push(dir_check(
                env,
                CACHE_ID,
                "Cache directory",
                cache_dir,
                "give this user write access to the cache directory, or pass a writable --cache-dir",
            ));
            checks.push(check_dir_permissions(
                env,
                CACHE_PERMS_ID,
                "Cache directory permissions",
                Some(cache_dir),
                "no cache directory specified",
            ));
        }
        None => {
            checks.push(check(
                CACHE_ID,
                "Cache directory",
                Status::Skipped,
                "no default cache directory; run and resume take --cache-dir",
                None,
            ));
            checks.push(check(
                CACHE_PERMS_ID,
                "Cache directory permissions",
                Status::Skipped,
                "no default cache directory; pass --cache-dir to verify permissions",
                None,
            ));
        }
    }
    checks.extend(extended_desktop_checks(env));
    checks.push(check_privilege_tools(env));
    checks.push(check_daemon_socket(env, options.daemon_socket.as_deref()));
    checks.push(check_model_runtime(env));
    checks.push(check_build_features());

    let overall = overall_status(&checks, options.strict);
    DoctorReport {
        protocol: PROTOCOL,
        execute_version: env.build_version().to_owned(),
        strict: options.strict,
        overall,
        checks,
    }
}

/// Structured JSON rendering for [`DoctorReport`] (`protocol: "execute.doctor/1"`),
/// including `overall`, `strict`, `remedy`, and `remediation`.
pub fn render_report_json(checks: &[Check], build_version: &str, strict: bool) -> Value {
    let overall = overall_status(checks, strict);
    let count = |status: Status| checks.iter().filter(|check| check.status == status).count();
    json!({
        "protocol": PROTOCOL,
        "execute_version": build_version,
        "strict": strict,
        "overall": overall.label(),
        "ok": overall != OverallStatus::Fail,
        "counts": {
            "ok": count(Status::Ok),
            "warn": count(Status::Warn),
            "fail": count(Status::Fail),
            "skipped": count(Status::Skipped),
        },
        "checks": checks.iter().map(|check| json!({
            "id": check.id,
            "title": check.title,
            "status": check.status.label(),
            "detail": check.detail,
            "remedy": check.remedy,
            "remediation": check.remedy,
        })).collect::<Vec<_>>(),
    })
}

/// Plain-text rendering for [`DoctorReport`], showing the overall status and strict mode.
pub fn render_report_text(checks: &[Check], strict: bool) -> String {
    let mut out = render_text(checks);
    let overall = overall_status(checks, strict);
    let mode = if strict { " (strict)" } else { "" };
    let _ = writeln!(out, "overall: {}{mode}", overall.label());
    out
}

fn check_helper_sidecar(
    env: &dyn DoctorProbeEnv,
    (id, title, name): (&'static str, &'static str, &str),
    (sidecar_id, sidecar_title): (&'static str, &'static str),
) -> Check {
    let helper_path = match locate_helper(env, id, title, name) {
        Ok(path) => path,
        Err(_) => {
            return check(
                sidecar_id,
                sidecar_title,
                Status::Skipped,
                format!("not checked; see {id}"),
                None,
            );
        }
    };
    let helper_name = helper_path.file_name().map_or_else(
        || name.to_owned(),
        |file| file.to_string_lossy().into_owned(),
    );
    let sidecar_path = helper_path.with_extension("sha256");
    let sidecar_name = sidecar_path.file_name().map_or_else(
        || format!("{name}.sha256"),
        |file| file.to_string_lossy().into_owned(),
    );
    match env.file_kind(&sidecar_path) {
        Ok(FileKind::Missing) => {
            let remedy = format!(
                "install the release checksum file {sidecar_name} beside {helper_name} for binary integrity verification"
            );
            check(
                sidecar_id,
                sidecar_title,
                Status::Warn,
                format!("{sidecar_name} not found beside {helper_name}"),
                Some(remedy.as_str()),
            )
        }
        Ok(FileKind::Symlink) => {
            let remedy =
                format!("replace {sidecar_name} with the regular checksum file from the release");
            check(
                sidecar_id,
                sidecar_title,
                Status::Fail,
                format!("{sidecar_name} is a symbolic link; refusing to trust it"),
                Some(remedy.as_str()),
            )
        }
        Ok(FileKind::Directory) => {
            let remedy =
                format!("replace {sidecar_name} with the regular checksum file from the release");
            check(
                sidecar_id,
                sidecar_title,
                Status::Fail,
                format!("{sidecar_name} is a directory, not a checksum file"),
                Some(remedy.as_str()),
            )
        }
        Err(error) => check(
            sidecar_id,
            sidecar_title,
            Status::Fail,
            format!("cannot inspect {sidecar_name}: {error}"),
            Some(INSTALL_REMEDY),
        ),
        Ok(FileKind::File) => {
            let text = match env.read_text_file(&sidecar_path) {
                Ok(text) => text,
                Err(error) => {
                    let remedy = format!(
                        "give this user read access to {sidecar_name} or reinstall from the release"
                    );
                    return check(
                        sidecar_id,
                        sidecar_title,
                        Status::Fail,
                        format!("cannot read {sidecar_name}: {error}"),
                        Some(remedy.as_str()),
                    );
                }
            };
            let recorded = text.split_whitespace().next().unwrap_or_default();
            if recorded.len() != 64 || !recorded.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                let remedy = format!(
                    "reinstall {sidecar_name} from the release (expected a 64-character lowercase SHA-256 hex digest)"
                );
                return check(
                    sidecar_id,
                    sidecar_title,
                    Status::Fail,
                    format!("{sidecar_name} is malformed; refusing to trust {helper_name}"),
                    Some(remedy.as_str()),
                );
            }
            let actual = match env.file_digest(&helper_path) {
                Ok(digest) => digest,
                Err(error) => {
                    let remedy = format!(
                        "give this user read access to {helper_name} or reinstall from the release"
                    );
                    return check(
                        sidecar_id,
                        sidecar_title,
                        Status::Fail,
                        format!("cannot hash {helper_name}: {error}"),
                        Some(remedy.as_str()),
                    );
                }
            };
            if actual.eq_ignore_ascii_case(recorded) {
                check(
                    sidecar_id,
                    sidecar_title,
                    Status::Ok,
                    format!("{helper_name} matches {sidecar_name}"),
                    None,
                )
            } else {
                let expected = recorded.to_ascii_lowercase();
                let remedy = format!(
                    "reinstall {helper_name} and {sidecar_name} together from the same release"
                );
                check(
                    sidecar_id,
                    sidecar_title,
                    Status::Fail,
                    format!("{helper_name} SHA-256 mismatch: expected {expected}, got {actual}"),
                    Some(remedy.as_str()),
                )
            }
        }
    }
}

fn check_manifest_dir_with_override(
    env: &dyn Environment,
    override_dir: Option<&Path>,
) -> (Check, Option<PathBuf>) {
    let title = "Manifest directory";
    let root = match override_dir {
        Some(path) => match env.file_kind(path) {
            Ok(FileKind::Directory | FileKind::Symlink) => path.to_path_buf(),
            Ok(FileKind::Missing) => {
                return (
                    check(
                        MANIFEST_DIR_ID,
                        title,
                        Status::Fail,
                        format!("manifest directory {} does not exist", path.display()),
                        Some(MANIFEST_REMEDY),
                    ),
                    None,
                );
            }
            Ok(FileKind::File) => {
                return (
                    check(
                        MANIFEST_DIR_ID,
                        title,
                        Status::Fail,
                        format!("{} is a file, not a manifest directory", path.display()),
                        Some(MANIFEST_REMEDY),
                    ),
                    None,
                );
            }
            Err(error) => {
                return (
                    check(
                        MANIFEST_DIR_ID,
                        title,
                        Status::Fail,
                        format!("cannot inspect {}: {error}", path.display()),
                        Some("give this user read access to the manifest directory"),
                    ),
                    None,
                );
            }
        },
        None => {
            let Some(candidates) = manifest_candidates(env) else {
                return (
                    check(
                        MANIFEST_DIR_ID,
                        title,
                        Status::Fail,
                        "cannot locate the running executable",
                        Some("run execute from its installed bin directory"),
                    ),
                    None,
                );
            };
            let Some(found) = candidates.iter().find(|candidate| {
                matches!(
                    env.file_kind(candidate),
                    Ok(FileKind::Directory | FileKind::Symlink)
                )
            }) else {
                let searched = candidates
                    .iter()
                    .map(|candidate| candidate.display().to_string())
                    .collect::<Vec<_>>()
                    .join(" or ");
                return (
                    check(
                        MANIFEST_DIR_ID,
                        title,
                        Status::Fail,
                        format!("no manifest directory; looked in {searched}"),
                        Some(MANIFEST_REMEDY),
                    ),
                    None,
                );
            };
            found.clone()
        }
    };
    let actual: BTreeSet<String> = match env.list_names(&root) {
        Ok(names) => names
            .into_iter()
            .filter(|name| name.ends_with(".json"))
            .collect(),
        Err(error) => {
            return (
                check(
                    MANIFEST_DIR_ID,
                    title,
                    Status::Fail,
                    format!("cannot read {}: {error}", root.display()),
                    Some("give this user read access to the manifest directory"),
                ),
                Some(root),
            );
        }
    };
    let expected: BTreeSet<String> = match env.bundled_manifest_files() {
        Ok(files) => files.into_iter().collect(),
        Err(_) => {
            return (
                check(
                    MANIFEST_DIR_ID,
                    title,
                    Status::Skipped,
                    "the bundled index did not load (see manifests.bundled-index)",
                    None,
                ),
                Some(root),
            );
        }
    };
    let missing: Vec<&String> = expected.difference(&actual).collect();
    let extra: Vec<&String> = actual.difference(&expected).collect();
    let result = if let Some(first) = missing.first() {
        check(
            MANIFEST_DIR_ID,
            title,
            Status::Fail,
            format!(
                "{} lacks {} bundled manifest(s), first {first}",
                root.display(),
                missing.len()
            ),
            Some("restore the missing manifests from the release (docs/releases.md)"),
        )
    } else if let Some(first) = extra.first() {
        check(
            MANIFEST_DIR_ID,
            title,
            Status::Warn,
            format!(
                "{} has {} manifest(s) the bundled index does not list, first {first}",
                root.display(),
                extra.len()
            ),
            Some("remove the extra files; the directory then matches the bundled index"),
        )
    } else {
        let digests = match env.bundled_manifest_digests() {
            Ok(digests) => digests,
            Err(_) => {
                return (
                    check(
                        MANIFEST_DIR_ID,
                        title,
                        Status::Skipped,
                        "the bundled index did not load (see manifests.bundled-index)",
                        None,
                    ),
                    Some(root),
                );
            }
        };
        let differing = differing_manifests(env, &root, &digests);
        if differing.is_empty() {
            check(
                MANIFEST_DIR_ID,
                title,
                Status::Ok,
                format!(
                    "{} holds the {} bundled manifests",
                    root.display(),
                    expected.len()
                ),
                None,
            )
        } else {
            check(
                MANIFEST_DIR_ID,
                title,
                Status::Fail,
                format!(
                    "{} has {} manifest(s) whose bytes differ from the bundled index: {}",
                    root.display(),
                    differing.len(),
                    listed_names(&differing)
                ),
                Some("restore the listed manifests from the release (docs/releases.md); this binary runs only the bytes it was built with"),
            )
        }
    };
    (result, Some(root))
}

fn check_manifest_dir_trust(env: &dyn Environment, root: Option<&Path>) -> Check {
    let title = "Manifest directory trust and permissions";
    if !matches!(env.platform(), Platform::Linux | Platform::MacOs) {
        return check(
            MANIFEST_DIR_TRUST_ID,
            title,
            Status::Skipped,
            "owner and mode rules apply to Unix only",
            None,
        );
    }
    let Some(root) = root else {
        return check(
            MANIFEST_DIR_TRUST_ID,
            title,
            Status::Skipped,
            "no manifest directory resolved; see manifests.directory",
            None,
        );
    };
    let Some(uid) = env.current_uid() else {
        return check(
            MANIFEST_DIR_TRUST_ID,
            title,
            Status::Skipped,
            "the current user id is not available on this platform",
            None,
        );
    };
    let shown = root.display();
    if matches!(env.file_kind(root), Ok(FileKind::Symlink)) {
        let remedy = format!("verify the target of {shown} is owned by root or uid {uid} and is not group- or world-writable");
        return check(
            MANIFEST_DIR_TRUST_ID,
            title,
            Status::Warn,
            format!("{shown} is a symbolic link; target directory permissions were not verified"),
            Some(remedy.as_str()),
        );
    }
    match env.unix_owner_and_mode(root) {
        Ok((owner, mode)) => {
            let mut violations: Vec<(String, String)> = Vec::new();
            if owner != 0 && owner != uid {
                violations.push((
                    format!("{shown} is owned by uid {owner}, not root or uid {uid}"),
                    format!("change ownership of {shown} to root or uid {uid}"),
                ));
            }
            if mode & 0o002 != 0 {
                violations.push((
                    format!("{shown} is world-writable (mode {mode:04o})"),
                    format!("run chmod o-w {shown} to remove world write access"),
                ));
            }
            if mode & 0o020 != 0 {
                violations.push((
                    format!("{shown} is group-writable (mode {mode:04o})"),
                    format!("run chmod g-w {shown} to remove group write access"),
                ));
            }
            if violations.is_empty() {
                check(
                    MANIFEST_DIR_TRUST_ID,
                    title,
                    Status::Ok,
                    format!("{shown} is trusted (owner uid {owner}, mode {mode:04o})"),
                    None,
                )
            } else {
                let detail = violations
                    .iter()
                    .map(|(detail, _)| detail.as_str())
                    .collect::<Vec<_>>()
                    .join("; ");
                let remedy = violations
                    .iter()
                    .map(|(_, remedy)| remedy.as_str())
                    .collect::<Vec<_>>()
                    .join("; ");
                check(
                    MANIFEST_DIR_TRUST_ID,
                    title,
                    Status::Fail,
                    detail,
                    Some(remedy.as_str()),
                )
            }
        }
        Err(error) => {
            let remedy = format!("give this user access to inspect {shown}");
            check(
                MANIFEST_DIR_TRUST_ID,
                title,
                Status::Fail,
                format!("cannot inspect owner and mode of {shown}: {error}"),
                Some(remedy.as_str()),
            )
        }
    }
}

fn check_dir_permissions(
    env: &dyn Environment,
    id: &'static str,
    title: &'static str,
    path: Option<&Path>,
    missing_reason: &str,
) -> Check {
    if !matches!(env.platform(), Platform::Linux | Platform::MacOs) {
        return check(
            id,
            title,
            Status::Skipped,
            "owner and mode rules apply to Unix only",
            None,
        );
    }
    let Some(path) = path else {
        return check(id, title, Status::Skipped, missing_reason, None);
    };
    let Some(uid) = env.current_uid() else {
        return check(
            id,
            title,
            Status::Skipped,
            "the current user id is not available on this platform",
            None,
        );
    };
    let shown = path.display();
    match env.file_kind(path) {
        Ok(FileKind::Missing) => check(
            id,
            title,
            Status::Skipped,
            format!("{shown} does not exist yet"),
            None,
        ),
        Ok(FileKind::Symlink) => {
            let remedy =
                format!("replace {shown} with a real directory owned by uid {uid} with mode 0700");
            check(
                id,
                title,
                Status::Fail,
                format!("{shown} is a symbolic link, not a directory"),
                Some(remedy.as_str()),
            )
        }
        Ok(FileKind::File) => {
            let remedy =
                format!("replace {shown} with a directory owned by uid {uid} with mode 0700");
            check(
                id,
                title,
                Status::Fail,
                format!("{shown} is a file, not a directory"),
                Some(remedy.as_str()),
            )
        }
        Err(error) => {
            let remedy = format!("give this user access to inspect {shown}");
            check(
                id,
                title,
                Status::Fail,
                format!("cannot inspect {shown}: {error}"),
                Some(remedy.as_str()),
            )
        }
        Ok(FileKind::Directory) => match env.unix_owner_and_mode(path) {
            Ok((owner, mode)) => {
                let mut violations: Vec<(String, String)> = Vec::new();
                if owner != uid {
                    violations.push((
                        format!("{shown} is owned by uid {owner}, not uid {uid}"),
                        format!("change ownership of {shown} to uid {uid}"),
                    ));
                }
                if mode & 0o002 != 0 {
                    violations.push((
                        format!("{shown} is world-writable (mode {mode:04o})"),
                        format!("run chmod 0700 on {shown}"),
                    ));
                }
                if mode & 0o020 != 0 {
                    violations.push((
                        format!("{shown} is group-writable (mode {mode:04o})"),
                        format!("run chmod 0700 on {shown}"),
                    ));
                }
                if violations.is_empty() {
                    check(
                        id,
                        title,
                        Status::Ok,
                        format!("{shown} is owned by uid {owner} with mode {mode:04o}"),
                        None,
                    )
                } else {
                    let detail = violations
                        .iter()
                        .map(|(detail, _)| detail.as_str())
                        .collect::<Vec<_>>()
                        .join("; ");
                    let remedy = violations
                        .iter()
                        .map(|(_, remedy)| remedy.as_str())
                        .collect::<Vec<_>>()
                        .join("; ");
                    check(id, title, Status::Fail, detail, Some(remedy.as_str()))
                }
            }
            Err(error) => {
                let remedy = format!("give this user access to inspect {shown}");
                check(
                    id,
                    title,
                    Status::Fail,
                    format!("cannot inspect owner and mode of {shown}: {error}"),
                    Some(remedy.as_str()),
                )
            }
        },
    }
}

fn extended_desktop_checks(env: &dyn DoctorProbeEnv) -> Vec<Check> {
    if env.platform() != Platform::Linux {
        let detail = "desktop session checks apply to Linux only";
        return vec![
            check(
                XDG_RUNTIME_ID,
                "XDG_RUNTIME_DIR",
                Status::Skipped,
                detail,
                None,
            ),
            check_xdg_private(env),
            check(
                HYPRLAND_ID,
                "Hyprland session",
                Status::Skipped,
                detail,
                None,
            ),
            check(
                HYPRLAND_SOCKET_ID,
                "Hyprland socket",
                Status::Skipped,
                detail,
                None,
            ),
            check(WAYLAND_ID, "Wayland display", Status::Skipped, detail, None),
            check(
                SYSTEMD_USER_ID,
                "systemd user bus",
                Status::Skipped,
                detail,
                None,
            ),
            check(QUICKSHELL_ID, "Quickshell", Status::Skipped, detail, None),
        ];
    }
    let has_desktop_env =
        var(env, "HYPRLAND_INSTANCE_SIGNATURE").is_some() || var(env, "WAYLAND_DISPLAY").is_some();
    let xdg = match var(env, "XDG_RUNTIME_DIR") {
        None if has_desktop_env => check(
            XDG_RUNTIME_ID,
            "XDG_RUNTIME_DIR",
            Status::Fail,
            "XDG_RUNTIME_DIR is not set inside a desktop session",
            Some("log in through systemd-logind or another session manager that sets it"),
        ),
        None => check(
            XDG_RUNTIME_ID,
            "XDG_RUNTIME_DIR",
            Status::Warn,
            "XDG_RUNTIME_DIR is not set (expected on headless servers without a user session)",
            Some("set XDG_RUNTIME_DIR via systemd-logind or a private 0700 directory if running desktop or daemon features"),
        ),
        Some(path) if !path.starts_with('/') => check(
            XDG_RUNTIME_ID,
            "XDG_RUNTIME_DIR",
            Status::Fail,
            format!("XDG_RUNTIME_DIR is `{path}`, not an absolute path"),
            Some("set XDG_RUNTIME_DIR to an absolute private directory such as /run/user/<uid>"),
        ),
        Some(path) => check(
            XDG_RUNTIME_ID,
            "XDG_RUNTIME_DIR",
            Status::Ok,
            format!("XDG_RUNTIME_DIR is {path}"),
            None,
        ),
    };
    let hyprland = match var(env, "HYPRLAND_INSTANCE_SIGNATURE") {
        None => check(
            HYPRLAND_ID,
            "Hyprland session",
            Status::Warn,
            "HYPRLAND_INSTANCE_SIGNATURE is not set, so this is not a Hyprland session",
            Some("run from a Hyprland session; hypr.* applets need it"),
        ),
        Some(signature) => check(
            HYPRLAND_ID,
            "Hyprland session",
            Status::Ok,
            format!(
                "HYPRLAND_INSTANCE_SIGNATURE is set; its event socket is $XDG_RUNTIME_DIR/hypr/{signature}/.socket2.sock"
            ),
            None,
        ),
    };
    let hyprland_socket = check_hyprland_socket(env);
    let wayland = match var(env, "WAYLAND_DISPLAY") {
        None => check(
            WAYLAND_ID,
            "Wayland display",
            Status::Warn,
            "WAYLAND_DISPLAY is not set, so no Wayland compositor is advertised",
            Some("start the session from Wayland; this check is advisory"),
        ),
        Some(display) => check(
            WAYLAND_ID,
            "Wayland display",
            Status::Ok,
            format!("WAYLAND_DISPLAY is {display}"),
            None,
        ),
    };
    let systemd_user = check_systemd_user(env);
    let quickshell = check_quickshell(env);
    vec![
        xdg,
        check_xdg_private(env),
        hyprland,
        hyprland_socket,
        wayland,
        systemd_user,
        quickshell,
    ]
}

fn check_hyprland_socket(env: &dyn DoctorProbeEnv) -> Check {
    let title = "Hyprland socket";
    let Some(signature) = var(env, "HYPRLAND_INSTANCE_SIGNATURE") else {
        return check(
            HYPRLAND_SOCKET_ID,
            title,
            Status::Skipped,
            "no Hyprland session active (HYPRLAND_INSTANCE_SIGNATURE is not set)",
            None,
        );
    };
    let Some(runtime_dir) = var(env, "XDG_RUNTIME_DIR").filter(|path| path.starts_with('/')) else {
        return check(
            HYPRLAND_SOCKET_ID,
            title,
            Status::Skipped,
            "XDG_RUNTIME_DIR is not set or not absolute; see desktop.xdg-runtime-dir",
            None,
        );
    };
    let socket_path = PathBuf::from(runtime_dir)
        .join("hypr")
        .join(signature)
        .join(".socket2.sock");
    let shown = socket_path.display();
    match env.probe_hyprland_socket(&socket_path) {
        SocketProbe::Reachable(detail) => check(
            HYPRLAND_SOCKET_ID,
            title,
            Status::Ok,
            format!("{shown} reachable: {detail}"),
            None,
        ),
        SocketProbe::Unavailable(detail) => {
            let remedy = "ensure Hyprland is running and exports HYPRLAND_INSTANCE_SIGNATURE";
            check(
                HYPRLAND_SOCKET_ID,
                title,
                Status::Warn,
                format!("{shown} unavailable: {detail}"),
                Some(remedy),
            )
        }
        SocketProbe::Failed(detail) => {
            let remedy = format!("restart the Hyprland session or inspect permissions on {shown}");
            check(
                HYPRLAND_SOCKET_ID,
                title,
                Status::Fail,
                format!("{shown} probe failed: {detail}"),
                Some(remedy.as_str()),
            )
        }
    }
}

fn check_systemd_user(env: &dyn DoctorProbeEnv) -> Check {
    let title = "systemd user bus";
    match env.probe_systemd_user() {
        SocketProbe::Reachable(detail) => check(SYSTEMD_USER_ID, title, Status::Ok, detail, None),
        SocketProbe::Unavailable(detail) => check(
            SYSTEMD_USER_ID,
            title,
            Status::Warn,
            detail,
            Some("start a systemd user session (or run loginctl enable-linger <user>) if using systemd service units or timers"),
        ),
        SocketProbe::Failed(detail) => check(
            SYSTEMD_USER_ID,
            title,
            Status::Fail,
            detail,
            Some("inspect `systemctl --user status` and verify $XDG_RUNTIME_DIR/bus"),
        ),
    }
}

fn check_quickshell(env: &dyn DoctorProbeEnv) -> Check {
    let title = "Quickshell";
    let Some(path) = env.find_on_path("quickshell") else {
        return check(
            QUICKSHELL_ID,
            title,
            Status::Warn,
            "quickshell not found on PATH; desktop UI applets are unavailable",
            Some("install quickshell to enable desktop.quickshell applets"),
        );
    };
    match env.run_command("quickshell", &["--version"]) {
        Ok(outcome) if outcome.success => {
            let version = first_line(&outcome.stdout)
                .or_else(|| first_line(&outcome.stderr))
                .unwrap_or("version unknown");
            check(
                QUICKSHELL_ID,
                title,
                Status::Ok,
                format!("{} ({version})", path.display()),
                None,
            )
        }
        Ok(outcome) => {
            let reason = first_line(&outcome.stderr)
                .or_else(|| first_line(&outcome.stdout))
                .unwrap_or("non-zero exit status");
            check(
                QUICKSHELL_ID,
                title,
                Status::Warn,
                format!("{} --version failed: {reason}", path.display()),
                Some("verify the quickshell installation by running `quickshell --version`"),
            )
        }
        Err(error) => check(
            QUICKSHELL_ID,
            title,
            Status::Warn,
            format!("could not execute {}: {error}", path.display()),
            Some("verify quickshell is executable on PATH"),
        ),
    }
}

fn check_privilege_tools(env: &dyn DoctorProbeEnv) -> Check {
    let title = "Privilege and session tools";
    if !matches!(env.platform(), Platform::Linux | Platform::MacOs) {
        return check(
            PRIVILEGE_TOOLS_ID,
            title,
            Status::Skipped,
            "polkit/sudo/logind checks apply to Unix only",
            None,
        );
    }
    let mut found = Vec::new();
    let mut missing = Vec::new();
    for tool in ["pkexec", "sudo", "loginctl"] {
        if env.probe_tool(tool).is_some() {
            found.push(tool);
        } else {
            missing.push(tool);
        }
    }
    if missing.is_empty() {
        check(
            PRIVILEGE_TOOLS_ID,
            title,
            Status::Ok,
            format!("found {}", found.join(", ")),
            None,
        )
    } else if found.is_empty() {
        check(
            PRIVILEGE_TOOLS_ID,
            title,
            Status::Warn,
            "none of pkexec, sudo, loginctl were found on PATH",
            Some("install polkit (pkexec), sudo, or systemd-logind (loginctl) if programs require privilege or session control"),
        )
    } else {
        let missing_list = missing.join(", ");
        let remedy = format!("install {missing_list} if programs require those capabilities");
        check(
            PRIVILEGE_TOOLS_ID,
            title,
            Status::Warn,
            format!("found {}; missing {missing_list}", found.join(", ")),
            Some(remedy.as_str()),
        )
    }
}

fn check_daemon_socket(env: &dyn DoctorProbeEnv, override_socket: Option<&Path>) -> Check {
    let title = "Daemon socket";
    let socket_path = match override_socket {
        Some(path) => Some(path.to_path_buf()),
        None if matches!(env.platform(), Platform::Linux | Platform::MacOs) => {
            match (
                var(env, "XDG_RUNTIME_DIR").filter(|value| value.starts_with('/')),
                env.current_uid(),
            ) {
                (Some(runtime_dir), Some(uid)) => Some(
                    PathBuf::from(runtime_dir)
                        .join(format!("execute-{uid}"))
                        .join("daemon.sock"),
                ),
                _ => None,
            }
        }
        None => None,
    };
    let Some(path) = socket_path else {
        return check(
            DAEMON_SOCKET_ID,
            title,
            Status::Skipped,
            "no daemon socket path resolved (set --daemon-socket or XDG_RUNTIME_DIR)",
            None,
        );
    };
    let shown = path.display();
    match env.probe_daemon_socket(&path) {
        SocketProbe::Reachable(detail) => check(
            DAEMON_SOCKET_ID,
            title,
            Status::Ok,
            format!("{shown} reachable: {detail}"),
            None,
        ),
        SocketProbe::Unavailable(detail) => check(
            DAEMON_SOCKET_ID,
            title,
            Status::Warn,
            format!("{shown} unavailable: {detail}"),
            Some("run `execute daemon start` if you need persistent background execution"),
        ),
        SocketProbe::Failed(detail) => {
            let remedy = format!("inspect daemon logs and remove any stale socket at {shown}");
            check(
                DAEMON_SOCKET_ID,
                title,
                Status::Fail,
                format!("{shown} probe failed: {detail}"),
                Some(remedy.as_str()),
            )
        }
    }
}

fn check_model_runtime(env: &dyn DoctorProbeEnv) -> Check {
    let title = "Model runtime readiness";
    let (state, detail) = env.probe_model_runtime();
    match state {
        ReadinessState::Ready => check(
            MODEL_RUNTIME_ID,
            title,
            Status::Ok,
            format!("{}: {detail}", state.label()),
            None,
        ),
        ReadinessState::Degraded => check(
            MODEL_RUNTIME_ID,
            title,
            Status::Warn,
            format!("{}: {detail}", state.label()),
            Some("verify execute-model version, trust permissions, and EXECUTE_MODEL_ENDPOINT configuration"),
        ),
        ReadinessState::Unavailable => check(
            MODEL_RUNTIME_ID,
            title,
            Status::Warn,
            format!("{}: {detail}", state.label()),
            Some("install execute-model or configure a model endpoint/fixtures; non-model programs continue to run"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    const VERSION: &str = "9.9.9";

    /// A fake machine. Anything not set reads as missing, unwritable or unavailable.
    struct Fake {
        platform: Platform,
        version: String,
        exe: Option<PathBuf>,
        vars: BTreeMap<String, String>,
        kinds: BTreeMap<PathBuf, FileKind>,
        dir_states: BTreeMap<PathBuf, DirState>,
        listings: BTreeMap<PathBuf, Result<Vec<String>, String>>,
        versions: BTreeMap<PathBuf, Result<String, String>>,
        /// Helpers that pass the trusted-input gate; any other helper is refused.
        trust: BTreeMap<PathBuf, Result<(), String>>,
        /// Every path `--version` was run on, in order.
        version_calls: RefCell<Vec<PathBuf>>,
        bundled: Result<Vec<String>, String>,
        /// Digests of manifest files on disk. A missing entry reads as unreadable.
        digests: BTreeMap<PathBuf, Result<String, String>>,
        /// Overrides for the indexed digest of a bundled file. The default is `sha-<file>`.
        bundled_digests: BTreeMap<String, String>,
        uid: Option<u32>,
        owners: BTreeMap<PathBuf, Result<(u32, u32), String>>,
    }

    impl Environment for Fake {
        fn platform(&self) -> Platform {
            self.platform
        }
        fn build_version(&self) -> &str {
            &self.version
        }
        fn env_var(&self, name: &str) -> Option<String> {
            self.vars.get(name).cloned()
        }
        fn current_exe(&self) -> Option<PathBuf> {
            self.exe.clone()
        }
        fn file_kind(&self, path: &Path) -> Result<FileKind, String> {
            Ok(self.kinds.get(path).copied().unwrap_or(FileKind::Missing))
        }
        fn dir_state(&self, path: &Path) -> DirState {
            self.dir_states
                .get(path)
                .copied()
                .unwrap_or(DirState::NotWritable)
        }
        fn list_names(&self, dir: &Path) -> Result<Vec<String>, String> {
            self.listings
                .get(dir)
                .cloned()
                .unwrap_or_else(|| Err("no such directory".to_owned()))
        }
        fn helper_version(&self, helper: &Path) -> Result<String, String> {
            self.version_calls.borrow_mut().push(helper.to_path_buf());
            self.versions
                .get(helper)
                .cloned()
                .unwrap_or_else(|| Err("not runnable".to_owned()))
        }
        fn find_on_path(&self, _binary: &str) -> Option<PathBuf> {
            None
        }
        fn bundled_manifest_files(&self) -> Result<Vec<String>, String> {
            self.bundled.clone()
        }
        fn bundled_manifest_digests(&self) -> Result<Vec<(String, String)>, String> {
            let files = self.bundled.clone()?;
            Ok(files
                .into_iter()
                .map(|file| {
                    let digest = self
                        .bundled_digests
                        .get(&file)
                        .cloned()
                        .unwrap_or_else(|| format!("sha-{file}"));
                    (file, digest)
                })
                .collect())
        }
        fn file_digest(&self, path: &Path) -> Result<String, String> {
            self.digests
                .get(path)
                .cloned()
                .unwrap_or_else(|| Err("unreadable".to_owned()))
        }
        fn helper_trust(&self, helper: &Path, _name: &str) -> Result<(), String> {
            self.trust
                .get(helper)
                .cloned()
                .unwrap_or_else(|| Err("refused".to_owned()))
        }
        fn current_uid(&self) -> Option<u32> {
            self.uid
        }
        fn unix_owner_and_mode(&self, path: &Path) -> Result<(u32, u32), String> {
            self.owners
                .get(path)
                .cloned()
                .unwrap_or_else(|| Err("no such entry".to_owned()))
        }
    }

    fn bin() -> PathBuf {
        PathBuf::from("/opt/execute/bin")
    }

    fn manifests() -> PathBuf {
        PathBuf::from("/opt/execute/share/execute/manifests")
    }

    /// A healthy Linux install with a desktop session.
    fn healthy() -> Fake {
        let mut fake = Fake {
            platform: Platform::Linux,
            version: VERSION.to_owned(),
            exe: Some(bin().join("execute")),
            vars: BTreeMap::new(),
            kinds: BTreeMap::new(),
            dir_states: BTreeMap::new(),
            listings: BTreeMap::new(),
            versions: BTreeMap::new(),
            trust: BTreeMap::new(),
            version_calls: RefCell::new(Vec::new()),
            bundled: Ok(vec!["awk.json".to_owned(), "cat.json".to_owned()]),
            digests: BTreeMap::new(),
            bundled_digests: BTreeMap::new(),
            uid: Some(1000),
            owners: BTreeMap::new(),
        };
        for (key, value) in [
            ("HOME", "/home/u"),
            ("XDG_RUNTIME_DIR", "/run/user/1000"),
            ("HYPRLAND_INSTANCE_SIGNATURE", "abc"),
            ("WAYLAND_DISPLAY", "wayland-1"),
        ] {
            fake.vars.insert(key.to_owned(), value.to_owned());
        }
        for name in ["execute-applet", "execute-model"] {
            let path = bin().join(name);
            fake.kinds.insert(path.clone(), FileKind::File);
            fake.trust.insert(path.clone(), Ok(()));
            fake.versions.insert(path, Ok(format!("{name} {VERSION}")));
        }
        fake.kinds.insert(manifests(), FileKind::Directory);
        fake.listings.insert(
            manifests(),
            Ok(vec![
                "awk.json".to_owned(),
                "cat.json".to_owned(),
                "README.txt".to_owned(),
            ]),
        );
        for name in ["awk.json", "cat.json"] {
            fake.digests
                .insert(manifests().join(name), Ok(format!("sha-{name}")));
        }
        let runtime = PathBuf::from("/run/user/1000");
        fake.kinds.insert(runtime.clone(), FileKind::Directory);
        fake.owners.insert(runtime, Ok((1000, 0o700)));
        fake.dir_states
            .insert(PathBuf::from("/home/u"), DirState::Writable);
        fake.dir_states.insert(
            PathBuf::from("/home/u/.local/state/execute"),
            DirState::Absent,
        );
        fake
    }

    fn find<'a>(checks: &'a [Check], id: &str) -> &'a Check {
        checks
            .iter()
            .find(|check| check.id == id)
            .expect("check present")
    }

    #[test]
    fn healthy_linux_install_is_ok_except_the_cache_check() {
        let checks = run_checks(&healthy());
        let ids: Vec<&str> = checks.iter().map(|check| check.id).collect();
        assert_eq!(
            ids,
            [
                "helpers.execute-applet",
                "helpers.execute-applet.trust",
                "helpers.execute-model",
                "helpers.execute-model.trust",
                "manifests.bundled-index",
                "manifests.directory",
                "dirs.home",
                "dirs.state",
                "dirs.cache",
                "desktop.xdg-runtime-dir",
                "desktop.xdg-runtime-dir.private",
                "desktop.hyprland-signature",
                "desktop.wayland-display",
                "build.features",
            ]
        );
        for check in &checks {
            let expected = if check.id == "dirs.cache" {
                Status::Skipped
            } else {
                Status::Ok
            };
            assert_eq!(check.status, expected, "{}: {}", check.id, check.detail);
            assert!(
                check.remedy.is_none(),
                "{} has no remedy when healthy",
                check.id
            );
        }
        assert!(!has_failures(&checks));
    }

    #[test]
    fn missing_helper_fails_with_remedy() {
        let mut fake = healthy();
        fake.kinds.remove(&bin().join("execute-applet"));
        let checks = run_checks(&fake);
        let check = find(&checks, "helpers.execute-applet");
        assert_eq!(check.status, Status::Fail);
        assert!(check.detail.contains("execute-applet is not beside"));
        assert!(check.remedy.is_some());
        assert_eq!(find(&checks, "helpers.execute-model").status, Status::Ok);
        assert!(has_failures(&checks));
    }

    #[test]
    fn symlinked_helper_fails() {
        let mut fake = healthy();
        fake.kinds
            .insert(bin().join("execute-model"), FileKind::Symlink);
        let checks = run_checks(&fake);
        let check = find(&checks, "helpers.execute-model");
        assert_eq!(check.status, Status::Fail);
        assert!(check.detail.contains("symbolic link"));
    }

    #[test]
    fn mismatched_helper_version_fails() {
        let mut fake = healthy();
        fake.versions.insert(
            bin().join("execute-applet"),
            Ok("execute-applet 0.0.1".to_owned()),
        );
        let checks = run_checks(&fake);
        let check = find(&checks, "helpers.execute-applet");
        assert_eq!(check.status, Status::Fail);
        assert!(check.detail.contains("expected `execute-applet 9.9.9`"));
        assert!(check.remedy.is_some());
    }

    #[test]
    fn helper_that_does_not_answer_version_fails() {
        let mut fake = healthy();
        fake.versions.insert(
            bin().join("execute-model"),
            Err("exited with exit code: 1".to_owned()),
        );
        let checks = run_checks(&fake);
        let check = find(&checks, "helpers.execute-model");
        assert_eq!(check.status, Status::Fail);
        assert!(check.detail.contains("did not answer --version"));
    }

    #[test]
    fn no_running_executable_fails_both_helpers() {
        let mut fake = healthy();
        fake.exe = None;
        let checks = run_checks(&fake);
        assert_eq!(find(&checks, "helpers.execute-applet").status, Status::Fail);
        assert_eq!(find(&checks, "helpers.execute-model").status, Status::Fail);
        assert_eq!(find(&checks, "manifests.directory").status, Status::Fail);
    }

    #[test]
    fn windows_helpers_are_looked_up_with_exe_suffix() {
        let mut fake = healthy();
        fake.platform = Platform::Windows;
        fake.kinds.clear();
        fake.versions.clear();
        for name in ["execute-applet", "execute-model"] {
            let path = bin().join(format!("{name}.exe"));
            fake.kinds.insert(path.clone(), FileKind::File);
            fake.trust.insert(path.clone(), Ok(()));
            fake.versions.insert(path, Ok(format!("{name} {VERSION}")));
        }
        let checks = run_checks(&fake);
        assert_eq!(find(&checks, "helpers.execute-applet").status, Status::Ok);
        assert_eq!(find(&checks, "helpers.execute-model").status, Status::Ok);

        fake.kinds.remove(&bin().join("execute-applet.exe"));
        let checks = run_checks(&fake);
        let check = find(&checks, "helpers.execute-applet");
        assert_eq!(check.status, Status::Fail);
        assert!(check.detail.contains("execute-applet.exe"));
    }

    #[test]
    fn bundled_index_ok_fail_and_empty() {
        let mut fake = healthy();
        assert_eq!(
            find(&run_checks(&fake), "manifests.bundled-index").status,
            Status::Ok
        );

        fake.bundled = Err("inflating bundled manifest bodies".to_owned());
        let checks = run_checks(&fake);
        let check = find(&checks, "manifests.bundled-index");
        assert_eq!(check.status, Status::Fail);
        assert!(check.remedy.is_some());
        // The directory check cannot compare against an index that did not load.
        assert_eq!(find(&checks, "manifests.directory").status, Status::Skipped);

        fake.bundled = Ok(Vec::new());
        assert_eq!(
            find(&run_checks(&fake), "manifests.bundled-index").status,
            Status::Fail
        );
    }

    #[test]
    fn missing_manifest_directory_fails_and_names_both_locations() {
        let mut fake = healthy();
        fake.kinds.remove(&manifests());
        let checks = run_checks(&fake);
        let check = find(&checks, "manifests.directory");
        assert_eq!(check.status, Status::Fail);
        let install = PathBuf::from("/opt/execute");
        assert!(check
            .detail
            .contains(&install.join("manifests").display().to_string()));
        assert!(check.detail.contains(
            &install
                .join("share")
                .join("execute")
                .join("manifests")
                .display()
                .to_string()
        ));
        assert!(check.remedy.as_deref().unwrap_or("").contains("bin/"));
    }

    #[test]
    fn symlinked_manifest_directory_is_accepted() {
        let mut fake = healthy();
        fake.kinds.insert(manifests(), FileKind::Symlink);
        assert_eq!(
            find(&run_checks(&fake), "manifests.directory").status,
            Status::Ok
        );
    }

    #[test]
    fn manifest_directory_missing_a_bundled_file_fails() {
        let mut fake = healthy();
        fake.listings
            .insert(manifests(), Ok(vec!["awk.json".to_owned()]));
        let checks = run_checks(&fake);
        let check = find(&checks, "manifests.directory");
        assert_eq!(check.status, Status::Fail);
        assert!(check.detail.contains("cat.json"));
    }

    #[test]
    fn manifest_directory_with_an_extra_manifest_warns() {
        let mut fake = healthy();
        fake.listings.insert(
            manifests(),
            Ok(vec![
                "awk.json".to_owned(),
                "cat.json".to_owned(),
                "local.json".to_owned(),
            ]),
        );
        let checks = run_checks(&fake);
        let check = find(&checks, "manifests.directory");
        assert_eq!(check.status, Status::Warn);
        assert!(check.detail.contains("local.json"));
        assert!(!has_failures(&checks));
    }

    #[test]
    fn unreadable_manifest_directory_fails() {
        let mut fake = healthy();
        fake.listings
            .insert(manifests(), Err("permission denied".to_owned()));
        let check = find(&run_checks(&fake), "manifests.directory").clone();
        assert_eq!(check.status, Status::Fail);
        assert!(check.detail.contains("permission denied"));
    }

    #[test]
    fn home_unset_fails_and_state_follows_it() {
        let mut fake = healthy();
        fake.vars.remove("HOME");
        let checks = run_checks(&fake);
        assert_eq!(find(&checks, "dirs.home").status, Status::Fail);
        assert_eq!(find(&checks, "dirs.state").status, Status::Fail);
    }

    #[test]
    fn userprofile_is_the_home_fallback() {
        let mut fake = healthy();
        fake.vars.remove("HOME");
        fake.vars
            .insert("USERPROFILE".to_owned(), "/home/u".to_owned());
        assert_eq!(find(&run_checks(&fake), "dirs.home").status, Status::Ok);
    }

    #[test]
    fn unwritable_home_fails() {
        let mut fake = healthy();
        fake.dir_states
            .insert(PathBuf::from("/home/u"), DirState::NotWritable);
        let check = find(&run_checks(&fake), "dirs.home").clone();
        assert_eq!(check.status, Status::Fail);
        assert!(check.remedy.is_some());
    }

    #[test]
    fn state_directory_resolves_through_xdg_state_home() {
        let mut fake = healthy();
        fake.vars
            .insert("XDG_STATE_HOME".to_owned(), "/srv/state".to_owned());
        fake.dir_states
            .insert(PathBuf::from("/srv/state/execute"), DirState::Writable);
        // Ok only if the resolved path is the one the fake knows as writable.
        assert_eq!(find(&run_checks(&fake), "dirs.state").status, Status::Ok);
    }

    #[test]
    fn relative_xdg_state_home_is_ignored() {
        let mut fake = healthy();
        fake.vars
            .insert("XDG_STATE_HOME".to_owned(), "relative/state".to_owned());
        fake.dir_states.insert(
            PathBuf::from("/home/u/.local/state/execute"),
            DirState::Writable,
        );
        assert_eq!(find(&run_checks(&fake), "dirs.state").status, Status::Ok);
    }

    #[test]
    fn unwritable_state_directory_fails() {
        let mut fake = healthy();
        fake.dir_states.insert(
            PathBuf::from("/home/u/.local/state/execute"),
            DirState::NotWritable,
        );
        assert_eq!(find(&run_checks(&fake), "dirs.state").status, Status::Fail);
    }

    #[test]
    fn state_directory_that_is_a_file_fails() {
        let mut fake = healthy();
        fake.dir_states.insert(
            PathBuf::from("/home/u/.local/state/execute"),
            DirState::NotADirectory,
        );
        assert_eq!(find(&run_checks(&fake), "dirs.state").status, Status::Fail);
    }

    #[test]
    fn windows_state_directory_uses_localappdata() {
        let mut fake = healthy();
        fake.platform = Platform::Windows;
        fake.vars.insert(
            "LOCALAPPDATA".to_owned(),
            "/users/u/AppData/Local".to_owned(),
        );
        fake.dir_states.insert(
            PathBuf::from("/users/u/AppData/Local/execute"),
            DirState::Writable,
        );
        assert_eq!(find(&run_checks(&fake), "dirs.state").status, Status::Ok);

        fake.vars.remove("LOCALAPPDATA");
        assert_eq!(find(&run_checks(&fake), "dirs.state").status, Status::Fail);
    }

    #[test]
    fn cache_check_is_always_skipped() {
        let check = find(&run_checks(&healthy()), "dirs.cache").clone();
        assert_eq!(check.status, Status::Skipped);
        assert!(check.detail.contains("--cache-dir"));
    }

    #[test]
    fn desktop_checks_are_skipped_off_linux() {
        for platform in [Platform::MacOs, Platform::Windows, Platform::Other] {
            let mut fake = healthy();
            fake.platform = platform;
            let checks = run_checks(&fake);
            for id in [XDG_RUNTIME_ID, HYPRLAND_ID, WAYLAND_ID] {
                assert_eq!(
                    find(&checks, id).status,
                    Status::Skipped,
                    "{id} on {platform:?}"
                );
            }
        }
    }

    #[test]
    fn xdg_runtime_dir_fails_when_unset_or_relative() {
        let mut fake = healthy();
        fake.vars.remove("XDG_RUNTIME_DIR");
        let check = find(&run_checks(&fake), XDG_RUNTIME_ID).clone();
        assert_eq!(check.status, Status::Fail);
        assert!(check.remedy.is_some());

        fake.vars
            .insert("XDG_RUNTIME_DIR".to_owned(), "run/user/1000".to_owned());
        let check = find(&run_checks(&fake), XDG_RUNTIME_ID).clone();
        assert_eq!(check.status, Status::Fail);
        assert!(check.detail.contains("not an absolute path"));
    }

    #[test]
    fn hyprland_signature_warns_when_unset() {
        let mut fake = healthy();
        fake.vars.remove("HYPRLAND_INSTANCE_SIGNATURE");
        let check = find(&run_checks(&fake), HYPRLAND_ID).clone();
        assert_eq!(check.status, Status::Warn);
        assert!(check.remedy.is_some());
        assert!(!has_failures(&run_checks(&fake)));
    }

    #[test]
    fn hyprland_signature_reports_the_event_socket_when_set() {
        let check = find(&run_checks(&healthy()), HYPRLAND_ID).clone();
        assert_eq!(check.status, Status::Ok);
        assert!(check.detail.contains("/hypr/abc/.socket2.sock"));
    }

    #[test]
    fn wayland_display_warns_when_unset_and_ok_when_set() {
        let mut fake = healthy();
        assert_eq!(find(&run_checks(&fake), WAYLAND_ID).status, Status::Ok);
        fake.vars.remove("WAYLAND_DISPLAY");
        let check = find(&run_checks(&fake), WAYLAND_ID).clone();
        assert_eq!(check.status, Status::Warn);
        assert!(check.remedy.is_some());
    }

    #[test]
    fn json_rendering_has_protocol_counts_and_null_remedies() {
        let mut fake = healthy();
        fake.kinds.remove(&bin().join("execute-applet"));
        let checks = run_checks(&fake);
        let value = render_json(&checks, VERSION);
        assert_eq!(value["protocol"], "execute.doctor/1");
        assert_eq!(value["execute_version"], VERSION);
        assert_eq!(value["ok"], false);
        assert_eq!(value["counts"]["fail"], 1);
        // The cache check and the trust check of the missing helper are skipped.
        assert_eq!(value["counts"]["skipped"], 2);
        assert_eq!(value["counts"]["ok"], 11);
        let entries = value["checks"].as_array().expect("checks array");
        assert_eq!(entries.len(), checks.len());
        let applet = entries
            .iter()
            .find(|entry| entry["id"] == "helpers.execute-applet")
            .expect("applet entry");
        assert_eq!(applet["status"], "fail");
        assert!(applet["remedy"].is_string());
        let healthy_entry = entries
            .iter()
            .find(|entry| entry["id"] == "helpers.execute-model")
            .expect("model entry");
        assert!(healthy_entry["remedy"].is_null());
    }

    #[test]
    fn json_is_ok_when_nothing_failed() {
        let checks = run_checks(&healthy());
        assert_eq!(render_json(&checks, VERSION)["ok"], true);
    }

    #[test]
    fn text_rendering_shows_status_detail_and_fix_lines() {
        let mut fake = healthy();
        fake.kinds.remove(&bin().join("execute-applet"));
        let text = render_text(&run_checks(&fake));
        assert!(text.contains("[fail]"));
        assert!(text.contains("helpers.execute-applet"));
        assert!(text.contains("fix: reinstall so execute"));
        assert!(text.contains("[skipped]"));
        assert!(text.ends_with("1 failed, 0 warnings, 2 skipped, 11 ok\n"));
    }

    #[test]
    fn details_stay_on_one_line() {
        let check = check(
            "x.y",
            "Title",
            Status::Fail,
            "first\nsecond",
            Some("fix\r\nit"),
        );
        assert_eq!(check.detail, "first second");
        assert_eq!(check.remedy.as_deref(), Some("fix  it"));
    }

    fn xdg_dir() -> PathBuf {
        PathBuf::from("/run/user/1000")
    }

    #[test]
    fn helper_trust_passing_helpers_are_probed_and_report_ok() {
        let fake = healthy();
        let checks = run_checks(&fake);
        assert_eq!(
            find(&checks, "helpers.execute-applet.trust").status,
            Status::Ok
        );
        assert_eq!(
            find(&checks, "helpers.execute-model.trust").status,
            Status::Ok
        );
        assert_eq!(fake.version_calls.borrow().len(), 2);
    }

    #[test]
    fn refused_helper_fails_its_trust_check_and_is_never_run() {
        let mut fake = healthy();
        let refused = bin().join("execute-model");
        fake.trust.insert(
            refused.clone(),
            Err(
                "bundled execute-model helper /opt/execute/bin/execute-model is group-writable"
                    .to_owned(),
            ),
        );
        let checks = run_checks(&fake);
        let trust = find(&checks, "helpers.execute-model.trust");
        assert_eq!(trust.status, Status::Fail);
        assert!(trust.detail.contains("refused by the trusted-input gate"));
        assert!(trust
            .remedy
            .as_deref()
            .unwrap_or("")
            .contains("/opt/execute/bin"));
        let version = find(&checks, "helpers.execute-model");
        assert_eq!(version.status, Status::Skipped);
        assert!(version.detail.contains("--version was not run"));
        assert!(!fake.version_calls.borrow().contains(&refused));
        assert!(has_failures(&checks));
        // The helper that passes is still probed.
        assert!(fake
            .version_calls
            .borrow()
            .contains(&bin().join("execute-applet")));
        assert_eq!(
            find(&checks, "helpers.execute-applet.trust").status,
            Status::Ok
        );
    }

    #[test]
    fn helper_trust_is_skipped_when_the_helper_is_missing() {
        let mut fake = healthy();
        fake.kinds.remove(&bin().join("execute-applet"));
        let checks = run_checks(&fake);
        let trust = find(&checks, "helpers.execute-applet.trust");
        assert_eq!(trust.status, Status::Skipped);
        assert!(trust.detail.contains("helpers.execute-applet"));
        assert!(!fake
            .version_calls
            .borrow()
            .contains(&bin().join("execute-applet")));
    }

    #[test]
    fn manifest_content_that_differs_from_the_index_fails_and_names_it() {
        let mut fake = healthy();
        fake.digests
            .insert(manifests().join("cat.json"), Ok("tampered".to_owned()));
        let check = find(&run_checks(&fake), "manifests.directory").clone();
        assert_eq!(check.status, Status::Fail);
        assert!(check.detail.contains("1 manifest(s) whose bytes differ"));
        assert!(check.detail.contains("cat.json"));
        assert!(!check.detail.contains("awk.json"));
        assert!(check.remedy.is_some());
    }

    #[test]
    fn unreadable_manifest_counts_as_differing() {
        let mut fake = healthy();
        fake.digests.insert(
            manifests().join("awk.json"),
            Err("permission denied".to_owned()),
        );
        let check = find(&run_checks(&fake), "manifests.directory").clone();
        assert_eq!(check.status, Status::Fail);
        assert!(check.detail.contains("awk.json"));
    }

    #[test]
    fn differing_manifest_names_are_bounded_to_ten_plus_a_count() {
        let names: Vec<String> = (0..12).map(|index| format!("m{index:02}.json")).collect();
        let mut fake = healthy();
        fake.bundled = Ok(names.clone());
        fake.listings.insert(manifests(), Ok(names.clone()));
        for name in &names {
            fake.digests
                .insert(manifests().join(name), Ok("tampered".to_owned()));
        }
        let check = find(&run_checks(&fake), "manifests.directory").clone();
        assert_eq!(check.status, Status::Fail);
        assert!(check.detail.contains("12 manifest(s)"));
        assert!(check.detail.contains("m09.json"));
        assert!(!check.detail.contains("m10.json"));
        assert!(check.detail.ends_with("and 2 more"));
    }

    #[test]
    fn matching_manifest_digests_stay_ok() {
        let check = find(&run_checks(&healthy()), "manifests.directory").clone();
        assert_eq!(check.status, Status::Ok);
    }

    #[test]
    fn xdg_runtime_dir_private_is_ok_for_an_owned_0700_directory() {
        let check = find(&run_checks(&healthy()), XDG_PRIVATE_ID).clone();
        assert_eq!(check.status, Status::Ok);
        assert!(check.remedy.is_none());
    }

    #[test]
    fn xdg_runtime_dir_private_is_skipped_when_unset_relative_or_uid_unknown() {
        let mut fake = healthy();
        fake.vars.remove("XDG_RUNTIME_DIR");
        assert_eq!(
            find(&run_checks(&fake), XDG_PRIVATE_ID).status,
            Status::Skipped
        );

        fake.vars
            .insert("XDG_RUNTIME_DIR".to_owned(), "run/user/1000".to_owned());
        assert_eq!(
            find(&run_checks(&fake), XDG_PRIVATE_ID).status,
            Status::Skipped
        );

        let mut fake = healthy();
        fake.uid = None;
        assert_eq!(
            find(&run_checks(&fake), XDG_PRIVATE_ID).status,
            Status::Skipped
        );
    }

    #[test]
    fn xdg_runtime_dir_private_fails_when_missing_or_not_a_directory() {
        let mut fake = healthy();
        fake.kinds.remove(&xdg_dir());
        let check = find(&run_checks(&fake), XDG_PRIVATE_ID).clone();
        assert_eq!(check.status, Status::Fail);
        assert!(check.detail.contains("does not exist"));
        assert!(check
            .remedy
            .as_deref()
            .unwrap_or("")
            .contains("/run/user/1000"));

        fake.kinds.insert(xdg_dir(), FileKind::Symlink);
        let check = find(&run_checks(&fake), XDG_PRIVATE_ID).clone();
        assert_eq!(check.status, Status::Fail);
        assert!(check.detail.contains("symbolic link"));

        fake.kinds.insert(xdg_dir(), FileKind::File);
        let check = find(&run_checks(&fake), XDG_PRIVATE_ID).clone();
        assert_eq!(check.status, Status::Fail);
        assert!(check.detail.contains("is a file, not a directory"));
    }

    #[test]
    fn xdg_runtime_dir_private_reports_each_violation_with_its_remedy() {
        let mut fake = healthy();
        fake.owners.insert(xdg_dir(), Ok((0, 0o755)));
        let check = find(&run_checks(&fake), XDG_PRIVATE_ID).clone();
        assert_eq!(check.status, Status::Fail);
        assert!(check.detail.contains("owned by uid 0, not uid 1000"));
        assert!(check.detail.contains("has mode 0755, not 0700"));
        let remedy = check.remedy.unwrap_or_default();
        assert!(remedy.contains("make this user own /run/user/1000"));
        assert!(remedy.contains("chmod 0700 on /run/user/1000"));
    }

    #[test]
    fn xdg_runtime_dir_private_fails_for_group_readable_mode_alone() {
        let mut fake = healthy();
        fake.owners.insert(xdg_dir(), Ok((1000, 0o750)));
        let check = find(&run_checks(&fake), XDG_PRIVATE_ID).clone();
        assert_eq!(check.status, Status::Fail);
        assert!(check.detail.contains("has mode 0750, not 0700"));
        assert!(!check.detail.contains("owned by"));
    }

    #[test]
    fn xdg_runtime_dir_private_reports_an_unreadable_owner_and_mode() {
        let mut fake = healthy();
        fake.owners
            .insert(xdg_dir(), Err("permission denied".to_owned()));
        let check = find(&run_checks(&fake), XDG_PRIVATE_ID).clone();
        assert_eq!(check.status, Status::Fail);
        assert!(check.detail.contains("permission denied"));
    }

    #[test]
    fn xdg_runtime_dir_private_runs_on_macos_and_skips_elsewhere() {
        let mut fake = healthy();
        fake.platform = Platform::MacOs;
        fake.owners.insert(xdg_dir(), Ok((1000, 0o755)));
        assert_eq!(
            find(&run_checks(&fake), XDG_PRIVATE_ID).status,
            Status::Fail
        );

        fake.platform = Platform::Windows;
        assert_eq!(
            find(&run_checks(&fake), XDG_PRIVATE_ID).status,
            Status::Skipped
        );
        fake.platform = Platform::Other;
        assert_eq!(
            find(&run_checks(&fake), XDG_PRIVATE_ID).status,
            Status::Skipped
        );
    }

    #[test]
    fn build_features_check_is_always_ok_and_matches_the_build() {
        let check = check_build_features();
        assert_eq!(check.id, FEATURES_ID);
        assert_eq!(check.status, Status::Ok);
        assert!(check.remedy.is_none());
        if enabled_features().is_empty() {
            assert_eq!(check.detail, "no optional features enabled");
        } else {
            assert!(check.detail.starts_with("built with "));
            for feature in enabled_features() {
                assert!(check.detail.contains(feature));
            }
        }
        assert_eq!(
            enabled_features().contains(&"graph"),
            cfg!(feature = "graph")
        );
    }

    #[test]
    fn build_features_check_is_present_in_every_run() {
        let checks = run_checks(&healthy());
        assert_eq!(find(&checks, FEATURES_ID).status, Status::Ok);
    }

    #[test]
    fn listed_names_stop_at_ten() {
        let names: Vec<String> = (0..10).map(|index| format!("n{index}")).collect();
        assert_eq!(listed_names(&names), names.join(", "));
        let mut more = names.clone();
        more.push("n10".to_owned());
        assert!(listed_names(&more).ends_with(", n9 and 1 more"));
    }
}
