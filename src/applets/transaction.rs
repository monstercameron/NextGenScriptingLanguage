//! Durable, file-only multi-target changes with explicit compensation.
//!
//! This is a recovery protocol, not a filesystem-wide atomic transaction.
//! Files become visible one at a time. The journal makes an interrupted run
//! inspectable and lets a caller explicitly complete or compensate it when the
//! current contents still match one of the recorded states.

use super::filesystem::{self, PathLock};
use super::{checkpoint_work, failed, invalid, required_string, AppletError, ExecutionContext};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const VERSION: u32 = 1;
const MAX_FILES: usize = 32;
const MAX_FILE_BYTES: usize = 16 * 1024 * 1024;
const MAX_TOTAL_BYTES: usize = 16 * 1024 * 1024;
const MAX_JOURNAL_BYTES: usize = 1024 * 1024;
const DEFAULT_LOCK_TIMEOUT_MS: u64 = 30_000;
const MAX_LOCK_TIMEOUT_MS: u64 = 300_000;
static TEMP_ID: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum TransactionState {
    Prepared,
    Applying,
    RollingBack,
    Committed,
    RolledBack,
    Partial,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum EntryState {
    Pending,
    Applying,
    Applied,
    Compensating,
    Compensated,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct JournalData {
    version: u32,
    state: TransactionState,
    entries: Vec<JournalEntry>,
    error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct JournalEntry {
    path: EncodedPath,
    before_hash: String,
    after_hash: String,
    /// Unix permission bits captured with the before image. Other platform
    /// metadata is intentionally not represented by this file-content journal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    before_mode: Option<u32>,
    after_exists: bool,
    before_blob: BlobRef,
    after_blob: BlobRef,
    state: EntryState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BlobRef {
    name: String,
    sha256: String,
    length: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    checksum: String,
    data: JournalData,
}

#[derive(Debug, Clone, Serialize)]
struct EnvelopeRef<'a> {
    checksum: String,
    data: &'a JournalData,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct EncodedPath(Vec<u8>);

impl<'de> Deserialize<'de> for EncodedPath {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let bytes = Vec::<u8>::deserialize(deserializer)?;
        #[cfg(windows)]
        if bytes.len() % 2 != 0 {
            return Err(serde::de::Error::custom(
                "transaction path must contain complete UTF-16 units",
            ));
        }
        Ok(Self(bytes))
    }
}

impl EncodedPath {
    fn from_path(path: &Path) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            Self(path.as_os_str().as_bytes().to_vec())
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            Self(
                path.as_os_str()
                    .encode_wide()
                    .flat_map(u16::to_le_bytes)
                    .collect(),
            )
        }
        #[cfg(not(any(unix, windows)))]
        {
            Self(path.to_string_lossy().as_bytes().to_vec())
        }
    }

    fn to_path(&self) -> Result<PathBuf, AppletError> {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            Ok(PathBuf::from(std::ffi::OsString::from_vec(self.0.clone())))
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStringExt;
            let units: Vec<u16> = self
                .0
                .as_chunks::<2>()
                .0
                .iter()
                .map(|unit| u16::from_le_bytes([unit[0], unit[1]]))
                .collect();
            Ok(PathBuf::from(std::ffi::OsString::from_wide(&units)))
        }
        #[cfg(not(any(unix, windows)))]
        {
            let text = std::str::from_utf8(&self.0)
                .map_err(|_| invalid("transaction path encoding is invalid"))?;
            Ok(PathBuf::from(text))
        }
    }
}

struct PlannedEntry {
    path: PathBuf,
    requested_path: String,
    expected_hash: String,
    after: Vec<u8>,
    after_exists: bool,
}

struct LoadedEntry {
    path: PathBuf,
    before: Vec<u8>,
    before_mode: Option<u32>,
    after: Vec<u8>,
    after_exists: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CurrentState {
    Before,
    After,
    Conflict,
}

/// Apply a bounded set of existing-file replacements and removals. A
/// successful result means every requested state was observed and the journal
/// says `committed`.
pub(super) fn apply(
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    #[cfg(test)]
    {
        apply_with_fault(args, cwd, context, None, None)
    }
    #[cfg(not(test))]
    {
        apply_with_fault(args, cwd, context, None)
    }
}

fn apply_with_fault(
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
    #[cfg(test)] crash_after_replace: Option<usize>,
    #[cfg(not(test))] _crash_after_replace: Option<usize>,
    #[cfg(test)] before_windows_target_preflight: Option<&dyn Fn(&Path)>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let timeout = lock_timeout(args)?;
    let journal = journal_path(required_string(args, "journal")?, cwd)?;
    let write_journal_dir = optional_journal_path(args, cwd)?;
    let operations = parse_operations(args, cwd, context)?;
    if operations.is_empty() || operations.len() > MAX_FILES {
        return Err(invalid(format!(
            "args.operations must contain 1 through {MAX_FILES} file changes"
        )));
    }

    reject_path_collisions(&journal, &operations)?;
    if let Some(wj_dir) = write_journal_dir.as_deref() {
        if wj_dir == journal {
            return Err(invalid("args.journal_path must differ from args.journal"));
        }
        reject_path_collisions(wj_dir, &operations)?;
    }
    #[cfg(not(windows))]
    let _target_locks = lock_targets(
        operations.iter().map(|operation| operation.path.as_path()),
        timeout,
        context,
    )?;

    let mut loaded = Vec::with_capacity(operations.len());
    let mut total = 0usize;
    for operation in operations {
        context.checkpoint()?;
        let (before, before_mode) = read_existing_regular_with_mode(&operation.path, context)?;
        let before_hash = digest_with_context(&before, context)?;
        if before_hash != operation.expected_hash {
            return Err(failed(
                "conflict",
                format!(
                    "expected content hash for {:?} is {}, found {}",
                    operation.requested_path, operation.expected_hash, before_hash
                ),
            ));
        }
        total = total
            .checked_add(before.len())
            .and_then(|value| value.checked_add(operation.after.len()))
            .ok_or_else(|| invalid("transaction payload size overflow"))?;
        if total > MAX_TOTAL_BYTES {
            return Err(invalid(format!(
                "transaction before/after content exceeds {MAX_TOTAL_BYTES} bytes"
            )));
        }
        loaded.push(LoadedEntry {
            path: operation.path,
            before,
            before_mode,
            after: operation.after,
            after_exists: operation.after_exists,
        });
    }

    let (stage, published) = create_journal_stage(&journal)?;
    let mut cleanup = DirectoryCleanup(Some(stage.clone()));
    let entries = write_blobs_and_entries(&stage, &loaded, context)?;
    let mut data = JournalData {
        version: VERSION,
        state: TransactionState::Prepared,
        entries,
        error: None,
    };
    persist_journal_at(
        &stage,
        &data,
        context,
        "transaction.journal.stage.file_sync",
    )?;
    sync_directory_at("transaction.journal.stage.sync", &stage).map_err(|error| {
        super::io_error(
            error,
            format!("syncing transaction journal {}", stage.display()),
        )
    })?;

    // Keep the lock attached to the journal across execution. Windows cannot
    // publish a directory while a child lock file is open, so it claims the
    // final name first and then verifies the prepared checksum under the lock.
    #[cfg(windows)]
    let _journal_lock = {
        // Route the directory publish through the pinned-parent backend so the
        // post-rename flush addresses the pre-rename handle instead of a
        // re-resolved path. A flush failure after the rename is
        // published-but-unsynced; only a failed rename keeps `io_error`.
        crate::platform::replace_file(&stage, &published).map_err(|error| {
            if error.published {
                cleanup.0 = None;
                failed(
                    "uncertain_effect",
                    format!(
                        "transaction journal {} was published but its directory entry may not be on disk: {}",
                        published.display(),
                        error.error
                    ),
                )
            } else {
                super::io_error(
                    error.error,
                    format!("publishing transaction journal {}", published.display()),
                )
            }
        })?;
        cleanup.0 = None;
        let lock = lock_published_prepared_journal(&published, &data, timeout, context)?;
        sync_directory_at(
            "transaction.journal.publish.sync",
            published.parent().unwrap_or_else(|| Path::new(".")),
        )
        .map_err(|error| {
            failed(
                "uncertain_effect",
                format!(
                    "journal was published but its parent could not be synced: {}: {error}",
                    published.display()
                ),
            )
        })?;
        lock
    };
    #[cfg(not(windows))]
    let _journal_lock = {
        let lock =
            filesystem::acquire_path_lock(&stage.join("transaction.lock"), timeout, context)?;
        // Same pinned-parent backend as the Windows branch above; on Unix this
        // is a plain rename with unchanged failure codes.
        crate::platform::replace_file(&stage, &published).map_err(|error| {
            if error.published {
                cleanup.0 = None;
                failed(
                    "uncertain_effect",
                    format!(
                        "transaction journal {} was published but its directory entry may not be on disk: {}",
                        published.display(),
                        error.error
                    ),
                )
            } else {
                super::io_error(
                    error.error,
                    format!("publishing transaction journal {}", published.display()),
                )
            }
        })?;
        cleanup.0 = None;
        sync_directory_at(
            "transaction.journal.publish.sync",
            published.parent().unwrap_or_else(|| Path::new(".")),
        )
        .map_err(|error| {
            failed(
                "uncertain_effect",
                format!(
                    "journal was published but its parent could not be synced: {}: {error}",
                    published.display()
                ),
            )
        })?;
        lock
    };

    #[cfg(all(test, windows))]
    if let Some(before_preflight) = before_windows_target_preflight {
        before_preflight(&published);
    }
    #[cfg(all(test, not(windows)))]
    let _ = before_windows_target_preflight;

    #[cfg(windows)]
    let _target_locks = {
        let locks = lock_targets(
            loaded.iter().map(|entry| entry.path.as_path()),
            timeout,
            context,
        )
            .map_err(|error| AppletError {
                code: error.code,
                kind: error.kind,
                message: format!(
                    "acquiring target locks for transaction journal {}; the published prepared journal remains for explicit recovery: {}",
                    published.display(),
                    error.message
                ),
            })?;
        verify_loaded_targets_unchanged(&published, &loaded, context)?;
        locks
    };

    let mut write_journal = match write_journal_dir.as_deref() {
        Some(dir) => Some(WriteJournal::open_or_create(dir, context)?),
        None => None,
    };
    data.state = TransactionState::Applying;
    persist_journal(&published, &data, context)?;
    #[allow(unused_mut)]
    let mut replaced = 0usize;
    #[cfg(not(test))]
    let _ = replaced;
    for index in 0..data.entries.len() {
        context.checkpoint()?;
        data.entries[index].state = EntryState::Applying;
        persist_journal(&published, &data, context)?;
        let path = data.entries[index].path.to_path()?;
        let after = &loaded[index].after;
        let before_hash = data.entries[index].before_hash.clone();
        let (permission_policy, mode) = loaded[index]
            .before_mode
            .map(|mode| ("exact", Some(mode)))
            .unwrap_or(("preserve", None));
        let write_journal_index = match write_journal.as_mut() {
            Some(wj) if data.entries[index].after_exists => {
                Some(wj.record_with_mode(&path, after, &before_hash, mode, context)?)
            }
            Some(wj) => Some(wj.record_removal(&path, &before_hash, context)?),
            None => None,
        };
        let outcome = if data.entries[index].after_exists {
            filesystem::atomic_replace_locked(
                &path,
                after,
                &before_hash,
                "reject",
                permission_policy,
                mode,
                context,
            )
            .map(|_| ())
        } else {
            remove_locked(&path, &before_hash, context)
        };
        match outcome {
            Ok(_) => {
                #[cfg(test)]
                {
                    replaced += 1;
                    if crash_after_replace == Some(replaced) {
                        return Err(failed(
                            "injected_crash",
                            format!("simulated crash after applying {}", path.display()),
                        ));
                    }
                }
                if let (Some(wj), Some(wj_index)) = (write_journal.as_mut(), write_journal_index) {
                    wj.commit(wj_index, context)?;
                }
                data.entries[index].state = EntryState::Applied;
                persist_journal(&published, &data, context)?;
            }
            Err(error) => {
                data.error = Some(error.to_string());
                data.state = TransactionState::Partial;
                persist_journal(&published, &data, context)?;
                let rollback =
                    drive_journal(&published, &mut data, &loaded, Decision::Rollback, context);
                return match rollback {
                    Ok(()) => Err(failed(
                        "transaction_rolled_back",
                        format!(
                            "file transaction failed and recorded changes were compensated; journal: {}; cause: {error}",
                            published.display()
                        ),
                    )),
                    Err(rollback_error) => Err(failed(
                        "manual_recovery",
                        format!(
                            "file transaction failed and compensation is incomplete; inspect/recover journal {}: operation error: {error}; recovery error: {rollback_error}",
                            published.display()
                        ),
                    )),
                };
            }
        }
    }
    data.state = TransactionState::Committed;
    data.error = None;
    persist_journal(&published, &data, context)?;
    Ok(receipt(&published, &data, "committed"))
}

/// Explicitly complete or compensate a previously published file journal.
pub(super) fn recover(
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let timeout = lock_timeout(args)?;
    let journal = journal_path(required_string(args, "journal")?, cwd)?;
    let decision = match required_string(args, "decision")? {
        "complete" => Decision::Complete,
        "rollback" => Decision::Rollback,
        other => {
            return Err(invalid(format!(
                "args.decision must be `complete` or `rollback`; received {other:?}"
            )));
        }
    };
    validate_journal_directory(&journal)?;
    let journal_file = journal.join("journal.json");
    let write_journal_file = journal.join(WRITE_JOURNAL_FILE);
    match fs::symlink_metadata(&journal_file) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if fs::symlink_metadata(&write_journal_file).is_ok() {
                let data = read_write_journal(&journal, context)?;
                if matches!(decision, Decision::Complete) {
                    if data.rollback_in_progress || data.rolled_back {
                        return Err(failed(
                            "rollback_pending",
                            format!(
                                "write journal {} has a pending or completed rollback; forward completion is refused",
                                journal.display()
                            ),
                        ));
                    }
                    return Err(invalid("write journals only support decision \"rollback\""));
                }
                let force = super::optional_bool(args, "force", false)?;
                let report = rollback_journal(&journal, force, context)?;
                return Ok(write_rollback_receipt(&journal, &report));
            }
            return Err(failed(
                "journal_corrupt",
                format!("transaction journal is missing: {}", journal_file.display()),
            ));
        }
        Err(error) => {
            return Err(super::io_error(
                error,
                format!("checking transaction journal {}", journal_file.display()),
            ));
        }
    }
    // Validate the journal before creating a lock file in the supplied path.
    let _ = read_journal(&journal, context)?;
    // Only a directory that holds a valid journal gets its Windows ACL made private
    // again (Unix checks owner and mode above), so recover never rewrites the ACL of
    // an arbitrary directory it was pointed at.
    #[cfg(windows)]
    crate::platform::windows::restrict_directory(&journal).map_err(|error| {
        failed(
            "io_error",
            format!("protecting transaction journal directory: {error:#}"),
        )
    })?;
    let _journal_lock =
        filesystem::acquire_path_lock(&journal.join("transaction.lock"), timeout, context)?;
    let mut data = read_journal(&journal, context)?;
    let loaded = load_entries(&journal, &data, context)?;
    let operations: Vec<_> = data
        .entries
        .iter()
        .zip(&loaded)
        .map(|(entry, loaded)| PlannedEntry {
            path: loaded.path.clone(),
            requested_path: loaded.path.to_string_lossy().into_owned(),
            expected_hash: entry.before_hash.clone(),
            after: loaded.after.clone(),
            after_exists: loaded.after_exists,
        })
        .collect();
    let _target_locks = lock_targets(
        operations.iter().map(|operation| operation.path.as_path()),
        timeout,
        context,
    )?;
    drive_journal(&journal, &mut data, &loaded, decision, context)?;
    let status = match data.state {
        TransactionState::Committed => "committed",
        TransactionState::RolledBack => "rolled_back",
        _ => {
            return Err(failed(
                "manual_recovery",
                format!(
                    "transaction remains partial; inspect journal {}",
                    journal.display()
                ),
            ));
        }
    };
    Ok(receipt(&journal, &data, status))
}

#[derive(Clone, Copy)]
enum Decision {
    Complete,
    Rollback,
}

fn drive_journal(
    directory: &Path,
    data: &mut JournalData,
    loaded: &[LoadedEntry],
    decision: Decision,
    context: &ExecutionContext<'_>,
) -> Result<(), AppletError> {
    context.checkpoint()?;
    let mut order: Vec<usize> = (0..data.entries.len()).collect();
    if matches!(decision, Decision::Rollback) {
        order.reverse();
        data.state = TransactionState::RollingBack;
    } else {
        data.state = TransactionState::Applying;
    }
    data.error = None;
    persist_journal(directory, data, context)?;

    for index in order {
        context.checkpoint()?;
        let entry = data.entries[index].clone();
        let path = entry.path.to_path()?;
        let current = match read_current_target(&path, context) {
            Ok(current) => current,
            Err(error) => {
                data.state = TransactionState::Partial;
                data.error = Some(error.to_string());
                persist_journal(directory, data, context)?;
                return Err(failed(
                    "manual_recovery",
                    format!(
                        "cannot classify transaction target {}: {error}",
                        path.display()
                    ),
                ));
            }
        };
        let before_matches = match current.as_deref() {
            Some(bytes) => digest_with_context(bytes, context)? == entry.before_hash,
            None => false,
        };
        let after_matches = match (current.as_deref(), entry.after_exists) {
            (None, false) => true,
            (Some(bytes), true) => digest_with_context(bytes, context)? == entry.after_hash,
            _ => false,
        };
        let state = if before_matches {
            CurrentState::Before
        } else if after_matches {
            CurrentState::After
        } else {
            CurrentState::Conflict
        };
        if state == CurrentState::Conflict {
            data.state = TransactionState::Partial;
            data.error = Some(format!("third-state content at {}", path.display()));
            persist_journal(directory, data, context)?;
            return Err(failed(
                "manual_recovery",
                format!(
                    "target {} matches neither recorded before nor after content; journal {} remains for manual recovery",
                    path.display(),
                    directory.display()
                ),
            ));
        }

        let needs_change = match decision {
            Decision::Complete => state == CurrentState::Before,
            Decision::Rollback => state == CurrentState::After,
        };
        if !needs_change {
            // Content matching the chosen state is not enough: applied and
            // compensated writes both carry the captured `before_mode`, so a
            // present target must also carry those bits before it is done.
            if current.is_some() {
                if let Err(error) = restore_journaled_mode(&path, entry.before_mode, context) {
                    data.state = TransactionState::Partial;
                    data.error = Some(error.to_string());
                    persist_journal(directory, data, context)?;
                    return Err(failed(
                        "manual_recovery",
                        format!(
                            "cannot restore journaled permission bits for {}; journal {} remains for manual recovery: {error}",
                            path.display(),
                            directory.display()
                        ),
                    ));
                }
            }
            data.entries[index].state = match decision {
                Decision::Complete => EntryState::Applied,
                Decision::Rollback => EntryState::Compensated,
            };
            persist_journal(directory, data, context)?;
            continue;
        }

        data.entries[index].state = match decision {
            Decision::Complete => EntryState::Applying,
            Decision::Rollback => EntryState::Compensating,
        };
        persist_journal(directory, data, context)?;
        let (expected, replacement, replacement_exists): (&str, &[u8], bool) = match decision {
            Decision::Complete => (
                entry.before_hash.as_str(),
                loaded[index].after.as_slice(),
                entry.after_exists,
            ),
            Decision::Rollback => (
                if entry.after_exists {
                    entry.after_hash.as_str()
                } else {
                    "missing"
                },
                loaded[index].before.as_slice(),
                true,
            ),
        };
        // Both the committed write and compensation preserve the captured
        // Unix mode. For a removed file the target is absent, so `preserve`
        // would otherwise recreate it with the helper's private default.
        let (permission_policy, mode) = entry
            .before_mode
            .map(|mode| ("exact", Some(mode)))
            .unwrap_or(("preserve", None));
        let update = if replacement_exists {
            filesystem::atomic_replace_locked(
                &path,
                replacement,
                expected,
                "reject",
                permission_policy,
                mode,
                context,
            )
            .map(|_| ())
        } else {
            remove_locked(&path, expected, context)
        };
        if let Err(error) = update {
            data.state = TransactionState::Partial;
            data.error = Some(error.to_string());
            persist_journal(directory, data, context)?;
            return Err(failed(
                "uncertain_effect",
                format!(
                    "could not confirm transaction update for {}; journal {} is recoverable: {error}",
                    path.display(),
                    directory.display()
                ),
            ));
        }
        let observed = read_current_target(&path, context)?;
        let expected_after = match decision {
            Decision::Complete if entry.after_exists => Some(entry.after_hash.as_str()),
            Decision::Complete => None,
            Decision::Rollback => Some(entry.before_hash.as_str()),
        };
        let matches_expected = match (observed.as_deref(), expected_after) {
            (None, None) => true,
            (Some(bytes), Some(expected)) => digest_with_context(bytes, context)? == expected,
            _ => false,
        };
        if !matches_expected {
            data.state = TransactionState::Partial;
            data.error = Some(format!("post-write hash mismatch at {}", path.display()));
            persist_journal(directory, data, context)?;
            return Err(failed(
                "uncertain_effect",
                format!(
                    "post-write verification differed for {}; journal {} is recoverable",
                    path.display(),
                    directory.display()
                ),
            ));
        }
        data.entries[index].state = match decision {
            Decision::Complete => EntryState::Applied,
            Decision::Rollback => EntryState::Compensated,
        };
        persist_journal(directory, data, context)?;
    }

    data.state = match decision {
        Decision::Complete => TransactionState::Committed,
        Decision::Rollback => TransactionState::RolledBack,
    };
    data.error = None;
    persist_journal(directory, data, context)
}

/// Restore the journaled Unix permission bits on a present target whose
/// content already matches the chosen recovery state. A no-op when the
/// journal captured no mode (non-Unix journals carry none).
fn restore_journaled_mode(
    path: &Path,
    journaled_mode: Option<u32>,
    context: &ExecutionContext<'_>,
) -> Result<(), AppletError> {
    context.checkpoint()?;
    #[cfg(unix)]
    if let Some(mode) = journaled_mode {
        let (_, current_mode) = read_existing_regular_with_mode(path, context)?;
        if current_mode != Some(mode) {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(|error| {
                super::io_error(
                    error,
                    format!(
                        "restoring transaction target permissions {}",
                        path.display()
                    ),
                )
            })?;
            let (_, restored_mode) = read_existing_regular_with_mode(path, context)?;
            if restored_mode != Some(mode) {
                return Err(failed(
                    "uncertain_effect",
                    format!(
                        "permission bits for {} differ from the journaled mode after restore",
                        path.display()
                    ),
                ));
            }
        }
    }
    #[cfg(not(unix))]
    let _ = (path, journaled_mode);
    Ok(())
}

fn parse_operations(
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Vec<PlannedEntry>, AppletError> {
    // Each target validation below issues its own filesystem syscalls, and a
    // single syscall can still block inside the operating system; only the
    // slices between calls are interruptible.
    context.checkpoint()?;
    let operations = args
        .get("operations")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("args.operations must be an array"))?;
    if operations.len() > MAX_FILES {
        return Err(invalid(format!(
            "transaction is limited to {MAX_FILES} files"
        )));
    }
    let mut parsed = Vec::with_capacity(operations.len());
    let mut seen = std::collections::BTreeSet::new();
    for (index, value) in operations.iter().enumerate() {
        context.checkpoint()?;
        let object = value
            .as_object()
            .ok_or_else(|| invalid(format!("args.operations[{index}] must be an object")))?;
        for key in object.keys() {
            if !matches!(
                key.as_str(),
                "path" | "expected_content_hash" | "action" | "content"
            ) {
                return Err(invalid(format!(
                    "args.operations[{index}] contains unsupported field {key:?}"
                )));
            }
        }
        let path_text = object
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid(format!("args.operations[{index}].path must be a string")))?;
        let requested = resolve_path(path_text, cwd);
        match fs::symlink_metadata(&requested) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(invalid(format!(
                    "transaction target cannot be a symlink: {path_text:?}"
                )));
            }
            Ok(metadata) if !metadata.is_file() => {
                return Err(invalid(format!(
                    "transaction target must be an existing regular file: {path_text:?}"
                )));
            }
            Ok(_) => {}
            Err(error) => {
                return Err(super::io_error(
                    error,
                    format!("checking transaction target {path_text:?}"),
                ));
            }
        }
        context.checkpoint()?;
        let path = fs::canonicalize(&requested)
            .map_err(|error| super::io_error(error, format!("resolving {path_text:?}")))?;
        context.checkpoint()?;
        if !seen.insert(path.clone()) {
            return Err(invalid(format!(
                "transaction contains duplicate target path {path_text:?}"
            )));
        }
        let expected_hash = object
            .get("expected_content_hash")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                invalid(format!(
                    "args.operations[{index}].expected_content_hash must be a string"
                ))
            })?
            .to_owned();
        if expected_hash.len() != 64
            || !expected_hash
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        {
            return Err(invalid(format!(
                "args.operations[{index}].expected_content_hash must be a lowercase SHA-256 hex digest"
            )));
        }
        let action = object
            .get("action")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid(format!("args.operations[{index}].action must be a string")))?;
        let (content, after_exists) = match action {
            "write" => (
                object
                    .get("content")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        invalid(format!(
                            "args.operations[{index}].content must be a string for write"
                        ))
                    })?
                    .as_bytes()
                    .to_vec(),
                true,
            ),
            "remove" if !object.contains_key("content") => (Vec::new(), false),
            "remove" => {
                return Err(invalid(format!(
                    "args.operations[{index}].content must be omitted for remove"
                )));
            }
            other => {
                return Err(invalid(format!(
                    "args.operations[{index}].action must be `write` or `remove`; received {other:?}"
                )));
            }
        };
        if content.len() > MAX_FILE_BYTES {
            return Err(invalid(format!(
                "args.operations[{index}].content exceeds {MAX_FILE_BYTES} bytes"
            )));
        }
        parsed.push(PlannedEntry {
            path,
            requested_path: path_text.to_owned(),
            expected_hash,
            after: content,
            after_exists,
        });
    }
    parsed.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(parsed)
}

fn lock_targets<'a>(
    paths: impl IntoIterator<Item = &'a Path>,
    timeout: Duration,
    context: &ExecutionContext<'_>,
) -> Result<Vec<PathLock>, AppletError> {
    context.checkpoint()?;
    let targets: Vec<&Path> = paths.into_iter().collect();
    let mut locks = target_lock_paths(&targets)?;
    locks.sort();
    locks.dedup();
    let started = Instant::now();
    locks
        .into_iter()
        .map(|path| {
            context.checkpoint()?;
            let remaining = timeout.saturating_sub(started.elapsed());
            filesystem::acquire_path_lock(&path, remaining, context)
        })
        .collect()
}

#[cfg(windows)]
fn verify_loaded_targets_unchanged(
    journal: &Path,
    loaded: &[LoadedEntry],
    context: &ExecutionContext<'_>,
) -> Result<(), AppletError> {
    for entry in loaded {
        context.checkpoint()?;
        let (current, mode) =
            read_existing_regular_with_mode(&entry.path, context).map_err(|error| {
            if matches!(error.code, "not_found" | "invalid_request") {
                failed(
                    "conflict",
                    format!(
                        "transaction target {} changed while journal {} was being prepared; the prepared journal remains for explicit recovery",
                        entry.path.display(),
                        journal.display(),
                    ),
                )
            } else {
                AppletError {
                    code: error.code,
                    kind: error.kind,
                    message: format!(
                        "checking target {} before applying transaction journal {}; the published prepared journal remains for explicit recovery: {}",
                        entry.path.display(),
                        journal.display(),
                        error.message
                    ),
                }
            }
        })?;
        if current.as_slice() != entry.before.as_slice() || mode != entry.before_mode {
            return Err(failed(
                "conflict",
                format!(
                    "transaction target {} changed while journal {} was being prepared; the prepared journal remains for explicit recovery",
                    entry.path.display(),
                    journal.display(),
                ),
            ));
        }
    }
    Ok(())
}

fn reject_path_collisions(journal: &Path, operations: &[PlannedEntry]) -> Result<(), AppletError> {
    for operation in operations {
        if operation.path == *journal {
            return Err(invalid("transaction journal cannot be a target file"));
        }
        let lock = filesystem::default_lock_path(&operation.path)?;
        let journal_identity = filesystem::lock_identity(journal);
        if lock == *journal || lock.starts_with(journal) || lock.starts_with(&journal_identity) {
            return Err(invalid("transaction journal overlaps a target lock file"));
        }
    }
    let targets: Vec<&Path> = operations
        .iter()
        .map(|operation| operation.path.as_path())
        .collect();
    target_lock_paths(&targets)?;
    Ok(())
}

/// Derives the advisory lock path of every target. A target may not be the lock
/// path of any target in the same transaction: the transaction holds that lock
/// while it replaces the file, so a cooperating writer would lock the new inode
/// while the old one is still held.
fn target_lock_paths(targets: &[&Path]) -> Result<Vec<PathBuf>, AppletError> {
    let locks = targets
        .iter()
        .map(|target| filesystem::default_lock_path(target))
        .collect::<Result<Vec<_>, _>>()?;
    // Compare canonical identities: a lock is built from the canonical parent,
    // so a lexically different spelling of the same lock file must still match.
    if targets.iter().any(|target| {
        let identity = filesystem::lock_identity(target);
        locks
            .iter()
            .any(|lock| lock.as_path() == *target || lock.as_path() == identity)
    }) {
        return Err(invalid(
            "transaction target cannot be another target's lock file",
        ));
    }
    Ok(locks)
}

fn journal_path(path: &str, cwd: &Path) -> Result<PathBuf, AppletError> {
    let requested = resolve_path(path, cwd);
    let leaf = requested
        .file_name()
        .ok_or_else(|| invalid("journal path must name a directory"))?;
    let parent = requested
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent = fs::canonicalize(parent)
        .map_err(|error| super::io_error(error, "resolving transaction journal parent"))?;
    let metadata = fs::metadata(&parent)
        .map_err(|error| super::io_error(error, "checking transaction journal parent"))?;
    if !metadata.is_dir() {
        return Err(invalid("transaction journal parent must be a directory"));
    }
    Ok(parent.join(leaf))
}

fn resolve_path(path: &str, cwd: &Path) -> PathBuf {
    let path = Path::new(path);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

fn create_journal_stage(final_path: &Path) -> Result<(PathBuf, PathBuf), AppletError> {
    if fs::symlink_metadata(final_path).is_ok() {
        return Err(failed(
            "journal_exists",
            format!(
                "transaction journal already exists: {}",
                final_path.display()
            ),
        ));
    }
    let parent = final_path.parent().unwrap_or_else(|| Path::new("."));
    let name = final_path
        .file_name()
        .ok_or_else(|| invalid("journal path must name a directory"))?;
    reclaim_abandoned_stages(parent, name);
    for _ in 0..100 {
        let sequence = TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let mut stage_name = std::ffi::OsString::from(".");
        stage_name.push(name);
        stage_name.push(format!(".prepare.{}.{}", std::process::id(), sequence));
        let stage = parent.join(stage_name);
        #[allow(unused_mut)]
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        match builder.create(&stage) {
            Ok(()) => {
                let mut cleanup = DirectoryCleanup(Some(stage.clone()));
                restrict_directory(&stage)?;
                cleanup.0 = None;
                return Ok((stage, final_path.to_path_buf()));
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(super::io_error(
                    error,
                    format!("creating transaction journal stage {}", stage.display()),
                ));
            }
        }
    }
    Err(failed(
        "temporary_path_exhausted",
        "could not allocate a transaction journal staging directory",
    ))
}

/// Remove unpublished staging directories for this journal whose creating
/// process no longer exists. `DirectoryCleanup` cannot run after a hard
/// interruption (SIGKILL or power loss), so the next attempt for the same
/// journal reclaims those orphans here. Anything that cannot be proven
/// abandoned is kept: names that do not parse as `.<journal>.prepare.<pid>.<seq>`,
/// stages owned by this or another live process, links, non-directories, and
/// (on Unix) directories owned by someone else. The published journal has a
/// different name, so a committed or recoverable journal is never touched.
/// Removal is best-effort through the same `DirectoryCleanup` the ordinary
/// failure path uses.
fn reclaim_abandoned_stages(parent: &Path, name: &std::ffi::OsStr) {
    let prefix = format!(".{}.prepare.", name.to_string_lossy());
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let file_name = file_name.to_string_lossy();
        let Some(suffix) = file_name.strip_prefix(prefix.as_str()) else {
            continue;
        };
        let Some((pid, sequence)) = suffix.split_once('.') else {
            continue;
        };
        let (Ok(pid), Ok(_)) = (pid.parse::<u32>(), sequence.parse::<u64>()) else {
            continue;
        };
        if pid == std::process::id() || process_alive(pid) {
            continue;
        }
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            continue;
        }
        #[cfg(unix)]
        if metadata.uid() != crate::platform::unix_ffi::effective_uid() {
            continue;
        }
        drop(DirectoryCleanup(Some(path)));
    }
}

#[cfg(unix)]
pub(super) fn process_alive(pid: u32) -> bool {
    if pid == 0 {
        return true;
    }
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 only checks that the process exists and may be signalled.
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    // EPERM means the process exists but belongs to someone else.
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(windows)]
pub(super) fn process_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ACCESS_DENIED};
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    // SAFETY: OpenProcess with a numeric pid has no pointer arguments; a returned
    // handle is closed exactly once below.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        // SAFETY: GetLastError reads this thread's last-error value, which OpenProcess set when it
        // returned NULL. The is_null check is plain Rust and makes no Win32 call, so no later call
        // has overwritten that value before GetLastError runs.
        // Access denied means the process exists.
        return unsafe { GetLastError() } == ERROR_ACCESS_DENIED;
    }
    // SAFETY: handle is non-null, so OpenProcess succeeded and returned a handle that this
    // function owns. It is closed exactly once here and not used after this call.
    unsafe { CloseHandle(handle) };
    true
}

#[cfg(not(any(unix, windows)))]
pub(super) fn process_alive(_pid: u32) -> bool {
    true
}

#[cfg(windows)]
fn lock_published_prepared_journal(
    journal: &Path,
    prepared: &JournalData,
    timeout: Duration,
    context: &ExecutionContext<'_>,
) -> Result<PathLock, AppletError> {
    context.checkpoint()?;
    let lock = filesystem::acquire_path_lock(&journal.join("transaction.lock"), timeout, context)
        .map_err(
        |error| AppletError {
            code: error.code,
            kind: error.kind,
            message: format!(
                "acquiring lock for published transaction journal {}; inspect it after any active recovery completes: {}",
                journal.display(),
                error.message
            ),
        },
    )?;
    let current = read_journal(journal, context)?;
    if current.state != TransactionState::Prepared
        || serialized_digest(&current, context)? != serialized_digest(prepared, context)?
    {
        return Err(failed(
            "conflict",
            format!(
                "transaction journal {} changed before its initial apply acquired the lock; leaving it untouched for explicit inspection or recovery",
                journal.display()
            ),
        ));
    }
    Ok(lock)
}

struct DirectoryCleanup(Option<PathBuf>);
impl Drop for DirectoryCleanup {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_dir_all(path);
        }
    }
}

fn write_blobs_and_entries(
    directory: &Path,
    loaded: &[LoadedEntry],
    context: &ExecutionContext<'_>,
) -> Result<Vec<JournalEntry>, AppletError> {
    let mut entries = Vec::with_capacity(loaded.len());
    for (index, item) in loaded.iter().enumerate() {
        context.checkpoint()?;
        let before_name = format!("{index:02}.before");
        let after_name = format!("{index:02}.after");
        write_private_new(&directory.join(&before_name), &item.before, context)?;
        write_private_new(&directory.join(&after_name), &item.after, context)?;
        let before_hash = digest_with_context(&item.before, context)?;
        let after_hash = digest_with_context(&item.after, context)?;
        entries.push(JournalEntry {
            path: EncodedPath::from_path(&item.path),
            before_hash: before_hash.clone(),
            after_hash: after_hash.clone(),
            before_mode: item.before_mode,
            after_exists: item.after_exists,
            before_blob: BlobRef {
                name: before_name,
                sha256: before_hash,
                length: item.before.len() as u64,
            },
            after_blob: BlobRef {
                name: after_name,
                sha256: after_hash,
                length: item.after.len() as u64,
            },
            state: EntryState::Pending,
        });
    }
    Ok(entries)
}

fn load_entries(
    directory: &Path,
    data: &JournalData,
    context: &ExecutionContext<'_>,
) -> Result<Vec<LoadedEntry>, AppletError> {
    if data.entries.is_empty() || data.entries.len() > MAX_FILES {
        return Err(failed(
            "journal_corrupt",
            "transaction journal has an invalid file count",
        ));
    }
    let mut total = 0usize;
    let mut entries = Vec::with_capacity(data.entries.len());
    let mut paths = std::collections::BTreeSet::new();
    for entry in &data.entries {
        context.checkpoint()?;
        let path = entry.path.to_path()?;
        if !path.is_absolute() || !paths.insert(path.clone()) {
            return Err(failed(
                "journal_corrupt",
                "transaction journal has a relative or duplicate target path",
            ));
        }
        if entry.before_mode.is_some_and(|mode| mode > 0o7777) {
            return Err(failed(
                "journal_corrupt",
                "transaction journal contains an invalid before permission mode",
            ));
        }
        #[cfg(not(unix))]
        if entry.before_mode.is_some() {
            return Err(failed(
                "journal_corrupt",
                "transaction journal contains a Unix mode on this platform",
            ));
        }
        let before = read_blob(directory, &entry.before_blob, context)?;
        let after = read_blob(directory, &entry.after_blob, context)?;
        if digest_with_context(&before, context)? != entry.before_hash
            || digest_with_context(&after, context)? != entry.after_hash
        {
            return Err(failed(
                "journal_corrupt",
                "transaction journal blob hash does not match its recorded target hash",
            ));
        }
        total = total
            .checked_add(before.len())
            .and_then(|value| value.checked_add(after.len()))
            .ok_or_else(|| failed("journal_corrupt", "transaction journal size overflow"))?;
        if total > MAX_TOTAL_BYTES {
            return Err(failed(
                "journal_corrupt",
                "transaction journal content exceeds its size limit",
            ));
        }
        if !entry.after_exists && !after.is_empty() {
            return Err(failed(
                "journal_corrupt",
                "removed transaction entries must have an empty after blob",
            ));
        }
        entries.push(LoadedEntry {
            path,
            before,
            before_mode: entry.before_mode,
            after,
            after_exists: entry.after_exists,
        });
    }
    Ok(entries)
}

fn read_blob(
    directory: &Path,
    blob: &BlobRef,
    context: &ExecutionContext<'_>,
) -> Result<Vec<u8>, AppletError> {
    context.checkpoint()?;
    let valid_name = matches!(blob.name.len(), 8 | 9)
        && blob.name.as_bytes()[0..2].iter().all(u8::is_ascii_digit)
        && matches!(&blob.name[2..], ".before" | ".after");
    if !valid_name {
        return Err(failed(
            "journal_corrupt",
            "transaction journal has an invalid blob name",
        ));
    }
    if blob.length > MAX_FILE_BYTES as u64 {
        return Err(failed(
            "journal_corrupt",
            "transaction blob exceeds its size limit",
        ));
    }
    let path = directory.join(&blob.name);
    let mut file = open_private_regular(&path, "transaction blob")?;
    let mut bytes = Vec::with_capacity(blob.length.min(MAX_FILE_BYTES as u64) as usize);
    read_chunked(&mut file, &mut bytes, &path, context)?;
    if bytes.len() != blob.length as usize || digest_with_context(&bytes, context)? != blob.sha256 {
        return Err(failed(
            "journal_corrupt",
            format!("transaction blob {} is truncated or corrupt", blob.name),
        ));
    }
    Ok(bytes)
}

fn read_journal(
    directory: &Path,
    context: &ExecutionContext<'_>,
) -> Result<JournalData, AppletError> {
    context.checkpoint()?;
    validate_journal_directory(directory)?;
    let path = directory.join("journal.json");
    let mut file = open_private_regular(&path, "transaction journal")?;
    let mut bytes = Vec::new();
    read_chunked_bounded(&mut file, &mut bytes, &path, MAX_JOURNAL_BYTES, context)?;
    if bytes.len() > MAX_JOURNAL_BYTES {
        return Err(failed(
            "journal_corrupt",
            "transaction journal is too large",
        ));
    }
    let envelope: Envelope = serde_json::from_slice(&bytes).map_err(|error| {
        failed(
            "journal_corrupt",
            format!("malformed transaction journal: {error}"),
        )
    })?;
    if serialized_digest(&envelope.data, context)? != envelope.checksum {
        return Err(failed(
            "journal_corrupt",
            "transaction journal checksum mismatch",
        ));
    }
    if envelope.data.version != VERSION {
        return Err(failed(
            "journal_corrupt",
            format!(
                "unsupported transaction journal version {}",
                envelope.data.version
            ),
        ));
    }
    Ok(envelope.data)
}

/// Publish the journal file (initial and every progress update) so recovery sees
/// either the previous state or the new one. Durability guarantee: the bytes are
/// synced before the rename; the rename is a POSIX-semantics replace or
/// `MOVEFILE_WRITE_THROUGH`; the parent directory is then flushed through a
/// handle pinned before the rename. A failed rename fails closed and keeps the
/// previous journal. A failed flush after a completed rename reports
/// `uncertain_effect` (published, durability unproven), never a clean failure.
/// Power-loss survival beyond that depends on the filesystem and is evidenced
/// only by the hard-reset lab.
fn persist_journal(
    directory: &Path,
    data: &JournalData,
    context: &ExecutionContext<'_>,
) -> Result<(), AppletError> {
    persist_journal_at(
        directory,
        data,
        context,
        "transaction.journal.progress.sync",
    )
}

fn persist_journal_at(
    directory: &Path,
    data: &JournalData,
    context: &ExecutionContext<'_>,
    sync_point: &str,
) -> Result<(), AppletError> {
    context.checkpoint()?;
    let envelope = EnvelopeRef {
        checksum: serialized_digest(data, context)?,
        data,
    };
    let bytes = serde_json::to_vec(&envelope).map_err(|error| {
        failed(
            "journal_error",
            format!("encoding transaction journal: {error}"),
        )
    })?;
    if bytes.len() > MAX_JOURNAL_BYTES {
        return Err(failed("journal_error", "transaction journal exceeds 1 MiB"));
    }
    let final_path = directory.join("journal.json");
    let temporary = directory.join(format!(
        ".journal.{}.{}.tmp",
        std::process::id(),
        TEMP_ID.fetch_add(1, Ordering::Relaxed)
    ));
    // A cancelled or expired budget while writing the temporary leaves a
    // `.journal.*.tmp` file behind unless it is removed here; the journal
    // itself keeps its last persisted state for explicit recovery.
    write_private_new(&temporary, &bytes, context).inspect_err(|_error| {
        let _ = fs::remove_file(&temporary);
    })?;
    // A single replace or sync call can still block inside the operating
    // system; only the slices between calls are interruptible. Failure codes
    // are unchanged.
    context.checkpoint()?;
    if let Err(error) = crate::platform::replace_file(&temporary, &final_path) {
        if error.published {
            // The temporary is gone: the rename succeeded and only the
            // durability flush failed. Report the published-but-unsynced
            // effect so recovery treats the new journal as possibly live
            // instead of re-running a publish that already happened.
            return Err(failed(
                "uncertain_effect",
                format!(
                    "transaction journal {} was published but its directory entry may not be on disk: {}",
                    final_path.display(),
                    error.error
                ),
            ));
        }
        let _ = fs::remove_file(&temporary);
        return Err(failed(
            "uncertain_effect",
            format!(
                "could not publish transaction journal {}: {}",
                final_path.display(),
                error.error
            ),
        ));
    }
    context.checkpoint()?;
    sync_directory_at(sync_point, directory).map_err(|error| {
        failed(
            "uncertain_effect",
            format!("journal update was published but directory sync failed: {error}"),
        )
    })?;
    context.checkpoint()?;
    Ok(())
}

fn serialized_digest(
    data: &JournalData,
    context: &ExecutionContext<'_>,
) -> Result<String, AppletError> {
    let bytes = serde_json::to_vec(data).map_err(|error| {
        failed(
            "journal_error",
            format!("encoding journal checksum: {error}"),
        )
    })?;
    digest_with_context(&bytes, context)
}

fn write_private_new(
    path: &Path,
    bytes: &[u8],
    context: &ExecutionContext<'_>,
) -> Result<(), AppletError> {
    context.checkpoint()?;
    let mut options = crate::platform::private_options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::{
            Foundation::GENERIC_WRITE,
            Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, READ_CONTROL, WRITE_DAC},
        };
        options
            .access_mode(GENERIC_WRITE | WRITE_DAC | READ_CONTROL)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let mut file = options.open(path).map_err(|error| {
        super::io_error(error, format!("creating private state {}", path.display()))
    })?;
    restrict_file(&file)?;
    // A cancelled budget mid-write leaves a partial file behind unless it is
    // removed here. A sync failure keeps the fully written file in place so
    // the journal directory shows what was persisted.
    if let Err(error) = write_chunked(&mut file, bytes, path, context) {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(error);
    }
    context.checkpoint()?;
    file.sync_all().map_err(|error| {
        super::io_error(error, format!("syncing private state {}", path.display()))
    })?;
    context.checkpoint()?;
    Ok(())
}

fn open_private_regular(path: &Path, label: &str) -> Result<File, AppletError> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| super::io_error(error, format!("checking {label} {}", path.display())))?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(failed(
            "journal_corrupt",
            format!("{label} must be a regular file: {}", path.display()),
        ));
    }
    check_private_metadata(&metadata, label)?;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options
        .open(path)
        .map_err(|error| super::io_error(error, format!("opening {label} {}", path.display())))?;
    if !file
        .metadata()
        .map_err(|error| super::io_error(error, format!("checking {label}")))?
        .is_file()
    {
        return Err(failed(
            "journal_corrupt",
            format!("{label} is not a regular file"),
        ));
    }
    check_private_metadata(
        &file
            .metadata()
            .map_err(|error| super::io_error(error, format!("checking {label}")))?,
        label,
    )?;
    Ok(file)
}

fn read_existing_regular(
    path: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Vec<u8>, AppletError> {
    read_existing_regular_with_mode(path, context).map(|(content, _)| content)
}

fn read_existing_regular_with_mode(
    path: &Path,
    context: &ExecutionContext<'_>,
) -> Result<(Vec<u8>, Option<u32>), AppletError> {
    context.checkpoint()?;
    let link_metadata = fs::symlink_metadata(path).map_err(|error| {
        super::io_error(
            error,
            format!("checking transaction target {}", path.display()),
        )
    })?;
    if !link_metadata.is_file() || link_metadata.file_type().is_symlink() {
        return Err(invalid(format!(
            "transaction target must remain an existing regular file: {}",
            path.display()
        )));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let mut file = options.open(path).map_err(|error| {
        super::io_error(
            error,
            format!("opening transaction target {}", path.display()),
        )
    })?;
    let before = file
        .metadata()
        .map_err(|error| super::io_error(error, "checking transaction target"))?;
    if !before.is_file() {
        return Err(invalid(format!(
            "transaction target is not regular: {}",
            path.display()
        )));
    }
    let mut content = Vec::new();
    read_chunked_bounded(&mut file, &mut content, path, MAX_FILE_BYTES, context)?;
    if content.len() > MAX_FILE_BYTES {
        return Err(invalid(format!(
            "transaction target exceeds {MAX_FILE_BYTES} bytes: {}",
            path.display()
        )));
    }
    let after = file
        .metadata()
        .map_err(|error| super::io_error(error, "rechecking transaction target"))?;
    let link_after = fs::symlink_metadata(path)
        .map_err(|error| super::io_error(error, "rechecking transaction target path"))?;
    if !same_target_metadata(&before, &after)
        || !same_target_metadata(&link_metadata, &link_after)
        || link_after.file_type().is_symlink()
    {
        return Err(failed(
            "conflict",
            format!(
                "transaction target changed while it was read: {}",
                path.display()
            ),
        ));
    }
    #[cfg(unix)]
    let mode = Some(before.mode() & 0o7777);
    #[cfg(not(unix))]
    let mode = None;
    Ok((content, mode))
}

fn read_current_target(
    path: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Option<Vec<u8>>, AppletError> {
    read_current_target_with_mode(path, context).map(|entry| entry.map(|(bytes, _)| bytes))
}

fn read_current_target_with_mode(
    path: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Option<(Vec<u8>, Option<u32>)>, AppletError> {
    context.checkpoint()?;
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => Err(failed(
            "manual_recovery",
            format!(
                "transaction target is no longer a regular file: {}",
                path.display()
            ),
        )),
        Ok(_) => read_existing_regular_with_mode(path, context).map(Some),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(super::io_error(
            error,
            format!("checking transaction target {}", path.display()),
        )),
    }
}

/// Remove an existing target after a fresh content-hash check while its
/// stable advisory path lock is held by the caller. Locks coordinate Flow's
/// applets; arbitrary writers that ignore the lock remain outside that CAS
/// boundary.
fn remove_locked(
    path: &Path,
    expected_hash: &str,
    context: &ExecutionContext<'_>,
) -> Result<(), AppletError> {
    context.checkpoint()?;
    let before = read_existing_regular(path, context)?;
    let observed_hash = digest_with_context(&before, context)?;
    if observed_hash != expected_hash {
        return Err(failed(
            "conflict",
            format!(
                "content changed before transaction removal at {}: expected {}, found {}",
                path.display(),
                expected_hash,
                observed_hash
            ),
        ));
    }
    // A single remove or sync call can still block inside the operating
    // system; only the slices between calls are interruptible. Failure codes
    // are unchanged.
    context.checkpoint()?;
    fs::remove_file(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            failed(
                "conflict",
                format!(
                    "target disappeared before transaction removal: {}",
                    path.display()
                ),
            )
        } else {
            super::io_error(
                error,
                format!("removing transaction target {}", path.display()),
            )
        }
    })?;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    context.checkpoint()?;
    sync_directory(parent).map_err(|error| {
        failed(
            "uncertain_effect",
            format!("target was removed but its parent could not be synced: {error}"),
        )
    })?;
    context.checkpoint()?;
    if read_current_target(path, context)?.is_some() {
        return Err(failed(
            "uncertain_effect",
            format!(
                "target still exists after transaction removal: {}",
                path.display()
            ),
        ));
    }
    Ok(())
}

fn same_target_metadata(left: &fs::Metadata, right: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        left.dev() == right.dev()
            && left.ino() == right.ino()
            && left.mode() == right.mode()
            && left.len() == right.len()
            && left.mtime() == right.mtime()
            && left.mtime_nsec() == right.mtime_nsec()
            && left.ctime() == right.ctime()
            && left.ctime_nsec() == right.ctime_nsec()
    }
    #[cfg(not(unix))]
    {
        left.is_file() == right.is_file()
            && left.len() == right.len()
            && left.modified().ok() == right.modified().ok()
    }
}

fn validate_journal_directory(path: &Path) -> Result<(), AppletError> {
    let metadata = fs::symlink_metadata(path).map_err(|error| {
        super::io_error(
            error,
            format!("checking transaction journal {}", path.display()),
        )
    })?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(failed(
            "journal_corrupt",
            format!(
                "transaction journal must be a real directory: {}",
                path.display()
            ),
        ));
    }
    check_private_metadata(&metadata, "transaction journal directory")?;
    Ok(())
}

fn restrict_directory(path: &Path) -> Result<(), AppletError> {
    #[cfg(unix)]
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .map_err(|error| super::io_error(error, "protecting transaction journal directory"))?;
    #[cfg(windows)]
    crate::platform::windows::restrict_directory(path).map_err(|error| {
        failed(
            "io_error",
            format!("protecting transaction journal directory: {error:#}"),
        )
    })?;
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| super::io_error(error, "checking transaction journal directory"))?;
    check_private_metadata(&metadata, "transaction journal directory")
}

fn restrict_file(file: &File) -> Result<(), AppletError> {
    #[cfg(unix)]
    file.set_permissions(fs::Permissions::from_mode(0o600))
        .map_err(|error| super::io_error(error, "protecting transaction journal file"))?;
    #[cfg(windows)]
    crate::platform::windows::restrict_file(file).map_err(|error| {
        failed(
            "io_error",
            format!("protecting transaction journal file: {error:#}"),
        )
    })?;
    check_private_metadata(
        &file
            .metadata()
            .map_err(|error| super::io_error(error, "checking transaction journal file"))?,
        "transaction journal file",
    )
}

fn check_private_metadata(metadata: &fs::Metadata, label: &str) -> Result<(), AppletError> {
    #[cfg(unix)]
    // SAFETY: geteuid(2) takes no arguments, cannot fail (POSIX), and has no memory preconditions.
    // Its result is compared with the owner uid in `metadata`.
    if metadata.uid() != crate::platform::unix_ffi::effective_uid() || metadata.mode() & 0o077 != 0
    {
        return Err(failed(
            "journal_untrusted",
            format!("{label} must be owned by the current user and private"),
        ));
    }
    #[cfg(windows)]
    if crate::platform::windows::is_reparse(metadata) {
        return Err(failed(
            "journal_untrusted",
            format!("{label} cannot be a reparse point"),
        ));
    }
    #[cfg(not(any(unix, windows)))]
    let _ = (metadata, label);
    Ok(())
}

/// Sync a transaction journal directory after hitting an optional test-only
/// failpoint seam (`src/failpoint.rs`). Without the `failpoints` feature this
/// compiles directly to [`sync_directory`].
fn sync_directory_at(point: &str, path: &Path) -> std::io::Result<()> {
    #[cfg(feature = "failpoints")]
    crate::failpoint::hit(point)?;
    #[cfg(not(feature = "failpoints"))]
    let _ = point;
    sync_directory(path)
}

fn sync_directory(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        File::open(path)?.sync_all()
    }
    #[cfg(windows)]
    {
        // Ask the OS to persist a just-published rename's directory entry.
        // Success means the flush call succeeded, not that the entry provably
        // survives power loss; see `platform::windows::sync_directory`.
        crate::platform::windows::sync_directory(path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Ok(())
    }
}

fn lock_timeout(args: &Map<String, Value>) -> Result<Duration, AppletError> {
    let millis = match args.get("lock_timeout_ms") {
        None => DEFAULT_LOCK_TIMEOUT_MS,
        Some(value) => value
            .as_u64()
            .filter(|value| *value <= MAX_LOCK_TIMEOUT_MS)
            .ok_or_else(|| {
                invalid(format!(
                    "args.lock_timeout_ms must be an integer from 0 through {MAX_LOCK_TIMEOUT_MS}"
                ))
            })?,
    };
    Ok(Duration::from_millis(millis))
}

/// Chunk between budget checks; each slice is plain CPU work with no helper thread.
const IO_CHUNK_BYTES: usize = 64 * 1024;

fn digest_with_context(
    bytes: &[u8],
    context: &ExecutionContext<'_>,
) -> Result<String, AppletError> {
    let mut hasher = Sha256::new();
    for chunk in bytes.chunks(IO_CHUNK_BYTES) {
        context.checkpoint()?;
        hasher.update(chunk);
    }
    context.checkpoint()?;
    Ok(to_hex_digest(hasher))
}

fn to_hex_digest(hasher: Sha256) -> String {
    let digest = hasher.finalize();
    let mut text = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(text, "{byte:02x}");
    }
    text
}

fn read_chunked(
    file: &mut File,
    content: &mut Vec<u8>,
    path: &Path,
    context: &ExecutionContext<'_>,
) -> Result<(), AppletError> {
    read_chunked_bounded(file, content, path, MAX_FILE_BYTES, context)
}

fn read_chunked_bounded(
    file: &mut File,
    content: &mut Vec<u8>,
    path: &Path,
    limit: usize,
    context: &ExecutionContext<'_>,
) -> Result<(), AppletError> {
    let cap = limit.saturating_add(1);
    let mut chunk = vec![0u8; IO_CHUNK_BYTES];
    let mut work = 0usize;
    loop {
        context.checkpoint()?;
        let end = content.len().saturating_add(IO_CHUNK_BYTES).min(cap);
        let want = end.saturating_sub(content.len());
        if want == 0 {
            break;
        }
        let read = file
            .read(&mut chunk[..want])
            .map_err(|error| super::io_error(error, format!("reading {}", path.display())))?;
        if read == 0 {
            break;
        }
        content.extend_from_slice(&chunk[..read]);
        work += 1;
        checkpoint_work(context, work)?;
        if content.len() >= cap {
            break;
        }
    }
    Ok(())
}

fn write_chunked(
    file: &mut File,
    bytes: &[u8],
    path: &Path,
    context: &ExecutionContext<'_>,
) -> Result<(), AppletError> {
    let mut written = 0usize;
    let mut work = 0usize;
    while written < bytes.len() {
        context.checkpoint()?;
        let end = written.saturating_add(IO_CHUNK_BYTES).min(bytes.len());
        file.write_all(&bytes[written..end]).map_err(|error| {
            super::io_error(error, format!("writing private state {}", path.display()))
        })?;
        written = end;
        work += 1;
        checkpoint_work(context, work)?;
    }
    Ok(())
}

#[cfg(test)]
fn digest(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut text = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(text, "{byte:02x}");
    }
    text
}

fn receipt(directory: &Path, data: &JournalData, status: &str) -> Value {
    let entries: Vec<Value> = data
        .entries
        .iter()
        .map(|entry| {
            serde_json::json!({
                "path": entry.path.to_path().map(|path| path.to_string_lossy().into_owned()).unwrap_or_default(),
                "before_hash": entry.before_hash,
                "after_hash": entry.after_hash,
                "before_mode": entry.before_mode,
                "after_exists": entry.after_exists,
                "state": entry.state,
            })
        })
        .collect();
    serde_json::json!({
        "status": status,
        "journal": directory.to_string_lossy(),
        "entries": entries,
    })
}

// Single-file write journal (#393). `fs.ensure_file`, `fs.ensure_line`,
// `conf.*`, `fs.ensure_symlink`, `fs.ensure_dir`, and `fs.transaction` can
// opt into recording their mutations into a shared write journal directory
// via `journal_path`. Before each mutation the journal records the target,
// pre-image digest (or symlink target / created-directory markers), Unix mode,
// and saved pre-image bytes for replaced regular files. Entries are marked
// committed only after the mutation returns. `recover_writes` handles
// uncommitted-only crash recovery, while `rollback_journal` rolls back an
// entire workflow in reverse order with conflict checks and per-entry
// persisted rollback progress so recovery itself is crash-resumable.

const WRITE_JOURNAL_VERSION: u32 = 1;
const WRITE_JOURNAL_FILE: &str = "writes.json";
const WRITE_JOURNAL_LOCK: &str = "writes.lock";
const MAX_WRITE_JOURNAL_ENTRIES: usize = 4096;
const MAX_WRITE_JOURNAL_BYTES: usize = 16 * 1024 * 1024;
/// Digest recorded for a target that did not exist before the write.
const MISSING_HASH: &str = "missing";
/// Marker hash recorded for an existing directory target.
const DIR_HASH: &str = "dir";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum WriteEntryKind {
    #[default]
    File,
    Symlink,
    Dir,
}

impl WriteEntryKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Symlink => "symlink",
            Self::Dir => "dir",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RollbackState {
    #[default]
    Pending,
    RollingBack,
    RolledBack,
    NotReplaced,
    Conflict,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteJournalData {
    version: u32,
    entries: Vec<WriteJournalEntry>,
    #[serde(default)]
    rollback_in_progress: bool,
    #[serde(default)]
    rolled_back: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteJournalEntry {
    #[serde(default)]
    kind: WriteEntryKind,
    path: EncodedPath,
    /// `missing` when the target did not exist before the write; the saved copy
    /// is then absent and recovery removes the created file. For symlinks,
    /// stores `symlink:<sha256>` or `missing`. For directories, stores `dir` or
    /// `missing`.
    before_hash: String,
    after_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    before_mode: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    after_mode: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    before_symlink_target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    after_symlink_target: Option<String>,
    /// Directories created by `fs.ensure_dir` in creation order (parent to
    /// child). Rollback removes them in reverse order only when still empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    created_dirs: Vec<EncodedPath>,
    committed: bool,
    #[serde(default)]
    rollback_state: RollbackState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rollback_error: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteJournalEnvelope {
    checksum: String,
    data: WriteJournalData,
}

#[derive(Serialize)]
struct WriteJournalEnvelopeRef<'a> {
    checksum: String,
    data: &'a WriteJournalData,
}

/// A private directory holding `writes.json` and one saved copy per replaced
/// existing file. The journal is updated before and after each mutation, so
/// recovery sees the state the last successful update recorded.
pub(super) struct WriteJournal {
    directory: PathBuf,
    data: WriteJournalData,
}

/// What uncommitted-only crash recovery (`recover_writes`) did with one target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum WriteRecovery {
    /// The recorded replacement was on disk without its commit mark, and the
    /// saved previous content was put back (or the created file removed).
    Restored,
    /// The recorded replacement never reached the target; it already holds the
    /// previous content. Nothing was written.
    NotReplaced,
    /// The entry was committed before the failure and is left as written.
    Committed,
    /// The target matches neither recorded state, or the restore could not be
    /// verified. It is left in place and the reason is reported.
    Conflict(String),
}

/// What full workflow rollback (`rollback_journal`) did with one entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum WriteRollbackOutcome {
    /// The target was restored to its pre-image (or created file/link/dir removed).
    RolledBack,
    /// The target already held its pre-image and was never replaced.
    NotReplaced,
    /// The entry had already been rolled back on an earlier recovery pass.
    AlreadyRolledBack,
    /// The target diverged externally or could not be restored safely.
    Conflict(String),
}

#[derive(Debug, Clone)]
pub(super) struct WriteRollbackEntryReport {
    pub(super) index: usize,
    pub(super) kind: WriteEntryKind,
    pub(super) path: PathBuf,
    pub(super) outcome: WriteRollbackOutcome,
}

#[derive(Debug, Clone)]
pub(super) struct WriteRollbackReport {
    pub(super) status: &'static str,
    pub(super) force: bool,
    pub(super) entries: Vec<WriteRollbackEntryReport>,
}

/// Parse an optional `journal_path` string argument and resolve it against `cwd`.
pub(super) fn optional_journal_path(
    args: &Map<String, Value>,
    cwd: &Path,
) -> Result<Option<PathBuf>, AppletError> {
    let Some(value) = args.get("journal_path") else {
        return Ok(None);
    };
    let text = value
        .as_str()
        .ok_or_else(|| invalid("args.journal_path must be a string"))?;
    if text.is_empty() || text.contains('\0') {
        return Err(invalid(
            "args.journal_path must be nonempty and contain no NUL",
        ));
    }
    journal_path(text, cwd).map(Some)
}

impl WriteJournal {
    /// Creates a new private journal directory. An existing directory is
    /// refused, so a stale journal is never overwritten.
    pub(super) fn create(
        directory: &Path,
        context: &ExecutionContext<'_>,
    ) -> Result<Self, AppletError> {
        #[allow(unused_mut)]
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        builder.create(directory).map_err(|error| {
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                failed(
                    "journal_exists",
                    format!("write journal already exists: {}", directory.display()),
                )
            } else {
                super::io_error(
                    error,
                    format!("creating write journal {}", directory.display()),
                )
            }
        })?;
        restrict_directory(directory)?;
        let journal = Self {
            directory: directory.to_path_buf(),
            data: WriteJournalData {
                version: WRITE_JOURNAL_VERSION,
                entries: Vec::new(),
                rollback_in_progress: false,
                rolled_back: false,
            },
        };
        journal.persist(context)?;
        Ok(journal)
    }

    /// Opens an existing write journal for appending new forward entries.
    /// Refuses while a rollback is in progress or has already completed.
    pub(super) fn open(
        directory: &Path,
        context: &ExecutionContext<'_>,
    ) -> Result<Self, AppletError> {
        validate_journal_directory(directory)?;
        let data = read_write_journal(directory, context)?;
        if data.rollback_in_progress || data.rolled_back {
            return Err(failed(
                "rollback_pending",
                format!(
                    "write journal {} has a pending or completed rollback; forward writes are refused",
                    directory.display()
                ),
            ));
        }
        Ok(Self {
            directory: directory.to_path_buf(),
            data,
        })
    }

    /// Opens an existing write journal or creates a new private one if absent.
    pub(super) fn open_or_create(
        directory: &Path,
        context: &ExecutionContext<'_>,
    ) -> Result<Self, AppletError> {
        match fs::symlink_metadata(directory) {
            Ok(_) => Self::open(directory, context),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match Self::create(directory, context) {
                    Ok(journal) => Ok(journal),
                    Err(error) if error.code == "journal_exists" => Self::open(directory, context),
                    Err(error) => Err(error),
                }
            }
            Err(error) => Err(super::io_error(
                error,
                format!("checking write journal {}", directory.display()),
            )),
        }
    }

    /// Replaces `path` with `content` through the journal. The caller holds the
    /// target's advisory lock. Any failure after `record` leaves the entry
    /// uncommitted, so recovery decides what the target should hold.
    pub(super) fn replace(
        &mut self,
        path: &Path,
        content: &[u8],
        expected_hash: &str,
        permission_policy: &str,
        mode: Option<u32>,
        context: &ExecutionContext<'_>,
    ) -> Result<(), AppletError> {
        let after_mode = (permission_policy == "exact").then_some(mode).flatten();
        let index = self.record_with_mode(path, content, expected_hash, after_mode, context)?;
        filesystem::atomic_replace_locked(
            path,
            content,
            expected_hash,
            "preserve",
            permission_policy,
            mode,
            context,
        )?;
        self.commit(index, context)
    }

    /// Records the target, its previous digest and a saved copy of its previous
    /// content, and publishes the entry before the replacement starts. Returns
    /// the entry index for `commit`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn record(
        &mut self,
        path: &Path,
        after: &[u8],
        expected_hash: &str,
        context: &ExecutionContext<'_>,
    ) -> Result<usize, AppletError> {
        self.record_with_mode(path, after, expected_hash, None, context)
    }

    /// Records a regular file replacement along with its requested post-image
    /// Unix mode, publishing the entry and pre-image blob before mutation.
    pub(super) fn record_with_mode(
        &mut self,
        path: &Path,
        after: &[u8],
        expected_hash: &str,
        after_mode: Option<u32>,
        context: &ExecutionContext<'_>,
    ) -> Result<usize, AppletError> {
        let after_hash = digest_with_context(after, context)?;
        self.record_file_entry(path, &after_hash, expected_hash, after_mode, context)
    }

    /// Records a regular file removal, saving the pre-image blob and mode with
    /// `after_hash = "missing"`.
    pub(super) fn record_removal(
        &mut self,
        path: &Path,
        expected_hash: &str,
        context: &ExecutionContext<'_>,
    ) -> Result<usize, AppletError> {
        self.record_file_entry(path, MISSING_HASH, expected_hash, None, context)
    }

    fn record_file_entry(
        &mut self,
        path: &Path,
        after_hash: &str,
        expected_hash: &str,
        after_mode: Option<u32>,
        context: &ExecutionContext<'_>,
    ) -> Result<usize, AppletError> {
        context.checkpoint()?;
        let target = journal_target(path)?;
        let before = read_before(&target, context)?;
        let before_hash = match &before {
            Some((bytes, _)) => digest_with_context(bytes, context)?,
            None => MISSING_HASH.to_owned(),
        };
        if before_hash != expected_hash {
            return Err(failed(
                "conflict",
                format!(
                    "expected content hash for {} is {}, found {}",
                    target.display(),
                    expected_hash,
                    before_hash
                ),
            ));
        }
        let index = self.data.entries.len();
        if index >= MAX_WRITE_JOURNAL_ENTRIES {
            return Err(invalid(format!(
                "write journal is limited to {MAX_WRITE_JOURNAL_ENTRIES} entries"
            )));
        }
        let before_mode = before.as_ref().and_then(|(_, mode)| *mode);
        if let Some((bytes, _)) = &before {
            write_private_new(&self.directory.join(blob_name(index)), bytes, context)?;
        }
        self.data.entries.push(WriteJournalEntry {
            kind: WriteEntryKind::File,
            path: EncodedPath::from_path(&target),
            before_hash,
            after_hash: after_hash.to_owned(),
            before_mode,
            after_mode,
            before_symlink_target: None,
            after_symlink_target: None,
            created_dirs: Vec::new(),
            committed: false,
            rollback_state: RollbackState::Pending,
            rollback_error: None,
        });
        self.persist(context)?;
        Ok(index)
    }

    /// Records a symlink creation or replacement before mutating the link path.
    /// Does not follow the symlink itself.
    pub(super) fn record_symlink(
        &mut self,
        link: &Path,
        before_target: Option<&str>,
        after_target: &str,
        context: &ExecutionContext<'_>,
    ) -> Result<usize, AppletError> {
        context.checkpoint()?;
        let target_path = journal_link_or_dir_path(link)?;
        let index = self.data.entries.len();
        if index >= MAX_WRITE_JOURNAL_ENTRIES {
            return Err(invalid(format!(
                "write journal is limited to {MAX_WRITE_JOURNAL_ENTRIES} entries"
            )));
        }
        let before_hash = match before_target {
            Some(prev) => symlink_target_hash(Path::new(prev), context)?,
            None => MISSING_HASH.to_owned(),
        };
        let after_hash = symlink_target_hash(Path::new(after_target), context)?;
        self.data.entries.push(WriteJournalEntry {
            kind: WriteEntryKind::Symlink,
            path: EncodedPath::from_path(&target_path),
            before_hash,
            after_hash,
            before_mode: None,
            after_mode: None,
            before_symlink_target: before_target.map(str::to_owned),
            after_symlink_target: Some(after_target.to_owned()),
            created_dirs: Vec::new(),
            committed: false,
            rollback_state: RollbackState::Pending,
            rollback_error: None,
        });
        self.persist(context)?;
        Ok(index)
    }

    /// Records a directory creation or permission update before mutating disk.
    /// `created_dirs` lists newly created directories in creation order
    /// (parent to child).
    pub(super) fn record_dir(
        &mut self,
        dir: &Path,
        created_dirs: &[PathBuf],
        before_mode: Option<u32>,
        after_mode: Option<u32>,
        context: &ExecutionContext<'_>,
    ) -> Result<usize, AppletError> {
        context.checkpoint()?;
        let target_path = match created_dirs.last() {
            Some(deepest) => deepest.clone(),
            None => journal_link_or_dir_path(dir)?,
        };
        let index = self.data.entries.len();
        if index >= MAX_WRITE_JOURNAL_ENTRIES {
            return Err(invalid(format!(
                "write journal is limited to {MAX_WRITE_JOURNAL_ENTRIES} entries"
            )));
        }
        let before_hash = if created_dirs.is_empty() {
            DIR_HASH.to_owned()
        } else {
            MISSING_HASH.to_owned()
        };
        let encoded_dirs = created_dirs
            .iter()
            .map(|p| EncodedPath::from_path(p))
            .collect();
        self.data.entries.push(WriteJournalEntry {
            kind: WriteEntryKind::Dir,
            path: EncodedPath::from_path(&target_path),
            before_hash,
            after_hash: DIR_HASH.to_owned(),
            before_mode,
            after_mode,
            before_symlink_target: None,
            after_symlink_target: None,
            created_dirs: encoded_dirs,
            committed: false,
            rollback_state: RollbackState::Pending,
            rollback_error: None,
        });
        self.persist(context)?;
        Ok(index)
    }

    /// Marks the entry committed once its replacement has returned.
    pub(super) fn commit(
        &mut self,
        index: usize,
        context: &ExecutionContext<'_>,
    ) -> Result<(), AppletError> {
        let entry = self
            .data
            .entries
            .get_mut(index)
            .ok_or_else(|| invalid("write journal has no entry with that index"))?;
        entry.committed = true;
        self.persist(context)
    }

    /// Publishes the journal with the same temporary, rename and directory-sync
    /// sequence as the multi-file journal.
    fn persist(&self, context: &ExecutionContext<'_>) -> Result<(), AppletError> {
        let lock = self.directory.join(WRITE_JOURNAL_LOCK);
        filesystem::with_path_lock(
            &lock,
            Duration::from_millis(DEFAULT_LOCK_TIMEOUT_MS),
            context,
            || persist_write_journal(&self.directory, &self.data, context),
        )
    }
}

fn persist_write_journal(
    directory: &Path,
    data: &WriteJournalData,
    context: &ExecutionContext<'_>,
) -> Result<(), AppletError> {
    context.checkpoint()?;
    let data_bytes = serde_json::to_vec(data)
        .map_err(|error| failed("journal_error", format!("encoding write journal: {error}")))?;
    let checksum = digest_with_context(&data_bytes, context)?;
    let bytes = serde_json::to_vec(&WriteJournalEnvelopeRef { checksum, data })
        .map_err(|error| failed("journal_error", format!("encoding write journal: {error}")))?;
    if bytes.len() > MAX_WRITE_JOURNAL_BYTES {
        return Err(failed(
            "journal_error",
            "write journal exceeds its size limit",
        ));
    }
    let final_path = directory.join(WRITE_JOURNAL_FILE);
    let temporary = directory.join(format!(
        ".writes.{}.{}.tmp",
        std::process::id(),
        TEMP_ID.fetch_add(1, Ordering::Relaxed)
    ));
    write_private_new(&temporary, &bytes, context).inspect_err(|_error| {
        let _ = fs::remove_file(&temporary);
    })?;
    context.checkpoint()?;
    if let Err(error) = crate::platform::replace_file(&temporary, &final_path) {
        if error.published {
            return Err(failed(
                "uncertain_effect",
                format!(
                    "write journal {} was published but its directory entry may not be on disk: {}",
                    final_path.display(),
                    error.error
                ),
            ));
        }
        let _ = fs::remove_file(&temporary);
        return Err(failed(
            "uncertain_effect",
            format!(
                "could not publish write journal {}: {}",
                final_path.display(),
                error.error
            ),
        ));
    }
    context.checkpoint()?;
    sync_directory(directory).map_err(|error| {
        failed(
            "uncertain_effect",
            format!("write journal update was published but directory sync failed: {error}"),
        )
    })?;
    context.checkpoint()?;
    Ok(())
}

fn persist_entry_rollback_state(
    directory: &Path,
    data: &mut WriteJournalData,
    index: usize,
    state: RollbackState,
    error: Option<String>,
    context: &ExecutionContext<'_>,
) -> Result<(), AppletError> {
    let lock = directory.join(WRITE_JOURNAL_LOCK);
    filesystem::with_path_lock(
        &lock,
        Duration::from_millis(DEFAULT_LOCK_TIMEOUT_MS),
        context,
        || {
            data.entries[index].rollback_state = state;
            data.entries[index].rollback_error = error;
            persist_write_journal(directory, data, context)
        },
    )
}

/// Computes the missing directories that `fs::create_dir_all(path)` will
/// create, in creation order (parent to child), anchored at the canonical
/// deepest existing ancestor.
pub(super) fn missing_dirs_canonical(path: &Path) -> Result<Vec<PathBuf>, AppletError> {
    let mut missing_names = Vec::new();
    let mut cursor = path;
    loop {
        if cursor.as_os_str().is_empty() {
            break;
        }
        match fs::symlink_metadata(cursor) {
            Ok(_) => break,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if let Some(name) = cursor.file_name() {
                    missing_names.push(name.to_os_string());
                }
                match cursor.parent() {
                    Some(parent) if parent != cursor => cursor = parent,
                    _ => break,
                }
            }
            Err(error) => {
                return Err(super::io_error(
                    error,
                    format!("checking {}", cursor.display()),
                ));
            }
        }
    }
    if missing_names.is_empty() {
        return Ok(Vec::new());
    }
    let anchor = if cursor.as_os_str().is_empty() {
        Path::new(".")
    } else {
        cursor
    };
    let mut current = fs::canonicalize(anchor)
        .map_err(|error| super::io_error(error, format!("resolving {}", anchor.display())))?;
    let mut result = Vec::with_capacity(missing_names.len());
    for name in missing_names.into_iter().rev() {
        current = current.join(name);
        result.push(current.clone());
    }
    Ok(result)
}

/// Rolls back all recorded entries (both committed and uncommitted) in strict
/// reverse order, persisting per-entry progress so rollback itself is
/// crash-resumable and never repeats a completed restore.
///
/// Unless `force` is `true`, entries whose current on-disk state matches
/// neither the recorded post-image nor pre-image are left untouched and
/// reported as conflicts. Non-empty directories are never recursively deleted.
pub(super) fn rollback_journal(
    directory: &Path,
    force: bool,
    context: &ExecutionContext<'_>,
) -> Result<WriteRollbackReport, AppletError> {
    context.checkpoint()?;
    validate_journal_directory(directory)?;
    let mut data = read_write_journal(directory, context)?;
    let lock = directory.join(WRITE_JOURNAL_LOCK);
    filesystem::with_path_lock(
        &lock,
        Duration::from_millis(DEFAULT_LOCK_TIMEOUT_MS),
        context,
        || {
            data.rollback_in_progress = true;
            data.rolled_back = false;
            persist_write_journal(directory, &data, context)
        },
    )?;

    let mut report_entries = Vec::with_capacity(data.entries.len());
    let mut conflict_count = 0usize;

    for index in (0..data.entries.len()).rev() {
        context.checkpoint()?;
        let entry = data.entries[index].clone();
        let path = entry.path.to_path()?;
        if matches!(
            entry.rollback_state,
            RollbackState::RolledBack | RollbackState::NotReplaced
        ) {
            report_entries.push(WriteRollbackEntryReport {
                index,
                kind: entry.kind,
                path,
                outcome: WriteRollbackOutcome::AlreadyRolledBack,
            });
            continue;
        }

        let outcome = match entry.kind {
            WriteEntryKind::File => {
                let target_lock = filesystem::default_lock_path(&path)?;
                let result = filesystem::with_path_lock(
                    &target_lock,
                    Duration::from_millis(DEFAULT_LOCK_TIMEOUT_MS),
                    context,
                    || {
                        rollback_file_entry(
                            directory, &mut data, index, &entry, &path, force, context,
                        )
                    },
                );
                match result {
                    Ok(outcome) => outcome,
                    Err(error) => WriteRollbackOutcome::Conflict(format!(
                        "could not roll back {}: {}",
                        path.display(),
                        error.message
                    )),
                }
            }
            WriteEntryKind::Symlink => {
                let target_lock = filesystem::default_lock_path(&path)?;
                let result = filesystem::with_path_lock(
                    &target_lock,
                    Duration::from_millis(DEFAULT_LOCK_TIMEOUT_MS),
                    context,
                    || {
                        rollback_symlink_entry(
                            directory, &mut data, index, &entry, &path, force, context,
                        )
                    },
                );
                match result {
                    Ok(outcome) => outcome,
                    Err(error) => WriteRollbackOutcome::Conflict(format!(
                        "could not roll back symlink {}: {}",
                        path.display(),
                        error.message
                    )),
                }
            }
            WriteEntryKind::Dir => {
                match rollback_dir_entry(directory, &mut data, index, &entry, &path, force, context)
                {
                    Ok(outcome) => outcome,
                    Err(error) => WriteRollbackOutcome::Conflict(format!(
                        "could not roll back directory {}: {}",
                        path.display(),
                        error.message
                    )),
                }
            }
        };

        match &outcome {
            WriteRollbackOutcome::RolledBack => {
                persist_entry_rollback_state(
                    directory,
                    &mut data,
                    index,
                    RollbackState::RolledBack,
                    None,
                    context,
                )?;
            }
            WriteRollbackOutcome::NotReplaced => {
                persist_entry_rollback_state(
                    directory,
                    &mut data,
                    index,
                    RollbackState::NotReplaced,
                    None,
                    context,
                )?;
            }
            WriteRollbackOutcome::Conflict(message) => {
                conflict_count += 1;
                persist_entry_rollback_state(
                    directory,
                    &mut data,
                    index,
                    RollbackState::Conflict,
                    Some(message.clone()),
                    context,
                )?;
            }
            WriteRollbackOutcome::AlreadyRolledBack => {}
        }

        report_entries.push(WriteRollbackEntryReport {
            index,
            kind: entry.kind,
            path,
            outcome,
        });
    }

    filesystem::with_path_lock(
        &lock,
        Duration::from_millis(DEFAULT_LOCK_TIMEOUT_MS),
        context,
        || {
            if conflict_count == 0 {
                data.rollback_in_progress = false;
                data.rolled_back = true;
            } else {
                data.rollback_in_progress = true;
                data.rolled_back = false;
            }
            persist_write_journal(directory, &data, context)
        },
    )?;

    Ok(WriteRollbackReport {
        status: if conflict_count == 0 {
            "rolled_back"
        } else {
            "partial"
        },
        force,
        entries: report_entries,
    })
}

fn write_rollback_receipt(directory: &Path, report: &WriteRollbackReport) -> Value {
    let mut rolled_back_count = 0usize;
    let mut not_replaced_count = 0usize;
    let mut skipped_count = 0usize;
    let mut conflict_count = 0usize;
    let entries: Vec<Value> = report
        .entries
        .iter()
        .map(|entry| {
            let (status, error) = match &entry.outcome {
                WriteRollbackOutcome::RolledBack => {
                    rolled_back_count += 1;
                    ("rolled_back", Value::Null)
                }
                WriteRollbackOutcome::NotReplaced => {
                    not_replaced_count += 1;
                    ("not_replaced", Value::Null)
                }
                WriteRollbackOutcome::AlreadyRolledBack => {
                    skipped_count += 1;
                    ("skipped", Value::Null)
                }
                WriteRollbackOutcome::Conflict(message) => {
                    conflict_count += 1;
                    ("conflict", Value::String(message.clone()))
                }
            };
            serde_json::json!({
                "index": entry.index,
                "kind": entry.kind.as_str(),
                "path": entry.path.to_string_lossy(),
                "status": status,
                "error": error,
            })
        })
        .collect();
    serde_json::json!({
        "status": report.status,
        "journal": directory.to_string_lossy(),
        "force": report.force,
        "rolled_back_count": rolled_back_count,
        "not_replaced_count": not_replaced_count,
        "skipped_count": skipped_count,
        "conflict_count": conflict_count,
        "entries": entries,
    })
}

fn rollback_file_entry(
    directory: &Path,
    data: &mut WriteJournalData,
    index: usize,
    entry: &WriteJournalEntry,
    path: &Path,
    force: bool,
    context: &ExecutionContext<'_>,
) -> Result<WriteRollbackOutcome, AppletError> {
    context.checkpoint()?;
    let current = match read_current_target_with_mode(path, context) {
        Ok(current) => current,
        Err(error) => {
            return Ok(WriteRollbackOutcome::Conflict(format!(
                "cannot classify {}: {}",
                path.display(),
                error.message
            )));
        }
    };
    let observed_hash = match &current {
        Some((bytes, _)) => digest_with_context(bytes, context)?,
        None => MISSING_HASH.to_owned(),
    };
    let observed_mode = current.as_ref().and_then(|(_, mode)| *mode);

    // Mode-only update where content before and after are identical.
    if entry.before_hash == entry.after_hash {
        if observed_hash != entry.before_hash && !force {
            return Ok(WriteRollbackOutcome::Conflict(format!(
                "{} content changed externally; left in place",
                path.display()
            )));
        }
        if observed_hash == MISSING_HASH {
            return Ok(WriteRollbackOutcome::Conflict(format!(
                "{} is missing; cannot restore permissions",
                path.display()
            )));
        }
        if observed_mode == entry.before_mode {
            return Ok(if entry.rollback_state == RollbackState::RollingBack {
                WriteRollbackOutcome::RolledBack
            } else {
                WriteRollbackOutcome::NotReplaced
            });
        }
        if !force && entry.after_mode.is_some() && observed_mode != entry.after_mode {
            return Ok(WriteRollbackOutcome::Conflict(format!(
                "{} permissions changed externally; left in place",
                path.display()
            )));
        }
        persist_entry_rollback_state(
            directory,
            data,
            index,
            RollbackState::RollingBack,
            None,
            context,
        )?;
        if observed_hash != entry.before_hash {
            let before = read_write_blob(directory, index, &entry.before_hash, context)?;
            let (policy, mode) = entry
                .before_mode
                .map(|mode| ("exact", Some(mode)))
                .unwrap_or(("preserve", None));
            filesystem::atomic_replace_locked(
                path,
                &before,
                &observed_hash,
                "preserve",
                policy,
                mode,
                context,
            )?;
        } else {
            restore_journaled_mode(path, entry.before_mode, context)?;
        }
        return Ok(WriteRollbackOutcome::RolledBack);
    }

    if observed_hash == entry.before_hash {
        if entry.rollback_state == RollbackState::RollingBack {
            if entry.before_hash != MISSING_HASH
                && entry.before_mode.is_some()
                && observed_mode != entry.before_mode
            {
                restore_journaled_mode(path, entry.before_mode, context)?;
            }
            return Ok(WriteRollbackOutcome::RolledBack);
        }
        return Ok(WriteRollbackOutcome::NotReplaced);
    }
    if observed_hash != entry.after_hash && !force {
        return Ok(WriteRollbackOutcome::Conflict(format!(
            "{} matches neither the journaled previous nor replacement content; left in place",
            path.display()
        )));
    }
    persist_entry_rollback_state(
        directory,
        data,
        index,
        RollbackState::RollingBack,
        None,
        context,
    )?;
    if entry.before_hash == MISSING_HASH {
        remove_locked(path, &observed_hash, context)?;
    } else {
        let before = read_write_blob(directory, index, &entry.before_hash, context)?;
        let (policy, mode) = entry
            .before_mode
            .map(|mode| ("exact", Some(mode)))
            .unwrap_or(("preserve", None));
        filesystem::atomic_replace_locked(
            path,
            &before,
            &observed_hash,
            "preserve",
            policy,
            mode,
            context,
        )?;
    }
    let restored = match read_current_target_with_mode(path, context)? {
        Some((bytes, mode)) => (digest_with_context(&bytes, context)?, mode),
        None => (MISSING_HASH.to_owned(), None),
    };
    if restored.0 != entry.before_hash {
        return Ok(WriteRollbackOutcome::Conflict(format!(
            "{} did not return to its journaled previous content after restore",
            path.display()
        )));
    }
    #[cfg(unix)]
    if entry.before_hash != MISSING_HASH
        && entry.before_mode.is_some()
        && restored.1 != entry.before_mode
    {
        restore_journaled_mode(path, entry.before_mode, context)?;
    }
    Ok(WriteRollbackOutcome::RolledBack)
}

fn rollback_symlink_entry(
    directory: &Path,
    data: &mut WriteJournalData,
    index: usize,
    entry: &WriteJournalEntry,
    path: &Path,
    force: bool,
    context: &ExecutionContext<'_>,
) -> Result<WriteRollbackOutcome, AppletError> {
    context.checkpoint()?;
    let observed_hash = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            let current_target = fs::read_link(path).map_err(|error| {
                super::io_error(error, format!("reading symlink {}", path.display()))
            })?;
            symlink_target_hash(&current_target, context)?
        }
        Ok(_) => {
            return Ok(WriteRollbackOutcome::Conflict(format!(
                "{} is no longer a symbolic link; left in place",
                path.display()
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => MISSING_HASH.to_owned(),
        Err(error) => {
            return Err(super::io_error(
                error,
                format!("checking symlink {}", path.display()),
            ));
        }
    };

    if observed_hash == entry.before_hash {
        return Ok(if entry.rollback_state == RollbackState::RollingBack {
            WriteRollbackOutcome::RolledBack
        } else {
            WriteRollbackOutcome::NotReplaced
        });
    }
    if observed_hash != entry.after_hash && !force {
        return Ok(WriteRollbackOutcome::Conflict(format!(
            "symlink {} target changed externally; left in place",
            path.display()
        )));
    }

    persist_entry_rollback_state(
        directory,
        data,
        index,
        RollbackState::RollingBack,
        None,
        context,
    )?;

    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    match entry.before_symlink_target.as_deref() {
        None => {
            if observed_hash != MISSING_HASH {
                remove_symlink_for_rollback(path)?;
                sync_directory(parent).map_err(|error| {
                    failed(
                        "uncertain_effect",
                        format!("symlink was removed but its parent could not be synced: {error}"),
                    )
                })?;
            }
            if fs::symlink_metadata(path).is_ok() {
                return Ok(WriteRollbackOutcome::Conflict(format!(
                    "symlink {} still exists after rollback removal",
                    path.display()
                )));
            }
        }
        Some(prev_target) => {
            let temp = temporary_symlink_path(path);
            let mut cleanup = TempSymlinkCleanup(Some(temp.clone()));
            create_symlink_for_rollback(prev_target, &temp, path)?;
            fs::rename(&temp, path).map_err(|error| {
                super::io_error(error, format!("restoring symlink {}", path.display()))
            })?;
            cleanup.0 = None;
            sync_directory(parent).map_err(|error| {
                failed(
                    "uncertain_effect",
                    format!("symlink was restored but its parent could not be synced: {error}"),
                )
            })?;
            let restored = fs::read_link(path).map_err(|error| {
                super::io_error(error, format!("verifying symlink {}", path.display()))
            })?;
            if symlink_target_hash(&restored, context)? != entry.before_hash {
                return Ok(WriteRollbackOutcome::Conflict(format!(
                    "symlink {} did not return to its recorded target after restore",
                    path.display()
                )));
            }
        }
    }
    Ok(WriteRollbackOutcome::RolledBack)
}

fn rollback_dir_entry(
    directory: &Path,
    data: &mut WriteJournalData,
    index: usize,
    entry: &WriteJournalEntry,
    path: &Path,
    force: bool,
    context: &ExecutionContext<'_>,
) -> Result<WriteRollbackOutcome, AppletError> {
    context.checkpoint()?;
    if entry.before_hash == MISSING_HASH {
        if entry.created_dirs.is_empty() {
            return Ok(WriteRollbackOutcome::NotReplaced);
        }
        let mut dirs = Vec::with_capacity(entry.created_dirs.len());
        for encoded in &entry.created_dirs {
            dirs.push(encoded.to_path()?);
        }
        let mut any_exists = false;
        for dir in &dirs {
            match fs::symlink_metadata(dir) {
                Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
                    any_exists = true;
                }
                Ok(_) => {
                    return Ok(WriteRollbackOutcome::Conflict(format!(
                        "{} is no longer a real directory; left in place",
                        dir.display()
                    )));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(super::io_error(
                        error,
                        format!("checking directory {}", dir.display()),
                    ));
                }
            }
        }
        if !any_exists {
            return Ok(if entry.rollback_state == RollbackState::RollingBack {
                WriteRollbackOutcome::RolledBack
            } else {
                WriteRollbackOutcome::NotReplaced
            });
        }

        persist_entry_rollback_state(
            directory,
            data,
            index,
            RollbackState::RollingBack,
            None,
            context,
        )?;
        for dir in dirs.into_iter().rev() {
            context.checkpoint()?;
            match fs::symlink_metadata(&dir) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
                Ok(_) => {
                    return Ok(WriteRollbackOutcome::Conflict(format!(
                        "{} is no longer a real directory; left in place",
                        dir.display()
                    )));
                }
                Err(error) => {
                    return Err(super::io_error(
                        error,
                        format!("checking directory {}", dir.display()),
                    ));
                }
            }
            if let Err(error) = fs::remove_dir(&dir) {
                if is_dir_not_empty(&error) {
                    // Clean up Execute's own advisory sibling lock files
                    // (`.*.execute-applet.lock`) left by atomic writes inside a
                    // directory created during this run, only if nothing else remains.
                    let mut lock_files = Vec::new();
                    let mut has_other = false;
                    if let Ok(entries) = fs::read_dir(&dir) {
                        for item in entries.flatten() {
                            let name = item.file_name();
                            let name_str = name.to_string_lossy();
                            let is_internal_lock = name_str.starts_with('.')
                                && name_str.ends_with(".execute-applet.lock")
                                && item
                                    .file_type()
                                    .is_ok_and(|ft| ft.is_file() && !ft.is_symlink());
                            if is_internal_lock {
                                lock_files.push(item.path());
                            } else {
                                has_other = true;
                                break;
                            }
                        }
                    }
                    if !has_other && !lock_files.is_empty() {
                        for lock_file in lock_files {
                            let _ = fs::remove_file(lock_file);
                        }
                        if fs::remove_dir(&dir).is_ok() {
                            let parent = dir.parent().unwrap_or_else(|| Path::new("."));
                            let _ = sync_directory(parent);
                            continue;
                        }
                    }
                    return Ok(WriteRollbackOutcome::Conflict(format!(
                        "created directory {} is not empty; left in place",
                        dir.display()
                    )));
                }
                return Err(super::io_error(
                    error,
                    format!("removing created directory {}", dir.display()),
                ));
            }
            let parent = dir.parent().unwrap_or_else(|| Path::new("."));
            sync_directory(parent).map_err(|error| {
                failed(
                    "uncertain_effect",
                    format!("directory was removed but its parent could not be synced: {error}"),
                )
            })?;
        }
        return Ok(WriteRollbackOutcome::RolledBack);
    }

    // Existing directory whose permissions were updated.
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => metadata,
        Ok(_) => {
            return Ok(WriteRollbackOutcome::Conflict(format!(
                "{} is no longer a real directory; left in place",
                path.display()
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(WriteRollbackOutcome::Conflict(format!(
                "directory {} is missing; cannot restore permissions",
                path.display()
            )));
        }
        Err(error) => {
            return Err(super::io_error(
                error,
                format!("checking directory {}", path.display()),
            ));
        }
    };

    #[cfg(unix)]
    {
        let current_mode = Some(metadata.mode() & 0o7777);
        if current_mode == entry.before_mode {
            return Ok(if entry.rollback_state == RollbackState::RollingBack {
                WriteRollbackOutcome::RolledBack
            } else {
                WriteRollbackOutcome::NotReplaced
            });
        }
        if !force && entry.after_mode.is_some() && current_mode != entry.after_mode {
            return Ok(WriteRollbackOutcome::Conflict(format!(
                "directory {} permissions changed externally; left in place",
                path.display()
            )));
        }
        if let Some(mode) = entry.before_mode {
            persist_entry_rollback_state(
                directory,
                data,
                index,
                RollbackState::RollingBack,
                None,
                context,
            )?;
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(|error| {
                super::io_error(
                    error,
                    format!("restoring directory permissions {}", path.display()),
                )
            })?;
            let restored = fs::symlink_metadata(path).map_err(|error| {
                super::io_error(error, format!("verifying directory {}", path.display()))
            })?;
            if (restored.mode() & 0o7777) != mode {
                return Ok(WriteRollbackOutcome::Conflict(format!(
                    "directory {} permissions differ from recorded mode after restore",
                    path.display()
                )));
            }
            return Ok(WriteRollbackOutcome::RolledBack);
        }
        Ok(WriteRollbackOutcome::NotReplaced)
    }
    #[cfg(not(unix))]
    {
        let _ = (metadata, force, directory, data, index);
        Ok(WriteRollbackOutcome::NotReplaced)
    }
}

/// Restores every journaled target whose replacement was recorded but not
/// committed, in reverse order. Committed entries are left alone. Each
/// restore runs under the target's advisory lock and only when the current
/// content is still the recorded replacement, so re-running recovery after a
/// partial pass changes nothing that was already put back.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn recover_writes(
    directory: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Vec<(PathBuf, WriteRecovery)>, AppletError> {
    context.checkpoint()?;
    validate_journal_directory(directory)?;
    let mut data = read_write_journal(directory, context)?;
    let mut report = Vec::with_capacity(data.entries.len());
    for index in (0..data.entries.len()).rev() {
        context.checkpoint()?;
        let entry = data.entries[index].clone();
        let path = entry.path.to_path()?;
        let outcome = if entry.committed {
            WriteRecovery::Committed
        } else {
            let locked = match entry.kind {
                WriteEntryKind::File => {
                    let lock = filesystem::default_lock_path(&path)?;
                    filesystem::with_path_lock(
                        &lock,
                        Duration::from_millis(DEFAULT_LOCK_TIMEOUT_MS),
                        context,
                        || restore_entry(directory, index, &entry, &path, context),
                    )
                }
                WriteEntryKind::Symlink => {
                    let lock = filesystem::default_lock_path(&path)?;
                    filesystem::with_path_lock(
                        &lock,
                        Duration::from_millis(DEFAULT_LOCK_TIMEOUT_MS),
                        context,
                        || {
                            rollback_symlink_entry(
                                directory, &mut data, index, &entry, &path, false, context,
                            )
                            .map(rollback_to_write_recovery)
                        },
                    )
                }
                WriteEntryKind::Dir => {
                    rollback_dir_entry(directory, &mut data, index, &entry, &path, false, context)
                        .map(rollback_to_write_recovery)
                }
            };
            match locked {
                Ok(outcome) => outcome,
                Err(error) => WriteRecovery::Conflict(format!(
                    "could not recover {}: {}",
                    path.display(),
                    error.message
                )),
            }
        };
        report.push((path, outcome));
    }
    report.reverse();
    Ok(report)
}

#[cfg_attr(not(test), allow(dead_code))]
fn rollback_to_write_recovery(outcome: WriteRollbackOutcome) -> WriteRecovery {
    match outcome {
        WriteRollbackOutcome::RolledBack => WriteRecovery::Restored,
        WriteRollbackOutcome::NotReplaced | WriteRollbackOutcome::AlreadyRolledBack => {
            WriteRecovery::NotReplaced
        }
        WriteRollbackOutcome::Conflict(msg) => WriteRecovery::Conflict(msg),
    }
}

fn restore_entry(
    directory: &Path,
    index: usize,
    entry: &WriteJournalEntry,
    path: &Path,
    context: &ExecutionContext<'_>,
) -> Result<WriteRecovery, AppletError> {
    context.checkpoint()?;
    let current = match read_current_target(path, context) {
        Ok(current) => current,
        Err(error) => {
            return Ok(WriteRecovery::Conflict(format!(
                "cannot classify {}: {}",
                path.display(),
                error.message
            )));
        }
    };
    let observed = match &current {
        Some(bytes) => digest_with_context(bytes, context)?,
        None => MISSING_HASH.to_owned(),
    };
    if observed == entry.before_hash {
        return Ok(WriteRecovery::NotReplaced);
    }
    if observed != entry.after_hash {
        return Ok(WriteRecovery::Conflict(format!(
            "{} matches neither the journaled previous nor replacement content; left in place",
            path.display()
        )));
    }
    if entry.before_hash == MISSING_HASH {
        remove_locked(path, &entry.after_hash, context)?;
    } else {
        let before = read_write_blob(directory, index, &entry.before_hash, context)?;
        let (policy, mode) = entry
            .before_mode
            .map(|mode| ("exact", Some(mode)))
            .unwrap_or(("preserve", None));
        filesystem::atomic_replace_locked(
            path,
            &before,
            &entry.after_hash,
            "preserve",
            policy,
            mode,
            context,
        )?;
    }
    let restored = match read_current_target(path, context)? {
        Some(bytes) => digest_with_context(&bytes, context)?,
        None => MISSING_HASH.to_owned(),
    };
    if restored != entry.before_hash {
        return Ok(WriteRecovery::Conflict(format!(
            "{} did not return to its journaled previous content after restore",
            path.display()
        )));
    }
    Ok(WriteRecovery::Restored)
}

fn read_write_journal(
    directory: &Path,
    context: &ExecutionContext<'_>,
) -> Result<WriteJournalData, AppletError> {
    context.checkpoint()?;
    let path = directory.join(WRITE_JOURNAL_FILE);
    let mut file = open_private_regular(&path, "write journal")?;
    let mut bytes = Vec::new();
    read_chunked_bounded(
        &mut file,
        &mut bytes,
        &path,
        MAX_WRITE_JOURNAL_BYTES,
        context,
    )?;
    if bytes.len() > MAX_WRITE_JOURNAL_BYTES {
        return Err(failed("journal_corrupt", "write journal is too large"));
    }
    let envelope: WriteJournalEnvelope = serde_json::from_slice(&bytes).map_err(|error| {
        failed(
            "journal_corrupt",
            format!("malformed write journal: {error}"),
        )
    })?;
    let data_bytes = serde_json::to_vec(&envelope.data).map_err(|error| {
        failed(
            "journal_corrupt",
            format!("re-encoding write journal: {error}"),
        )
    })?;
    if digest_with_context(&data_bytes, context)? != envelope.checksum {
        return Err(failed("journal_corrupt", "write journal checksum mismatch"));
    }
    if envelope.data.version != WRITE_JOURNAL_VERSION
        || envelope.data.entries.len() > MAX_WRITE_JOURNAL_ENTRIES
    {
        return Err(failed(
            "journal_corrupt",
            "write journal has an unsupported version or entry count",
        ));
    }
    for entry in &envelope.data.entries {
        if entry.before_mode.is_some_and(|mode| mode > 0o7777)
            || entry.after_mode.is_some_and(|mode| mode > 0o7777)
        {
            return Err(failed(
                "journal_corrupt",
                "write journal contains an invalid permission mode",
            ));
        }
    }
    Ok(envelope.data)
}

fn read_write_blob(
    directory: &Path,
    index: usize,
    expected_hash: &str,
    context: &ExecutionContext<'_>,
) -> Result<Vec<u8>, AppletError> {
    context.checkpoint()?;
    let path = directory.join(blob_name(index));
    let mut file = open_private_regular(&path, "write journal saved copy")?;
    let mut bytes = Vec::new();
    read_chunked_bounded(&mut file, &mut bytes, &path, MAX_FILE_BYTES, context)?;
    if bytes.len() > MAX_FILE_BYTES || digest_with_context(&bytes, context)? != expected_hash {
        return Err(failed(
            "journal_corrupt",
            format!(
                "write journal saved copy {} is truncated or corrupt",
                path.display()
            ),
        ));
    }
    Ok(bytes)
}

fn blob_name(index: usize) -> String {
    format!("{index:04}.before")
}

fn symlink_target_hash(
    target: &Path,
    context: &ExecutionContext<'_>,
) -> Result<String, AppletError> {
    let bytes = os_str_bytes(target.as_os_str());
    Ok(format!("symlink:{}", digest_with_context(&bytes, context)?))
}

fn os_str_bytes(value: &std::ffi::OsStr) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        value.as_bytes().to_vec()
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        value.encode_wide().flat_map(u16::to_le_bytes).collect()
    }
    #[cfg(not(any(unix, windows)))]
    {
        value.to_string_lossy().as_bytes().to_vec()
    }
}

fn is_dir_not_empty(error: &std::io::Error) -> bool {
    if error.kind() == std::io::ErrorKind::DirectoryNotEmpty {
        return true;
    }
    #[cfg(unix)]
    {
        matches!(error.raw_os_error(), Some(libc::ENOTEMPTY | libc::EEXIST))
    }
    #[cfg(not(unix))]
    {
        false
    }
}

fn temporary_symlink_path(link: &Path) -> PathBuf {
    let sequence = TEMP_ID.fetch_add(1, Ordering::Relaxed);
    let mut name = filesystem::sibling_prefix(link.file_name().unwrap_or_default());
    name.push(format!(".{}.{sequence}.rb.tmp", std::process::id()));
    link.with_file_name(name)
}

struct TempSymlinkCleanup(Option<PathBuf>);
impl Drop for TempSymlinkCleanup {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_file(path);
        }
    }
}

fn create_symlink_for_rollback(target: &str, at: &Path, link: &Path) -> Result<(), AppletError> {
    #[cfg(unix)]
    {
        let _ = link;
        std::os::unix::fs::symlink(target, at)
            .map_err(|error| super::io_error(error, format!("creating symlink {}", at.display())))
    }
    #[cfg(windows)]
    {
        let resolved = if Path::new(target).is_absolute() {
            PathBuf::from(target)
        } else {
            link.parent().unwrap_or(Path::new(".")).join(target)
        };
        let result = if resolved.is_dir() {
            std::os::windows::fs::symlink_dir(target, at)
        } else {
            std::os::windows::fs::symlink_file(target, at)
        };
        result.map_err(|error| super::io_error(error, format!("creating symlink {}", at.display())))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (target, at, link);
        Err(invalid("symbolic links are not supported on this platform"))
    }
}

fn remove_symlink_for_rollback(path: &Path) -> Result<(), AppletError> {
    #[cfg(windows)]
    let result = {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
        let is_dir_link = fs::symlink_metadata(path)
            .map(|m| m.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0)
            .unwrap_or(false);
        if is_dir_link {
            fs::remove_dir(path)
        } else {
            fs::remove_file(path)
        }
    };
    #[cfg(not(windows))]
    let result = fs::remove_file(path);
    result.map_err(|error| super::io_error(error, format!("removing symlink {}", path.display())))
}

/// Canonical path of a symlink or directory entry without following the leaf
/// symlink itself.
fn journal_link_or_dir_path(path: &Path) -> Result<PathBuf, AppletError> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|error| super::io_error(error, "getting current directory"))?
            .join(path)
    };
    let Some(name) = abs.file_name() else {
        return Ok(abs);
    };
    let parent = abs
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent = fs::canonicalize(parent)
        .map_err(|error| super::io_error(error, format!("resolving {}", parent.display())))?;
    Ok(parent.join(name))
}

/// Canonical path of the target, so recovery addresses the same file the
/// write replaced even when the caller named it through a symbolic link. A
/// target that does not exist yet is named by its canonical parent.
fn journal_target(path: &Path) -> Result<PathBuf, AppletError> {
    match fs::canonicalize(path) {
        Ok(target) => Ok(target),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if fs::symlink_metadata(path).is_ok() {
                return Err(invalid(format!(
                    "write journal cannot record a dangling symbolic link: {}",
                    path.display()
                )));
            }
            let name = path
                .file_name()
                .ok_or_else(|| invalid(format!("path has no file name: {}", path.display())))?;
            let parent = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            let parent = fs::canonicalize(parent).map_err(|error| {
                super::io_error(error, format!("resolving {}", parent.display()))
            })?;
            Ok(parent.join(name))
        }
        Err(error) => Err(super::io_error(
            error,
            format!("resolving {}", path.display()),
        )),
    }
}

/// Content and Unix mode of a file before a journaled write, or `None` when it is absent.
type BeforeContent = Option<(Vec<u8>, Option<u32>)>;

/// Previous content and Unix mode of the target, or `None` when it is absent.
fn read_before(
    target: &Path,
    context: &ExecutionContext<'_>,
) -> Result<BeforeContent, AppletError> {
    match fs::symlink_metadata(target) {
        Ok(_) => read_existing_regular_with_mode(target, context).map(Some),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(super::io_error(
            error,
            format!("checking {}", target.display()),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(journal: &Path, files: &[(&Path, &str, &str)]) -> Map<String, Value> {
        serde_json::from_value(serde_json::json!({
            "journal": journal,
            "operations": files.iter().map(|(path, old, new)| serde_json::json!({
                "path": path,
                "expected_content_hash": digest(old.as_bytes()),
                "action": "write",
                "content": new,
            })).collect::<Vec<_>>(),
        }))
        .unwrap()
    }

    #[cfg(windows)]
    #[test]
    fn newly_created_private_journal_files_can_be_published_and_replaced() {
        let temp = tempfile::tempdir().unwrap();
        let published = temp.path().join("journal.json");
        let first = temp.path().join(".journal.first.tmp");
        let second = temp.path().join(".journal.second.tmp");

        write_private_new(
            &first,
            b"first private journal",
            &ExecutionContext::unrestricted(),
        )
        .unwrap();
        crate::platform::replace_file(&first, &published).unwrap();
        assert_eq!(fs::read(&published).unwrap(), b"first private journal");

        write_private_new(
            &second,
            b"replacement journal",
            &ExecutionContext::unrestricted(),
        )
        .unwrap();
        crate::platform::replace_file(&second, &published).unwrap();
        assert_eq!(fs::read(published).unwrap(), b"replacement journal");
    }

    #[cfg(windows)]
    #[test]
    fn publisher_refuses_a_journal_recovered_during_the_lock_gap() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("config.json");
        fs::write(&target, b"before").unwrap();
        let loaded = vec![LoadedEntry {
            path: target.clone(),
            before: b"before".to_vec(),
            before_mode: None,
            after: b"after".to_vec(),
            after_exists: true,
        }];
        let journal = temp.path().join("journal");
        let (stage, published) = create_journal_stage(&journal).unwrap();
        let context = ExecutionContext::unrestricted();
        let entries = write_blobs_and_entries(&stage, &loaded, &context).unwrap();
        let prepared = JournalData {
            version: VERSION,
            state: TransactionState::Prepared,
            entries,
            error: None,
        };
        persist_journal(&stage, &prepared, &context).unwrap();
        fs::rename(&stage, &published).unwrap();

        let recovery_lock = filesystem::acquire_path_lock(
            &published.join("transaction.lock"),
            Duration::from_millis(DEFAULT_LOCK_TIMEOUT_MS),
            &context,
        )
        .unwrap();
        let recovery_entries = load_entries(&published, &prepared, &context).unwrap();
        let mut recovered = read_journal(&published, &context).unwrap();
        drive_journal(
            &published,
            &mut recovered,
            &recovery_entries,
            Decision::Complete,
            &context,
        )
        .unwrap();
        drop(recovery_lock);

        let error = match lock_published_prepared_journal(
            &published,
            &prepared,
            Duration::from_millis(DEFAULT_LOCK_TIMEOUT_MS),
            &context,
        ) {
            Ok(_) => panic!("publisher must not reapply a recovered journal"),
            Err(error) => error,
        };
        assert_eq!(error.code, "conflict");
        assert!(error.message.contains(published.to_string_lossy().as_ref()));
        assert_eq!(
            read_journal(&published, &context).unwrap().state,
            TransactionState::Committed
        );
        assert_eq!(fs::read(target).unwrap(), b"after");
    }

    #[cfg(windows)]
    #[test]
    fn target_preflight_conflict_names_preserved_prepared_journal() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("config.json");
        fs::write(&target, b"before").unwrap();
        let loaded = vec![LoadedEntry {
            path: target.clone(),
            before: b"before".to_vec(),
            before_mode: None,
            after: b"after".to_vec(),
            after_exists: true,
        }];
        let journal = temp.path().join("journal");
        let (stage, published) = create_journal_stage(&journal).unwrap();
        let context = ExecutionContext::unrestricted();
        let entries = write_blobs_and_entries(&stage, &loaded, &context).unwrap();
        let prepared = JournalData {
            version: VERSION,
            state: TransactionState::Prepared,
            entries,
            error: None,
        };
        persist_journal(&stage, &prepared, &context).unwrap();
        fs::rename(&stage, &published).unwrap();

        let _journal_lock = filesystem::acquire_path_lock(
            &published.join("transaction.lock"),
            Duration::from_millis(DEFAULT_LOCK_TIMEOUT_MS),
            &context,
        )
        .unwrap();
        fs::write(&target, b"third-party update").unwrap();

        let error = verify_loaded_targets_unchanged(&published, &loaded, &context).unwrap_err();
        assert_eq!(error.code, "conflict");
        assert!(error.message.contains(published.to_string_lossy().as_ref()));
        assert!(error.message.contains("remains for explicit recovery"));
        assert_eq!(
            read_journal(&published, &context).unwrap().state,
            TransactionState::Prepared
        );
        assert_eq!(fs::read(target).unwrap(), b"third-party update");
    }

    #[cfg(windows)]
    #[test]
    fn apply_rejects_target_drift_after_publication_without_overwriting_it() {
        let temp = tempfile::tempdir().unwrap();
        let journal = temp.path().join("journal");
        let target = temp.path().join("config.json");
        fs::write(&target, b"before").unwrap();
        let plan = args(&journal, &[(&target, "before", "after")]);
        let changed_target = target.clone();
        let context = ExecutionContext::unrestricted();
        let inspect_context = ExecutionContext::unrestricted();
        let interpose_target_drift = move |published: &Path| {
            assert_eq!(
                read_journal(published, &inspect_context).unwrap().state,
                TransactionState::Prepared
            );
            fs::write(&changed_target, b"third-party update").unwrap();
        };

        let error = apply_with_fault(
            &plan,
            temp.path(),
            &context,
            None,
            Some(&interpose_target_drift),
        )
        .unwrap_err();

        let published_journal = fs::canonicalize(&journal).unwrap();
        assert_eq!(error.code, "conflict");
        assert!(error
            .message
            .contains(published_journal.to_string_lossy().as_ref()));
        assert!(error.message.contains("remains for explicit recovery"));
        assert_eq!(fs::read(&target).unwrap(), b"third-party update");
        assert_eq!(
            read_journal(&journal, &context).unwrap().state,
            TransactionState::Prepared
        );
    }

    #[test]
    fn target_that_is_another_targets_lock_file_is_rejected_on_apply_and_recovery() {
        let temp = tempfile::tempdir().unwrap();
        let journal = temp.path().join("journal");
        let config = temp.path().join("config");
        let lock = temp.path().join(".config.execute-applet.lock");
        fs::write(&config, "before").unwrap();
        fs::write(&lock, "lock").unwrap();
        let plan = args(
            &journal,
            &[
                (config.as_path(), "before", "after"),
                (lock.as_path(), "lock", "replaced"),
            ],
        );
        let context = ExecutionContext::unrestricted();

        let error = apply(&plan, temp.path(), &context).unwrap_err();
        assert_eq!(error.code, "invalid_request");
        assert!(error.message.contains("lock file"));
        assert!(fs::symlink_metadata(&journal).is_err());
        assert_eq!(fs::read_to_string(&config).unwrap(), "before");
        assert_eq!(fs::read_to_string(&lock).unwrap(), "lock");

        let error = lock_targets(
            [config.as_path(), lock.as_path()],
            Duration::from_millis(DEFAULT_LOCK_TIMEOUT_MS),
            &context,
        )
        .err()
        .expect("recovery must refuse a target that is another target's lock file");
        assert_eq!(error.code, "invalid_request");
        assert!(lock_targets(
            [config.as_path()],
            Duration::from_millis(DEFAULT_LOCK_TIMEOUT_MS),
            &context,
        )
        .is_ok());
    }

    fn remove_args(journal: &Path, path: &Path, old: &[u8]) -> Map<String, Value> {
        serde_json::from_value(serde_json::json!({
            "journal": journal,
            "operations": [{
                "path": path,
                "expected_content_hash": digest(old),
                "action": "remove"
            }]
        }))
        .unwrap()
    }

    #[test]
    fn committed_file_set_can_be_explicitly_compensated_and_completed() {
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("first.conf");
        let second = temp.path().join("second.conf");
        let journal = temp.path().join("journal");
        fs::write(&first, "before one").unwrap();
        fs::write(&second, "before two").unwrap();
        let plan = args(
            &journal,
            &[
                (first.as_path(), "before one", "after one"),
                (second.as_path(), "before two", "after two"),
            ],
        );

        let context = ExecutionContext::unrestricted();
        let applied = apply(&plan, temp.path(), &context).unwrap();
        assert_eq!(applied["status"], "committed");
        assert_eq!(fs::read_to_string(&first).unwrap(), "after one");
        assert_eq!(fs::read_to_string(&second).unwrap(), "after two");

        let rollback = serde_json::json!({"journal": journal, "decision": "rollback"});
        let rolled_back = recover(rollback.as_object().unwrap(), temp.path(), &context).unwrap();
        assert_eq!(rolled_back["status"], "rolled_back");
        assert_eq!(fs::read_to_string(&first).unwrap(), "before one");
        assert_eq!(fs::read_to_string(&second).unwrap(), "before two");

        let complete = serde_json::json!({"journal": journal, "decision": "complete"});
        let completed = recover(complete.as_object().unwrap(), temp.path(), &context).unwrap();
        assert_eq!(completed["status"], "committed");
        assert_eq!(fs::read_to_string(&first).unwrap(), "after one");
        assert_eq!(fs::read_to_string(&second).unwrap(), "after two");
    }

    #[test]
    fn crash_after_rename_before_progress_is_reconciled_by_hash() {
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("first.conf");
        let second = temp.path().join("second.conf");
        let journal = temp.path().join("journal");
        fs::write(&first, "before one").unwrap();
        fs::write(&second, "before two").unwrap();
        let plan = args(
            &journal,
            &[
                (first.as_path(), "before one", "after one"),
                (second.as_path(), "before two", "after two"),
            ],
        );

        let context = ExecutionContext::unrestricted();
        let crashed = apply_with_fault(&plan, temp.path(), &context, Some(1), None);
        assert!(crashed.is_err());
        assert_eq!(fs::read_to_string(&first).unwrap(), "after one");
        assert_eq!(fs::read_to_string(&second).unwrap(), "before two");

        let rollback = serde_json::json!({"journal": journal, "decision": "rollback"});
        let recovered = recover(rollback.as_object().unwrap(), temp.path(), &context).unwrap();
        assert_eq!(recovered["status"], "rolled_back");
        assert_eq!(fs::read_to_string(&first).unwrap(), "before one");
        assert_eq!(fs::read_to_string(&second).unwrap(), "before two");
    }

    #[test]
    fn recovery_refuses_a_third_party_state_and_preserves_the_journal() {
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("first.conf");
        let second = temp.path().join("second.conf");
        let journal = temp.path().join("journal");
        fs::write(&first, "before one").unwrap();
        fs::write(&second, "before two").unwrap();
        let plan = args(
            &journal,
            &[
                (first.as_path(), "before one", "after one"),
                (second.as_path(), "before two", "after two"),
            ],
        );
        let context = ExecutionContext::unrestricted();
        assert!(apply_with_fault(&plan, temp.path(), &context, Some(1), None).is_err());
        fs::write(&first, "manual edit").unwrap();

        let rollback = serde_json::json!({"journal": journal, "decision": "rollback"});
        let error = recover(rollback.as_object().unwrap(), temp.path(), &context).unwrap_err();
        assert_eq!(error.code, "manual_recovery");
        assert_eq!(fs::read_to_string(&first).unwrap(), "manual edit");
        assert!(journal.join("journal.json").is_file());
    }

    #[test]
    fn duplicate_targets_and_mismatched_hashes_are_rejected_before_mutation() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("one.conf");
        let journal = temp.path().join("journal");
        fs::write(&file, "before").unwrap();
        let duplicate = args(
            &journal,
            &[
                (file.as_path(), "before", "one"),
                (file.as_path(), "before", "two"),
            ],
        );
        let context = ExecutionContext::unrestricted();
        assert!(apply(&duplicate, temp.path(), &context).is_err());
        let mismatch = args(&journal, &[(file.as_path(), "wrong", "new")]);
        assert!(apply(&mismatch, temp.path(), &context).is_err());
        assert_eq!(fs::read_to_string(file).unwrap(), "before");
        assert!(!journal.exists());
    }

    #[test]
    fn removal_is_journaled_and_can_be_explicitly_compensated_or_completed() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join(".obsolete");
        let journal = temp.path().join("journal");
        fs::write(&target, b"").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
        }
        let plan = remove_args(&journal, &target, b"");

        let context = ExecutionContext::unrestricted();
        let applied = apply(&plan, temp.path(), &context).unwrap();
        assert_eq!(applied["status"], "committed");
        assert_eq!(applied["entries"][0]["after_exists"], false);
        assert!(!target.exists());

        let rollback = serde_json::json!({"journal": journal, "decision": "rollback"});
        let rolled_back = recover(rollback.as_object().unwrap(), temp.path(), &context).unwrap();
        assert_eq!(rolled_back["status"], "rolled_back");
        assert_eq!(fs::read(&target).unwrap(), b"");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&target).unwrap().permissions().mode() & 0o7777,
                0o640
            );
        }

        let complete = serde_json::json!({"journal": journal, "decision": "complete"});
        let completed = recover(complete.as_object().unwrap(), temp.path(), &context).unwrap();
        assert_eq!(completed["status"], "committed");
        assert!(!target.exists());
    }

    #[test]
    fn crash_after_unlink_is_classified_as_absent_and_explicitly_recovered() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("obsolete");
        let journal = temp.path().join("journal");
        fs::write(&target, b"old contents").unwrap();
        let plan = remove_args(&journal, &target, b"old contents");

        let context = ExecutionContext::unrestricted();
        let crashed = apply_with_fault(&plan, temp.path(), &context, Some(1), None);
        assert!(crashed.is_err());
        assert!(!target.exists());

        let rollback = serde_json::json!({"journal": journal, "decision": "rollback"});
        let recovered = recover(rollback.as_object().unwrap(), temp.path(), &context).unwrap();
        assert_eq!(recovered["status"], "rolled_back");
        assert_eq!(fs::read(&target).unwrap(), b"old contents");
    }

    // The permission-bits setup and assertions are `cfg(unix)`-gated: only
    // Unix journals capture a mode. On other platforms this still exercises
    // the content-already-matches recovery path.
    #[test]
    fn recovery_restores_journaled_mode_when_content_already_matches() {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("secret.conf");
        let journal = temp.path().join("journal");
        fs::write(&target, "before").unwrap();
        #[cfg(unix)]
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
        let plan = args(&journal, &[(target.as_path(), "before", "after")]);
        let context = ExecutionContext::unrestricted();

        // Interrupt after the after bytes land, then widen the mode without
        // touching the contents.
        assert!(apply_with_fault(&plan, temp.path(), &context, Some(1), None).is_err());
        assert_eq!(fs::read_to_string(&target).unwrap(), "after");
        #[cfg(unix)]
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();

        let complete = serde_json::json!({"journal": journal, "decision": "complete"});
        let completed = recover(complete.as_object().unwrap(), temp.path(), &context).unwrap();
        assert_eq!(completed["status"], "committed");
        assert_eq!(fs::read_to_string(&target).unwrap(), "after");
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o7777,
            0o600
        );

        // Same for rollback: roll back, widen the mode, recover again.
        let rollback = serde_json::json!({"journal": journal, "decision": "rollback"});
        recover(rollback.as_object().unwrap(), temp.path(), &context).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "before");
        #[cfg(unix)]
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
        let rolled_back = recover(rollback.as_object().unwrap(), temp.path(), &context).unwrap();
        assert_eq!(rolled_back["status"], "rolled_back");
        assert_eq!(fs::read_to_string(&target).unwrap(), "before");
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o7777,
            0o600
        );
    }

    #[test]
    fn abandoned_preparation_stage_is_reclaimed_by_the_next_attempt() {
        fn dead_pid() -> u32 {
            #[cfg(windows)]
            let mut child = std::process::Command::new("cmd")
                .args(["/C", "exit", "0"])
                .spawn()
                .unwrap();
            #[cfg(not(windows))]
            let mut child = std::process::Command::new("true").spawn().unwrap();
            let pid = child.id();
            child.wait().unwrap();
            pid
        }

        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("config.json");
        let journal = temp.path().join("journal");
        fs::write(&target, b"before").unwrap();

        // Simulate a hard interruption during preparation: a real stage with
        // a blob in it, left behind by a process that no longer exists.
        let (stage, _) = create_journal_stage(&journal).unwrap();
        fs::write(stage.join("00.before"), b"before").unwrap();
        let abandoned = temp
            .path()
            .join(format!(".journal.prepare.{}.0", dead_pid()));
        fs::rename(&stage, &abandoned).unwrap();

        // A stage belonging to this live process and an unrelated directory
        // must survive the reclaim.
        let active = temp
            .path()
            .join(format!(".journal.prepare.{}.999", std::process::id()));
        fs::create_dir(&active).unwrap();
        fs::write(active.join("00.before"), b"before").unwrap();
        let unrelated = temp.path().join("unrelated");
        fs::create_dir(&unrelated).unwrap();

        let plan = args(&journal, &[(&target, "before", "after")]);
        let context = ExecutionContext::unrestricted();
        let applied = apply(&plan, temp.path(), &context).unwrap();
        assert_eq!(applied["status"], "committed");
        assert!(!abandoned.exists(), "abandoned stage must be reclaimed");
        assert!(active.join("00.before").exists(), "live stage must be kept");
        assert!(unrelated.is_dir());
        assert_eq!(
            read_journal(&journal, &context).unwrap().state,
            TransactionState::Committed
        );
        assert_eq!(fs::read(&target).unwrap(), b"after");
    }

    // Each write-journal test stops at one injected point and checks that every
    // target holds either its full previous content or its full replacement.

    #[test]
    fn write_journal_crash_after_record_keeps_the_previous_content() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("config.conf");
        fs::write(&target, "old").unwrap();
        let journal_dir = temp.path().join("writes");
        let context = ExecutionContext::unrestricted();
        let mut journal = WriteJournal::create(&journal_dir, &context).unwrap();
        journal
            .record(&target, b"new", &digest(b"old"), &context)
            .unwrap();
        // Injected crash: the entry is published, the replacement never starts.
        assert_eq!(fs::read_to_string(&target).unwrap(), "old");

        let report = recover_writes(&journal_dir, &context).unwrap();
        assert_eq!(
            report,
            vec![(
                fs::canonicalize(&target).unwrap(),
                WriteRecovery::NotReplaced
            )]
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), "old");
    }

    #[test]
    fn write_journal_crash_after_replace_before_commit_restores_the_previous_content() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("config.conf");
        fs::write(&target, "old").unwrap();
        let journal_dir = temp.path().join("writes");
        let context = ExecutionContext::unrestricted();
        let mut journal = WriteJournal::create(&journal_dir, &context).unwrap();
        journal
            .record(&target, b"new", &digest(b"old"), &context)
            .unwrap();
        filesystem::atomic_replace_locked(
            &target,
            b"new",
            &digest(b"old"),
            "preserve",
            "preserve",
            None,
            &context,
        )
        .unwrap();
        // Injected crash: the file is replaced, the commit mark is never written.
        assert_eq!(fs::read_to_string(&target).unwrap(), "new");

        let report = recover_writes(&journal_dir, &context).unwrap();
        assert_eq!(
            report,
            vec![(fs::canonicalize(&target).unwrap(), WriteRecovery::Restored)]
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), "old");
    }

    #[test]
    fn write_journal_crash_after_commit_keeps_the_committed_replacement() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("config.conf");
        fs::write(&target, "old").unwrap();
        let journal_dir = temp.path().join("writes");
        let context = ExecutionContext::unrestricted();
        let mut journal = WriteJournal::create(&journal_dir, &context).unwrap();
        // The commit mark is persisted before the injected crash.
        journal
            .replace(&target, b"new", &digest(b"old"), "preserve", None, &context)
            .unwrap();

        let report = recover_writes(&journal_dir, &context).unwrap();
        assert_eq!(
            report,
            vec![(fs::canonicalize(&target).unwrap(), WriteRecovery::Committed)]
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), "new");
    }

    #[test]
    fn write_journal_restores_uncommitted_targets_including_a_created_file() {
        let temp = tempfile::tempdir().unwrap();
        let committed = temp.path().join("committed.conf");
        let uncommitted = temp.path().join("uncommitted.conf");
        let created = temp.path().join("created.conf");
        fs::write(&committed, "old-a").unwrap();
        fs::write(&uncommitted, "old-b").unwrap();
        let journal_dir = temp.path().join("writes");
        let context = ExecutionContext::unrestricted();
        let mut journal = WriteJournal::create(&journal_dir, &context).unwrap();
        journal
            .replace(
                &committed,
                b"new-a",
                &digest(b"old-a"),
                "preserve",
                None,
                &context,
            )
            .unwrap();
        journal
            .record(&uncommitted, b"new-b", &digest(b"old-b"), &context)
            .unwrap();
        filesystem::atomic_replace_locked(
            &uncommitted,
            b"new-b",
            &digest(b"old-b"),
            "preserve",
            "preserve",
            None,
            &context,
        )
        .unwrap();
        journal
            .record(&created, b"new-c", MISSING_HASH, &context)
            .unwrap();
        filesystem::atomic_replace_locked(
            &created,
            b"new-c",
            MISSING_HASH,
            "preserve",
            "preserve",
            None,
            &context,
        )
        .unwrap();
        // Injected crash before either later commit mark.

        let report = recover_writes(&journal_dir, &context).unwrap();
        assert_eq!(
            report,
            vec![
                (
                    fs::canonicalize(&committed).unwrap(),
                    WriteRecovery::Committed
                ),
                (
                    fs::canonicalize(&uncommitted).unwrap(),
                    WriteRecovery::Restored
                ),
                (
                    fs::canonicalize(temp.path()).unwrap().join("created.conf"),
                    WriteRecovery::Restored
                ),
            ]
        );
        assert_eq!(fs::read_to_string(&committed).unwrap(), "new-a");
        assert_eq!(fs::read_to_string(&uncommitted).unwrap(), "old-b");
        assert!(
            !created.exists(),
            "a file created by the failed run is removed"
        );
    }

    #[test]
    fn write_journal_reports_a_concurrent_edit_and_restores_the_other_targets() {
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("first.conf");
        let second = temp.path().join("second.conf");
        fs::write(&first, "old-a").unwrap();
        fs::write(&second, "old-b").unwrap();
        let journal_dir = temp.path().join("writes");
        let context = ExecutionContext::unrestricted();
        let mut journal = WriteJournal::create(&journal_dir, &context).unwrap();
        for (path, old, new) in [(&first, "old-a", "new-a"), (&second, "old-b", "new-b")] {
            journal
                .record(path, new.as_bytes(), &digest(old.as_bytes()), &context)
                .unwrap();
            filesystem::atomic_replace_locked(
                path,
                new.as_bytes(),
                &digest(old.as_bytes()),
                "preserve",
                "preserve",
                None,
                &context,
            )
            .unwrap();
        }
        // Injected crash before either commit mark. A writer that ignores the
        // lock then edits the first file.
        fs::write(&first, "third party").unwrap();

        let report = recover_writes(&journal_dir, &context).unwrap();
        assert_eq!(report[0].0, fs::canonicalize(&first).unwrap());
        assert!(
            matches!(report[0].1, WriteRecovery::Conflict(_)),
            "the concurrent edit must be reported: {:?}",
            report[0].1
        );
        assert_eq!(
            report[1],
            (fs::canonicalize(&second).unwrap(), WriteRecovery::Restored)
        );
        assert_eq!(fs::read_to_string(&first).unwrap(), "third party");
        assert_eq!(fs::read_to_string(&second).unwrap(), "old-b");
    }

    #[test]
    fn write_journal_leaves_an_uncommitted_target_with_third_party_content_in_place() {
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("first.conf");
        let second = temp.path().join("second.conf");
        fs::write(&first, "old-a").unwrap();
        fs::write(&second, "old-b").unwrap();
        let journal_dir = temp.path().join("writes");
        let context = ExecutionContext::unrestricted();
        let mut journal = WriteJournal::create(&journal_dir, &context).unwrap();
        journal
            .record(&first, b"new-a", &digest(b"old-a"), &context)
            .unwrap();
        filesystem::atomic_replace_locked(
            &first,
            b"new-a",
            &digest(b"old-a"),
            "preserve",
            "preserve",
            None,
            &context,
        )
        .unwrap();
        journal
            .replace(
                &second,
                b"new-b",
                &digest(b"old-b"),
                "preserve",
                None,
                &context,
            )
            .unwrap();
        // A concurrent writer edits the uncommitted first file after the crash.
        fs::write(&first, "third party").unwrap();

        let report = recover_writes(&journal_dir, &context).unwrap();
        assert_eq!(report[0].0, fs::canonicalize(&first).unwrap());
        assert!(
            matches!(report[0].1, WriteRecovery::Conflict(_)),
            "a third-party edit must be reported, not overwritten: {:?}",
            report[0].1
        );
        assert_eq!(
            report[1],
            (fs::canonicalize(&second).unwrap(), WriteRecovery::Committed)
        );
        assert_eq!(fs::read_to_string(&first).unwrap(), "third party");
        assert_eq!(fs::read_to_string(&second).unwrap(), "new-b");
    }

    #[test]
    fn write_journal_recovery_is_idempotent_after_a_restore() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("config.conf");
        fs::write(&target, "old").unwrap();
        let journal_dir = temp.path().join("writes");
        let context = ExecutionContext::unrestricted();
        let mut journal = WriteJournal::create(&journal_dir, &context).unwrap();
        journal
            .record(&target, b"new", &digest(b"old"), &context)
            .unwrap();
        filesystem::atomic_replace_locked(
            &target,
            b"new",
            &digest(b"old"),
            "preserve",
            "preserve",
            None,
            &context,
        )
        .unwrap();
        let first = recover_writes(&journal_dir, &context).unwrap();
        assert_eq!(first[0].1, WriteRecovery::Restored);
        // A second pass, as after a crash during recovery, restores nothing.
        let second = recover_writes(&journal_dir, &context).unwrap();
        assert_eq!(second[0].1, WriteRecovery::NotReplaced);
        assert_eq!(fs::read_to_string(&target).unwrap(), "old");
    }
}
