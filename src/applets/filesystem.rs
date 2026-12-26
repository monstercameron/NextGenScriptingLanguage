//! Filesystem operations use a retained advisory lock file shared by
//! cooperating callers, hash-based expected-content checks and a metadata
//! recheck immediately before atomic replacement. This is not a portable
//! compare-and-swap against arbitrary writers and does not make multiple files
//! transactional. The parent directory is assumed to be trusted: portable
//! path-based rename still has a narrow race with non-cooperating writers.
//!
//! A preserved final symlink is resolved to its canonical target and opened
//! without following another final symlink; the link and target identity are
//! rechecked before replacement. The default lock is derived from the
//! canonical identity of the target, so a symlink alias, a `..` spelling and
//! (on Windows) a case-only spelling share one lock file beside the referent.
//! Limits: hard links are separate directory entries and still get separate
//! locks; a target whose parent directory does not exist yet keeps its
//! lexical lock path; non-cooperating writers are not stopped by any lock. Writes sync the temp file; Unix then syncs
//! the parent directory, while Windows asks the OS to persist the rename
//! entry during replacement and syncs the parent afterwards. A successful
//! flush means the OS was asked, not that the entry provably survives power
//! loss. Permission preservation covers Unix mode bits only; ownership,
//! ACLs, extended attributes and timestamps are not copied. File content is
//! capped at 16 MiB to keep reads and CAS checks bounded.

use super::{
    checkpoint_work, failed, invalid, io_error, optional_bool, required_string, AppletError,
    ExecutionContext,
};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static TEMP_ID: AtomicU64 = AtomicU64::new(0);
const MAX_FILE_BYTES: usize = 16 * 1024 * 1024;
/// Advisory-lock polling slice. Each slice rechecks the execution budget, so
/// cancellation and deadlines preempt a held lock within milliseconds. No
/// helper thread is spawned: the waiter polls and returns, never abandoning
/// work to a detached thread.
const LOCK_POLL_INTERVAL: Duration = Duration::from_millis(5);
/// File copy chunk. Reads and temp-file writes move through this many bytes
/// between budget checks, so large files stay interruptible while each
/// individual `read`/`write` system call can still block on a stalled
/// filesystem (for example NFS).
const IO_CHUNK_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SymlinkPolicy {
    Preserve,
    Reject,
    Replace,
}

#[derive(Debug, Clone, Copy)]
enum PermissionPolicy {
    Preserve,
    Private,
    Exact(u32),
}

struct FileState {
    content: Vec<u8>,
    content_hash: String,
    snapshot: String,
    symlink: Option<String>,
    resolved_path: PathBuf,
    mode: Option<u32>,
}

struct BrokenSymlink {
    metadata: fs::Metadata,
    target: PathBuf,
}

pub(super) fn read(
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let path = resolve_path(required_string(args, "path")?, cwd);
    let state = inspect(&path, context)?.ok_or_else(|| {
        super::absence(
            "not_found",
            format!("file does not exist: {}", path.display()),
        )
    })?;
    let content = String::from_utf8(state.content)
        .map_err(|error| invalid(format!("file is not UTF-8 text: {error}")))?;
    Ok(serde_json::json!({
        "content": content,
        "content_hash": state.content_hash,
        "snapshot": state.snapshot,
        "symlink": state.symlink,
        "mode": state.mode,
    }))
}

pub(super) fn write_atomic(
    args: &Map<String, Value>,
    input: &[u8],
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let path = resolve_path(required_string(args, "path")?, cwd);
    let _ = result_path(&path)?;
    let content = match args.get("content") {
        Some(Value::String(value)) => value.as_bytes().to_vec(),
        Some(_) => return Err(invalid("args.content must be a string")),
        None => input.to_vec(),
    };
    if content.len() > MAX_FILE_BYTES {
        return Err(invalid(format!(
            "file content exceeds the {MAX_FILE_BYTES}-byte limit"
        )));
    }
    let expected_hash = required_string(args, "expected_content_hash")?;
    let symlink_policy = parse_symlink_policy(args)?;
    let permission_policy = parse_permission_policy(args)?;
    let lock_path = lock_path(args, &path, cwd)?;
    validate_lock_path(&lock_path, &path)?;
    let lock_timeout = lock_timeout(args)?;

    with_path_lock(&lock_path, lock_timeout, context, || {
        write_atomic_locked(
            &path,
            &content,
            expected_hash,
            symlink_policy,
            permission_policy,
            context,
        )
    })
}

/// Remove one final filesystem entry only when the snapshot still matches.
/// For a symlink this removes the link itself and never follows it for the
/// unlink operation. Snapshot reads still inspect the target so callers can
/// use `fs.snapshot` for either regular files or live symlinks.
pub(super) fn unlink_checked(
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let path = resolve_path(required_string(args, "path")?, cwd);
    let _ = result_path(&path)?;
    let expected_snapshot = required_string(args, "expected_snapshot")?;
    let lock_path = lock_path(args, &path, cwd)?;
    validate_lock_path(&lock_path, &path)?;
    let lock_timeout = lock_timeout(args)?;

    with_path_lock(&lock_path, lock_timeout, context, || {
        let initial = inspect(&path, context)?.ok_or_else(|| {
            super::absence(
                "not_found",
                format!("file does not exist: {}", path.display()),
            )
        })?;
        if initial.snapshot != expected_snapshot {
            return Err(failed(
                "conflict",
                format!("file changed since it was snapshotted: {}", path.display()),
            ));
        }

        // Re-read immediately before unlinking to narrow the window for
        // non-cooperating writers. The stable advisory lock coordinates only
        // cooperating applets; the containing directory must be trusted.
        context.checkpoint()?;
        let current = inspect(&path, context)?.ok_or_else(|| {
            failed(
                "conflict",
                format!("file disappeared before unlink: {}", path.display()),
            )
        })?;
        if current.snapshot != expected_snapshot {
            return Err(failed(
                "conflict",
                format!("file changed before unlink: {}", path.display()),
            ));
        }
        let symlink = current.symlink.clone();
        // A single unlink or sync call can still block inside the operating
        // system; only the slices between calls are interruptible. Error
        // codes are unchanged.
        context.checkpoint()?;
        fs::remove_file(&path).map_err(|error| {
            failed(
                "uncertain_effect",
                format!("could not confirm unlink of {}: {error}", path.display()),
            )
        })?;
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        context.checkpoint()?;
        sync_directory(parent).map_err(|error| {
            failed(
                "uncertain_effect",
                format!("entry was unlinked but parent sync failed: {error}"),
            )
        })?;
        context.checkpoint()?;
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Ok(_) => {
                return Err(failed(
                    "uncertain_effect",
                    format!("entry remains after unlink: {}", path.display()),
                ));
            }
            Err(error) => {
                return Err(failed(
                    "uncertain_effect",
                    format!("could not verify unlink of {}: {error}", path.display()),
                ));
            }
        }
        Ok(serde_json::json!({
            "path": result_path(&path)?,
            "removed": true,
            "symlink": symlink,
        }))
    })
}

/// `fs.stat`: one typed record for `path`. A trailing symbolic link is not
/// followed unless `follow` (or its alias `follow_symlinks`) is true, so
/// `type` then names the link itself and `symlink_target` reports its raw link
/// target. An absent path, or one whose parent is not a directory, answers
/// `{"type": "absent"}` with null fields rather than an error, as `fs.test`
/// does. A dangling link is absent under `follow`. `mode`, `ctime_unix_ms`,
/// `uid`, `gid`, `nlink`, `device` and `inode` are Unix metadata fields and
/// `read_only` is the Windows attribute; each is null elsewhere. `mtime_ns` is
/// nanoseconds since the Unix epoch and `atime_unix_ms` is milliseconds since
/// the Unix epoch, null when the platform does not report them.
pub(super) fn stat(
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let path = resolve_path(required_string(args, "path")?, cwd);
    let follow = match (args.get("follow"), args.get("follow_symlinks")) {
        (Some(_), Some(_)) => {
            return Err(invalid(
                "pass only one of args.follow or args.follow_symlinks",
            ));
        }
        (Some(_), None) => optional_bool(args, "follow", false)?,
        (None, Some(_)) => optional_bool(args, "follow_symlinks", false)?,
        (None, None) => false,
    };
    context.checkpoint()?;
    let looked_up = if follow {
        fs::metadata(&path)
    } else {
        fs::symlink_metadata(&path)
    };
    let metadata = match looked_up {
        Ok(metadata) => metadata,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(serde_json::json!({
                "type": "absent",
                "size": null,
                "mode": null,
                "read_only": null,
                "mtime_ns": null,
                "atime_unix_ms": null,
                "ctime_unix_ms": null,
                "uid": null,
                "gid": null,
                "nlink": null,
                "device": null,
                "inode": null,
                "symlink_target": null,
            }));
        }
        Err(error) => return Err(io_error(error, format!("checking {}", path.display()))),
    };
    let file_type = metadata.file_type();
    let kind = if file_type.is_symlink() {
        "symlink"
    } else if file_type.is_file() {
        "file"
    } else if file_type.is_dir() {
        "directory"
    } else {
        "other"
    };
    let symlink_target = if !follow && file_type.is_symlink() {
        match fs::read_link(&path) {
            Ok(target) => Some(target.to_string_lossy().into_owned()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(io_error(
                    error,
                    format!("reading symlink {}", path.display()),
                ))
            }
        }
    } else {
        None
    };
    let (uid, gid, nlink, device, inode) = unix_stat_fields(&metadata);
    Ok(serde_json::json!({
        "type": kind,
        "size": metadata.len(),
        "mode": file_mode(&metadata),
        "read_only": read_only_flag(&metadata),
        "mtime_ns": modified_ns(&metadata),
        "atime_unix_ms": metadata.accessed().ok().and_then(system_time_unix_ms),
        "ctime_unix_ms": ctime_unix_ms(&metadata),
        "uid": uid,
        "gid": gid,
        "nlink": nlink,
        "device": device,
        "inode": inode,
        "symlink_target": symlink_target,
    }))
}

#[cfg(unix)]
fn unix_stat_fields(
    metadata: &fs::Metadata,
) -> (
    Option<u64>,
    Option<u64>,
    Option<u64>,
    Option<u64>,
    Option<u64>,
) {
    use std::os::unix::fs::MetadataExt;
    (
        Some(u64::from(metadata.uid())),
        Some(u64::from(metadata.gid())),
        Some(metadata.nlink()),
        Some(metadata.dev()),
        Some(metadata.ino()),
    )
}

#[cfg(not(unix))]
fn unix_stat_fields(
    _metadata: &fs::Metadata,
) -> (
    Option<u64>,
    Option<u64>,
    Option<u64>,
    Option<u64>,
    Option<u64>,
) {
    (None, None, None, None, None)
}

#[cfg(unix)]
fn ctime_unix_ms(metadata: &fs::Metadata) -> Option<i64> {
    use std::os::unix::fs::MetadataExt;
    metadata
        .ctime()
        .checked_mul(1_000)?
        .checked_add(metadata.ctime_nsec().div_euclid(1_000_000))
}

#[cfg(not(unix))]
fn ctime_unix_ms(_metadata: &fs::Metadata) -> Option<i64> {
    None
}

fn system_time_unix_ms(time: std::time::SystemTime) -> Option<i64> {
    match time.duration_since(std::time::UNIX_EPOCH) {
        Ok(after) => i64::try_from(after.as_millis()).ok(),
        Err(before) => i64::try_from(before.duration().as_millis())
            .ok()
            .and_then(i64::checked_neg),
    }
}

const DEFAULT_DISCOVERY_MAX_ENTRIES: usize = 10_000;
const MAX_DISCOVERY_ENTRIES: usize = 100_000;
const MAX_DISCOVERY_SCANNED: usize = 1_000_000;
const MAX_FIND_DEPTH: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiscoveryKind {
    File,
    Dir,
    Symlink,
}

impl DiscoveryKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Dir => "dir",
            Self::Symlink => "symlink",
        }
    }
}

fn classify_entry_kind(file_type: fs::FileType) -> &'static str {
    if file_type.is_symlink() {
        "symlink"
    } else if file_type.is_file() {
        "file"
    } else if file_type.is_dir() {
        "dir"
    } else {
        "other"
    }
}

#[derive(Debug, Eq, PartialEq)]
struct DiscoveryEntry {
    name: String,
    path: String,
    kind: &'static str,
    size: u64,
    mtime_unix_ms: Option<i64>,
    mode: Option<u32>,
}

impl DiscoveryEntry {
    fn into_json(self) -> Value {
        serde_json::json!({
            "name": self.name,
            "path": self.path,
            "kind": self.kind,
            "size": self.size,
            "mtime_unix_ms": self.mtime_unix_ms,
            "mode": self.mode,
        })
    }
}

impl Ord for DiscoveryEntry {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.name
            .cmp(&other.name)
            .then_with(|| self.path.cmp(&other.path))
    }
}

impl PartialOrd for DiscoveryEntry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug, PartialEq, Eq)]
enum NameGlobToken {
    Literal(char),
    AnyOne,
    AnyRun,
    Set(NameCharSet),
}

#[derive(Debug, PartialEq, Eq)]
struct NameCharSet {
    negated: bool,
    ranges: Vec<(char, char)>,
}

impl NameCharSet {
    fn contains(&self, character: char) -> bool {
        let inside = self
            .ranges
            .iter()
            .any(|(low, high)| *low <= character && character <= *high);
        inside != self.negated
    }
}

fn compile_name_glob(pattern: &str) -> Result<Vec<NameGlobToken>, AppletError> {
    if pattern.is_empty() {
        return Err(invalid("args.name_glob cannot be empty"));
    }
    if pattern.contains('\0') {
        return Err(invalid("args.name_glob must not contain NUL"));
    }
    if pattern.contains('/') || (cfg!(windows) && pattern.contains('\\')) {
        return Err(invalid(
            "args.name_glob must match a single entry name without path separators",
        ));
    }
    let characters: Vec<char> = pattern.chars().collect();
    let mut tokens = Vec::new();
    let mut index = 0;
    while index < characters.len() {
        let character = characters[index];
        index += 1;
        match character {
            '*' => {
                if tokens.last() != Some(&NameGlobToken::AnyRun) {
                    tokens.push(NameGlobToken::AnyRun);
                }
            }
            '?' => tokens.push(NameGlobToken::AnyOne),
            '[' => tokens.push(NameGlobToken::Set(parse_name_set(&characters, &mut index)?)),
            other => tokens.push(NameGlobToken::Literal(other)),
        }
    }
    Ok(tokens)
}

fn parse_name_set(characters: &[char], index: &mut usize) -> Result<NameCharSet, AppletError> {
    let unterminated = || invalid("args.name_glob has an unterminated [ set");
    let negated = matches!(characters.get(*index), Some('!' | '^'));
    if negated {
        *index += 1;
    }
    let mut ranges = Vec::new();
    let mut first = true;
    loop {
        let low = *characters.get(*index).ok_or_else(unterminated)?;
        *index += 1;
        if low == ']' && !first {
            break;
        }
        first = false;
        let is_range = characters.get(*index) == Some(&'-')
            && characters.get(*index + 1).is_some_and(|next| *next != ']');
        if is_range {
            let high = characters[*index + 1];
            *index += 2;
            if high < low {
                return Err(invalid(format!(
                    "args.name_glob has a reversed range {low}-{high} in a [ set"
                )));
            }
            ranges.push((low, high));
        } else {
            ranges.push((low, low));
        }
    }
    Ok(NameCharSet { negated, ranges })
}

fn name_glob_matches(tokens: &[NameGlobToken], name: &[char]) -> bool {
    let (mut token, mut character) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while character < name.len() {
        match tokens.get(token) {
            Some(NameGlobToken::AnyRun) => {
                star = Some((token + 1, character));
                token += 1;
                continue;
            }
            Some(NameGlobToken::AnyOne) => {
                token += 1;
                character += 1;
                continue;
            }
            Some(NameGlobToken::Literal(expected)) if *expected == name[character] => {
                token += 1;
                character += 1;
                continue;
            }
            Some(NameGlobToken::Set(set)) if set.contains(name[character]) => {
                token += 1;
                character += 1;
                continue;
            }
            _ => {}
        }
        match star {
            Some((resume_token, resume_character)) => {
                token = resume_token;
                character = resume_character + 1;
                star = Some((resume_token, character));
            }
            None => return false,
        }
    }
    while matches!(tokens.get(token), Some(NameGlobToken::AnyRun)) {
        token += 1;
    }
    token == tokens.len()
}

fn parse_discovery_kind(args: &Map<String, Value>) -> Result<Option<DiscoveryKind>, AppletError> {
    match args.get("kind") {
        None => Ok(None),
        Some(Value::String(value)) => match value.as_str() {
            "file" => Ok(Some(DiscoveryKind::File)),
            "dir" => Ok(Some(DiscoveryKind::Dir)),
            "symlink" => Ok(Some(DiscoveryKind::Symlink)),
            other => Err(invalid(format!(
                "args.kind must be \"file\", \"dir\", or \"symlink\"; received {other:?}"
            ))),
        },
        Some(_) => Err(invalid("args.kind must be a string")),
    }
}

fn parse_max_entries(args: &Map<String, Value>) -> Result<usize, AppletError> {
    match args.get("max_entries") {
        None => Ok(DEFAULT_DISCOVERY_MAX_ENTRIES),
        Some(value) => value
            .as_u64()
            .filter(|&limit| limit <= MAX_DISCOVERY_ENTRIES as u64)
            .map(|limit| limit as usize)
            .ok_or_else(|| {
                invalid(format!(
                    "args.max_entries must be an integer from 0 through {MAX_DISCOVERY_ENTRIES}"
                ))
            }),
    }
}

fn parse_optional_i64(args: &Map<String, Value>, name: &str) -> Result<Option<i64>, AppletError> {
    match args.get(name) {
        None => Ok(None),
        Some(value) => value
            .as_i64()
            .map(Some)
            .ok_or_else(|| invalid(format!("args.{name} must be an integer"))),
    }
}

fn parse_optional_u64(args: &Map<String, Value>, name: &str) -> Result<Option<u64>, AppletError> {
    match args.get(name) {
        None => Ok(None),
        Some(value) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| invalid(format!("args.{name} must be a nonnegative integer"))),
    }
}

fn parse_extension_filter(args: &Map<String, Value>) -> Result<Option<String>, AppletError> {
    match args.get("extension") {
        None => Ok(None),
        Some(Value::String(raw)) => {
            let trimmed = raw.strip_prefix('.').unwrap_or(raw.as_str());
            if trimmed.is_empty()
                || trimmed.contains('\0')
                || trimmed.contains('/')
                || (cfg!(windows) && trimmed.contains('\\'))
            {
                return Err(invalid(
                    "args.extension must be a nonempty extension without path separators or NUL",
                ));
            }
            Ok(Some(trimmed.to_owned()))
        }
        Some(_) => Err(invalid("args.extension must be a string")),
    }
}

fn is_hidden_name(name: &std::ffi::OsStr) -> bool {
    name.as_encoded_bytes().first() == Some(&b'.')
}

fn utf8_entry_name(name: &std::ffi::OsStr, dir: &Path) -> Result<String, AppletError> {
    name.to_str().map(str::to_owned).ok_or_else(|| {
        failed(
            "io_error",
            format!("non-UTF-8 entry name in {}", dir.display()),
        )
    })
}

#[cfg(unix)]
type DirId = (u64, u64);

#[cfg(not(unix))]
type DirId = PathBuf;

fn dir_id(path: &Path, metadata: &fs::Metadata) -> Result<DirId, AppletError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = path;
        Ok((metadata.dev(), metadata.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        let resolved = fs::canonicalize(path)
            .map_err(|error| io_error(error, format!("resolving {}", path.display())))?;
        Ok(strip_verbatim(resolved))
    }
}

fn is_symlink_loop_or_missing(error: &std::io::Error) -> bool {
    if matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    ) {
        return true;
    }
    #[cfg(unix)]
    if error.raw_os_error() == Some(libc::ELOOP) {
        return true;
    }
    false
}

/// `fs.list`: list one directory's direct entries deterministically sorted by
/// name. Does not follow symbolic links. Hidden entries (names beginning with
/// `.`) are omitted unless `include_hidden` is true. Bounded by `max_entries`
/// (default 10,000, hard limit 100,000) using a bounded max-heap so memory
/// stays `O(max_entries)` and the lexicographically smallest entries are kept.
pub(super) fn list_dir(
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let dir = resolve_path(required_string(args, "path")?, cwd);
    let _ = result_path(&dir)?;
    let include_hidden = optional_bool(args, "include_hidden", false)?;
    let kind_filter = parse_discovery_kind(args)?;
    let max_entries = parse_max_entries(args)?;

    context.checkpoint()?;
    let read_dir = fs::read_dir(&dir)
        .map_err(|error| io_error(error, format!("listing directory {}", dir.display())))?;

    let mut heap = std::collections::BinaryHeap::<DiscoveryEntry>::with_capacity(
        max_entries.min(1024).saturating_add(1),
    );
    let mut truncated = false;
    let mut scanned = 0usize;

    for item in read_dir {
        scanned += 1;
        if scanned > MAX_DISCOVERY_SCANNED {
            truncated = true;
            break;
        }
        checkpoint_work(context, scanned)?;
        let entry =
            item.map_err(|error| io_error(error, format!("reading directory {}", dir.display())))?;
        let os_name = entry.file_name();
        if !include_hidden && is_hidden_name(&os_name) {
            continue;
        }
        if let Some(expected_kind) = kind_filter {
            let file_type = entry.file_type().map_err(|error| {
                io_error(error, format!("inspecting {}", entry.path().display()))
            })?;
            if classify_entry_kind(file_type) != expected_kind.as_str() {
                continue;
            }
        }
        let name = utf8_entry_name(&os_name, &dir)?;
        let entry_path = entry.path();
        let path_text = result_path(&entry_path)?.to_owned();
        if max_entries == 0 {
            truncated = true;
            break;
        }
        if heap.len() == max_entries {
            if let Some(largest) = heap.peek() {
                if name.as_str() > largest.name.as_str()
                    || (name.as_str() == largest.name.as_str()
                        && path_text.as_str() >= largest.path.as_str())
                {
                    truncated = true;
                    continue;
                }
            }
        }
        let metadata = entry
            .metadata()
            .map_err(|error| io_error(error, format!("statting {}", entry_path.display())))?;
        let record = DiscoveryEntry {
            name,
            path: path_text,
            kind: classify_entry_kind(metadata.file_type()),
            size: metadata.len(),
            mtime_unix_ms: metadata.modified().ok().and_then(system_time_unix_ms),
            mode: file_mode(&metadata),
        };
        if heap.len() == max_entries {
            heap.pop();
            truncated = true;
        }
        heap.push(record);
    }

    context.checkpoint()?;
    let entries: Vec<Value> = heap
        .into_sorted_vec()
        .into_iter()
        .map(DiscoveryEntry::into_json)
        .collect();
    Ok(serde_json::json!({
        "entries": entries,
        "truncated": truncated,
    }))
}

/// `fs.find`: iterative deterministic recursive directory walk bounded by
/// `max_entries` (default 10,000, hard limit 100,000), `max_depth` (hard limit
/// 256), and a scan cap, observing cooperative cancellation checkpoints. When
/// `follow_symlinks` is true, symlinked directories are traversed with cycle
/// protection keyed by `(dev, ino)` on Unix or canonical path elsewhere.
pub(super) fn find(
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let root = resolve_path(required_string(args, "path")?, cwd);
    let _ = result_path(&root)?;
    let kind_filter = parse_discovery_kind(args)?;
    let name_glob = match args.get("name_glob") {
        None => None,
        Some(Value::String(pattern)) => Some(compile_name_glob(pattern)?),
        Some(_) => return Err(invalid("args.name_glob must be a string")),
    };
    let extension = parse_extension_filter(args)?;
    let max_depth = match args.get("max_depth") {
        None => MAX_FIND_DEPTH,
        Some(value) => value
            .as_u64()
            .map(|depth| depth.min(MAX_FIND_DEPTH as u64) as usize)
            .ok_or_else(|| invalid("args.max_depth must be a nonnegative integer"))?,
    };
    let min_size = parse_optional_u64(args, "min_size")?;
    let max_size = parse_optional_u64(args, "max_size")?;
    let newer_than_unix_ms = parse_optional_i64(args, "newer_than_unix_ms")?;
    let include_hidden = optional_bool(args, "include_hidden", false)?;
    let follow_symlinks = optional_bool(args, "follow_symlinks", false)?;
    let max_entries = parse_max_entries(args)?;

    context.checkpoint()?;
    let root_metadata = fs::metadata(&root)
        .map_err(|error| io_error(error, format!("inspecting {}", root.display())))?;
    if !root_metadata.is_dir() {
        return Err(invalid(format!(
            "path is not a directory: {}",
            root.display()
        )));
    }

    let mut visited = std::collections::HashSet::<DirId>::new();
    if follow_symlinks {
        visited.insert(dir_id(&root, &root_metadata)?);
    }

    let mut stack: Vec<(PathBuf, usize)> = Vec::new();
    if max_depth >= 1 {
        stack.push((root, 1));
    }
    let mut results: Vec<DiscoveryEntry> = Vec::with_capacity(max_entries.min(1024));
    let mut name_chars: Vec<char> = Vec::new();
    let mut truncated = false;
    let mut scanned = 0usize;

    'walk: while let Some((dir, depth)) = stack.pop() {
        context.checkpoint()?;
        let read_dir = match fs::read_dir(&dir) {
            Ok(read_dir) => read_dir,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                continue;
            }
            Err(error) => {
                return Err(io_error(
                    error,
                    format!("reading directory {}", dir.display()),
                ));
            }
        };

        let mut os_names = Vec::new();
        for item in read_dir {
            scanned += 1;
            if scanned > MAX_DISCOVERY_SCANNED {
                truncated = true;
                break 'walk;
            }
            checkpoint_work(context, scanned)?;
            let entry = item
                .map_err(|error| io_error(error, format!("reading directory {}", dir.display())))?;
            let os_name = entry.file_name();
            if !include_hidden && is_hidden_name(&os_name) {
                continue;
            }
            os_names.push(os_name);
        }
        os_names.sort_unstable();

        let mut child_dirs: Vec<(PathBuf, usize)> = Vec::new();
        for os_name in os_names {
            checkpoint_work(context, scanned)?;
            let entry_path = dir.join(&os_name);
            let metadata = if follow_symlinks {
                match fs::metadata(&entry_path) {
                    Ok(metadata) => metadata,
                    Err(error) if is_symlink_loop_or_missing(&error) => {
                        match fs::symlink_metadata(&entry_path) {
                            Ok(metadata) => metadata,
                            Err(inner)
                                if matches!(
                                    inner.kind(),
                                    std::io::ErrorKind::NotFound
                                        | std::io::ErrorKind::NotADirectory
                                ) =>
                            {
                                continue;
                            }
                            Err(inner) => {
                                return Err(io_error(
                                    inner,
                                    format!("statting {}", entry_path.display()),
                                ));
                            }
                        }
                    }
                    Err(error) => {
                        return Err(io_error(
                            error,
                            format!("statting {}", entry_path.display()),
                        ));
                    }
                }
            } else {
                match fs::symlink_metadata(&entry_path) {
                    Ok(metadata) => metadata,
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                        ) =>
                    {
                        continue;
                    }
                    Err(error) => {
                        return Err(io_error(
                            error,
                            format!("statting {}", entry_path.display()),
                        ));
                    }
                }
            };

            let file_type = metadata.file_type();
            let kind = classify_entry_kind(file_type);
            let is_dir = file_type.is_dir();

            if is_dir && depth < max_depth {
                let should_descend = if follow_symlinks {
                    visited.insert(dir_id(&entry_path, &metadata)?)
                } else {
                    true
                };
                if should_descend {
                    child_dirs.push((entry_path.clone(), depth + 1));
                }
            }

            if let Some(expected_kind) = kind_filter {
                if kind != expected_kind.as_str() {
                    continue;
                }
            }

            let name = utf8_entry_name(&os_name, &dir)?;
            if let Some(tokens) = name_glob.as_deref() {
                name_chars.clear();
                name_chars.extend(name.chars());
                if !name_glob_matches(tokens, &name_chars) {
                    continue;
                }
            }
            if let Some(expected_ext) = extension.as_deref() {
                let actual_ext = Path::new(&name).extension().and_then(|ext| ext.to_str());
                if actual_ext != Some(expected_ext) {
                    continue;
                }
            }

            let size = metadata.len();
            if min_size.is_some_and(|min| size < min) || max_size.is_some_and(|max| size > max) {
                continue;
            }
            let mtime_unix_ms = metadata.modified().ok().and_then(system_time_unix_ms);
            if let Some(threshold) = newer_than_unix_ms {
                if !mtime_unix_ms.is_some_and(|mtime| mtime > threshold) {
                    continue;
                }
            }

            if results.len() >= max_entries {
                truncated = true;
                break 'walk;
            }
            let path_text = result_path(&entry_path)?.to_owned();
            results.push(DiscoveryEntry {
                name,
                path: path_text,
                kind,
                size,
                mtime_unix_ms,
                mode: file_mode(&metadata),
            });
        }

        for child in child_dirs.into_iter().rev() {
            stack.push(child);
        }
    }

    context.checkpoint()?;
    results.sort_unstable_by(|left, right| left.path.cmp(&right.path));
    let entries: Vec<Value> = results.into_iter().map(DiscoveryEntry::into_json).collect();
    Ok(serde_json::json!({
        "entries": entries,
        "truncated": truncated,
    }))
}

/// Windows read-only attribute; `None` on other platforms, where `mode` is the
/// meaningful permission report.
#[cfg(windows)]
fn read_only_flag(metadata: &fs::Metadata) -> Option<bool> {
    Some(metadata.permissions().readonly())
}

#[cfg(not(windows))]
fn read_only_flag(metadata: &fs::Metadata) -> Option<bool> {
    let _ = metadata;
    None
}

/// Modification time as signed nanoseconds since the Unix epoch. Times before
/// the epoch are negative. `None` when the platform reports no time or the
/// value does not fit in 64 bits.
fn modified_ns(metadata: &fs::Metadata) -> Option<i64> {
    let modified = metadata.modified().ok()?;
    match modified.duration_since(std::time::UNIX_EPOCH) {
        Ok(after) => i64::try_from(after.as_nanos()).ok(),
        Err(before) => i64::try_from(before.duration().as_nanos())
            .ok()
            .map(|nanos| -nanos),
    }
}

/// `fs.realpath`: the canonical form of an existing `path`, with every symbolic
/// link resolved. An absent path is refused with the `not_found` absence error
/// rather than answered, because it has no canonical name.
pub(super) fn realpath(
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let path = resolve_path(required_string(args, "path")?, cwd);
    context.checkpoint()?;
    let resolved = fs::canonicalize(&path)
        .map_err(|error| io_error(error, format!("resolving {}", path.display())))?;
    let resolved = strip_verbatim(resolved);
    Ok(serde_json::json!({
        "realpath": result_path(&resolved)?,
    }))
}

/// `fs.copy`: copy one regular file from `from` to `to`. Safe defaults:
/// a source that is a symbolic link is refused unless `follow` is true, and
/// the source must otherwise be a regular file. An existing destination is
/// refused unless `overwrite` is true; a destination that is a directory or a
/// symbolic link is always refused; source and destination naming the same
/// file are refused before the destination is opened for writing.
///
/// Without `overwrite` the destination is created with create-new semantics,
/// so a file that appears in the meantime is never clobbered. A reader may see
/// the partial file until the copy finishes, and a failed copy removes what it
/// created. With `overwrite` the bytes go to a temporary sibling that is synced
/// and then renamed over the destination, so a reader never sees a partial file
/// and a failed copy leaves the old destination intact. The copy streams in
/// chunks with a budget check between them. On Unix the source's permission
/// bits are applied to the new file, never its setuid, setgid or sticky bits.
/// The destination lock and the path checks are those `fs.write_atomic` uses.
/// The result is `{from, to, bytes_copied, replaced}`.
pub(super) fn copy(
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let from = resolve_path(required_string(args, "from")?, cwd);
    let to = resolve_path(required_string(args, "to")?, cwd);
    let _ = result_path(&from)?;
    let _ = result_path(&to)?;
    let follow = optional_bool(args, "follow", false)?;
    let overwrite = optional_bool(args, "overwrite", false)?;
    // Refuse before the destination lock file is opened, since that lock file
    // is created beside the destination. The check is repeated under the lock.
    copy_preflight(&from, &to, follow, overwrite, context)?;
    let lock_path = lock_path(args, &to, cwd)?;
    validate_lock_path(&lock_path, &to)?;
    let lock_timeout = lock_timeout(args)?;

    with_path_lock(&lock_path, lock_timeout, context, || {
        copy_locked(&from, &to, follow, overwrite, context)
    })
}

/// Every refusal `fs.copy` makes before it writes. It runs before the
/// destination lock is taken and again under the lock, so a change in between
/// is still refused. Returns the canonical source path and whether a
/// destination exists.
fn copy_preflight(
    from: &Path,
    to: &Path,
    follow: bool,
    overwrite: bool,
    context: &ExecutionContext<'_>,
) -> Result<(PathBuf, bool), AppletError> {
    context.checkpoint()?;
    let link = fs::symlink_metadata(from)
        .map_err(|error| io_error(error, format!("checking {}", from.display())))?;
    if link.file_type().is_symlink() && !follow {
        return Err(invalid(format!(
            "refusing to copy symbolic link {} without follow",
            from.display()
        )));
    }
    context.checkpoint()?;
    let open_path = fs::canonicalize(from)
        .map_err(|error| io_error(error, format!("resolving {}", from.display())))?;
    let metadata = fs::metadata(&open_path)
        .map_err(|error| io_error(error, format!("checking {}", from.display())))?;
    if !metadata.is_file() {
        return Err(invalid(format!(
            "source is not a regular file: {}",
            from.display()
        )));
    }
    context.checkpoint()?;
    let destination = match fs::symlink_metadata(to) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(io_error(error, format!("checking {}", to.display()))),
    };
    if let Some(existing) = destination.as_ref() {
        if existing.file_type().is_symlink() {
            return Err(invalid(format!(
                "refusing to write through symbolic link {}",
                to.display()
            )));
        }
        if existing.is_dir() {
            return Err(invalid(format!(
                "destination is a directory: {}",
                to.display()
            )));
        }
        if same_file(&open_path, &metadata, to, existing)? {
            return Err(invalid(format!(
                "source and destination are the same file: {}",
                to.display()
            )));
        }
        if !overwrite {
            return Err(failed(
                "conflict",
                format!("destination already exists: {}", to.display()),
            ));
        }
    }
    Ok((open_path, destination.is_some()))
}

/// Whether two existing paths name one file. On Unix this compares device and
/// inode. Elsewhere the standard library has no stable file identity, so the
/// canonical paths are compared instead; a hard link to the source is not
/// detected there.
fn same_file(
    source: &Path,
    source_metadata: &fs::Metadata,
    destination: &Path,
    destination_metadata: &fs::Metadata,
) -> Result<bool, AppletError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = (source, destination);
        Ok(source_metadata.dev() == destination_metadata.dev()
            && source_metadata.ino() == destination_metadata.ino())
    }
    #[cfg(not(unix))]
    {
        let _ = (source_metadata, destination_metadata);
        let resolved = fs::canonicalize(destination)
            .map_err(|error| io_error(error, format!("resolving {}", destination.display())))?;
        Ok(resolved == source)
    }
}

/// The copy itself, run while the destination lock is held.
fn copy_locked(
    from: &Path,
    to: &Path,
    follow: bool,
    overwrite: bool,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let (open_path, replaced) = copy_preflight(from, to, follow, overwrite, context)?;
    let mut source_file = super::open_regular_input(&open_path, from, true, context)?;
    let opened = source_file
        .metadata()
        .map_err(|error| io_error(error, format!("checking {}", from.display())))?;
    // Keep only the permission bits: setuid, setgid and sticky are never copied.
    let mode = file_mode(&opened).map(|mode| mode & 0o777);

    let parent = to
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = to
        .file_name()
        .ok_or_else(|| invalid(format!("path has no file name: {}", to.display())))?;
    let (staged_path, mut staged) = if overwrite {
        create_temp(parent, file_name)?
    } else {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(to).map_err(|error| {
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                failed(
                    "conflict",
                    format!("destination appeared before the copy: {}", to.display()),
                )
            } else {
                io_error(error, format!("creating {}", to.display()))
            }
        })?;
        (to.to_path_buf(), file)
    };
    // Removes the staged file on any early return. It is disarmed only once
    // the staged file has become the destination.
    let mut cleanup = TempCleanup(Some(staged_path.clone()));

    let copied = copy_chunked(&mut source_file, &mut staged, &staged_path, context)?;
    if copied != opened.len() {
        return Err(failed(
            "conflict",
            format!("source changed while copying: {}", from.display()),
        ));
    }
    if let Some(mode) = mode {
        set_mode(&staged, mode).map_err(|error| {
            io_error(
                error,
                format!("setting permissions on {}", staged_path.display()),
            )
        })?;
    }
    context.checkpoint()?;
    staged.sync_all().map_err(|error| {
        io_error(
            error,
            format!("syncing temporary file {}", staged_path.display()),
        )
    })?;
    drop(staged);

    if overwrite {
        // Recheck the destination immediately before the rename.
        copy_preflight(from, to, follow, overwrite, context)?;
        context.checkpoint()?;
        crate::platform::replace_file(&staged_path, to).map_err(|error| {
            if error.published {
                failed(
                    "uncertain_effect",
                    format!(
                        "copy to {} was published but its directory entry may not be on disk: {}",
                        to.display(),
                        error.error
                    ),
                )
            } else {
                failed(
                    "uncertain_effect",
                    format!(
                        "could not confirm copy to {}: {}",
                        to.display(),
                        error.error
                    ),
                )
            }
        })?;
    }
    cleanup.0 = None;
    context.checkpoint()?;
    sync_directory(parent).map_err(|error| {
        failed(
            "uncertain_effect",
            format!(
                "copy to {} completed but syncing its parent failed: {error}",
                to.display()
            ),
        )
    })?;
    Ok(serde_json::json!({
        "from": result_path(from)?,
        "to": result_path(to)?,
        "bytes_copied": copied,
        "replaced": replaced,
    }))
}

/// `fs.move`: move one regular file from `from` to `to`. The source and
/// destination rules are those of `fs.copy`, except that a symbolic-link source
/// is always refused: this slice moves no links, so neither the link nor its
/// target is moved, and `follow` is not accepted.
///
/// Within one filesystem the move is a single rename. With `overwrite` it is
/// `std::fs::rename`, which replaces the destination in one step. Without it,
/// the destination is created by a hard link, which fails if the destination
/// exists, and the source name is then removed. That is race-free against a
/// file that appears after the preflight, and it needs hard-link support
/// (Unix and NTFS). Across filesystems the rename fails with a cross-device
/// error and the file is copied instead (see `move_by_copy`).
///
/// The result is `{from, to, bytes, replaced, method}`, where `method` is
/// `"rename"` or `"copy"`. A failure before the source is removed leaves the
/// source untouched. A failed source removal after the destination is in place
/// is `uncertain_effect`, because both files then exist.
pub(super) fn move_file(
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let from = resolve_path(required_string(args, "from")?, cwd);
    let to = resolve_path(required_string(args, "to")?, cwd);
    let _ = result_path(&from)?;
    let _ = result_path(&to)?;
    let overwrite = optional_bool(args, "overwrite", false)?;
    // A missing source is left to the preflight, which reports it as absent.
    if let Ok(link) = fs::symlink_metadata(&from) {
        if link.file_type().is_symlink() {
            return Err(invalid(format!(
                "refusing to move symbolic link {}: fs.move moves regular files only",
                from.display()
            )));
        }
    }
    // Refuse before the destination lock file is opened, since that lock file
    // is created beside the destination. The check is repeated under the lock.
    copy_preflight(&from, &to, false, overwrite, context)?;
    let lock_path = lock_path(args, &to, cwd)?;
    validate_lock_path(&lock_path, &to)?;
    let lock_timeout = lock_timeout(args)?;

    with_path_lock(&lock_path, lock_timeout, context, || {
        move_locked(&from, &to, overwrite, &SystemSteps, context)
    })
}

/// The filesystem steps `fs.move` takes. `SystemSteps` performs them for real;
/// tests substitute an implementation that fails one step, which is how the
/// cross-device fallback is exercised without a second filesystem.
trait MoveSteps {
    /// Rename `from` over `to`, replacing `to` if it exists.
    fn rename_over(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        fs::rename(from, to)
    }
    /// Make `to` name the file `from` names. Fails with `AlreadyExists` when
    /// `to` exists.
    fn link_new(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        fs::hard_link(from, to)
    }
    /// Remove the source name once the destination has been verified.
    fn unlink_source(&self, path: &Path) -> std::io::Result<()> {
        fs::remove_file(path)
    }
    /// Stream the source bytes into the staged temporary file.
    fn copy_bytes(
        &self,
        source: &mut File,
        destination: &mut File,
        destination_path: &Path,
        context: &ExecutionContext<'_>,
    ) -> Result<u64, AppletError> {
        copy_chunked(source, destination, destination_path, context)
    }
}

struct SystemSteps;

impl MoveSteps for SystemSteps {}

/// The move itself, run while the destination lock is held.
fn move_locked(
    from: &Path,
    to: &Path,
    overwrite: bool,
    steps: &dyn MoveSteps,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let (open_path, replaced) = copy_preflight(from, to, false, overwrite, context)?;
    let bytes = fs::metadata(&open_path)
        .map_err(|error| io_error(error, format!("checking {}", from.display())))?
        .len();
    context.checkpoint()?;
    let placed = if overwrite {
        steps.rename_over(&open_path, to)
    } else {
        steps.link_new(&open_path, to)
    };
    match placed {
        Ok(()) => {
            if !overwrite {
                steps
                    .unlink_source(&open_path)
                    .map_err(|error| both_exist(from, to, error))?;
            }
            sync_move_parents(from, to)?;
            move_record(from, to, bytes, replaced, "rename")
        }
        Err(error) if is_cross_device(&error) => {
            move_by_copy(from, &open_path, to, overwrite, replaced, steps, context)
        }
        Err(error) => Err(place_error(error, to)),
    }
}

/// The cross-device fallback. The bytes go to a temporary sibling of `to`,
/// which is synced and placed at `to` under the same no-clobber rule as the
/// rename path. The destination is then read back and its size and SHA-256
/// compared with the source, and only after that is the source name removed.
/// Any failure before the removal leaves the source untouched and removes the
/// unverified destination. With `overwrite`, that removal also discards the
/// previous destination, which the rename replaced: it is not restored.
fn move_by_copy(
    from: &Path,
    open_path: &Path,
    to: &Path,
    overwrite: bool,
    replaced: bool,
    steps: &dyn MoveSteps,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let mut source = super::open_regular_input(open_path, from, true, context)?;
    let opened = source
        .metadata()
        .map_err(|error| io_error(error, format!("checking {}", from.display())))?;
    // As in copy, only the permission bits are carried over.
    let mode = file_mode(&opened).map(|mode| mode & 0o777);
    let file_name = to
        .file_name()
        .ok_or_else(|| invalid(format!("path has no file name: {}", to.display())))?;
    let (temp_path, mut temp) = create_temp(parent_dir(to), file_name)?;
    // Removes the temporary name on every early return. It is disarmed after an
    // overwrite rename, which consumes the name.
    let mut cleanup = TempCleanup(Some(temp_path.clone()));
    let copied = steps.copy_bytes(&mut source, &mut temp, &temp_path, context)?;
    if copied != opened.len() {
        return Err(failed(
            "conflict",
            format!("source changed while copying: {}", from.display()),
        ));
    }
    if let Some(mode) = mode {
        set_mode(&temp, mode).map_err(|error| {
            io_error(
                error,
                format!("setting permissions on {}", temp_path.display()),
            )
        })?;
    }
    context.checkpoint()?;
    temp.sync_all().map_err(|error| {
        io_error(
            error,
            format!("syncing temporary file {}", temp_path.display()),
        )
    })?;
    drop(temp);

    // Digest the source from its start, so the destination is compared with the
    // bytes it is supposed to hold, not with the copy's own count.
    source
        .seek(SeekFrom::Start(0))
        .map_err(|error| io_error(error, format!("rewinding {}", from.display())))?;
    let (source_len, source_digest) = stream_digest(&mut source, context)?;
    if source_len != copied {
        return Err(failed(
            "conflict",
            format!("source changed while copying: {}", from.display()),
        ));
    }

    context.checkpoint()?;
    let placed = if overwrite {
        steps.rename_over(&temp_path, to)
    } else {
        steps.link_new(&temp_path, to)
    };
    placed.map_err(|error| place_error(error, to))?;
    if overwrite {
        cleanup.0 = None;
    }

    let verified = super::open_regular_input(to, to, true, context)
        .and_then(|mut placed| stream_digest(&mut placed, context));
    let reason = match verified {
        Ok((len, digest)) if len == copied && digest == source_digest => None,
        Ok(_) => Some(failed(
            "io_error",
            format!(
                "copy to {} does not match the source; the source is untouched",
                to.display()
            ),
        )),
        Err(error) => Some(error),
    };
    if let Some(reason) = reason {
        return Err(discard_unverified(to, reason));
    }

    steps
        .unlink_source(open_path)
        .map_err(|error| both_exist(from, to, error))?;
    sync_move_parents(from, to)?;
    move_record(from, to, copied, replaced, "copy")
}

/// Remove a destination that failed verification. If the removal also fails,
/// the unverified file may remain, and that is reported as such.
fn discard_unverified(to: &Path, reason: AppletError) -> AppletError {
    match fs::remove_file(to) {
        Ok(()) => reason,
        Err(error) => failed(
            "uncertain_effect",
            format!(
                "{reason}; removing {} also failed, so the unverified file may remain: {error}",
                to.display()
            ),
        ),
    }
}

/// Whether a rename or hard link failed because its two paths are on different
/// filesystems: by the stable `CrossesDevices` kind, or by the OS code.
fn is_cross_device(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::CrossesDevices
        || error.raw_os_error() == Some(CROSS_DEVICE_OS_CODE)
}

#[cfg(unix)]
const CROSS_DEVICE_OS_CODE: i32 = libc::EXDEV;
/// `ERROR_NOT_SAME_DEVICE`.
#[cfg(windows)]
const CROSS_DEVICE_OS_CODE: i32 = 17;
#[cfg(not(any(unix, windows)))]
const CROSS_DEVICE_OS_CODE: i32 = -1;

/// Size and SHA-256 of everything `reader` yields, read in chunks with a budget
/// check between them.
fn stream_digest<R: Read>(
    reader: &mut R,
    context: &ExecutionContext<'_>,
) -> Result<(u64, String), AppletError> {
    let mut hasher = Sha256::new();
    let mut chunk = vec![0u8; IO_CHUNK_BYTES];
    let mut total = 0u64;
    let mut work = 0usize;
    loop {
        context.checkpoint()?;
        let read = reader
            .read(&mut chunk)
            .map_err(|error| io_error(error, "reading file for digest"))?;
        if read == 0 {
            break;
        }
        let data = chunk
            .get(..read)
            .ok_or_else(|| failed("io_error", "read reported more bytes than the buffer holds"))?;
        hasher.update(data);
        total = total.saturating_add(read as u64);
        work += 1;
        checkpoint_work(context, work)?;
    }
    Ok((total, to_hex(hasher.finalize().as_slice())))
}

/// The directory that holds `path`, `.` for a bare name.
fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

/// Map a failed placement at `to`. An existing `to` is a conflict, as in copy.
fn place_error(error: std::io::Error, to: &Path) -> AppletError {
    if error.kind() == std::io::ErrorKind::AlreadyExists {
        failed(
            "conflict",
            format!("destination appeared before the move: {}", to.display()),
        )
    } else {
        io_error(error, format!("placing {}", to.display()))
    }
}

fn both_exist(from: &Path, to: &Path, error: std::io::Error) -> AppletError {
    failed(
        "uncertain_effect",
        format!(
            "moved to {} but removing {} failed, so both files exist: {error}",
            to.display(),
            from.display()
        ),
    )
}

/// Sync the directories holding both paths, so the entry changes are asked to
/// reach the disk. A failure after the move is `uncertain_effect`.
fn sync_move_parents(from: &Path, to: &Path) -> Result<(), AppletError> {
    for parent in [parent_dir(from), parent_dir(to)] {
        sync_directory(parent).map_err(|error| {
            failed(
                "uncertain_effect",
                format!(
                    "move of {} to {} completed but syncing {} failed: {error}",
                    from.display(),
                    to.display(),
                    parent.display()
                ),
            )
        })?;
    }
    Ok(())
}

fn move_record(
    from: &Path,
    to: &Path,
    bytes: u64,
    replaced: bool,
    method: &str,
) -> Result<Value, AppletError> {
    Ok(serde_json::json!({
        "from": result_path(from)?,
        "to": result_path(to)?,
        "bytes": bytes,
        "replaced": replaced,
        "method": method,
    }))
}

/// Stream `source` into `destination` in `IO_CHUNK_BYTES` pieces, checking the
/// execution budget before each read. Returns the number of bytes written.
fn copy_chunked<R: Read, W: Write>(
    source: &mut R,
    destination: &mut W,
    destination_path: &Path,
    context: &ExecutionContext<'_>,
) -> Result<u64, AppletError> {
    let mut chunk = vec![0u8; IO_CHUNK_BYTES];
    let mut copied = 0u64;
    let mut work = 0usize;
    loop {
        context.checkpoint()?;
        let read = source
            .read(&mut chunk)
            .map_err(|error| io_error(error, "reading source file"))?;
        if read == 0 {
            break;
        }
        let data = chunk
            .get(..read)
            .ok_or_else(|| failed("io_error", "read reported more bytes than the buffer holds"))?;
        destination.write_all(data).map_err(|error| {
            io_error(
                error,
                format!("writing temporary file {}", destination_path.display()),
            )
        })?;
        copied = copied.saturating_add(read as u64);
        work += 1;
        checkpoint_work(context, work)?;
    }
    Ok(copied)
}

pub(crate) struct PathLock {
    // The OS lock remains held until this file descriptor is dropped.
    _file: File,
}

pub(crate) fn acquire_path_lock(
    lock_path: &Path,
    timeout: Duration,
    context: &ExecutionContext<'_>,
) -> Result<PathLock, AppletError> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Nonblocking so a FIFO planted at the lock path cannot hang the
        // open; the regular-file check below then refuses it.
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    let file = options
        .open(lock_path)
        .map_err(|error| io_error(error, format!("opening lock {}", lock_path.display())))?;
    let metadata = file
        .metadata()
        .map_err(|error| io_error(error, format!("checking lock {}", lock_path.display())))?;
    if !metadata.is_file() {
        return Err(invalid(format!(
            "lock path is not a regular file: {}",
            lock_path.display()
        )));
    }
    let started = Instant::now();
    loop {
        // Check the budget before each attempt so a cancelled or expired
        // caller preempts the wait instead of sleeping through it. This
        // returns the caller's cancellation or deadline error, never a
        // retried or converted lock result.
        context.checkpoint()?;
        match file.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(io_error(error, format!("locking {}", lock_path.display())));
            }
            Err(std::fs::TryLockError::WouldBlock) if started.elapsed() >= timeout => {
                // Re-check the budget so a wait that outlived its deadline
                // reports the deadline instead of a plain lock timeout.
                context.checkpoint()?;
                return Err(failed(
                    "lock_timeout",
                    format!("timed out waiting for lock {}", lock_path.display()),
                ));
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                std::thread::sleep(
                    LOCK_POLL_INTERVAL.min(timeout.saturating_sub(started.elapsed())),
                );
            }
        }
    }
    Ok(PathLock { _file: file })
}

pub(super) fn with_path_lock<T>(
    lock_path: &Path,
    timeout: Duration,
    context: &ExecutionContext<'_>,
    action: impl FnOnce() -> Result<T, AppletError>,
) -> Result<T, AppletError> {
    // Keep this descriptor alive through the operation. The stable lock file
    // is intentionally retained: unlinking it could split concurrent lockers
    // across different inodes.
    let _guard = acquire_path_lock(lock_path, timeout, context)?;
    action()
}

/// Replace one path while the caller holds a stable advisory lock for it.
/// `path` must already be resolved against the workflow working directory.
pub(crate) fn atomic_replace_locked(
    path: &Path,
    content: &[u8],
    expected_hash: &str,
    symlink_policy: &str,
    permissions_policy: &str,
    mode: Option<u32>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    if content.len() > MAX_FILE_BYTES {
        return Err(invalid(format!(
            "file content exceeds the {MAX_FILE_BYTES}-byte limit"
        )));
    }
    write_atomic_locked(
        path,
        content,
        expected_hash,
        parse_symlink_policy_value(symlink_policy)?,
        parse_permission_policy_value(permissions_policy, mode)?,
        context,
    )
}

fn write_atomic_locked(
    path: &Path,
    content: &[u8],
    expected_hash: &str,
    symlink_policy: SymlinkPolicy,
    permission_policy: PermissionPolicy,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let _ = result_path(path)?;
    if symlink_policy == SymlinkPolicy::Reject {
        match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(invalid(format!(
                    "refusing to write through symlink {}",
                    path.display()
                )));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_error(error, format!("checking {}", path.display()))),
        }
    }
    let initial_broken_link = broken_symlink(path)?;
    if symlink_policy == SymlinkPolicy::Preserve && initial_broken_link.is_some() {
        return Err(super::absence(
            "not_found",
            format!("symlink target does not exist: {}", path.display()),
        ));
    }
    context.checkpoint()?;
    let initial = match inspect(path, context) {
        Ok(initial) => initial,
        Err(error)
            if symlink_policy == SymlinkPolicy::Replace
                && initial_broken_link.is_some()
                && error.kind == super::AppletErrorKind::Absence =>
        {
            None
        }
        Err(error) => return Err(error),
    };
    match (&initial, expected_hash) {
        (None, "missing") => {}
        (None, _) => {
            return Err(failed(
                "conflict",
                format!(
                    "expected file content at {} but the file is missing",
                    path.display()
                ),
            ));
        }
        (Some(_), "missing") => {
            return Err(failed(
                "conflict",
                format!("expected {} to be missing", path.display()),
            ));
        }
        (Some(state), expected) if state.content_hash != expected => {
            return Err(failed(
                "conflict",
                format!("content changed since it was read: {}", path.display()),
            ));
        }
        (Some(_), _) => {}
    }

    if matches!(permission_policy, PermissionPolicy::Preserve) {
        if let Some(unchanged) = initial.as_ref().filter(|state| state.content == content) {
            return Ok(serde_json::json!({
                "path": result_path(path)?,
                "content_hash": unchanged.content_hash,
                "snapshot": unchanged.snapshot,
                "changed": false,
            }));
        }
    }

    let target = if symlink_policy == SymlinkPolicy::Preserve {
        initial
            .as_ref()
            .filter(|state| state.symlink.is_some())
            .map(|state| state.resolved_path.clone())
            .unwrap_or_else(|| path.to_path_buf())
    } else {
        path.to_path_buf()
    };
    let parent = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = target
        .file_name()
        .ok_or_else(|| invalid(format!("path has no file name: {}", target.display())))?;

    let mode = match permission_policy {
        PermissionPolicy::Private => Some(0o600),
        PermissionPolicy::Exact(mode) => Some(mode),
        PermissionPolicy::Preserve => initial
            .as_ref()
            .and_then(|state| state.mode)
            .or(Some(0o600)),
    };
    let (temp_path, mut temp_file) = create_temp(parent, file_name)?;
    let mut cleanup = TempCleanup(Some(temp_path.clone()));
    write_chunked(&mut temp_file, content, &temp_path, context)?;
    if let Some(mode) = mode {
        set_mode(&temp_file, mode).map_err(|error| {
            io_error(
                error,
                format!("setting permissions on {}", temp_path.display()),
            )
        })?;
    }
    // Each single sync, link-metadata, or rename call below can still block
    // inside the operating system; only the slices between calls are
    // interruptible. Error codes are unchanged: rename and parent-sync
    // failures keep reporting `uncertain_effect`.
    context.checkpoint()?;
    temp_file.sync_all().map_err(|error| {
        io_error(
            error,
            format!("syncing temporary file {}", temp_path.display()),
        )
    })?;
    drop(temp_file);

    context.checkpoint()?;
    let current_broken_link = broken_symlink(path)?;
    context.checkpoint()?;
    let current = match inspect(path, context) {
        Ok(current) => current,
        Err(error)
            if symlink_policy == SymlinkPolicy::Replace
                && current_broken_link.is_some()
                && error.kind == super::AppletErrorKind::Absence =>
        {
            None
        }
        Err(error) => return Err(error),
    };
    if current.as_ref().map(|state| state.snapshot.as_str())
        != initial.as_ref().map(|state| state.snapshot.as_str())
        || !same_broken_symlink(initial_broken_link.as_ref(), current_broken_link.as_ref())
    {
        return Err(failed(
            "conflict",
            format!(
                "file changed while preparing atomic write: {}",
                path.display()
            ),
        ));
    }
    if symlink_policy == SymlinkPolicy::Reject
        && fs::symlink_metadata(path)
            .map(|metadata| metadata.file_type().is_symlink())
            .unwrap_or(false)
    {
        return Err(failed(
            "conflict",
            format!(
                "path became a symlink while preparing write: {}",
                path.display()
            ),
        ));
    }
    if symlink_policy == SymlinkPolicy::Preserve {
        let target_now = current.as_ref().map(|state| &state.resolved_path);
        if initial
            .as_ref()
            .and_then(|state| state.symlink.as_ref())
            .is_some()
            && target_now != Some(&target)
        {
            return Err(failed(
                "conflict",
                format!(
                    "symlink target changed while preparing write: {}",
                    path.display()
                ),
            ));
        }
    }

    context.checkpoint()?;
    // On Windows this also asks the OS to persist the rename entry; on Unix
    // it is a plain rename and the parent flush below provides durability.
    crate::platform::replace_file(&temp_path, &target).map_err(|error| {
        if error.published {
            // The temporary is gone: the rename succeeded and only the
            // durability flush failed. The replacement must be treated as
            // possibly live instead of re-run.
            failed(
                "uncertain_effect",
                format!(
                    "replacement of {} was published but its directory entry may not be on disk: {}",
                    target.display(),
                    error.error
                ),
            )
        } else {
            failed(
                "uncertain_effect",
                format!(
                    "could not confirm replacement of {}: {}",
                    target.display(),
                    error.error
                ),
            )
        }
    })?;
    cleanup.0 = None;
    context.checkpoint()?;
    sync_directory(parent).map_err(|error| {
        failed(
            "uncertain_effect",
            format!(
                "replacement occurred but syncing its parent failed for {}: {error}",
                target.display()
            ),
        )
    })?;
    context.checkpoint()?;

    // Report the same path view that callers used to read the snapshot. In
    // particular, `preserve` must keep reporting the original symlink rather
    // than only the canonical target we atomically replaced.
    context.checkpoint()?;
    let written = inspect(path, context)
        .map_err(|error| {
            failed(
                "uncertain_effect",
                format!(
                    "replacement occurred but verification failed for {}: {error}",
                    path.display()
                ),
            )
        })?
        .ok_or_else(|| {
            failed(
                "uncertain_effect",
                format!(
                    "replacement occurred but the file is missing: {}",
                    path.display()
                ),
            )
        })?;
    Ok(serde_json::json!({
        "path": result_path(path)?,
        "content_hash": written.content_hash,
        "snapshot": written.snapshot,
        "changed": true,
    }))
}

pub(crate) fn write_jsonc_update(
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
    updated: impl FnOnce(&str) -> Result<Option<String>, AppletError>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let path = resolve_path(required_string(args, "path")?, cwd);
    let _ = result_path(&path)?;
    let expected_hash = required_string(args, "expected_content_hash")?;
    let symlink_policy = parse_symlink_policy(args)?;
    let permission_policy = parse_permission_policy(args)?;
    let lock_path = lock_path(args, &path, cwd)?;
    validate_lock_path(&lock_path, &path)?;
    let lock_timeout = lock_timeout(args)?;
    with_path_lock(&lock_path, lock_timeout, context, || {
        let initial = inspect(&path, context)?.ok_or_else(|| {
            super::absence(
                "not_found",
                format!("file does not exist: {}", path.display()),
            )
        })?;
        if initial.content_hash != expected_hash {
            return Err(failed(
                "conflict",
                format!("content changed since it was read: {}", path.display()),
            ));
        }
        let original = String::from_utf8(initial.content.clone())
            .map_err(|error| invalid(format!("JSONC file is not UTF-8: {error}")))?;
        let Some(updated) = updated(&original)? else {
            context.checkpoint()?;
            let current = inspect(&path, context)?.ok_or_else(|| {
                failed(
                    "conflict",
                    format!("file disappeared during JSONC update: {}", path.display()),
                )
            })?;
            if current.snapshot != initial.snapshot {
                return Err(failed(
                    "conflict",
                    format!("file changed during JSONC update: {}", path.display()),
                ));
            }
            return Ok(serde_json::json!({
                "path": result_path(&path)?,
                "content_hash": initial.content_hash,
                "snapshot": initial.snapshot,
                "changed": false,
            }));
        };
        write_atomic_locked(
            &path,
            updated.as_bytes(),
            expected_hash,
            symlink_policy,
            permission_policy,
            context,
        )
    })
}

pub(crate) fn resolve_path(path: &str, cwd: &Path) -> PathBuf {
    let path = Path::new(path);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

/// The exact text to return for a filesystem result path. Callers feed a
/// returned path into later operations, and a lossy rendering of a
/// non-UTF-8 path (for example a relative path joined to a non-UTF-8
/// working directory) can name a different existing file. Refuse such a
/// path before any mutation instead of returning a misleading result.
fn result_path(path: &Path) -> Result<&str, AppletError> {
    path.to_str().ok_or_else(|| {
        invalid(format!(
            "path is not valid UTF-8 and cannot be returned losslessly; refusing to operate so the result path cannot name a different file (use a UTF-8 working directory or an absolute UTF-8 path): {}",
            path.display()
        ))
    })
}

fn broken_symlink(path: &Path) -> Result<Option<BrokenSymlink>, AppletError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => metadata,
        Ok(_) => return Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io_error(error, format!("checking {}", path.display()))),
    };
    match fs::canonicalize(path) {
        Ok(_) => Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let target = fs::read_link(path)
                .map_err(|error| io_error(error, format!("reading symlink {}", path.display())))?;
            Ok(Some(BrokenSymlink { metadata, target }))
        }
        Err(error) => Err(io_error(
            error,
            format!("resolving symlink {}", path.display()),
        )),
    }
}

fn same_broken_symlink(left: Option<&BrokenSymlink>, right: Option<&BrokenSymlink>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => {
            same_metadata(&left.metadata, &right.metadata) && left.target == right.target
        }
        (None, None) => true,
        _ => false,
    }
}

fn parse_symlink_policy(args: &Map<String, Value>) -> Result<SymlinkPolicy, AppletError> {
    parse_symlink_policy_value(required_string(args, "symlink_policy")?)
}

fn parse_symlink_policy_value(value: &str) -> Result<SymlinkPolicy, AppletError> {
    match value {
        "preserve" => Ok(SymlinkPolicy::Preserve),
        "reject" => Ok(SymlinkPolicy::Reject),
        "replace" => Ok(SymlinkPolicy::Replace),
        other => Err(invalid(format!(
            "args.symlink_policy must be preserve, reject, or replace; received {other:?}"
        ))),
    }
}

fn parse_permission_policy(args: &Map<String, Value>) -> Result<PermissionPolicy, AppletError> {
    let mode = args
        .get("mode")
        .and_then(Value::as_u64)
        .and_then(|mode| u32::try_from(mode).ok());
    parse_permission_policy_value(required_string(args, "permissions_policy")?, mode)
}

fn parse_permission_policy_value(
    value: &str,
    mode: Option<u32>,
) -> Result<PermissionPolicy, AppletError> {
    let policy = match value {
        "preserve" => Ok(PermissionPolicy::Preserve),
        "private" => Ok(PermissionPolicy::Private),
        "exact" => {
            let mode = mode.filter(|mode| *mode <= 0o7777).ok_or_else(|| {
                invalid("args.mode must be an integer permission mode from 0 through 4095")
            })?;
            Ok(PermissionPolicy::Exact(mode))
        }
        other => Err(invalid(format!(
            "args.permissions_policy must be preserve, private, or exact; received {other:?}"
        ))),
    }?;
    #[cfg(not(unix))]
    if !matches!(policy, PermissionPolicy::Preserve) {
        return Err(invalid(
            "private and exact permission policies are supported only on Unix",
        ));
    }
    Ok(policy)
}

fn lock_path(args: &Map<String, Value>, target: &Path, cwd: &Path) -> Result<PathBuf, AppletError> {
    if let Some(lock) = args.get("lock") {
        let lock = lock
            .as_str()
            .ok_or_else(|| invalid("args.lock must be a string"))?;
        return Ok(resolve_path(lock, cwd));
    }
    default_lock_path(target)
}

pub(crate) fn default_lock_path(target: &Path) -> Result<PathBuf, AppletError> {
    target
        .file_name()
        .ok_or_else(|| invalid(format!("path has no file name: {}", target.display())))?;
    // Every spelling of one file must name the same lock, so the lock sits
    // beside the canonical identity rather than beside the spelling given.
    let identity = lock_identity(target);
    let name = identity
        .file_name()
        .ok_or_else(|| invalid(format!("path has no file name: {}", target.display())))?;
    let mut lock_name = sibling_prefix(&case_folded_name(name));
    lock_name.push(".lock");
    let directory = identity.parent().unwrap_or(Path::new("."));
    Ok(directory.join(lock_name))
}

/// The canonical identity a default lock is derived from. A symlink alias
/// resolves to its referent, `./a/../a/f` resolves to `a/f`, and an existing
/// file on Windows takes its on-disk letter case. A target that does not
/// exist yet keeps its name inside its canonical parent, because the parent
/// is the only part that must already exist. When nothing canonicalizes (for
/// example a missing parent) the lexical path is used and the write itself
/// reports the error.
pub(crate) fn lock_identity(target: &Path) -> PathBuf {
    if let Ok(resolved) = fs::canonicalize(target) {
        return strip_verbatim(resolved);
    }
    let parent = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    match (fs::canonicalize(parent), target.file_name()) {
        (Ok(directory), Some(name)) => strip_verbatim(directory).join(name),
        _ => target.to_path_buf(),
    }
}

/// Windows canonical paths carry the verbatim `\\?\` prefix. Drive-letter
/// paths lose it so the lock path reads, and compares, like the lexical path.
/// UNC and other verbatim forms are returned unchanged.
#[cfg(windows)]
fn strip_verbatim(path: PathBuf) -> PathBuf {
    let stripped = path.to_str().and_then(|text| {
        let rest = text.strip_prefix(r"\\?\")?;
        let drive = rest.as_bytes();
        (drive.len() >= 3
            && drive[0].is_ascii_alphabetic()
            && drive[1] == b':'
            && drive[2] == b'\\')
            .then(|| PathBuf::from(rest))
    });
    stripped.unwrap_or(path)
}

#[cfg(not(windows))]
fn strip_verbatim(path: PathBuf) -> PathBuf {
    path
}

/// NTFS compares names case-insensitively, so on Windows names that differ
/// only in case (including long names that are hashed) fold to one lock. The
/// fold may also merge two distinct names on a case-sensitive directory; that
/// only serializes them and cannot make a write succeed that should conflict.
#[cfg(windows)]
fn case_folded_name(name: &std::ffi::OsStr) -> OsString {
    OsString::from(name.to_string_lossy().to_lowercase())
}

#[cfg(not(windows))]
fn case_folded_name(name: &std::ffi::OsStr) -> OsString {
    name.to_os_string()
}

/// The prefix of the lock and temporary files kept next to `file_name`:
/// `.NAME.execute-applet` while that leaves room for a suffix within the 255-byte
/// name limit of common file systems, otherwise a stable digest of the name.
pub(crate) fn sibling_prefix(file_name: &std::ffi::OsStr) -> OsString {
    const MAX_READABLE_NAME_BYTES: usize = 180;
    if file_name.len() <= MAX_READABLE_NAME_BYTES {
        let mut prefix = OsString::from(".");
        prefix.push(file_name);
        prefix.push(".execute-applet");
        return prefix;
    }
    let digest = Sha256::digest(file_name.as_encoded_bytes());
    OsString::from(format!(".execute-applet.{}", to_hex(&digest[..8])))
}

fn lock_timeout(args: &Map<String, Value>) -> Result<Duration, AppletError> {
    let timeout_ms = match args.get("lock_timeout_ms") {
        None => 30_000,
        Some(value) => value
            .as_u64()
            .filter(|value| *value <= 300_000)
            .ok_or_else(|| {
                invalid("args.lock_timeout_ms must be an integer from 0 through 300000")
            })?,
    };
    Ok(Duration::from_millis(timeout_ms))
}

pub(crate) fn validate_lock_path(lock: &Path, target: &Path) -> Result<(), AppletError> {
    if lock == target
        || (fs::canonicalize(lock).ok().is_some()
            && fs::canonicalize(lock).ok() == fs::canonicalize(target).ok())
    {
        return Err(invalid(
            "lock path must be distinct from the file being updated",
        ));
    }
    #[cfg(unix)]
    let (lock_metadata, target_metadata) = (
        fs::symlink_metadata(lock).ok(),
        fs::symlink_metadata(target).ok(),
    );
    #[cfg(unix)]
    if let (Some(lock_metadata), Some(target_metadata)) = (lock_metadata, target_metadata) {
        use std::os::unix::fs::MetadataExt;
        if lock_metadata.dev() == target_metadata.dev()
            && lock_metadata.ino() == target_metadata.ino()
        {
            return Err(invalid(
                "lock path must be distinct from the file being updated",
            ));
        }
    }
    Ok(())
}

fn inspect(path: &Path, context: &ExecutionContext<'_>) -> Result<Option<FileState>, AppletError> {
    context.checkpoint()?;
    let link_metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io_error(error, format!("checking {}", path.display()))),
    };
    let symlink = if link_metadata.file_type().is_symlink() {
        context.checkpoint()?;
        let target = fs::read_link(path)
            .map_err(|error| io_error(error, format!("reading symlink {}", path.display())))?;
        Some(target.to_string_lossy().into_owned())
    } else {
        None
    };
    let resolved_path = fs::canonicalize(path)
        .map_err(|error| io_error(error, format!("resolving {}", path.display())))?;
    // Bounded open (threat model H7): the resolved path carries no symlink,
    // so refusing a final link here only re-verifies the resolution, while
    // the nonblocking open keeps a FIFO target from hanging.
    let mut file = super::open_regular_input(&resolved_path, path, true, context)?;
    let before = file
        .metadata()
        .map_err(|error| io_error(error, format!("checking {}", path.display())))?;
    if !before.is_file() {
        return Err(invalid(format!(
            "path is not a regular file: {}",
            path.display()
        )));
    }
    let mut content = Vec::new();
    read_chunked(&mut file, &mut content, path, context)?;
    if content.len() > MAX_FILE_BYTES {
        return Err(invalid(format!(
            "file exceeds the {MAX_FILE_BYTES}-byte read limit: {}",
            path.display()
        )));
    }
    let after = file
        .metadata()
        .map_err(|error| io_error(error, format!("checking {}", path.display())))?;
    if !same_metadata(&before, &after) {
        return Err(failed(
            "conflict",
            format!("file changed while reading: {}", path.display()),
        ));
    }
    let link_after = fs::symlink_metadata(path)
        .map_err(|error| io_error(error, format!("rechecking {}", path.display())))?;
    if !same_metadata(&link_metadata, &link_after)
        || (symlink.is_some()
            && fs::read_link(path)
                .ok()
                .map(|value| value.to_string_lossy().into_owned())
                != symlink)
        || fs::canonicalize(path).ok().as_deref() != Some(resolved_path.as_path())
    {
        return Err(failed(
            "conflict",
            format!("path changed while reading: {}", path.display()),
        ));
    }

    let content_hash = hash_chunked(&content, context)?;
    let mut hasher = Sha256::new();
    hasher.update(path.as_os_str().to_string_lossy().as_bytes());
    hasher.update([0]);
    add_metadata(&mut hasher, &link_metadata);
    hasher.update(symlink.as_deref().unwrap_or("").as_bytes());
    hasher.update([0]);
    hasher.update(resolved_path.as_os_str().to_string_lossy().as_bytes());
    hasher.update([0]);
    add_metadata(&mut hasher, &after);
    hasher.update(content_hash.as_bytes());
    let snapshot = to_hex(hasher.finalize().as_slice());
    let mode = file_mode(&after);
    Ok(Some(FileState {
        content,
        content_hash,
        snapshot,
        symlink,
        resolved_path,
        mode,
    }))
}

/// Copy at most `MAX_FILE_BYTES + 1` bytes from `file` in chunks, checking
/// the execution budget between chunks. Each individual `read` call can
/// still block on a stalled filesystem; only the slices between calls are
/// interruptible. Reads one byte past the limit so callers can distinguish
/// an over-limit file without a second pass.
fn read_chunked(
    file: &mut File,
    content: &mut Vec<u8>,
    path: &Path,
    context: &ExecutionContext<'_>,
) -> Result<(), AppletError> {
    let limit = MAX_FILE_BYTES + 1;
    let mut chunk = vec![0u8; IO_CHUNK_BYTES];
    let mut work = 0usize;
    loop {
        context.checkpoint()?;
        let end = content.len().saturating_add(IO_CHUNK_BYTES).min(limit);
        let want = end.saturating_sub(content.len());
        if want == 0 {
            // Already read past the limit; drain nothing further.
            break;
        }
        let read = file
            .read(&mut chunk[..want])
            .map_err(|error| io_error(error, format!("reading {}", path.display())))?;
        if read == 0 {
            break;
        }
        content.extend_from_slice(&chunk[..read]);
        work += 1;
        checkpoint_work(context, work)?;
        if content.len() >= limit {
            break;
        }
    }
    Ok(())
}

/// Write `content` to an already-created temp file in chunks, checking the
/// execution budget between chunks. A cancelled or expired caller stops
/// before the rename, so no partial replacement becomes visible.
fn write_chunked(
    file: &mut File,
    content: &[u8],
    temp_path: &Path,
    context: &ExecutionContext<'_>,
) -> Result<(), AppletError> {
    let mut written = 0usize;
    let mut work = 0usize;
    while written < content.len() {
        context.checkpoint()?;
        let end = written.saturating_add(IO_CHUNK_BYTES).min(content.len());
        file.write_all(&content[written..end]).map_err(|error| {
            io_error(
                error,
                format!("writing temporary file {}", temp_path.display()),
            )
        })?;
        written = end;
        work += 1;
        checkpoint_work(context, work)?;
    }
    Ok(())
}

/// Hash `content` in 64 KiB chunks, checking the budget for every chunk so
/// a large file stops promptly on cancellation or deadline instead of
/// hashing to completion first. Each chunk hash is plain CPU work; a thread
/// blocked inside a single operating-system call stays blocked, and only the
/// slices between calls are interruptible.
fn hash_chunked(content: &[u8], context: &ExecutionContext<'_>) -> Result<String, AppletError> {
    let mut hasher = Sha256::new();
    for chunk in content.chunks(IO_CHUNK_BYTES) {
        context.checkpoint()?;
        hasher.update(chunk);
    }
    context.checkpoint()?;
    Ok(to_hex(hasher.finalize().as_slice()))
}

fn same_metadata(left: &fs::Metadata, right: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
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

fn add_metadata(hasher: &mut Sha256, metadata: &fs::Metadata) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        for value in [
            metadata.dev(),
            metadata.ino(),
            u64::from(metadata.mode()),
            metadata.len(),
            metadata.mtime() as u64,
            metadata.mtime_nsec() as u64,
            metadata.ctime() as u64,
            metadata.ctime_nsec() as u64,
        ] {
            hasher.update(value.to_le_bytes());
        }
    }
    #[cfg(not(unix))]
    {
        hasher.update(metadata.len().to_le_bytes());
        if let Ok(modified) = metadata.modified() {
            if let Ok(duration) = modified.duration_since(std::time::UNIX_EPOCH) {
                hasher.update(duration.as_nanos().to_le_bytes());
            }
        }
        hasher.update([u8::from(metadata.permissions().readonly())]);
    }
}

fn file_mode(metadata: &fs::Metadata) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Some(metadata.permissions().mode() & 0o7777)
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        None
    }
}

fn set_mode(file: &File, mode: u32) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(mode))
    }
    #[cfg(not(unix))]
    {
        let _ = (file, mode);
        Ok(())
    }
}

pub(crate) fn hash(content: &[u8]) -> String {
    to_hex(Sha256::digest(content).as_slice())
}

fn to_hex(bytes: &[u8]) -> String {
    let mut result = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(result, "{byte:02x}");
    }
    result
}

fn create_temp(parent: &Path, file_name: &std::ffi::OsStr) -> Result<(PathBuf, File), AppletError> {
    let prefix = sibling_prefix(file_name);
    reclaim_abandoned_temps(parent, &prefix);
    for _ in 0..100 {
        let sequence = TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let mut temp_name = prefix.clone();
        temp_name.push(format!(".{}.{}.tmp", std::process::id(), sequence));
        let temp_path = parent.join(temp_name);
        let mut options = OpenOptions::new();
        options.write(true).read(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&temp_path) {
            Ok(file) => return Ok((temp_path, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(io_error(error, format!("creating {}", temp_path.display()))),
        }
    }
    Err(failed(
        "io_error",
        "could not allocate a unique temporary file name",
    ))
}

fn sync_directory(path: &Path) -> Result<(), AppletError> {
    #[cfg(unix)]
    {
        File::open(path)
            .and_then(|directory| directory.sync_all())
            .map_err(|error| io_error(error, format!("syncing directory {}", path.display())))?;
    }
    #[cfg(windows)]
    {
        // Ask the OS to persist a just-published rename's directory entry.
        // Success means the flush call succeeded, not that the entry provably
        // survives power loss; see `platform::windows::sync_directory`.
        crate::platform::windows::sync_directory(path)
            .map_err(|error| io_error(error, format!("syncing directory {}", path.display())))?;
    }
    #[cfg(not(any(unix, windows)))]
    let _ = path;
    Ok(())
}

/// Remove sibling temporary files for this output whose creating process no
/// longer exists. `TempCleanup` cannot run after a hard interruption
/// (SIGKILL or power loss), so the next write for the same output reclaims
/// those orphans here, mirroring `transaction::reclaim_abandoned_stages`.
/// Anything that cannot be proven abandoned is kept: names that do not parse
/// as `<prefix>.<pid>.<seq>.tmp`, temporaries owned by this or another live
/// process (via the shared `transaction::process_alive` helper), links,
/// non-files, and (on Unix) files owned by someone else. Removal is
/// best-effort through the same `TempCleanup` the ordinary failure path uses.
fn reclaim_abandoned_temps(parent: &Path, prefix: &std::ffi::OsStr) {
    let prefix = format!("{}.", prefix.to_string_lossy());
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let file_name = file_name.to_string_lossy();
        let Some(suffix) = file_name
            .strip_prefix(prefix.as_str())
            .and_then(|suffix| suffix.strip_suffix(".tmp"))
        else {
            continue;
        };
        let Some((pid, sequence)) = suffix.split_once('.') else {
            continue;
        };
        let (Ok(pid), Ok(_)) = (pid.parse::<u32>(), sequence.parse::<u64>()) else {
            continue;
        };
        if pid == std::process::id() || super::transaction::process_alive(pid) {
            continue;
        }
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            continue;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if metadata.uid() != crate::platform::unix_ffi::effective_uid() {
                continue;
            }
        }
        drop(TempCleanup(Some(path)));
    }
}

// Normal error returns and unwinding clean up the temporary file. Forced
// process termination can leave a hidden `.execute-applet.*.tmp` file behind;
// the next write for the same output reclaims it once its creating process
// is gone (see `reclaim_abandoned_temps`).
struct TempCleanup(Option<PathBuf>);

impl Drop for TempCleanup {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_file(path);
        }
    }
}

fn validate_nonempty_path_arg<'a>(
    args: &'a Map<String, Value>,
    name: &str,
) -> Result<&'a str, AppletError> {
    let raw = required_string(args, name)?;
    if raw.is_empty() || raw.contains('\0') {
        return Err(invalid(format!(
            "args.{name} must be nonempty and contain no NUL"
        )));
    }
    Ok(raw)
}

fn parse_optional_string<'a>(
    args: &'a Map<String, Value>,
    name: &str,
) -> Result<Option<&'a str>, AppletError> {
    match args.get(name) {
        None => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.as_str())),
        Some(_) => Err(invalid(format!("args.{name} must be a string"))),
    }
}

fn parse_optional_u32(args: &Map<String, Value>, name: &str) -> Result<Option<u32>, AppletError> {
    match args.get(name) {
        None => Ok(None),
        Some(value) => value
            .as_u64()
            .and_then(|v| u32::try_from(v).ok())
            .map(Some)
            .ok_or_else(|| invalid(format!("args.{name} must be a u32 integer"))),
    }
}

fn parse_unix_mode_value(value: &Value, name: &str) -> Result<u32, AppletError> {
    match value {
        Value::String(text) => {
            if text.is_empty()
                || text.len() > 4
                || !text.bytes().all(|byte| (b'0'..=b'7').contains(&byte))
            {
                return Err(invalid(format!(
                    "args.{name} {text:?} must be 1 to 4 octal digits such as \"0755\" or \"755\""
                )));
            }
            u32::from_str_radix(text, 8)
                .map_err(|_| invalid(format!("args.{name} {text:?} is not a valid octal mode")))
        }
        Value::Number(number) => {
            let mode = number.as_u64().ok_or_else(|| {
                invalid(format!(
                    "args.{name} must be octal text such as \"0755\" or an integer from 0 through 4095"
                ))
            })?;
            if mode > 0o7777 {
                return Err(invalid(format!(
                    "args.{name} must be from 0 through 0o7777 (4095); received {mode}"
                )));
            }
            Ok(mode as u32)
        }
        _ => Err(invalid(format!(
            "args.{name} must be octal text such as \"0755\" or an integer from 0 through 4095"
        ))),
    }
}

fn parse_optional_unix_mode(
    args: &Map<String, Value>,
    name: &str,
) -> Result<Option<u32>, AppletError> {
    match args.get(name) {
        None => Ok(None),
        Some(value) => parse_unix_mode_value(value, name).map(Some),
    }
}

#[cfg(unix)]
fn path_to_cstr(path: &Path) -> Result<std::ffi::CString, AppletError> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| invalid(format!("path contains NUL byte: {}", path.display())))
}

fn lexical_normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(
                    normalized.components().next_back(),
                    Some(Component::Normal(_))
                ) {
                    normalized.pop();
                } else if !normalized.has_root() {
                    normalized.push(component.as_os_str());
                }
            }
            Component::Normal(part) => normalized.push(part),
        }
    }
    normalized
}

fn is_root_path(path: &Path) -> bool {
    use std::path::Component;
    let normalized = lexical_normalize(path);
    let mut saw_root = false;
    for component in normalized.components() {
        match component {
            Component::Prefix(_) => {}
            Component::RootDir => saw_root = true,
            _ => return false,
        }
    }
    saw_root
}

/// `fs.free_space`: report filesystem capacity in bytes for the filesystem
/// containing `path` using `statvfs` on Unix.
pub(super) fn free_space(
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let raw = validate_nonempty_path_arg(args, "path")?;
    let path = resolve_path(raw, cwd);
    let path_str = result_path(&path)?.to_owned();
    #[cfg(unix)]
    {
        let c_path = path_to_cstr(&path)?;
        let mut stat: libc::statvfs = {
            // SAFETY: `libc::statvfs` is a plain-old-data C struct where all-zero bytes are valid.
            unsafe { std::mem::zeroed() }
        };
        let rc = {
            // SAFETY: `c_path` is a valid NUL-terminated path and `stat` is a writable `statvfs` buffer.
            unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) }
        };
        if rc != 0 {
            let error = std::io::Error::last_os_error();
            return Err(io_error(
                error,
                format!("checking free space for {}", path.display()),
            ));
        }
        let block_size = if stat.f_frsize > 0 {
            stat.f_frsize as u128
        } else {
            stat.f_bsize as u128
        };
        let total_bytes =
            u64::try_from((stat.f_blocks as u128).saturating_mul(block_size)).unwrap_or(u64::MAX);
        let free_bytes =
            u64::try_from((stat.f_bfree as u128).saturating_mul(block_size)).unwrap_or(u64::MAX);
        let available_bytes =
            u64::try_from((stat.f_bavail as u128).saturating_mul(block_size)).unwrap_or(u64::MAX);
        Ok(serde_json::json!({
            "path": path_str,
            "available_bytes": available_bytes,
            "free_bytes": free_bytes,
            "total_bytes": total_bytes,
        }))
    }
    #[cfg(not(unix))]
    {
        let _ = path_str;
        Err(failed(
            "unsupported",
            "fs.free_space is not supported on this platform",
        ))
    }
}

fn check_remove_within(
    target: &Path,
    within_path: &Path,
    exists_meta: Option<&fs::Metadata>,
) -> Result<(), AppletError> {
    let canonical_within = fs::canonicalize(within_path).map_err(|error| {
        io_error(
            error,
            format!("resolving within boundary {}", within_path.display()),
        )
    })?;
    let within_meta = fs::metadata(&canonical_within).map_err(|error| {
        io_error(
            error,
            format!("inspecting within boundary {}", canonical_within.display()),
        )
    })?;
    if !within_meta.is_dir() {
        return Err(invalid(format!(
            "args.within must be an existing directory: {}",
            within_path.display()
        )));
    }
    let normalized_target = lexical_normalize(target);
    let normalized_within = lexical_normalize(within_path);
    if !normalized_target.starts_with(&normalized_within)
        && !normalized_target.starts_with(&canonical_within)
    {
        return Err(invalid(format!(
            "path escapes within boundary: {}",
            target.display()
        )));
    }
    if let Some(meta) = exists_meta {
        if normalized_target == normalized_within || normalized_target == canonical_within {
            return Ok(());
        }
        let raw_parent = target
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let canonical_parent = fs::canonicalize(raw_parent).map_err(|error| {
            io_error(error, format!("resolving parent of {}", target.display()))
        })?;
        let file_name = target
            .file_name()
            .ok_or_else(|| invalid("refusing to remove filesystem root"))?;
        let candidate = canonical_parent.join(file_name);
        if !candidate.starts_with(&canonical_within) {
            return Err(invalid(format!(
                "path escapes within boundary: {}",
                target.display()
            )));
        }
        if is_root_path(&candidate) {
            return Err(invalid("refusing to remove filesystem root"));
        }
        if meta.file_type().is_symlink() {
            let link_target = fs::read_link(target).map_err(|error| {
                io_error(error, format!("reading symlink {}", target.display()))
            })?;
            let resolved_link = if link_target.is_absolute() {
                link_target
            } else {
                canonical_parent.join(link_target)
            };
            let normalized_link = lexical_normalize(&resolved_link);
            if !normalized_link.starts_with(&canonical_within) {
                return Err(invalid(format!(
                    "symlink escapes within boundary: {}",
                    target.display()
                )));
            }
            if let Ok(canonical_link) = fs::canonicalize(&resolved_link) {
                if !canonical_link.starts_with(&canonical_within) {
                    return Err(invalid(format!(
                        "symlink escapes within boundary: {}",
                        target.display()
                    )));
                }
            }
        }
    } else {
        let mut probe = normalized_target.as_path();
        loop {
            match fs::symlink_metadata(probe) {
                Ok(_) => {
                    let canonical_ancestor = fs::canonicalize(probe).map_err(|error| {
                        io_error(error, format!("resolving ancestor of {}", target.display()))
                    })?;
                    if !canonical_ancestor.starts_with(&canonical_within) {
                        return Err(invalid(format!(
                            "path escapes within boundary: {}",
                            target.display()
                        )));
                    }
                    break;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    let Some(parent) = probe.parent() else {
                        return Err(invalid(format!(
                            "path escapes within boundary: {}",
                            target.display()
                        )));
                    };
                    if parent == probe {
                        return Err(invalid(format!(
                            "path escapes within boundary: {}",
                            target.display()
                        )));
                    }
                    probe = parent;
                }
                Err(error) => {
                    return Err(io_error(
                        error,
                        format!("inspecting ancestor of {}", target.display()),
                    ));
                }
            }
        }
    }
    Ok(())
}

fn remove_dir_no_follow(
    dir: &Path,
    context: &ExecutionContext<'_>,
    entries_removed: &mut u64,
) -> Result<(), AppletError> {
    let read_dir = fs::read_dir(dir)
        .map_err(|error| io_error(error, format!("reading directory {}", dir.display())))?;
    for (index, item) in read_dir.enumerate() {
        checkpoint_work(context, index)?;
        let entry =
            item.map_err(|error| io_error(error, format!("reading entry in {}", dir.display())))?;
        let entry_path = entry.path();
        // `DirEntry::file_type` does not follow symbolic links.
        let file_type = entry
            .file_type()
            .map_err(|error| io_error(error, format!("inspecting {}", entry_path.display())))?;
        if file_type.is_symlink() || !file_type.is_dir() {
            fs::remove_file(&entry_path)
                .map_err(|error| io_error(error, format!("removing {}", entry_path.display())))?;
            *entries_removed += 1;
        } else {
            remove_dir_no_follow(&entry_path, context, entries_removed)?;
        }
    }
    fs::remove_dir(dir)
        .map_err(|error| io_error(error, format!("removing directory {}", dir.display())))?;
    *entries_removed += 1;
    Ok(())
}

/// `fs.remove`: guarded removal that always refuses the filesystem root,
/// enforces an optional `within` containment directory (including refusing
/// traversal and symlinks escaping `within`), and never follows symbolic links
/// during recursive deletion.
pub(super) fn remove(
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let raw_path = validate_nonempty_path_arg(args, "path")?;
    let recursive = optional_bool(args, "recursive", false)?;
    let missing_ok = optional_bool(args, "missing_ok", false)?;
    let within_raw = parse_optional_string(args, "within")?;
    let target = resolve_path(raw_path, cwd);
    let _ = result_path(&target)?;
    if is_root_path(&target) {
        return Err(invalid("refusing to remove filesystem root"));
    }
    let meta = match fs::symlink_metadata(&target) {
        Ok(meta) => Some(meta),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(io_error(error, format!("inspecting {}", target.display()))),
    };
    if let Some(within_str) = within_raw {
        if within_str.is_empty() || within_str.contains('\0') {
            return Err(invalid("args.within must be nonempty and contain no NUL"));
        }
        let within_path = resolve_path(within_str, cwd);
        let _ = result_path(&within_path)?;
        check_remove_within(&target, &within_path, meta.as_ref())?;
    }
    let Some(meta) = meta else {
        if missing_ok {
            return Ok(serde_json::json!({
                "removed": false,
                "entries_removed": 0,
            }));
        }
        return Err(super::absence(
            "not_found",
            format!("path does not exist: {}", target.display()),
        ));
    };
    let mut entries_removed = 0u64;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        fs::remove_file(&target)
            .map_err(|error| io_error(error, format!("removing {}", target.display())))?;
        entries_removed += 1;
    } else {
        if !recursive {
            return Err(invalid(format!(
                "path is a directory; pass recursive: true to remove it: {}",
                target.display()
            )));
        }
        remove_dir_no_follow(&target, context, &mut entries_removed)?;
    }
    sync_directory(parent_dir(&target))?;
    Ok(serde_json::json!({
        "removed": true,
        "entries_removed": entries_removed,
    }))
}

/// `fs.chmod`: set Unix permission mode bits on `path`. Accepts octal text
/// (such as `"0755"` or `"755"`) or an integer (`0..=0o7777`). Refuses
/// symbolic links unless `follow_symlinks` is true, and reports `changed: false`
/// when the mode already matches.
pub(super) fn chmod(
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let raw_path = validate_nonempty_path_arg(args, "path")?;
    let path = resolve_path(raw_path, cwd);
    let path_str = result_path(&path)?.to_owned();
    let mode_value = args
        .get("mode")
        .ok_or_else(|| invalid("missing required parameter args.mode"))?;
    let target_mode = parse_unix_mode_value(mode_value, "mode")?;
    let follow = optional_bool(args, "follow_symlinks", false)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let link_meta = fs::symlink_metadata(&path)
            .map_err(|error| io_error(error, format!("inspecting {}", path.display())))?;
        if link_meta.file_type().is_symlink() && !follow {
            return Err(invalid(format!(
                "refusing to chmod symbolic link (pass follow_symlinks: true to follow): {}",
                path.display()
            )));
        }
        let effective_meta = if follow {
            fs::metadata(&path)
                .map_err(|error| io_error(error, format!("inspecting {}", path.display())))?
        } else {
            link_meta
        };
        let current_mode = effective_meta.permissions().mode() & 0o7777;
        if current_mode == target_mode {
            return Ok(serde_json::json!({
                "path": path_str,
                "changed": false,
                "mode": current_mode,
            }));
        }
        fs::set_permissions(&path, fs::Permissions::from_mode(target_mode))
            .map_err(|error| io_error(error, format!("setting mode on {}", path.display())))?;
        Ok(serde_json::json!({
            "path": path_str,
            "changed": true,
            "mode": target_mode,
        }))
    }
    #[cfg(not(unix))]
    {
        let _ = (path_str, target_mode, follow);
        Err(failed(
            "unsupported",
            "fs.chmod is not supported on this platform",
        ))
    }
}

/// `fs.chown`: set Unix `uid` and/or `gid` on `path`. Uses `lchown` by default
/// (never follows a trailing symlink) and `chown` when `follow_symlinks` is
/// true. Returns `{changed, uid, gid}` idempotently.
pub(super) fn chown(
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let raw_path = validate_nonempty_path_arg(args, "path")?;
    let path = resolve_path(raw_path, cwd);
    let _ = result_path(&path)?;
    let requested_uid = parse_optional_u32(args, "uid")?;
    let requested_gid = parse_optional_u32(args, "gid")?;
    if requested_uid.is_none() && requested_gid.is_none() {
        return Err(invalid(
            "fs.chown requires at least one of args.uid or args.gid",
        ));
    }
    let follow = optional_bool(args, "follow_symlinks", false)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = if follow {
            fs::metadata(&path)
                .map_err(|error| io_error(error, format!("inspecting {}", path.display())))?
        } else {
            fs::symlink_metadata(&path)
                .map_err(|error| io_error(error, format!("inspecting {}", path.display())))?
        };
        let current_uid = metadata.uid();
        let current_gid = metadata.gid();
        let next_uid = requested_uid.unwrap_or(current_uid);
        let next_gid = requested_gid.unwrap_or(current_gid);
        if next_uid == current_uid && next_gid == current_gid {
            return Ok(serde_json::json!({
                "changed": false,
                "uid": current_uid,
                "gid": current_gid,
            }));
        }
        let c_path = path_to_cstr(&path)?;
        let rc = if follow {
            // SAFETY: `c_path` is a valid NUL-terminated path string.
            unsafe {
                libc::chown(
                    c_path.as_ptr(),
                    next_uid as libc::uid_t,
                    next_gid as libc::gid_t,
                )
            }
        } else {
            // SAFETY: `c_path` is a valid NUL-terminated path string.
            unsafe {
                libc::lchown(
                    c_path.as_ptr(),
                    next_uid as libc::uid_t,
                    next_gid as libc::gid_t,
                )
            }
        };
        if rc != 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::EPERM) {
                return Err(failed(
                    "permission_denied",
                    format!("changing ownership of {}: {error}", path.display()),
                ));
            }
            return Err(io_error(
                error,
                format!("changing ownership of {}", path.display()),
            ));
        }
        Ok(serde_json::json!({
            "changed": true,
            "uid": next_uid,
            "gid": next_gid,
        }))
    }
    #[cfg(not(unix))]
    {
        let _ = (requested_uid, requested_gid, follow);
        Err(failed(
            "unsupported",
            "fs.chown is not supported on this platform",
        ))
    }
}

/// `fs.swap`: atomically exchange `left` and `right` (directories, files, or
/// symlinks) using `renameat2(RENAME_EXCHANGE)` on Linux or
/// `renamex_np(RENAME_SWAP)` on macOS. Verifies both paths exist and refuses
/// equal paths or the filesystem root.
pub(super) fn swap(
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let left_raw = validate_nonempty_path_arg(args, "left")?;
    let right_raw = validate_nonempty_path_arg(args, "right")?;
    let left = resolve_path(left_raw, cwd);
    let right = resolve_path(right_raw, cwd);
    let left_str = result_path(&left)?.to_owned();
    let right_str = result_path(&right)?.to_owned();
    if is_root_path(&left) || is_root_path(&right) {
        return Err(invalid("fs.swap refuses to swap filesystem root"));
    }
    if lexical_normalize(&left) == lexical_normalize(&right) {
        return Err(invalid("fs.swap refuses to swap a path with itself"));
    }
    let left_meta = fs::symlink_metadata(&left)
        .map_err(|error| io_error(error, format!("inspecting {}", left.display())))?;
    let right_meta = fs::symlink_metadata(&right)
        .map_err(|error| io_error(error, format!("inspecting {}", right.display())))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if left_meta.dev() == right_meta.dev() && left_meta.ino() == right_meta.ino() {
            return Err(invalid("fs.swap refuses to swap a path with itself"));
        }
    }
    #[cfg(not(unix))]
    let _ = (left_meta, right_meta);

    #[cfg(target_os = "linux")]
    {
        const RENAME_EXCHANGE: libc::c_uint = 2;
        let left_c = path_to_cstr(&left)?;
        let right_c = path_to_cstr(&right)?;
        let rc = {
            // SAFETY: `left_c` and `right_c` are valid NUL-terminated path strings.
            unsafe {
                libc::syscall(
                    libc::SYS_renameat2,
                    libc::AT_FDCWD,
                    left_c.as_ptr(),
                    libc::AT_FDCWD,
                    right_c.as_ptr(),
                    RENAME_EXCHANGE,
                )
            }
        };
        if rc != 0 {
            let error = std::io::Error::last_os_error();
            if matches!(
                error.raw_os_error(),
                Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP)
            ) {
                return Err(failed(
                    "unsupported",
                    format!(
                        "atomic swap is not supported for {} and {}: {error}",
                        left.display(),
                        right.display()
                    ),
                ));
            }
            return Err(io_error(
                error,
                format!("swapping {} and {}", left.display(), right.display()),
            ));
        }
        sync_move_parents(&left, &right)?;
        Ok(serde_json::json!({
            "swapped": true,
            "left": left_str,
            "right": right_str,
            "method": "renameat2",
        }))
    }
    #[cfg(target_os = "macos")]
    {
        let left_c = path_to_cstr(&left)?;
        let right_c = path_to_cstr(&right)?;
        let rc = {
            // SAFETY: `left_c` and `right_c` are valid NUL-terminated path strings.
            unsafe { libc::renamex_np(left_c.as_ptr(), right_c.as_ptr(), libc::RENAME_SWAP) }
        };
        if rc != 0 {
            let error = std::io::Error::last_os_error();
            if matches!(error.raw_os_error(), Some(libc::ENOTSUP | libc::EINVAL)) {
                return Err(failed(
                    "unsupported",
                    format!(
                        "atomic swap is not supported for {} and {}: {error}",
                        left.display(),
                        right.display()
                    ),
                ));
            }
            return Err(io_error(
                error,
                format!("swapping {} and {}", left.display(), right.display()),
            ));
        }
        sync_move_parents(&left, &right)?;
        Ok(serde_json::json!({
            "swapped": true,
            "left": left_str,
            "right": right_str,
            "method": "renamex_np",
        }))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (left_str, right_str);
        Err(failed(
            "unsupported",
            "atomic swap requires Linux renameat2(RENAME_EXCHANGE) or macOS renamex_np(RENAME_SWAP) and is not supported on this platform",
        ))
    }
}

/// `fs.touch`: create an empty file at `path` if missing (unless `no_create`
/// is true), optionally set its modification time via `mtime_unix_ms`, and
/// refuse symbolic links when `no_follow` is true.
pub(super) fn touch(
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let raw_path = validate_nonempty_path_arg(args, "path")?;
    let path = resolve_path(raw_path, cwd);
    let _ = result_path(&path)?;
    let no_create = optional_bool(args, "no_create", false)?;
    let no_follow = optional_bool(args, "no_follow", false)?;
    let mtime_unix_ms = parse_optional_i64(args, "mtime_unix_ms")?;

    let created = match fs::symlink_metadata(&path) {
        Ok(meta) => {
            if no_follow && meta.file_type().is_symlink() {
                return Err(invalid(format!(
                    "refusing to touch symbolic link (no_follow is true): {}",
                    path.display()
                )));
            }
            false
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if no_create {
                return Ok(serde_json::json!({
                    "created": false,
                    "path": raw_path,
                }));
            }
            match OpenOptions::new().create_new(true).write(true).open(&path) {
                Ok(_) => true,
                Err(create_err) if create_err.kind() == std::io::ErrorKind::AlreadyExists => {
                    if no_follow {
                        let meta = fs::symlink_metadata(&path).map_err(|error| {
                            io_error(error, format!("inspecting {}", path.display()))
                        })?;
                        if meta.file_type().is_symlink() {
                            return Err(invalid(format!(
                                "refusing to touch symbolic link (no_follow is true): {}",
                                path.display()
                            )));
                        }
                    }
                    false
                }
                Err(create_err) => {
                    return Err(io_error(create_err, format!("creating {}", path.display())));
                }
            }
        }
        Err(error) => return Err(io_error(error, format!("inspecting {}", path.display()))),
    };

    #[cfg(unix)]
    if mtime_unix_ms.is_some() || !created {
        let times = if let Some(ms) = mtime_unix_ms {
            let secs = ms.div_euclid(1_000);
            let nsec = ms.rem_euclid(1_000) * 1_000_000;
            let tv_sec = libc::time_t::try_from(secs)
                .map_err(|_| invalid(format!("args.mtime_unix_ms is out of range: {ms}")))?;
            [
                libc::timespec {
                    tv_sec: 0,
                    tv_nsec: libc::UTIME_OMIT,
                },
                libc::timespec {
                    tv_sec,
                    tv_nsec: nsec as _,
                },
            ]
        } else {
            [
                libc::timespec {
                    tv_sec: 0,
                    tv_nsec: libc::UTIME_NOW,
                },
                libc::timespec {
                    tv_sec: 0,
                    tv_nsec: libc::UTIME_NOW,
                },
            ]
        };
        let c_path = path_to_cstr(&path)?;
        let flags = if no_follow {
            libc::AT_SYMLINK_NOFOLLOW
        } else {
            0
        };
        let rc = {
            // SAFETY: `c_path` is a valid NUL-terminated path string and `times` points to two initialized `timespec` entries.
            unsafe { libc::utimensat(libc::AT_FDCWD, c_path.as_ptr(), times.as_ptr(), flags) }
        };
        if rc != 0 {
            let error = std::io::Error::last_os_error();
            return Err(io_error(
                error,
                format!("updating timestamps on {}", path.display()),
            ));
        }
    }
    #[cfg(not(unix))]
    if mtime_unix_ms.is_some() {
        return Err(failed(
            "unsupported",
            "setting mtime_unix_ms is not supported on this platform",
        ));
    }

    Ok(serde_json::json!({
        "created": created,
        "path": raw_path,
    }))
}

/// `fs.mkdir`: create a directory at `path`, optionally creating missing
/// parents (`parents`, default `true`) and applying an explicit Unix octal or
/// integer `mode`. Returns `{created: false}` idempotently if the directory
/// already exists.
pub(super) fn mkdir(
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let raw_path = validate_nonempty_path_arg(args, "path")?;
    let path = resolve_path(raw_path, cwd);
    let _ = result_path(&path)?;
    let parents = optional_bool(args, "parents", true)?;
    let mode = parse_optional_unix_mode(args, "mode")?;

    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_dir() => {
            return Ok(serde_json::json!({
                "created": false,
                "path": raw_path,
            }));
        }
        Ok(meta) => {
            let kind = if meta.file_type().is_symlink() {
                "symbolic link"
            } else {
                "non-directory entry"
            };
            return Err(failed(
                "conflict",
                format!("path already exists as a {kind}: {}", path.display()),
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(io_error(error, format!("inspecting {}", path.display()))),
    }

    let create_result = if parents {
        fs::create_dir_all(&path)
    } else {
        fs::create_dir(&path)
    };
    create_result
        .map_err(|error| io_error(error, format!("creating directory {}", path.display())))?;

    #[cfg(unix)]
    if let Some(mode_bits) = mode {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(mode_bits))
            .map_err(|error| io_error(error, format!("setting mode on {}", path.display())))?;
    }
    #[cfg(not(unix))]
    let _ = mode;

    Ok(serde_json::json!({
        "created": true,
        "path": raw_path,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::applets::{AppletErrorKind, ExecutionBudgetExceeded};

    fn write_args() -> Map<String, Value> {
        serde_json::json!({
            "path": "out.txt",
            "expected_content_hash": "missing",
            "symlink_policy": "reject",
            "permissions_policy": "preserve",
            "content": "written",
        })
        .as_object()
        .unwrap()
        .clone()
    }

    #[test]
    fn write_atomic_result_path_names_the_file_it_wrote() {
        let directory = tempfile::tempdir().unwrap();
        let context = ExecutionContext::unrestricted();
        let result = write_atomic(&write_args(), b"", directory.path(), &context).unwrap();
        let expected = directory.path().join("out.txt");
        assert_eq!(result["path"], expected.to_str().unwrap());
        let returned = Path::new(result["path"].as_str().unwrap());
        assert_eq!(fs::read(returned).unwrap(), b"written");
    }

    #[test]
    fn orphaned_atomic_write_temporary_is_reclaimed_by_the_next_write() {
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

        let directory = tempfile::tempdir().unwrap();
        let prefix = sibling_prefix(std::ffi::OsStr::new("out.txt"));
        let prefix = prefix.to_string_lossy();
        let dead = dead_pid();

        // Simulate a hard interruption before the rename: a temporary for
        // this output left behind by a process that no longer exists.
        let orphaned = directory.path().join(format!("{prefix}.{dead}.0.tmp"));
        fs::write(&orphaned, b"orphaned").unwrap();

        // A temporary belonging to this live process, one for a different
        // output, and an unparsable name must all survive the reclaim.
        let active = directory
            .path()
            .join(format!("{prefix}.{}.999.tmp", std::process::id()));
        fs::write(&active, b"active").unwrap();
        let other_prefix = sibling_prefix(std::ffi::OsStr::new("other.txt"));
        let other = directory
            .path()
            .join(format!("{}.{dead}.0.tmp", other_prefix.to_string_lossy()));
        fs::write(&other, b"other").unwrap();
        let unparsable = directory.path().join(format!("{prefix}.nope.tmp"));
        fs::write(&unparsable, b"unparsable").unwrap();

        let context = ExecutionContext::unrestricted();
        let result = write_atomic(&write_args(), b"", directory.path(), &context).unwrap();
        assert_eq!(result["changed"], true);
        assert!(!orphaned.exists(), "orphaned temporary must be reclaimed");
        assert!(active.exists(), "live process temporary must be kept");
        assert!(other.exists(), "another output's temporary must be kept");
        assert!(unparsable.exists(), "unparsable name must be kept");
        assert_eq!(
            fs::read(directory.path().join("out.txt")).unwrap(),
            b"written"
        );
    }

    /// A relative path in a non-UTF-8 working directory resolves to a path
    /// whose lossy rendering names a sibling directory. The applet must
    /// refuse before mutating instead of returning that sibling's path.
    #[cfg(unix)]
    #[test]
    fn non_utf8_cwd_fails_before_mutation_so_result_cannot_name_sibling() {
        use std::os::unix::ffi::OsStringExt;

        let directory = tempfile::tempdir().unwrap();
        let actual = directory
            .path()
            .join(OsString::from_vec(b"bad-\xff".to_vec()));
        let lossy_name = actual.file_name().unwrap().to_string_lossy().into_owned();
        let sibling = directory.path().join(&lossy_name);
        assert_ne!(actual, sibling);
        fs::create_dir(&actual).unwrap();
        fs::create_dir(&sibling).unwrap();
        fs::write(sibling.join("out.txt"), b"sibling").unwrap();
        let context = ExecutionContext::unrestricted();

        let error = write_atomic(&write_args(), b"", &actual, &context).unwrap_err();
        assert_eq!(error.code, "invalid_request");
        assert!(error.message.contains("cannot be returned losslessly"));
        assert!(!actual.join("out.txt").exists());
        assert_eq!(fs::read(sibling.join("out.txt")).unwrap(), b"sibling");

        fs::write(actual.join("victim.txt"), b"actual").unwrap();
        fs::write(sibling.join("victim.txt"), b"sibling-victim").unwrap();
        let snapshot = inspect(&actual.join("victim.txt"), &context)
            .unwrap()
            .unwrap()
            .snapshot;
        let args = serde_json::json!({
            "path": "victim.txt",
            "expected_snapshot": snapshot,
        })
        .as_object()
        .unwrap()
        .clone();
        let error = unlink_checked(&args, &actual, &context).unwrap_err();
        assert_eq!(error.code, "invalid_request");
        assert!(error.message.contains("cannot be returned losslessly"));
        assert_eq!(fs::read(actual.join("victim.txt")).unwrap(), b"actual");
        assert_eq!(
            fs::read(sibling.join("victim.txt")).unwrap(),
            b"sibling-victim"
        );
    }

    fn lock_for(target: &Path) -> PathBuf {
        default_lock_path(target).unwrap()
    }

    /// Holding the default lock of one spelling must block the other spelling.
    fn assert_exclusive_locks(first: &Path, second: &Path) {
        let context = ExecutionContext::unrestricted();
        let held = acquire_path_lock(&lock_for(first), Duration::ZERO, &context).unwrap();
        let error = acquire_path_lock(&lock_for(second), Duration::ZERO, &context)
            .err()
            .expect("the second spelling must wait on the lock the first holds");
        assert_eq!(error.code, "lock_timeout");
        drop(held);
    }

    #[test]
    fn default_lock_is_shared_by_parent_directory_spellings() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join("real.txt"), b"real").unwrap();
        fs::create_dir(directory.path().join("sub")).unwrap();
        let spelled = directory.path().join("sub").join("..").join("real.txt");
        assert_eq!(
            lock_for(&directory.path().join("real.txt")),
            lock_for(&spelled)
        );
        // A target that does not exist yet still resolves its parent.
        let missing = directory.path().join("sub").join("..").join("new.txt");
        assert_eq!(
            lock_for(&directory.path().join("new.txt")),
            lock_for(&missing)
        );
    }

    #[cfg(unix)]
    #[test]
    fn default_lock_is_shared_by_symlink_alias_and_excludes_the_real_path() {
        let directory = tempfile::tempdir().unwrap();
        let real = directory.path().join("real.txt");
        let alias = directory.path().join("alias.txt");
        fs::write(&real, b"real").unwrap();
        std::os::unix::fs::symlink("real.txt", &alias).unwrap();
        assert_eq!(lock_for(&real), lock_for(&alias));
        assert_exclusive_locks(&real, &alias);
    }

    /// NTFS names differ only in case for the same file. Long names take the
    /// hashed lock prefix, so both the readable and the hashed forms are covered.
    #[cfg(windows)]
    #[test]
    fn default_lock_folds_windows_case_aliases_including_long_names() {
        let directory = tempfile::tempdir().unwrap();
        let upper = format!("{}X", "a".repeat(190));
        let lower = format!("{}x", "a".repeat(190));
        fs::write(directory.path().join(&upper), b"real").unwrap();
        assert_eq!(
            lock_for(&directory.path().join(&upper)),
            lock_for(&directory.path().join(&lower))
        );
        assert_exclusive_locks(
            &directory.path().join(&upper),
            &directory.path().join(&lower),
        );
        assert_eq!(
            lock_for(&directory.path().join("Report.TXT")),
            lock_for(&directory.path().join("report.txt"))
        );
    }

    /// A real-path writer and a symlink-alias writer that both expect the same
    /// content hash must not both succeed. Both start while the lock for the
    /// real file is held; the outcome is decided by serialization.
    #[cfg(unix)]
    #[test]
    fn alias_and_real_path_writers_with_same_expected_hash_conflict() {
        let directory = tempfile::tempdir().unwrap();
        let real = directory.path().join("real.txt");
        let alias = directory.path().join("alias.txt");
        fs::write(&real, b"start").unwrap();
        std::os::unix::fs::symlink("real.txt", &alias).unwrap();
        let expected = hash(b"start");
        let cwd = directory.path().to_path_buf();
        let held = {
            let context = ExecutionContext::unrestricted();
            acquire_path_lock(&lock_for(&real), Duration::from_secs(5), &context).unwrap()
        };
        let spawn_writer = |path: PathBuf, content: &'static str| {
            let expected = expected.clone();
            let cwd = cwd.clone();
            std::thread::spawn(move || {
                let args = serde_json::json!({
                    "path": path.to_str().unwrap(),
                    "expected_content_hash": expected,
                    "symlink_policy": "preserve",
                    "permissions_policy": "preserve",
                    "content": content,
                })
                .as_object()
                .unwrap()
                .clone();
                let context = ExecutionContext::unrestricted();
                write_atomic(&args, b"", &cwd, &context)
            })
        };
        let through_alias = spawn_writer(alias.clone(), "via-alias");
        let through_real = spawn_writer(real.clone(), "via-real");
        std::thread::sleep(Duration::from_millis(100));
        drop(held);
        let results = [through_alias.join().unwrap(), through_real.join().unwrap()];
        let successes = results.iter().filter(|result| result.is_ok()).count();
        assert_eq!(successes, 1, "exactly one conflicting write may succeed");
        assert!(results
            .iter()
            .filter_map(|result| result.as_ref().err())
            .all(|error| error.code == "conflict"));
    }

    fn path_args(path: &Path, extra: Value) -> Map<String, Value> {
        let mut args = serde_json::json!({ "path": path.to_str().unwrap() })
            .as_object()
            .unwrap()
            .clone();
        if let Value::Object(extra) = extra {
            args.extend(extra);
        }
        args
    }

    #[test]
    fn stat_reports_a_file_and_a_directory_with_typed_fields() {
        let directory = tempfile::tempdir().unwrap();
        let context = ExecutionContext::unrestricted();
        let file = directory.path().join("file.txt");
        fs::write(&file, b"hello").unwrap();
        let record = stat(&path_args(&file, Value::Null), directory.path(), &context).unwrap();
        assert_eq!(record["type"], "file");
        assert_eq!(record["size"], 5);
        assert!(record["mtime_ns"].as_i64().is_some(), "{record}");
        assert_eq!(record["mode"].is_u64(), cfg!(unix), "{record}");
        assert_eq!(record["read_only"].is_boolean(), cfg!(windows), "{record}");

        let subdirectory = directory.path().join("sub");
        fs::create_dir(&subdirectory).unwrap();
        let record = stat(
            &path_args(&subdirectory, Value::Null),
            directory.path(),
            &context,
        )
        .unwrap();
        assert_eq!(record["type"], "directory");
    }

    #[test]
    fn stat_of_an_absent_path_is_a_typed_result_not_an_error() {
        let directory = tempfile::tempdir().unwrap();
        let context = ExecutionContext::unrestricted();
        let missing = directory.path().join("missing");
        let record = stat(
            &path_args(&missing, Value::Null),
            directory.path(),
            &context,
        )
        .unwrap();
        assert_eq!(record["type"], "absent");
        assert!(record["size"].is_null());
        assert!(record["mtime_ns"].is_null());

        let file = directory.path().join("file.txt");
        fs::write(&file, b"").unwrap();
        let under_file = file.join("child");
        let record = stat(
            &path_args(&under_file, Value::Null),
            directory.path(),
            &context,
        )
        .unwrap();
        assert_eq!(record["type"], "absent");
    }

    #[test]
    fn stat_rejects_a_missing_path_argument() {
        let context = ExecutionContext::unrestricted();
        assert!(stat(&Map::new(), Path::new("/"), &context).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn stat_does_not_follow_a_trailing_symlink_unless_asked() {
        use std::os::unix::fs::symlink;
        let directory = tempfile::tempdir().unwrap();
        let context = ExecutionContext::unrestricted();
        let target = directory.path().join("target.txt");
        fs::write(&target, b"abc").unwrap();
        let link = directory.path().join("link");
        symlink(&target, &link).unwrap();

        let record = stat(&path_args(&link, Value::Null), directory.path(), &context).unwrap();
        assert_eq!(record["type"], "symlink");
        let record = stat(
            &path_args(&link, serde_json::json!({ "follow": true })),
            directory.path(),
            &context,
        )
        .unwrap();
        assert_eq!(record["type"], "file");
        assert_eq!(record["size"], 3);

        let dangling = directory.path().join("dangling");
        symlink(directory.path().join("nowhere"), &dangling).unwrap();
        let record = stat(
            &path_args(&dangling, Value::Null),
            directory.path(),
            &context,
        )
        .unwrap();
        assert_eq!(record["type"], "symlink");
        let record = stat(
            &path_args(&dangling, serde_json::json!({ "follow": true })),
            directory.path(),
            &context,
        )
        .unwrap();
        assert_eq!(record["type"], "absent");
    }

    #[test]
    fn realpath_resolves_an_existing_file_and_refuses_an_absent_one() {
        let directory = tempfile::tempdir().unwrap();
        let context = ExecutionContext::unrestricted();
        let file = directory.path().join("file.txt");
        fs::write(&file, b"").unwrap();
        let result = realpath(&path_args(&file, Value::Null), directory.path(), &context).unwrap();
        let expected = strip_verbatim(fs::canonicalize(&file).unwrap());
        assert_eq!(result["realpath"], expected.to_str().unwrap());

        let missing = directory.path().join("missing");
        let error = realpath(
            &path_args(&missing, Value::Null),
            directory.path(),
            &context,
        )
        .unwrap_err();
        assert_eq!(error.code, "not_found");
        assert_eq!(error.kind, AppletErrorKind::Absence);
    }

    #[cfg(unix)]
    #[test]
    fn realpath_resolves_symlinks_and_refuses_a_dangling_link() {
        use std::os::unix::fs::symlink;
        let directory = tempfile::tempdir().unwrap();
        let context = ExecutionContext::unrestricted();
        let real_directory = directory.path().join("real");
        fs::create_dir(&real_directory).unwrap();
        let file = real_directory.join("file.txt");
        fs::write(&file, b"").unwrap();
        let link = directory.path().join("link");
        symlink(&real_directory, &link).unwrap();

        let result = realpath(
            &path_args(&link.join("file.txt"), Value::Null),
            directory.path(),
            &context,
        )
        .unwrap();
        let expected = fs::canonicalize(&file).unwrap();
        assert_eq!(result["realpath"], expected.to_str().unwrap());

        let dangling = directory.path().join("dangling");
        symlink(directory.path().join("nowhere"), &dangling).unwrap();
        assert!(realpath(
            &path_args(&dangling, Value::Null),
            directory.path(),
            &context
        )
        .is_err());
    }

    fn copy_args(from: &Path, to: &Path, extra: Value) -> Map<String, Value> {
        let mut args = serde_json::json!({
            "from": from.to_str().unwrap(),
            "to": to.to_str().unwrap(),
        })
        .as_object()
        .unwrap()
        .clone();
        if let Value::Object(extra) = extra {
            args.extend(extra);
        }
        args
    }

    /// Staged `.tmp` files left behind. The advisory lock file is retained on
    /// purpose, so it is not counted.
    fn temporary_count(directory: &Path) -> usize {
        fs::read_dir(directory)
            .unwrap()
            .filter(|entry| {
                entry
                    .as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".tmp")
            })
            .count()
    }

    #[test]
    fn copy_plain_file_copies_bytes_and_reports_a_new_destination() {
        let directory = tempfile::tempdir().unwrap();
        let context = ExecutionContext::unrestricted();
        let source = directory.path().join("source.txt");
        let destination = directory.path().join("copy.txt");
        fs::write(&source, b"hello copy").unwrap();
        let record = copy(
            &copy_args(&source, &destination, Value::Null),
            directory.path(),
            &context,
        )
        .unwrap();
        assert_eq!(record["bytes_copied"].as_u64(), Some(10), "{record}");
        assert_eq!(record["replaced"], false, "{record}");
        assert_eq!(fs::read(&destination).unwrap(), b"hello copy");
        assert_eq!(fs::read(&source).unwrap(), b"hello copy");
    }

    #[test]
    fn copy_refuses_an_existing_destination_unless_overwrite_is_true() {
        let directory = tempfile::tempdir().unwrap();
        let context = ExecutionContext::unrestricted();
        let source = directory.path().join("source.txt");
        let destination = directory.path().join("keep.txt");
        fs::write(&source, b"new").unwrap();
        fs::write(&destination, b"old").unwrap();
        let error = copy(
            &copy_args(&source, &destination, Value::Null),
            directory.path(),
            &context,
        )
        .unwrap_err();
        assert_eq!(error.code, "conflict");
        assert_eq!(fs::read(&destination).unwrap(), b"old");
    }

    #[test]
    fn copy_overwrite_replaces_the_destination_and_reports_it() {
        let directory = tempfile::tempdir().unwrap();
        let context = ExecutionContext::unrestricted();
        let source = directory.path().join("source.txt");
        let destination = directory.path().join("target.txt");
        fs::write(&source, b"fresh bytes").unwrap();
        fs::write(&destination, b"stale").unwrap();
        let record = copy(
            &copy_args(
                &source,
                &destination,
                serde_json::json!({ "overwrite": true }),
            ),
            directory.path(),
            &context,
        )
        .unwrap();
        assert_eq!(record["replaced"], true, "{record}");
        assert_eq!(record["bytes_copied"].as_u64(), Some(11), "{record}");
        assert_eq!(fs::read(&destination).unwrap(), b"fresh bytes");
        assert_eq!(
            temporary_count(directory.path()),
            0,
            "no temporary may remain"
        );
    }

    #[test]
    fn copy_failure_midway_with_overwrite_leaves_the_old_destination_intact() {
        // Injected fault: the budget checkpoint fails after a few dozen calls.
        // A 5 MB source is 80 chunks, so the failure lands inside the streaming
        // loop, after the staged temporary has received data.
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source.bin");
        let destination = directory.path().join("target.bin");
        fs::write(&source, vec![7u8; 5 * 1024 * 1024]).unwrap();
        fs::write(&destination, b"old content").unwrap();
        let calls = std::cell::Cell::new(0usize);
        let checkpoint = || {
            calls.set(calls.get() + 1);
            if calls.get() > 40 {
                Err(ExecutionBudgetExceeded::Cancelled)
            } else {
                Ok(())
            }
        };
        let context = ExecutionContext::new(&checkpoint);
        let error = copy(
            &copy_args(
                &source,
                &destination,
                serde_json::json!({ "overwrite": true }),
            ),
            directory.path(),
            &context,
        )
        .unwrap_err();
        assert_eq!(error.kind, AppletErrorKind::Cancelled);
        assert_eq!(fs::read(&destination).unwrap(), b"old content");
        assert_eq!(
            temporary_count(directory.path()),
            0,
            "no temporary may remain"
        );
    }

    #[test]
    fn copy_failure_midway_without_overwrite_removes_the_partial_destination() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source.bin");
        let destination = directory.path().join("new.bin");
        fs::write(&source, vec![3u8; 5 * 1024 * 1024]).unwrap();
        let calls = std::cell::Cell::new(0usize);
        let checkpoint = || {
            calls.set(calls.get() + 1);
            if calls.get() > 40 {
                Err(ExecutionBudgetExceeded::Cancelled)
            } else {
                Ok(())
            }
        };
        let context = ExecutionContext::new(&checkpoint);
        let error = copy(
            &copy_args(&source, &destination, Value::Null),
            directory.path(),
            &context,
        )
        .unwrap_err();
        assert_eq!(error.kind, AppletErrorKind::Cancelled);
        assert!(
            !destination.exists(),
            "a failed copy must not leave its partial file"
        );
    }

    #[test]
    fn copy_refuses_the_same_file_before_writing() {
        let directory = tempfile::tempdir().unwrap();
        let context = ExecutionContext::unrestricted();
        let file = directory.path().join("same.txt");
        fs::write(&file, b"keep").unwrap();
        fs::create_dir(directory.path().join("sub")).unwrap();
        let spelled = directory.path().join("sub").join("..").join("same.txt");
        for overwrite in [false, true] {
            let error = copy(
                &copy_args(
                    &file,
                    &spelled,
                    serde_json::json!({ "overwrite": overwrite }),
                ),
                directory.path(),
                &context,
            )
            .unwrap_err();
            assert_eq!(error.code, "invalid_request");
            assert!(error.message.contains("same file"), "{}", error.message);
            assert_eq!(fs::read(&file).unwrap(), b"keep");
        }
        assert_eq!(
            temporary_count(directory.path()),
            0,
            "no temporary may remain"
        );
    }

    #[test]
    fn copy_refuses_a_directory_destination_and_a_directory_source() {
        let directory = tempfile::tempdir().unwrap();
        let context = ExecutionContext::unrestricted();
        let source = directory.path().join("source.txt");
        fs::write(&source, b"data").unwrap();
        let destination_directory = directory.path().join("dest-dir");
        fs::create_dir(&destination_directory).unwrap();
        let error = copy(
            &copy_args(
                &source,
                &destination_directory,
                serde_json::json!({ "overwrite": true }),
            ),
            directory.path(),
            &context,
        )
        .unwrap_err();
        assert_eq!(error.code, "invalid_request");
        assert!(error.message.contains("directory"), "{}", error.message);
        assert!(destination_directory.is_dir());

        let source_directory = directory.path().join("src-dir");
        fs::create_dir(&source_directory).unwrap();
        let error = copy(
            &copy_args(
                &source_directory,
                &directory.path().join("out.txt"),
                Value::Null,
            ),
            directory.path(),
            &context,
        )
        .unwrap_err();
        assert_eq!(error.code, "invalid_request");
        assert!(
            error.message.contains("not a regular file"),
            "{}",
            error.message
        );
    }

    #[test]
    fn copy_of_an_absent_source_is_an_absence_error() {
        let directory = tempfile::tempdir().unwrap();
        let context = ExecutionContext::unrestricted();
        let error = copy(
            &copy_args(
                &directory.path().join("missing"),
                &directory.path().join("out.txt"),
                Value::Null,
            ),
            directory.path(),
            &context,
        )
        .unwrap_err();
        assert_eq!(error.code, "not_found");
        assert_eq!(error.kind, AppletErrorKind::Absence);
    }

    #[test]
    fn copy_streams_five_megabytes_byte_for_byte() {
        let directory = tempfile::tempdir().unwrap();
        let context = ExecutionContext::unrestricted();
        let source = directory.path().join("big.bin");
        let destination = directory.path().join("big-copy.bin");
        let data: Vec<u8> = (0..5 * 1024 * 1024)
            .map(|index| (index % 251) as u8)
            .collect();
        fs::write(&source, &data).unwrap();
        let record = copy(
            &copy_args(&source, &destination, Value::Null),
            directory.path(),
            &context,
        )
        .unwrap();
        assert_eq!(record["bytes_copied"].as_u64(), Some(data.len() as u64));
        assert!(fs::read(&destination).unwrap() == data);
    }

    #[cfg(unix)]
    #[test]
    fn copy_refuses_a_symlink_source_unless_follow_is_true() {
        use std::os::unix::fs::symlink;
        let directory = tempfile::tempdir().unwrap();
        let context = ExecutionContext::unrestricted();
        let target = directory.path().join("target.txt");
        fs::write(&target, b"secret").unwrap();
        let link = directory.path().join("link");
        symlink(&target, &link).unwrap();
        let destination = directory.path().join("out.txt");

        let error = copy(
            &copy_args(&link, &destination, Value::Null),
            directory.path(),
            &context,
        )
        .unwrap_err();
        assert_eq!(error.code, "invalid_request");
        assert!(
            error.message.contains("without follow"),
            "{}",
            error.message
        );
        assert!(!destination.exists());

        let record = copy(
            &copy_args(&link, &destination, serde_json::json!({ "follow": true })),
            directory.path(),
            &context,
        )
        .unwrap();
        assert_eq!(record["bytes_copied"].as_u64(), Some(6));
        assert_eq!(fs::read(&destination).unwrap(), b"secret");
    }

    #[cfg(unix)]
    #[test]
    fn copy_refuses_a_symlink_destination_even_with_overwrite() {
        use std::os::unix::fs::symlink;
        let directory = tempfile::tempdir().unwrap();
        let context = ExecutionContext::unrestricted();
        let target = directory.path().join("target.txt");
        fs::write(&target, b"original").unwrap();
        let link = directory.path().join("dest-link");
        symlink(&target, &link).unwrap();
        let source = directory.path().join("source.txt");
        fs::write(&source, b"new").unwrap();

        let error = copy(
            &copy_args(&source, &link, serde_json::json!({ "overwrite": true })),
            directory.path(),
            &context,
        )
        .unwrap_err();
        assert_eq!(error.code, "invalid_request");
        assert_eq!(fs::read(&target).unwrap(), b"original");
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
    }

    #[cfg(unix)]
    #[test]
    fn copy_carries_permission_bits_but_never_setuid_setgid_or_sticky() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let context = ExecutionContext::unrestricted();
        let source = directory.path().join("tool.sh");
        fs::write(&source, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o7755)).unwrap();
        let destination = directory.path().join("tool-copy.sh");
        copy(
            &copy_args(&source, &destination, Value::Null),
            directory.path(),
            &context,
        )
        .unwrap();
        let mode = fs::metadata(&destination).unwrap().permissions().mode();
        assert_eq!(mode & 0o7777, 0o755, "only the rwx bits may be carried");
    }

    fn move_args(from: &Path, to: &Path, extra: Value) -> Map<String, Value> {
        copy_args(from, to, extra)
    }

    /// Fault injection for the move steps. Each field fails one step; every
    /// other step is the real filesystem operation.
    #[derive(Default)]
    struct InjectedSteps {
        /// The next rename or hard link fails with a cross-device error. Only
        /// the first call fails, so the copy fallback's own placement succeeds.
        cross_device: std::cell::Cell<bool>,
        /// The copy stops after this many bytes with an error.
        fail_copy_after: Option<u64>,
        /// The copy writes the bytes with the first one altered.
        corrupt_copy: bool,
        /// The destination appears just before the no-clobber placement.
        dest_appears_first: bool,
        /// Removing the source name fails.
        fail_unlink: bool,
    }

    impl MoveSteps for InjectedSteps {
        fn rename_over(&self, from: &Path, to: &Path) -> std::io::Result<()> {
            if self.cross_device.replace(false) {
                return Err(std::io::Error::from(std::io::ErrorKind::CrossesDevices));
            }
            fs::rename(from, to)
        }

        fn link_new(&self, from: &Path, to: &Path) -> std::io::Result<()> {
            if self.cross_device.replace(false) {
                return Err(std::io::Error::from(std::io::ErrorKind::CrossesDevices));
            }
            if self.dest_appears_first {
                fs::write(to, b"appeared late")?;
            }
            fs::hard_link(from, to)
        }

        fn unlink_source(&self, path: &Path) -> std::io::Result<()> {
            if self.fail_unlink {
                return Err(std::io::Error::other("injected unlink failure"));
            }
            fs::remove_file(path)
        }

        fn copy_bytes(
            &self,
            source: &mut File,
            destination: &mut File,
            destination_path: &Path,
            context: &ExecutionContext<'_>,
        ) -> Result<u64, AppletError> {
            if let Some(limit) = self.fail_copy_after {
                let mut partial = (&mut *source).take(limit);
                copy_chunked(&mut partial, destination, destination_path, context)?;
                return Err(failed(
                    "io_error",
                    "injected failure midway through the copy",
                ));
            }
            if self.corrupt_copy {
                let mut bytes = Vec::new();
                source
                    .read_to_end(&mut bytes)
                    .map_err(|error| io_error(error, "reading source file"))?;
                if let Some(first) = bytes.first_mut() {
                    *first ^= 0xff;
                }
                destination
                    .write_all(&bytes)
                    .map_err(|error| io_error(error, "writing temporary file"))?;
                return Ok(bytes.len() as u64);
            }
            copy_chunked(source, destination, destination_path, context)
        }
    }

    #[test]
    fn move_renames_a_file_and_reports_the_rename_path() {
        let directory = tempfile::tempdir().unwrap();
        let context = ExecutionContext::unrestricted();
        let source = directory.path().join("source.txt");
        let destination = directory.path().join("moved.txt");
        fs::write(&source, b"hello move").unwrap();
        let record = move_file(
            &move_args(&source, &destination, Value::Null),
            directory.path(),
            &context,
        )
        .unwrap();
        assert_eq!(record["bytes"].as_u64(), Some(10), "{record}");
        assert_eq!(record["replaced"], false, "{record}");
        assert_eq!(record["method"], "rename", "{record}");
        assert_eq!(fs::read(&destination).unwrap(), b"hello move");
        assert!(!source.exists());
        assert_eq!(temporary_count(directory.path()), 0);
    }

    #[test]
    fn move_refuses_an_existing_destination_unless_overwrite_is_true() {
        let directory = tempfile::tempdir().unwrap();
        let context = ExecutionContext::unrestricted();
        let source = directory.path().join("source.txt");
        let destination = directory.path().join("target.txt");
        fs::write(&source, b"new").unwrap();
        fs::write(&destination, b"old").unwrap();

        let error = move_file(
            &move_args(&source, &destination, Value::Null),
            directory.path(),
            &context,
        )
        .unwrap_err();
        assert_eq!(error.code, "conflict");
        assert_eq!(fs::read(&source).unwrap(), b"new");
        assert_eq!(fs::read(&destination).unwrap(), b"old");

        let record = move_file(
            &move_args(
                &source,
                &destination,
                serde_json::json!({ "overwrite": true }),
            ),
            directory.path(),
            &context,
        )
        .unwrap();
        assert_eq!(record["replaced"], true, "{record}");
        assert_eq!(record["method"], "rename", "{record}");
        assert_eq!(fs::read(&destination).unwrap(), b"new");
        assert!(!source.exists());
    }

    #[test]
    fn move_refuses_the_same_file_before_anything_changes() {
        let directory = tempfile::tempdir().unwrap();
        let context = ExecutionContext::unrestricted();
        let source = directory.path().join("same.txt");
        fs::write(&source, b"keep").unwrap();
        let overwrite = serde_json::json!({ "overwrite": true });

        let error = move_file(
            &move_args(&source, &source, overwrite.clone()),
            directory.path(),
            &context,
        )
        .unwrap_err();
        assert_eq!(error.code, "invalid_request");
        assert!(error.message.contains("same file"), "{}", error.message);
        assert_eq!(fs::read(&source).unwrap(), b"keep");

        #[cfg(unix)]
        {
            // A hard link names the same device and inode, so it is the same file.
            let alias = directory.path().join("alias.txt");
            fs::hard_link(&source, &alias).unwrap();
            let error = move_file(
                &move_args(&source, &alias, overwrite),
                directory.path(),
                &context,
            )
            .unwrap_err();
            assert!(error.message.contains("same file"), "{}", error.message);
            assert_eq!(fs::read(&source).unwrap(), b"keep");
            assert_eq!(fs::read(&alias).unwrap(), b"keep");
        }
    }

    #[test]
    fn move_refuses_a_directory_source_and_a_directory_destination() {
        let directory = tempfile::tempdir().unwrap();
        let context = ExecutionContext::unrestricted();
        let folder = directory.path().join("folder");
        fs::create_dir(&folder).unwrap();
        let file = directory.path().join("file.txt");
        fs::write(&file, b"data").unwrap();

        let error = move_file(
            &move_args(&folder, &directory.path().join("out"), Value::Null),
            directory.path(),
            &context,
        )
        .unwrap_err();
        assert_eq!(error.code, "invalid_request");
        assert!(folder.is_dir());

        for overwrite in [false, true] {
            let error = move_file(
                &move_args(
                    &file,
                    &folder,
                    serde_json::json!({ "overwrite": overwrite }),
                ),
                directory.path(),
                &context,
            )
            .unwrap_err();
            assert!(
                error.message.contains("destination is a directory"),
                "{}",
                error.message
            );
        }
        assert_eq!(fs::read(&file).unwrap(), b"data");
    }

    #[cfg(unix)]
    #[test]
    fn move_refuses_a_symlink_source_and_a_symlink_destination() {
        use std::os::unix::fs::symlink;
        let directory = tempfile::tempdir().unwrap();
        let context = ExecutionContext::unrestricted();
        let target = directory.path().join("target.txt");
        fs::write(&target, b"secret").unwrap();
        let link = directory.path().join("link");
        symlink(&target, &link).unwrap();

        let error = move_file(
            &move_args(&link, &directory.path().join("out.txt"), Value::Null),
            directory.path(),
            &context,
        )
        .unwrap_err();
        assert_eq!(error.code, "invalid_request");
        assert!(error.message.contains("symbolic link"), "{}", error.message);
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read(&target).unwrap(), b"secret");

        let source = directory.path().join("source.txt");
        fs::write(&source, b"payload").unwrap();
        let dest_link = directory.path().join("dest-link");
        symlink(&target, &dest_link).unwrap();
        let error = move_file(
            &move_args(
                &source,
                &dest_link,
                serde_json::json!({ "overwrite": true }),
            ),
            directory.path(),
            &context,
        )
        .unwrap_err();
        assert!(error.message.contains("symbolic link"), "{}", error.message);
        assert_eq!(fs::read(&source).unwrap(), b"payload");
        assert_eq!(fs::read(&target).unwrap(), b"secret");
    }

    #[test]
    fn move_of_an_absent_source_is_a_not_found_error() {
        let directory = tempfile::tempdir().unwrap();
        let context = ExecutionContext::unrestricted();
        let error = move_file(
            &move_args(
                &directory.path().join("missing.txt"),
                &directory.path().join("out.txt"),
                Value::Null,
            ),
            directory.path(),
            &context,
        )
        .unwrap_err();
        assert_eq!(error.code, "not_found");
    }

    #[test]
    fn move_that_loses_a_race_to_a_new_destination_does_not_clobber_it() {
        let directory = tempfile::tempdir().unwrap();
        let context = ExecutionContext::unrestricted();
        let source = directory.path().join("source.txt");
        let destination = directory.path().join("dest.txt");
        fs::write(&source, b"mine").unwrap();
        let steps = InjectedSteps {
            dest_appears_first: true,
            ..InjectedSteps::default()
        };
        let error = move_locked(&source, &destination, false, &steps, &context).unwrap_err();
        assert_eq!(error.code, "conflict", "{}", error.message);
        assert_eq!(fs::read(&source).unwrap(), b"mine");
        assert_eq!(fs::read(&destination).unwrap(), b"appeared late");
    }

    #[test]
    fn move_whose_source_removal_fails_reports_that_both_files_exist() {
        let directory = tempfile::tempdir().unwrap();
        let context = ExecutionContext::unrestricted();
        let source = directory.path().join("source.txt");
        let destination = directory.path().join("dest.txt");
        fs::write(&source, b"kept twice").unwrap();
        let steps = InjectedSteps {
            fail_unlink: true,
            ..InjectedSteps::default()
        };
        let error = move_locked(&source, &destination, false, &steps, &context).unwrap_err();
        assert_eq!(error.code, "uncertain_effect");
        assert!(
            error.message.contains("both files exist"),
            "{}",
            error.message
        );
        assert_eq!(fs::read(&source).unwrap(), b"kept twice");
        assert_eq!(fs::read(&destination).unwrap(), b"kept twice");
    }

    #[test]
    fn cross_device_rename_falls_back_to_a_verified_copy_without_overwrite() {
        let directory = tempfile::tempdir().unwrap();
        let context = ExecutionContext::unrestricted();
        let source = directory.path().join("source.txt");
        let destination = directory.path().join("dest.txt");
        fs::write(&source, b"across devices").unwrap();
        let steps = InjectedSteps {
            cross_device: std::cell::Cell::new(true),
            ..InjectedSteps::default()
        };
        let record = move_locked(&source, &destination, false, &steps, &context).unwrap();
        assert_eq!(record["method"], "copy", "{record}");
        assert_eq!(record["bytes"].as_u64(), Some(14), "{record}");
        assert_eq!(record["replaced"], false, "{record}");
        assert_eq!(fs::read(&destination).unwrap(), b"across devices");
        assert!(!source.exists());
        assert_eq!(temporary_count(directory.path()), 0);
    }

    #[test]
    fn cross_device_fallback_with_overwrite_replaces_the_destination() {
        let directory = tempfile::tempdir().unwrap();
        let context = ExecutionContext::unrestricted();
        let source = directory.path().join("source.txt");
        let destination = directory.path().join("dest.txt");
        fs::write(&source, b"fresh").unwrap();
        fs::write(&destination, b"stale").unwrap();
        let steps = InjectedSteps {
            cross_device: std::cell::Cell::new(true),
            ..InjectedSteps::default()
        };
        let record = move_locked(&source, &destination, true, &steps, &context).unwrap();
        assert_eq!(record["method"], "copy", "{record}");
        assert_eq!(record["replaced"], true, "{record}");
        assert_eq!(fs::read(&destination).unwrap(), b"fresh");
        assert!(!source.exists());
        assert_eq!(temporary_count(directory.path()), 0);
    }

    #[test]
    fn copy_fallback_failing_midway_keeps_the_source_and_removes_its_partial_copy() {
        let directory = tempfile::tempdir().unwrap();
        let context = ExecutionContext::unrestricted();
        let source = directory.path().join("source.txt");
        let destination = directory.path().join("dest.txt");
        fs::write(&source, b"0123456789").unwrap();
        let steps = InjectedSteps {
            cross_device: std::cell::Cell::new(true),
            fail_copy_after: Some(4),
            ..InjectedSteps::default()
        };
        let error = move_locked(&source, &destination, false, &steps, &context).unwrap_err();
        assert_eq!(error.code, "io_error", "{}", error.message);
        assert_eq!(fs::read(&source).unwrap(), b"0123456789");
        assert!(!destination.exists());
        assert_eq!(temporary_count(directory.path()), 0);
    }

    #[test]
    fn copy_fallback_failing_midway_with_overwrite_keeps_the_old_destination() {
        let directory = tempfile::tempdir().unwrap();
        let context = ExecutionContext::unrestricted();
        let source = directory.path().join("source.txt");
        let destination = directory.path().join("dest.txt");
        fs::write(&source, b"0123456789").unwrap();
        fs::write(&destination, b"old").unwrap();
        let steps = InjectedSteps {
            cross_device: std::cell::Cell::new(true),
            fail_copy_after: Some(4),
            ..InjectedSteps::default()
        };
        let error = move_locked(&source, &destination, true, &steps, &context).unwrap_err();
        assert_eq!(error.code, "io_error", "{}", error.message);
        assert_eq!(fs::read(&source).unwrap(), b"0123456789");
        assert_eq!(fs::read(&destination).unwrap(), b"old");
        assert_eq!(temporary_count(directory.path()), 0);
    }

    #[test]
    fn copy_fallback_that_does_not_verify_is_removed_and_the_source_kept() {
        let directory = tempfile::tempdir().unwrap();
        let context = ExecutionContext::unrestricted();
        let source = directory.path().join("source.txt");
        let destination = directory.path().join("dest.txt");
        fs::write(&source, b"verify me").unwrap();
        let steps = InjectedSteps {
            cross_device: std::cell::Cell::new(true),
            corrupt_copy: true,
            ..InjectedSteps::default()
        };
        let error = move_locked(&source, &destination, false, &steps, &context).unwrap_err();
        assert_eq!(error.code, "io_error", "{}", error.message);
        assert!(
            error.message.contains("does not match"),
            "{}",
            error.message
        );
        assert_eq!(fs::read(&source).unwrap(), b"verify me");
        assert!(!destination.exists());
        assert_eq!(temporary_count(directory.path()), 0);
    }

    #[test]
    fn copy_fallback_whose_source_removal_fails_reports_that_both_files_exist() {
        let directory = tempfile::tempdir().unwrap();
        let context = ExecutionContext::unrestricted();
        let source = directory.path().join("source.txt");
        let destination = directory.path().join("dest.txt");
        fs::write(&source, b"verified bytes").unwrap();
        let steps = InjectedSteps {
            cross_device: std::cell::Cell::new(true),
            fail_unlink: true,
            ..InjectedSteps::default()
        };
        let error = move_locked(&source, &destination, false, &steps, &context).unwrap_err();
        assert_eq!(error.code, "uncertain_effect", "{}", error.message);
        assert!(
            error.message.contains("both files exist"),
            "{}",
            error.message
        );
        assert_eq!(fs::read(&source).unwrap(), b"verified bytes");
        assert_eq!(fs::read(&destination).unwrap(), b"verified bytes");
        assert_eq!(temporary_count(directory.path()), 0);
    }

    #[test]
    fn cross_device_is_recognised_by_kind_or_by_the_os_code() {
        assert!(is_cross_device(&std::io::Error::from(
            std::io::ErrorKind::CrossesDevices
        )));
        assert!(is_cross_device(&std::io::Error::from_raw_os_error(
            CROSS_DEVICE_OS_CODE
        )));
        assert!(!is_cross_device(&std::io::Error::from(
            std::io::ErrorKind::AlreadyExists
        )));
        assert!(!is_cross_device(&std::io::Error::from(
            std::io::ErrorKind::NotFound
        )));
    }
}
