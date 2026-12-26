//! Three-way merge decisions over line hunks (issue #385).
//!
//! Each side is aligned to the base with an LCS diff, and differences that overlap or touch
//! form one hunk. A hunk changed on one side takes that side. A hunk changed identically on
//! both sides keeps the user's lines. Any other hunk changed on both sides is `Human`, and is
//! written between the conflict markers below. Composed lines are copies of base, user or
//! default lines, or one of those three markers.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::ops::Range;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Opening marker of a `Human` hunk.
pub const MARKER_USER: &str = "<<<<<<< user";
/// Separator between the user lines and the default lines of a `Human` hunk.
pub const MARKER_SPLIT: &str = "=======";
/// Closing marker of a `Human` hunk.
pub const MARKER_DEFAULT: &str = ">>>>>>> default";
/// Minimum confidence percentage required to resolve a conflicting hunk automatically.
pub const DEFAULT_CONFIDENCE_THRESHOLD: u8 = 85;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Bounded classification for a conflicting hunk (closed enum; model output is never code).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HunkClassification {
    /// Keep the user's lines.
    KeepUser,
    /// Take the new default's lines.
    TakeDefault,
    /// Defer the hunk to a human reviewer with conflict markers.
    #[serde(alias = "human")]
    HumanReview,
}

impl HunkClassification {
    /// Maps a closed classification label string to [`HunkClassification`].
    ///
    /// Any unrecognized label deterministically falls back to [`HunkClassification::HumanReview`].
    pub fn from_label(label: &str) -> Self {
        match label {
            "keep-user" | "keep_user" | "KeepUser" => Self::KeepUser,
            "take-default" | "take_default" | "TakeDefault" => Self::TakeDefault,
            _ => Self::HumanReview,
        }
    }

    /// Maps a label and confidence percentage using [`DEFAULT_CONFIDENCE_THRESHOLD`] (`85`).
    ///
    /// Any confidence below `85` defaults to [`HunkClassification::HumanReview`].
    pub fn from_label_with_confidence(label: &str, confidence_percent: u8) -> Self {
        Self::from_label_with_threshold(label, confidence_percent, DEFAULT_CONFIDENCE_THRESHOLD)
    }

    /// Maps a label and confidence percentage using an explicit minimum threshold.
    ///
    /// Any confidence strictly below `minimum` defaults to [`HunkClassification::HumanReview`].
    pub fn from_label_with_threshold(label: &str, confidence_percent: u8, minimum: u8) -> Self {
        if confidence_percent < minimum {
            Self::HumanReview
        } else {
            Self::from_label(label)
        }
    }

    /// Parses a `jev.classify`-shaped JSON response into a bounded [`HunkClassification`].
    ///
    /// Only `label`, `confidence_percent`, and `accepted` are inspected; extra fields such as
    /// model-suggested replacement text are ignored by construction.
    pub fn from_model_response(value: &Value, minimum: u8) -> Self {
        if value.get("accepted").and_then(Value::as_bool) == Some(false) {
            return Self::HumanReview;
        }
        let Some(label) = value.get("label").and_then(Value::as_str) else {
            return Self::HumanReview;
        };
        let Some(confidence_raw) = value.get("confidence_percent").and_then(Value::as_u64) else {
            return Self::HumanReview;
        };
        let Ok(confidence) = u8::try_from(confidence_raw) else {
            return Self::HumanReview;
        };
        if confidence > 100 {
            return Self::HumanReview;
        }
        Self::from_label_with_threshold(label, confidence, minimum)
    }

    /// Returns the canonical kebab-case label used with `jev.classify`.
    pub fn as_label(self) -> &'static str {
        match self {
            Self::KeepUser => "keep-user",
            Self::TakeDefault => "take-default",
            Self::HumanReview => "human",
        }
    }

    /// Converts this classification into the corresponding hunk [`Decision`].
    pub fn to_decision(self) -> Decision {
        match self {
            Self::KeepUser => Decision::KeepUser,
            Self::TakeDefault => Decision::TakeDefault,
            Self::HumanReview => Decision::Human,
        }
    }
}

/// Applies the confidence threshold to a [`HunkClassification`].
///
/// Any confidence strictly below `minimum` defaults to [`HunkClassification::HumanReview`].
pub fn apply_confidence_threshold(
    classification: HunkClassification,
    confidence_percent: u8,
    minimum: u8,
) -> HunkClassification {
    if confidence_percent < minimum {
        HunkClassification::HumanReview
    } else {
        classification
    }
}

/// Re-composes a three-way merge using bounded [`HunkClassification`] decisions for
/// conflicting (`Decision::Human`) hunks, indexed by hunk id.
///
/// Deterministic single-side hunks are never overridden. Missing entries default to
/// [`HunkClassification::HumanReview`]. Every emitted line still comes from `user`,
/// `default`, or one of the three conflict markers.
pub fn compose_with_classifications(
    base: &[&str],
    user: &[&str],
    default: &[&str],
    classifications: &[HunkClassification],
) -> Merge {
    let initial = merge(base, user, default);
    let mut hunks = Vec::with_capacity(initial.hunks.len());
    let mut lines = Vec::new();
    let mut cursor = 0;

    for (index, hunk) in initial.hunks.into_iter().enumerate() {
        let decision = if hunk.decision == Decision::Human {
            classifications
                .get(index)
                .copied()
                .unwrap_or(HunkClassification::HumanReview)
                .to_decision()
        } else {
            hunk.decision
        };

        push_all(&mut lines, span(base, cursor..hunk.base.start));
        match decision {
            Decision::KeepUser => push_all(&mut lines, span(user, hunk.user.clone())),
            Decision::TakeDefault => push_all(&mut lines, span(default, hunk.default.clone())),
            Decision::Human => {
                lines.push(MARKER_USER.to_string());
                push_all(&mut lines, span(user, hunk.user.clone()));
                lines.push(MARKER_SPLIT.to_string());
                push_all(&mut lines, span(default, hunk.default.clone()));
                lines.push(MARKER_DEFAULT.to_string());
            }
        }
        cursor = hunk.base.end;
        hunks.push(Hunk { decision, ..hunk });
    }
    push_all(&mut lines, span(base, cursor..base.len()));

    Merge { hunks, lines }
}

/// Error returned when a config path violates the allowlist or path-safety policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathValidationError {
    /// Path is empty or resolves to no path components.
    EmptyPath,
    /// Path contains a parent-directory traversal component (`..`).
    ParentTraversal { path: PathBuf },
    /// Absolute path is outside the configured root directory.
    OutsideRoot { path: PathBuf, root: PathBuf },
    /// Normalized relative path is not in the explicit config allowlist.
    NotAllowlisted { relative: PathBuf },
    /// Root, an ancestor under root, or the target path is a symbolic link.
    SymlinkRejected { path: PathBuf },
    /// Filesystem metadata lookup failed.
    Io { path: PathBuf, message: String },
}

impl fmt::Display for PathValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyPath => write!(f, "config path is empty"),
            Self::ParentTraversal { path } => {
                write!(
                    f,
                    "config path contains parent traversal (`..`): {}",
                    path.display()
                )
            }
            Self::OutsideRoot { path, root } => {
                write!(
                    f,
                    "config path {} is outside root {}",
                    path.display(),
                    root.display()
                )
            }
            Self::NotAllowlisted { relative } => {
                write!(
                    f,
                    "config path {} is not in the allowlist",
                    relative.display()
                )
            }
            Self::SymlinkRejected { path } => {
                write!(
                    f,
                    "refusing symbolic link in config path: {}",
                    path.display()
                )
            }
            Self::Io { path, message } => {
                write!(f, "failed to inspect {}: {message}", path.display())
            }
        }
    }
}

impl std::error::Error for PathValidationError {}

/// Validates configuration paths against an explicit allowlist under a root directory.
///
/// Refuses empty paths, parent traversal (`..`), paths outside `root`, paths not listed
/// in the explicit allowlist, and symbolic links at `root` or any existing segment below it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AllowlistedConfigPath {
    root: PathBuf,
    allowlist: Vec<PathBuf>,
}

impl AllowlistedConfigPath {
    /// Creates a validator rooted at `root` permitting only `allowed_relative_paths`.
    pub fn new<I, P>(
        root: impl Into<PathBuf>,
        allowed_relative_paths: I,
    ) -> Result<Self, PathValidationError>
    where
        I: IntoIterator<Item = P>,
        P: AsRef<Path>,
    {
        let mut allowlist = Vec::new();
        for entry in allowed_relative_paths {
            let normalized = normalize_relative(entry.as_ref())?;
            if !allowlist.contains(&normalized) {
                allowlist.push(normalized);
            }
        }
        Ok(Self {
            root: root.into(),
            allowlist,
        })
    }

    /// Configured root directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Normalized relative paths permitted by this validator.
    pub fn allowlist(&self) -> &[PathBuf] {
        &self.allowlist
    }

    /// Validates either an absolute path under `root` or a relative path against the allowlist.
    pub fn validate(&self, candidate: &Path) -> Result<PathBuf, PathValidationError> {
        if candidate.as_os_str().is_empty() {
            return Err(PathValidationError::EmptyPath);
        }
        if candidate
            .components()
            .any(|component| matches!(component, Component::ParentDir))
        {
            return Err(PathValidationError::ParentTraversal {
                path: candidate.to_path_buf(),
            });
        }
        if candidate.is_absolute() {
            let relative = candidate.strip_prefix(&self.root).map_err(|_| {
                PathValidationError::OutsideRoot {
                    path: candidate.to_path_buf(),
                    root: self.root.clone(),
                }
            })?;
            self.validate_relative(relative)
        } else {
            self.validate_relative(candidate)
        }
    }

    /// Validates a relative path against the allowlist and rejects symlinks under `root`.
    pub fn validate_relative(&self, relative: &Path) -> Result<PathBuf, PathValidationError> {
        let clean_rel = normalize_relative(relative)?;
        if !self.allowlist.iter().any(|allowed| allowed == &clean_rel) {
            return Err(PathValidationError::NotAllowlisted {
                relative: clean_rel,
            });
        }

        match fs::symlink_metadata(&self.root) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(PathValidationError::SymlinkRejected {
                        path: self.root.clone(),
                    });
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {
                return Ok(self.root.join(clean_rel));
            }
            Err(err) => {
                return Err(PathValidationError::Io {
                    path: self.root.clone(),
                    message: err.to_string(),
                });
            }
        }

        let mut cursor = self.root.clone();
        for component in clean_rel.components() {
            cursor.push(component);
            match fs::symlink_metadata(&cursor) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        return Err(PathValidationError::SymlinkRejected { path: cursor });
                    }
                }
                Err(err) if err.kind() == ErrorKind::NotFound => break,
                Err(err) => {
                    return Err(PathValidationError::Io {
                        path: cursor,
                        message: err.to_string(),
                    });
                }
            }
        }

        Ok(self.root.join(clean_rel))
    }
}

/// Error returned when staging, validating, backing up, or applying a [`SafeMergePlan`] fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SafeMergeError {
    /// Refused to apply a merge containing unresolved `Human` conflict hunks.
    UnresolvedConflicts { count: usize },
    /// The validator hook rejected the staged output.
    ValidationFailed { message: String },
    /// Destination or backup path is a symbolic link.
    SymlinkRejected { path: PathBuf },
    /// Destination path failed allowlist validation.
    InvalidPath(PathValidationError),
    /// Filesystem failure during staging, backup, replacement, or rollback.
    Io {
        stage: &'static str,
        path: PathBuf,
        message: String,
    },
}

impl fmt::Display for SafeMergeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnresolvedConflicts { count } => {
                write!(
                    f,
                    "refusing to apply merge with {count} unresolved conflict(s)"
                )
            }
            Self::ValidationFailed { message } => {
                write!(f, "staged config validation failed: {message}")
            }
            Self::SymlinkRejected { path } => {
                write!(f, "refusing symbolic link at {}", path.display())
            }
            Self::InvalidPath(err) => write!(f, "{err}"),
            Self::Io {
                stage,
                path,
                message,
            } => write!(f, "merge {stage} failed for {}: {message}", path.display()),
        }
    }
}

impl std::error::Error for SafeMergeError {}

impl From<PathValidationError> for SafeMergeError {
    fn from(value: PathValidationError) -> Self {
        Self::InvalidPath(value)
    }
}

/// Outcome of a successfully applied [`SafeMergePlan`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SafeMergeOutcome {
    pub destination: PathBuf,
    pub backup: Option<PathBuf>,
    pub staged_bytes: usize,
}

/// Stages merged output, runs an optional validator hook (e.g. `luac -p`, JSON, or TOML check),
/// preserves a `.bak` backup of the existing file, and atomically replaces the destination only
/// when validation succeeds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SafeMergePlan {
    destination: PathBuf,
    content: String,
    backup_path: PathBuf,
    unresolved_conflicts: usize,
}

impl SafeMergePlan {
    /// Builds a plan from composed lines, refusing application if conflict markers are present.
    pub fn new(destination: impl Into<PathBuf>, merged_lines: &[String]) -> Self {
        let destination = destination.into();
        let backup_path = default_backup_path(&destination);
        let unresolved_conflicts = merged_lines
            .iter()
            .filter(|line| line.as_str() == MARKER_USER)
            .count();
        Self {
            destination,
            content: join_lines(merged_lines),
            backup_path,
            unresolved_conflicts,
        }
    }

    /// Builds a plan from a [`Merge`], recording its exact `human_count()`.
    pub fn from_merge(destination: impl Into<PathBuf>, merged: &Merge) -> Self {
        let destination = destination.into();
        let backup_path = default_backup_path(&destination);
        Self {
            destination,
            content: join_lines(&merged.lines),
            backup_path,
            unresolved_conflicts: merged.human_count(),
        }
    }

    /// Builds a plan only after validating `candidate` with `allowlist`.
    pub fn with_validated_path(
        allowlist: &AllowlistedConfigPath,
        candidate: &Path,
        merged: &Merge,
    ) -> Result<Self, PathValidationError> {
        let destination = allowlist.validate(candidate)?;
        Ok(Self::from_merge(destination, merged))
    }

    /// Overrides the default `<destination>.bak` backup path.
    pub fn with_backup_path(mut self, backup_path: impl Into<PathBuf>) -> Self {
        self.backup_path = backup_path.into();
        self
    }

    /// Destination file that will be atomically replaced.
    pub fn destination(&self) -> &Path {
        &self.destination
    }

    /// Backup path written before replacing an existing destination.
    pub fn backup_path(&self) -> &Path {
        &self.backup_path
    }

    /// Rendered text to stage and write.
    pub fn content(&self) -> &str {
        &self.content
    }

    /// Number of unresolved human conflict hunks preventing application.
    pub fn unresolved_conflicts(&self) -> usize {
        self.unresolved_conflicts
    }

    /// Stages the merged output to a sibling temp file, runs the optional `validator` hook,
    /// writes a `.bak` backup of any existing destination, and atomically renames the staged
    /// file into place only when validation succeeds.
    ///
    /// On validator failure the staged file is removed, no backup is written, and the original
    /// destination is left untouched. If atomic replacement fails after creating the backup and
    /// the destination is missing, the destination is restored from the backup before returning.
    pub fn apply_with_backup_and_validate(
        &self,
        validator: Option<&dyn Fn(&Path) -> Result<(), String>>,
    ) -> Result<SafeMergeOutcome, SafeMergeError> {
        if self.unresolved_conflicts > 0 {
            return Err(SafeMergeError::UnresolvedConflicts {
                count: self.unresolved_conflicts,
            });
        }

        let orig_meta = inspect_non_symlink(&self.destination)?;
        let _ = inspect_non_symlink(&self.backup_path)?;

        let parent = match self.destination.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir,
            _ => Path::new("."),
        };
        if !parent.exists() {
            fs::create_dir_all(parent).map_err(|err| SafeMergeError::Io {
                stage: "mkdir",
                path: parent.to_path_buf(),
                message: err.to_string(),
            })?;
        }

        let staged_path = sibling_temp_path(&self.destination, "merge3.tmp");
        let mut staged_guard = TempFileGuard::new(staged_path.clone());
        {
            let mut staged = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&staged_path)
                .map_err(|err| SafeMergeError::Io {
                    stage: "stage",
                    path: staged_path.clone(),
                    message: err.to_string(),
                })?;
            staged
                .write_all(self.content.as_bytes())
                .map_err(|err| SafeMergeError::Io {
                    stage: "stage",
                    path: staged_path.clone(),
                    message: err.to_string(),
                })?;
            staged.flush().map_err(|err| SafeMergeError::Io {
                stage: "stage",
                path: staged_path.clone(),
                message: err.to_string(),
            })?;
            staged.sync_all().map_err(|err| SafeMergeError::Io {
                stage: "stage",
                path: staged_path.clone(),
                message: err.to_string(),
            })?;
        }

        if let Some(check) = validator {
            if let Err(message) = check(&staged_path) {
                return Err(SafeMergeError::ValidationFailed { message });
            }
        }

        if let Some(ref meta) = orig_meta {
            fs::set_permissions(&staged_path, meta.permissions()).map_err(|err| {
                SafeMergeError::Io {
                    stage: "permissions",
                    path: staged_path.clone(),
                    message: err.to_string(),
                }
            })?;
        }

        let created_backup = if orig_meta.is_some() {
            write_backup_atomic(&self.destination, &self.backup_path)?;
            true
        } else {
            false
        };

        if let Err(err) = fs::rename(&staged_path, &self.destination) {
            if created_backup && !self.destination.exists() {
                let _ = fs::copy(&self.backup_path, &self.destination);
            }
            return Err(SafeMergeError::Io {
                stage: "replace",
                path: self.destination.clone(),
                message: err.to_string(),
            });
        }
        staged_guard.disarm();
        sync_parent_dir(parent);

        Ok(SafeMergeOutcome {
            destination: self.destination.clone(),
            backup: created_backup.then(|| self.backup_path.clone()),
            staged_bytes: self.content.len(),
        })
    }
}

/// Built-in validator hook confirming that a staged config file parses as valid JSON.
pub fn validate_json_file(path: &Path) -> Result<(), String> {
    let text = fs::read_to_string(path).map_err(|err| format!("read {}: {err}", path.display()))?;
    serde_json::from_str::<Value>(&text)
        .map(|_| ())
        .map_err(|err| format!("invalid JSON in {}: {err}", path.display()))
}

struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

fn normalize_relative(path: &Path) -> Result<PathBuf, PathValidationError> {
    if path.as_os_str().is_empty() {
        return Err(PathValidationError::EmptyPath);
    }
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => normalized.push(part),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(PathValidationError::ParentTraversal {
                    path: path.to_path_buf(),
                });
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(PathValidationError::NotAllowlisted {
                    relative: path.to_path_buf(),
                });
            }
        }
    }
    if normalized.as_os_str().is_empty() {
        return Err(PathValidationError::EmptyPath);
    }
    Ok(normalized)
}

fn default_backup_path(destination: &Path) -> PathBuf {
    let mut name = destination.as_os_str().to_os_string();
    name.push(".bak");
    PathBuf::from(name)
}

fn sibling_temp_path(target: &Path, label: &str) -> PathBuf {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let base = target
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("config");
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    parent.join(format!(".{base}.{label}.{}.{seq}", std::process::id()))
}

fn join_lines(lines: &[String]) -> String {
    if lines.is_empty() {
        String::new()
    } else {
        let mut out = lines.join("\n");
        out.push('\n');
        out
    }
}

fn inspect_non_symlink(path: &Path) -> Result<Option<fs::Metadata>, SafeMergeError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(SafeMergeError::SymlinkRejected {
                    path: path.to_path_buf(),
                });
            }
            Ok(Some(meta))
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(SafeMergeError::Io {
            stage: "stat",
            path: path.to_path_buf(),
            message: err.to_string(),
        }),
    }
}

fn write_backup_atomic(destination: &Path, backup_path: &Path) -> Result<(), SafeMergeError> {
    let backup_parent = match backup_path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    if !backup_parent.exists() {
        fs::create_dir_all(backup_parent).map_err(|err| SafeMergeError::Io {
            stage: "backup_mkdir",
            path: backup_parent.to_path_buf(),
            message: err.to_string(),
        })?;
    }

    let backup_tmp = sibling_temp_path(backup_path, "bak.tmp");
    let mut backup_guard = TempFileGuard::new(backup_tmp.clone());
    {
        let mut src = File::open(destination).map_err(|err| SafeMergeError::Io {
            stage: "backup_read",
            path: destination.to_path_buf(),
            message: err.to_string(),
        })?;
        let mut dst = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&backup_tmp)
            .map_err(|err| SafeMergeError::Io {
                stage: "backup_write",
                path: backup_tmp.clone(),
                message: err.to_string(),
            })?;
        io::copy(&mut src, &mut dst).map_err(|err| SafeMergeError::Io {
            stage: "backup_copy",
            path: backup_tmp.clone(),
            message: err.to_string(),
        })?;
        dst.flush().map_err(|err| SafeMergeError::Io {
            stage: "backup_flush",
            path: backup_tmp.clone(),
            message: err.to_string(),
        })?;
        dst.sync_all().map_err(|err| SafeMergeError::Io {
            stage: "backup_sync",
            path: backup_tmp.clone(),
            message: err.to_string(),
        })?;
    }
    fs::rename(&backup_tmp, backup_path).map_err(|err| SafeMergeError::Io {
        stage: "backup_commit",
        path: backup_path.to_path_buf(),
        message: err.to_string(),
    })?;
    backup_guard.disarm();
    sync_parent_dir(backup_parent);
    Ok(())
}

#[cfg(unix)]
fn sync_parent_dir(parent: &Path) {
    let _ = File::open(parent).and_then(|dir| dir.sync_all());
}

#[cfg(not(unix))]
fn sync_parent_dir(_parent: &Path) {}

/// What happens to one hunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Keep the user's lines.
    KeepUser,
    /// Take the new default's lines.
    TakeDefault,
    /// Leave both sides between conflict markers for a person.
    Human,
}

/// One hunk, with the line ranges it covers in the base, the user file and the default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hunk {
    pub base: Range<usize>,
    pub user: Range<usize>,
    pub default: Range<usize>,
    pub decision: Decision,
}

/// The merge result: one decision per hunk (its index is the hunk id) and the composed lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Merge {
    pub hunks: Vec<Hunk>,
    pub lines: Vec<String>,
}

impl Merge {
    /// Number of hunks left for a person.
    pub fn human_count(&self) -> usize {
        self.hunks
            .iter()
            .filter(|hunk| hunk.decision == Decision::Human)
            .count()
    }
}

/// A difference between the base and one side: `base` lines were replaced by `side` lines.
struct Change {
    base: Range<usize>,
    side: Range<usize>,
}

/// Merges `user` and `default` against their common `base`, one line per element.
pub fn merge(base: &[&str], user: &[&str], default: &[&str]) -> Merge {
    let user_changes = changes(base, user);
    let default_changes = changes(base, default);

    let mut tagged: Vec<(bool, &Change)> = user_changes
        .iter()
        .map(|change| (true, change))
        .chain(default_changes.iter().map(|change| (false, change)))
        .collect();
    tagged.sort_by_key(|(_, change)| (change.base.start, change.base.end));

    // Changes that overlap or touch on the base form one hunk.
    let mut groups: Vec<(Range<usize>, bool, bool)> = Vec::new();
    for (from_user, change) in tagged {
        match groups.last_mut() {
            Some((range, user_changed, default_changed)) if change.base.start <= range.end => {
                range.end = range.end.max(change.base.end);
                if from_user {
                    *user_changed = true;
                } else {
                    *default_changed = true;
                }
            }
            _ => groups.push((change.base.clone(), from_user, !from_user)),
        }
    }

    let mut hunks = Vec::with_capacity(groups.len());
    let mut lines = Vec::new();
    let mut cursor = 0;
    for (range, user_changed, default_changed) in groups {
        let user_span =
            side_at(&user_changes, range.start, false)..side_at(&user_changes, range.end, true);
        let default_span = side_at(&default_changes, range.start, false)
            ..side_at(&default_changes, range.end, true);
        let user_lines = span(user, user_span.clone());
        let default_lines = span(default, default_span.clone());

        let decision = if user_changed && default_changed {
            if user_lines == default_lines {
                Decision::KeepUser
            } else {
                Decision::Human
            }
        } else if default_changed {
            Decision::TakeDefault
        } else {
            Decision::KeepUser
        };

        push_all(&mut lines, span(base, cursor..range.start));
        match decision {
            Decision::KeepUser => push_all(&mut lines, user_lines),
            Decision::TakeDefault => push_all(&mut lines, default_lines),
            Decision::Human => {
                lines.push(MARKER_USER.to_string());
                push_all(&mut lines, user_lines);
                lines.push(MARKER_SPLIT.to_string());
                push_all(&mut lines, default_lines);
                lines.push(MARKER_DEFAULT.to_string());
            }
        }
        cursor = range.end;
        hunks.push(Hunk {
            base: range,
            user: user_span,
            default: default_span,
            decision,
        });
    }
    push_all(&mut lines, span(base, cursor..base.len()));

    Merge { hunks, lines }
}

/// True when every composed line is a copy of a user or default line, or a conflict marker.
pub fn is_composed_from(lines: &[String], user: &[&str], default: &[&str]) -> bool {
    lines.iter().all(|line| {
        let line = line.as_str();
        [MARKER_USER, MARKER_SPLIT, MARKER_DEFAULT].contains(&line)
            || user.contains(&line)
            || default.contains(&line)
    })
}

/// Differences between `base` and `side`, in base order.
fn changes(base: &[&str], side: &[&str]) -> Vec<Change> {
    let mut matches = lcs_pairs(base, side);
    matches.push((base.len(), side.len()));

    let mut out = Vec::new();
    let (mut base_next, mut side_next) = (0, 0);
    for (base_at, side_at) in matches {
        if base_next < base_at || side_next < side_at {
            out.push(Change {
                base: base_next..base_at,
                side: side_next..side_at,
            });
        }
        base_next = base_at + 1;
        side_next = side_at + 1;
    }
    out
}

/// Maps a base line boundary to the matching boundary in one side.
///
/// A start boundary sits before any insertion at that point, and an end boundary after all
/// changes that end there.
fn side_at(changes: &[Change], point: usize, end: bool) -> usize {
    let shift: isize = changes
        .iter()
        .filter(|change| {
            change.base.end < point
                || (change.base.end == point && (end || change.base.start < point))
        })
        .map(|change| change.side.len() as isize - change.base.len() as isize)
        .sum();
    usize::try_from(point as isize + shift).unwrap_or(0)
}

/// Longest common subsequence of two line lists, as matched index pairs.
fn lcs_pairs(a: &[&str], b: &[&str]) -> Vec<(usize, usize)> {
    let (n, m) = (a.len(), b.len());
    // table[i][j] is the LCS length of a[i..] and b[j..].
    let mut table = vec![vec![0usize; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            table[i][j] = if a[i] == b[j] {
                table[i + 1][j + 1] + 1
            } else {
                table[i + 1][j].max(table[i][j + 1])
            };
        }
    }

    let mut pairs = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if a[i] == b[j] {
            pairs.push((i, j));
            i += 1;
            j += 1;
        } else if table[i + 1][j] >= table[i][j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    pairs
}

/// The lines of `lines` in `range`, or nothing when the range is out of bounds.
fn span<'b, 'a>(lines: &'b [&'a str], range: Range<usize>) -> &'b [&'a str] {
    lines.get(range).unwrap_or(&[])
}

fn push_all(out: &mut Vec<String>, lines: &[&str]) {
    out.extend(lines.iter().map(|line| (*line).to_string()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn touching_changes_form_one_hunk() {
        // The user replaces line b, and the default inserts after it: one hunk, a conflict.
        let merged = merge(&["a", "b", "c"], &["a", "X", "c"], &["a", "b", "Y", "c"]);
        assert_eq!(merged.hunks.len(), 1);
        assert_eq!(merged.hunks[0].base, 1..2);
        assert_eq!(merged.hunks[0].decision, Decision::Human);
        assert_eq!(
            merged.lines,
            [
                "a",
                MARKER_USER,
                "X",
                MARKER_SPLIT,
                "b",
                "Y",
                MARKER_DEFAULT,
                "c"
            ]
        );
    }
}
