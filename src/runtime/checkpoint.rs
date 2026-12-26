//! Durable journal for opt-in, resumable finite and service execution.
use crate::ast::Value;
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, BufRead, Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::unix::ffi::{OsStrExt, OsStringExt};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

#[path = "../platform/publish.rs"]
#[allow(dead_code)]
mod publish;

pub(super) mod elements;
#[cfg(feature = "graph")]
pub(crate) mod graph;
pub(crate) mod resolutions;

/// The `kind` a graph run's journal body carries. It lives here rather than in the graph
/// module so a build without graph support still recognizes and refuses a graph checkpoint.
pub(crate) const GRAPH_KIND: &str = "graph";

/// Whether a journal body belongs to a graph run.
pub(crate) fn is_graph_body(body: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|value| {
            value
                .get("kind")
                .and_then(|kind| kind.as_str())
                .map(|kind| kind == GRAPH_KIND)
        })
        .unwrap_or(false)
}
#[allow(dead_code)]
mod leaf_cursor;
// `checkpoint status` reads the element log with the runtime's line bound.
#[cfg(all(feature = "agent-advisory", not(target_arch = "wasm32")))]
pub(crate) use elements::element_line_limit;
use elements::ElementReplay;

#[cfg(test)]
mod lane_v3_tests;

const LEGACY_JOURNAL_VERSION: u32 = 1;
/// Version 2 keeps completed nodes inline in the journal.
const INLINE_JOURNAL_VERSION: u32 = 2;
/// The longest completed-node or graph log line read back. Writers stay below it:
/// a completed node line holds only ids and paths, and a graph record is capped at
/// 16 MiB when it is written (#187).
pub(super) const MAX_CHECKPOINT_LOG_LINE: usize = 16 * 1024 * 1024;
/// Version 3 keeps completed nodes in the append-only `completed.jsonl` log and
/// records only how many lines are committed, plus their chain digest.
const SEGMENTED_JOURNAL_VERSION: u32 = 3;
/// Version 4 adds the per-element log `elements.jsonl` for top-level `for each`
/// and `parallel for each` nodes.
const ELEMENTS_JOURNAL_VERSION: u32 = 4;
/// Version 5 is the one version gate for every journal. It adds mode `graph`:
/// `journal.json` holds the graph's committed count and in-flight set, and
/// `graph.jsonl` holds its completed nodes. Older builds refuse it by version.
/// Version 6 marks the in-flight node's element kind (`for_each` or
/// `parallel_for_each`) so `checkpoint resolve` can tell element nodes from
/// plain nodes and sequential loops from parallel groups. Older builds refuse
/// it by version; this build reads versions 1 through 6, treating a missing
/// marker as a pre-marking journal and failing closed where the kind matters.
const JOURNAL_VERSION: u32 = 6;
/// Version 5 added step ids. Version 6 journals carry the same body plus the
/// optional in-flight `element_kind` marker.
const STEP_ID_JOURNAL_VERSION: u32 = 5;
const COMPLETED_LOG: &str = "completed.jsonl";
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Settings for one checkpoint directory. The directory holds an exclusive lock,
/// a checksummed journal, and content-addressed state blobs.
#[derive(Debug, Clone)]
pub struct CheckpointOptions {
    pub directory: PathBuf,
    pub program_path: PathBuf,
    pub resume: bool,
    pub retry_uncertain: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct ExecutionState {
    pub cwd: PathBuf,
    pub output: Vec<u8>,
    pub bindings: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct CompletedNode {
    pub fingerprint: String,
    pub start: usize,
    /// Exclusive step index.
    pub end: usize,
    /// The id of the node's first step, from `ast::step_ids`. Resume matches the node
    /// by this id, so a node is identified by its statement, not its position. Absent
    /// in journals written before step ids were recorded; those match by index.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_id: Option<String>,
    /// The node's source line when it was recorded, for resume diagnostics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    #[serde(with = "path_serde")]
    pub cwd_before: PathBuf,
}

mod path_serde {
    use super::EncodedPath;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::path::{Path, PathBuf};

    pub fn serialize<S>(path: &Path, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        EncodedPath::from_path(path).serialize(serializer)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<PathBuf, D::Error>
    where
        D: Deserializer<'de>,
    {
        EncodedPath::deserialize(deserializer).map(|path| path.to_path())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Running,
    Failed,
    Interrupted,
    Completed,
    Idle,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    input_signature: Option<String>,
    /// Set when the input signature is the keyed form. A journal without the marker predates
    /// the keyed form and may match the legacy unkeyed digest once; a marked journal never may.
    #[serde(default, skip_serializing_if = "is_false")]
    keyed_inputs: bool,
    program_path: EncodedPath,
    initial_cwd: EncodedPath,
    mode: String,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Lineage digest of a journal identity: SHA-256 over a length-prefixed encoding of the
/// program path, the initial working directory, the execution mode and the keyed input
/// signature. Each of those is checked on every resume, so the digest is the same for a
/// run and its resumes. The input signature is an HMAC-SHA256 under the per-user input
/// key over each input's kind and value, so no raw input value is hashed or stored here.
/// The legacy unkeyed signature is a plain hash of the input values, which could be
/// guessed offline, so an identity that holds it has no lineage digest.
#[cfg(feature = "records")]
fn lineage_digest_of(identity: &Identity) -> Result<String> {
    let signature = match (identity.input_signature.as_deref(), identity.keyed_inputs) {
        (Some(keyed), true) => Some(keyed),
        (None, false) => None,
        _ => bail!(
            "the checkpoint identity holds an unkeyed input digest, so it has no lineage digest"
        ),
    };
    let mut encoding = Vec::new();
    push_lineage_field(&mut encoding, b"execute.checkpoint-lineage-v1");
    push_lineage_field(&mut encoding, &identity.program_path.0);
    push_lineage_field(&mut encoding, &identity.initial_cwd.0);
    push_lineage_field(&mut encoding, identity.mode.as_bytes());
    match signature {
        Some(keyed) => {
            encoding.push(1);
            push_lineage_field(&mut encoding, keyed.as_bytes());
        }
        None => encoding.push(0),
    }
    Ok(format!("{:x}", Sha256::digest(&encoding)))
}

#[cfg(feature = "records")]
fn push_lineage_field(encoding: &mut Vec<u8>, bytes: &[u8]) {
    encoding.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    encoding.extend_from_slice(bytes);
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct EncodedPath(Vec<u8>);

impl<'de> Deserialize<'de> for EncodedPath {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let bytes = Vec::<u8>::deserialize(deserializer)?;
        #[cfg(windows)]
        if bytes.len() % 2 != 0 {
            return Err(serde::de::Error::custom(
                "Windows checkpoint path must contain complete UTF-16 units",
            ));
        }
        Ok(Self(bytes))
    }
}
impl EncodedPath {
    fn from_path(path: &Path) -> Self {
        #[cfg(unix)]
        {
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
    }
    fn to_path(&self) -> PathBuf {
        #[cfg(unix)]
        {
            PathBuf::from(std::ffi::OsString::from_vec(self.0.clone()))
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStringExt;
            let wide: Vec<u16> = self
                .0
                .as_chunks::<2>()
                .0
                .iter()
                .map(|v| u16::from_le_bytes([v[0], v[1]]))
                .collect();
            PathBuf::from(std::ffi::OsString::from_wide(&wide))
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BlobRef {
    sha256: String,
    length: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotRef {
    cwd: EncodedPath,
    output: BlobRef,
    bindings: BTreeMap<String, BlobRef>,
}

/// What a checkpoint node records when it begins.
pub(super) struct NodeBegin<'a> {
    pub fingerprint: &'a str,
    /// Inclusive first step index.
    pub start: usize,
    /// Exclusive step index.
    pub end: usize,
    /// The first step's source line.
    pub line: usize,
    pub cwd_before: &'a Path,
    pub retry_safe: bool,
    /// The first step's id, from `ast::step_ids`.
    pub step_id: Option<String>,
    /// Which element-node kind this node is, if it tracks per-element records.
    /// `None` for plain nodes. The marker lets resolve and resume tell element
    /// nodes from plain nodes without the program.
    pub element_kind: Option<ElementNodeKind>,
}

/// Which per-element tracking an in-flight node uses (#536). Sequential
/// `for each` loops replay committed output and bindings per element; parallel
/// (`parallel for each`) groups replay only whole-element results, so their
/// elements resolve as retry, never as committed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ElementNodeKind {
    ForEach,
    ParallelForEach,
}

/// One process launched for an in-flight node. Recorded so that a resume can tell
/// whether a process from a killed run is still alive. `start_time` and `boot_id`
/// together identify the process, so a reused pid is not mistaken for the original.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProcessRecord {
    pub(crate) pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) process_group: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) boot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) start_time: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) step_id: Option<String>,
}

/// Active journal state shared between a `Journal` and `spawn.rs` on the same
/// thread so launched stage processes are durably recorded in `journal.json`
/// before returning control and cleared once reaped.
struct ActiveJournalRecorder {
    directory: PathBuf,
    #[cfg(unix)]
    directory_handle: Option<File>,
    generation: u64,
    snapshot: Option<JournalDisk>,
    processes: Vec<ProcessRecord>,
    pending_emission: Option<PendingEmission>,
    failed: bool,
}

impl ActiveJournalRecorder {
    fn new(directory: PathBuf) -> Self {
        Self {
            directory,
            #[cfg(unix)]
            directory_handle: None,
            generation: 0,
            snapshot: None,
            processes: Vec::new(),
            pending_emission: None,
            failed: false,
        }
    }

    fn persist_snapshot(&mut self) -> Result<()> {
        let Some(disk) = self.snapshot.as_mut() else {
            return Ok(());
        };
        if let Some(node) = disk.in_flight.as_mut() {
            node.processes = self.processes.clone();
        } else {
            return Ok(());
        }
        let result = {
            #[cfg(unix)]
            {
                let handle = self
                    .directory_handle
                    .as_ref()
                    .context("missing pinned checkpoint directory handle")?;
                write_envelope(
                    &self.directory,
                    handle,
                    disk,
                    "checkpoint journal",
                    "checkpoint.journal.body.write",
                    Some("checkpoint.journal.header.write"),
                )
            }
            #[cfg(not(unix))]
            {
                write_envelope(
                    &self.directory,
                    disk,
                    "checkpoint journal",
                    "checkpoint.journal.body.write",
                    Some("checkpoint.journal.header.write"),
                )
            }
        };
        if result.is_err() {
            self.failed = true;
        }
        result
    }
}

thread_local! {
    static ACTIVE_PROCESS_RECORDER: std::cell::RefCell<
        Option<std::sync::Arc<std::sync::Mutex<ActiveJournalRecorder>>>
    > = const { std::cell::RefCell::new(None) };
}

/// RAII guard that removes a launched stage process from the active checkpoint
/// journal when dropped (after the child has been reaped).
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) struct ActiveProcessGuard {
    recorder: std::sync::Arc<std::sync::Mutex<ActiveJournalRecorder>>,
    generation: u64,
    pid: u32,
    boot_id: Option<String>,
    start_time: Option<u64>,
}

impl Drop for ActiveProcessGuard {
    fn drop(&mut self) {
        let Ok(mut recorder) = self.recorder.lock() else {
            return;
        };
        if recorder.generation != self.generation || recorder.snapshot.is_none() {
            return;
        }
        let before = recorder.processes.len();
        recorder.processes.retain(|record| {
            !(record.pid == self.pid
                && record.boot_id == self.boot_id
                && record.start_time == self.start_time)
        });
        if recorder.processes.len() != before {
            let _ = recorder.persist_snapshot();
        }
    }
}

/// Capture a `ProcessRecord` for the given live PID using current OS identity
/// (`process_group`, Linux `boot_id`, and Linux `/proc/<pid>/stat` `start_time`).
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn capture_process_record(pid: u32, step_id: Option<String>) -> ProcessRecord {
    ProcessRecord {
        pid,
        process_group: process_group_id(pid),
        boot_id: current_boot_id(),
        start_time: process_start_time(pid),
        step_id,
    }
}

/// Durably record a newly launched stage PID in the current thread's active
/// checkpoint journal, if any. Returns `Ok(None)` when execution is not
/// checkpointed or has no in-flight node.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn record_active_process(pid: u32) -> Result<Option<ActiveProcessGuard>> {
    let recorder = ACTIVE_PROCESS_RECORDER.with(|slot| slot.borrow().clone());
    let Some(recorder) = recorder else {
        return Ok(None);
    };
    let (generation, boot_id, start_time) = {
        let mut state = recorder
            .lock()
            .map_err(|_| anyhow!("checkpoint active process recorder lock is poisoned"))?;
        let Some(step_id) = state
            .snapshot
            .as_ref()
            .and_then(|disk| disk.in_flight.as_ref())
            .map(|node| node.step_id.clone())
        else {
            return Ok(None);
        };
        let record = capture_process_record(pid, step_id);
        let duplicate = state.processes.iter().any(|existing| {
            existing.pid == record.pid
                && existing.boot_id == record.boot_id
                && existing.start_time == record.start_time
        });
        let previous_len = state.processes.len();
        if !duplicate {
            state.processes.push(record.clone());
        }
        if let Err(error) = state.persist_snapshot() {
            state.processes.truncate(previous_len);
            return Err(error);
        }
        (state.generation, record.boot_id, record.start_time)
    };
    Ok(Some(ActiveProcessGuard {
        recorder,
        generation,
        pid,
        boot_id,
        start_time,
    }))
}

#[cfg(target_os = "linux")]
pub(crate) fn current_boot_id() -> Option<String> {
    let raw = fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn current_boot_id() -> Option<String> {
    None
}

#[cfg(target_os = "linux")]
fn read_proc_stat(pid: u32) -> Option<(char, u64)> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after_command = stat.rsplit_once(')')?.1;
    let mut fields = after_command.split_whitespace();
    let state = fields.next()?.chars().next()?; // field 3
    let start_time = fields.nth(18)?.parse::<u64>().ok()?; // field 22
    Some((state, start_time))
}

#[cfg(target_os = "linux")]
pub(crate) fn process_start_time(pid: u32) -> Option<u64> {
    read_proc_stat(pid).map(|(_, start_time)| start_time)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn process_start_time(_pid: u32) -> Option<u64> {
    None
}

#[cfg(unix)]
fn process_group_id(pid: u32) -> Option<u32> {
    let raw_pid = i32::try_from(pid).ok()?;
    if raw_pid <= 0 {
        return None;
    }
    // SAFETY: getpgid takes only a pid_t integer and no pointers. Negative return values
    // (such as ESRCH) are rejected below.
    let pgid = unsafe { libc::getpgid(raw_pid) };
    (pgid > 0).then(|| pgid as u32)
}

#[cfg(not(unix))]
fn process_group_id(_pid: u32) -> Option<u32> {
    None
}

/// Return true when `record` matches the current host boot id and process start
/// time and refers to a live (non-zombie) process.
pub(crate) fn process_is_still_running(record: &ProcessRecord, current_boot: Option<&str>) -> bool {
    if record.pid <= 1 {
        return false;
    }
    if let Some(expected_boot) = record.boot_id.as_deref() {
        if current_boot != Some(expected_boot) {
            return false;
        }
    }
    #[cfg(target_os = "linux")]
    {
        let Some(expected_start) = record.start_time else {
            return false;
        };
        let Some((state, actual_start)) = read_proc_stat(record.pid) else {
            return false;
        };
        if matches!(state, 'Z' | 'X' | 'x') {
            return false;
        }
        actual_start == expected_start
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        let _ = current_boot;
        if record.start_time.is_some() {
            return false;
        }
        let Ok(raw_pid) = i32::try_from(record.pid) else {
            return false;
        };
        // SAFETY: kill(pid, 0) sends no signal and takes no pointers; it only probes
        // whether `raw_pid` exists and is visible to this process.
        let rc = unsafe { libc::kill(raw_pid, 0) };
        rc == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(not(unix))]
    {
        let _ = current_boot;
        false
    }
}

/// Filter `records` to the processes verified to still be running.
pub(crate) fn still_running_processes(records: &[ProcessRecord]) -> Vec<ProcessRecord> {
    if records.is_empty() {
        return Vec::new();
    }
    let boot = current_boot_id();
    records
        .iter()
        .filter(|record| process_is_still_running(record, boot.as_deref()))
        .cloned()
        .collect()
}

/// Format a structured error message listing still-running processes.
pub(crate) fn format_still_running_error(alive: &[ProcessRecord]) -> String {
    let details: Vec<String> = alive
        .iter()
        .map(|record| {
            let mut parts = vec![format!("pid={}", record.pid)];
            if let Some(pgid) = record.process_group {
                parts.push(format!("pgid={pgid}"));
            }
            if let Some(step_id) = record.step_id.as_deref().filter(|s| !s.is_empty()) {
                parts.push(format!("step_id={step_id}"));
            }
            parts.join(" ")
        })
        .collect();
    format!(
        "checkpoint has still-running process(es): [{}]; stop them or pass --kill-orphans before resuming",
        details.join(", ")
    )
}

/// Cleanly terminate a verified-identity orphan process (SIGTERM, grace wait,
/// then SIGKILL). Returns `Ok(true)` if a live verified process was signalled,
/// `Ok(false)` if it was already dead or its identity did not match.
#[cfg(unix)]
pub(crate) fn terminate_verified_process(
    record: &ProcessRecord,
    grace: std::time::Duration,
) -> Result<bool> {
    let boot = current_boot_id();
    if !process_is_still_running(record, boot.as_deref()) {
        return Ok(false);
    }
    // Only signal the process group when the target is its own dedicated group
    // leader (and never this process's own group).
    let own_group = record
        .process_group
        .filter(|&pgid| pgid > 1 && pgid == record.pid && pgid != std::process::id())
        .filter(|&pgid| process_group_id(record.pid) == Some(pgid));
    let send =
        |signal: crate::process_table::SignalKind, raw_signal: libc::c_int| -> Result<bool> {
            if !process_is_still_running(record, boot.as_deref()) {
                return Ok(false);
            }
            if let Some(pgid) = own_group {
                if let Ok(raw_pgid) = i32::try_from(pgid) {
                    if process_group_id(record.pid) == Some(pgid)
                        && process_is_still_running(record, boot.as_deref())
                    {
                        // SAFETY: kill(-pgid, sig) takes no pointers. `pgid` was verified to be
                        // strictly greater than 1, equal to the verified live leader's pid, and
                        // not this process's pid, so -pgid addresses only that child's group.
                        unsafe { libc::kill(-raw_pgid, raw_signal) };
                    }
                }
            }
            match crate::process_table::send_signal(record.pid, record.start_time, signal) {
                Ok(crate::process_table::SignalOutcome::Signalled) => Ok(true),
                Ok(crate::process_table::SignalOutcome::AlreadyExited) => Ok(false),
                Ok(crate::process_table::SignalOutcome::PermissionDenied) => {
                    bail!(
                        "permission denied terminating still-running checkpoint process pid {}",
                        record.pid
                    )
                }
                Err(crate::process_table::ProcessError::IdentityMismatch { .. }) => Ok(false),
                Err(error) => {
                    // If we already signalled the dedicated process group above, the leader may
                    // have raced to exit; otherwise fail closed.
                    if own_group.is_some() && !process_is_still_running(record, boot.as_deref()) {
                        Ok(true)
                    } else {
                        bail!(
                            "failed to signal still-running checkpoint process pid {}: {error}",
                            record.pid
                        )
                    }
                }
            }
        };

    let signalled = send(crate::process_table::SignalKind::Term, libc::SIGTERM)?;
    if !signalled && !process_is_still_running(record, boot.as_deref()) {
        return Ok(false);
    }
    let deadline = std::time::Instant::now() + grace;
    while std::time::Instant::now() < deadline {
        if !process_is_still_running(record, boot.as_deref()) {
            return Ok(true);
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    if !process_is_still_running(record, boot.as_deref()) {
        return Ok(true);
    }
    let _ = send(crate::process_table::SignalKind::Kill, libc::SIGKILL)?;
    let kill_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while std::time::Instant::now() < kill_deadline {
        if !process_is_still_running(record, boot.as_deref()) {
            return Ok(true);
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    if process_is_still_running(record, boot.as_deref()) {
        bail!(
            "still-running checkpoint process pid {} did not exit after SIGKILL",
            record.pid
        );
    }
    Ok(true)
}

#[cfg(not(unix))]
pub(crate) fn terminate_verified_process(
    record: &ProcessRecord,
    _grace: std::time::Duration,
) -> Result<bool> {
    let boot = current_boot_id();
    if !process_is_still_running(record, boot.as_deref()) {
        return Ok(false);
    }
    bail!(
        "cannot terminate still-running checkpoint process pid {} on this platform",
        record.pid
    )
}

/// Terminate verified-identity still-running processes recorded in a checkpoint
/// directory's `journal.json`, clear them durably, and return the terminated PIDs.
/// Acquires the checkpoint resolve lock first so it fails closed when locked.
#[cfg(all(feature = "agent-advisory", not(target_arch = "wasm32")))]
pub(crate) fn kill_recorded_orphans(
    directory: &Path,
    grace: std::time::Duration,
) -> Result<Vec<u32>> {
    let _lock = acquire_resolve_lock(directory)?;
    #[cfg(unix)]
    let pinned = open_pinned_directory(directory)?;
    let raw = {
        #[cfg(unix)]
        {
            let file = open_journal_for_read_at(&pinned, std::ffi::OsStr::new("journal.json"))?;
            let mut bytes = Vec::new();
            file.take(16 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
            bytes
        }
        #[cfg(not(unix))]
        {
            let journal_path = directory.join("journal.json");
            let file = open_regular_readonly(&journal_path, "checkpoint journal")?;
            let mut bytes = Vec::new();
            file.take(16 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
            bytes
        }
    };
    let envelope: JournalEnvelope =
        serde_json::from_slice(&raw).context("checkpoint journal is malformed or corrupt")?;
    let body = envelope.data.get();
    if is_graph_body(body) {
        return Ok(Vec::new());
    }
    let version: JournalVersion =
        serde_json::from_str(body).context("checkpoint journal has no version")?;
    if !matches!(
        version.version,
        SEGMENTED_JOURNAL_VERSION
            | ELEMENTS_JOURNAL_VERSION
            | STEP_ID_JOURNAL_VERSION
            | JOURNAL_VERSION
    ) {
        return Ok(Vec::new());
    }
    let mut disk: JournalDiskWire =
        serde_json::from_str(body).context("checkpoint journal is malformed or corrupt")?;
    if serialized_digest(&disk)? != envelope.checksum {
        bail!("checkpoint journal checksum mismatch");
    }
    let Some(node) = disk.in_flight.as_mut() else {
        return Ok(Vec::new());
    };
    if node.processes.is_empty() {
        return Ok(Vec::new());
    }
    let alive = still_running_processes(&node.processes);
    let mut killed = Vec::new();
    for record in &alive {
        if terminate_verified_process(record, grace)? {
            killed.push(record.pid);
        }
    }
    node.processes.clear();
    #[cfg(unix)]
    write_envelope(
        directory,
        &pinned,
        &disk,
        "checkpoint journal",
        "checkpoint.journal.body.write",
        Some("checkpoint.journal.header.write"),
    )?;
    #[cfg(not(unix))]
    write_envelope(
        directory,
        &disk,
        "checkpoint journal",
        "checkpoint.journal.body.write",
        Some("checkpoint.journal.header.write"),
    )?;
    Ok(killed)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct InFlightNode {
    fingerprint: String,
    /// Stable base identity for per-element records across edited loop bodies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    element_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    element_start: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    element_end: Option<usize>,
    start: usize,
    end: usize,
    line: usize,
    cwd_before: EncodedPath,
    retry_safe: bool,
    /// The element log as it was at the last journal write. Element commits do not
    /// write the journal, so lines after this anchor are covered only by the chain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    elements: Option<elements::ElementAnchor>,
    /// The first step's id, carried into the completed record. Absent before v5.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    step_id: Option<String>,
    /// Which element-node kind the in-flight node is. Absent before v6 (and
    /// for plain nodes): pre-marking journals fall back to the element log,
    /// failing closed where the kind matters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    element_kind: Option<ElementNodeKind>,
    /// Processes launched for this node. Absent (read as empty) in journals written
    /// before this field existed, and omitted while empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    processes: Vec<ProcessRecord>,
}

impl InFlightNode {
    fn completed(&self) -> CompletedNode {
        CompletedNode {
            step_id: self.step_id.clone(),
            line: Some(self.line),
            fingerprint: self.fingerprint.clone(),
            start: self.start,
            end: self.end,
            cwd_before: self.cwd_before.to_path(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct JournalData {
    version: u32,
    identity: Identity,
    status: Status,
    completed: Vec<CompletedNode>,
    in_flight: Option<InFlightNode>,
    snapshot: SnapshotRef,
    error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    listener_cursor: Option<ListenerEventCursor>,
    /// SHA-256 of the output the service handler delivered, recorded right after
    /// the write and cleared when the event finishes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    emitted_sha256: Option<String>,
    /// The exit status of the native command that failed the checkpoint, when it
    /// exited with one. Absent in older journals and for every other failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    failure_exit_code: Option<i32>,
}

/// Maximum byte length accepted for a journald `__CURSOR` string.
#[allow(dead_code)]
pub const MAX_JOURNALD_CURSOR_BYTES: usize = 4096;
/// Maximum byte length accepted for a remote producer cursor string.
#[allow(dead_code)]
pub const MAX_REMOTE_CURSOR_BYTES: usize = 1024;
/// Maximum number of unread records buffered in a checkpoint's read-ahead queue.
pub const MAX_PENDING_LISTENER_RECORDS: usize = 1024;
/// Maximum total raw payload bytes buffered in a checkpoint's read-ahead queue.
pub const MAX_PENDING_LISTENER_BYTES: usize = 4 * 1024 * 1024;

/// Outcome of comparing a persisted [`FileTailCursor`] against the current file on disk.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileTailResume {
    /// Same `(device, inode)` and file is at least as large as `byte_offset`.
    Resume { offset: u64 },
    /// `(device, inode)` changed (log rotation or replacement); caller must reset to 0.
    Rotated { reset_offset: u64 },
    /// Same `(device, inode)` but file shrank below `byte_offset` (truncation); reset to 0.
    Truncated { reset_offset: u64 },
}

/// Typed durable cursor for file-tailing listeners, detecting rotation via `(device, inode)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileTailCursor {
    pub device: u64,
    pub inode: u64,
    pub byte_offset: u64,
}

#[allow(dead_code)]
impl FileTailCursor {
    pub const fn new(device: u64, inode: u64, byte_offset: u64) -> Self {
        Self {
            device,
            inode,
            byte_offset,
        }
    }

    #[cfg(unix)]
    pub fn from_metadata(metadata: &fs::Metadata, byte_offset: u64) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            byte_offset,
        }
    }

    #[cfg(unix)]
    pub fn from_path(path: &Path, byte_offset: u64) -> Result<Self> {
        let metadata = fs::metadata(path)
            .with_context(|| format!("reading file identity for {}", path.display()))?;
        Ok(Self::from_metadata(&metadata, byte_offset))
    }

    /// True when the observed file identity matches this cursor's `(device, inode)`.
    pub const fn matches_file(&self, device: u64, inode: u64) -> bool {
        self.device == device && self.inode == inode
    }

    /// Decide whether to resume from `byte_offset` or reset to 0 on rotation or truncation.
    pub const fn resume_offset(
        &self,
        device: u64,
        inode: u64,
        current_size: u64,
    ) -> FileTailResume {
        if !self.matches_file(device, inode) {
            FileTailResume::Rotated { reset_offset: 0 }
        } else if current_size < self.byte_offset {
            FileTailResume::Truncated { reset_offset: 0 }
        } else {
            FileTailResume::Resume {
                offset: self.byte_offset,
            }
        }
    }

    /// Advance the byte offset after durably consuming `bytes`.
    pub fn advance(&mut self, bytes: u64) -> Result<()> {
        self.byte_offset = self
            .byte_offset
            .checked_add(bytes)
            .ok_or_else(|| anyhow!("file tail cursor byte offset overflow"))?;
        Ok(())
    }

    /// Reset this cursor to a rotated or replaced file identity and offset.
    pub fn reset_to_file(&mut self, device: u64, inode: u64, byte_offset: u64) {
        self.device = device;
        self.inode = inode;
        self.byte_offset = byte_offset;
    }
}

/// Validated, bounded systemd journald `__CURSOR` token.
#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct JournaldCursor(String);

impl std::fmt::Debug for JournaldCursor {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("JournaldCursor")
            .field(&"<redacted>")
            .finish()
    }
}

#[allow(dead_code)]
impl JournaldCursor {
    /// Validate and wrap a journald `__CURSOR` string.
    /// Rejects empty/whitespace-only strings, strings exceeding
    /// [`MAX_JOURNALD_CURSOR_BYTES`], and ASCII control characters.
    pub fn new(raw: impl Into<String>) -> Result<Self> {
        let value = raw.into();
        validate_journald_cursor(&value)?;
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_inner(self) -> String {
        self.0
    }
}

impl TryFrom<String> for JournaldCursor {
    type Error = anyhow::Error;

    fn try_from(value: String) -> Result<Self> {
        Self::new(value)
    }
}

impl<'de> Deserialize<'de> for JournaldCursor {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::new(value).map_err(serde::de::Error::custom)
    }
}

fn validate_journald_cursor(value: &str) -> Result<()> {
    if value.trim().is_empty() {
        bail!("journald cursor must not be empty");
    }
    if value.len() > MAX_JOURNALD_CURSOR_BYTES {
        bail!("journald cursor exceeds maximum length of {MAX_JOURNALD_CURSOR_BYTES} bytes");
    }
    if value.bytes().any(|b| b < 0x20 || b == 0x7f) {
        bail!("journald cursor must not contain control characters");
    }
    Ok(())
}

fn validate_remote_cursor(value: &str) -> Result<()> {
    if value.is_empty() {
        bail!("remote cursor must not be empty");
    }
    if value.len() > MAX_REMOTE_CURSOR_BYTES {
        bail!("remote cursor exceeds maximum length of {MAX_REMOTE_CURSOR_BYTES} bytes");
    }
    if value.bytes().any(|b| b == 0 || b == b'\r' || b == b'\n') {
        bail!("remote cursor must not contain NUL, CR, or LF");
    }
    Ok(())
}

/// Typed producer cursor stored alongside the legacy byte `stream_offset`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum ProducerCursor {
    FileTail(FileTailCursor),
    Journald(JournaldCursor),
    Remote(String),
}

impl ProducerCursor {
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::FileTail(_) => Ok(()),
            Self::Journald(cursor) => validate_journald_cursor(cursor.as_str()),
            Self::Remote(cursor) => validate_remote_cursor(cursor),
        }
    }
}

mod bytes_base64 {
    use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&BASE64.encode(bytes))
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Vec<u8>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let encoded = String::deserialize(deserializer)?;
        BASE64
            .decode(encoded.as_bytes())
            .map_err(serde::de::Error::custom)
    }
}

/// One complete record already drained from a listener pipe but not yet admitted
/// as the active handler event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingListenerRecord {
    pub stream_offset: u64,
    #[serde(with = "bytes_base64")]
    pub bytes: Vec<u8>,
}

/// Bounded read-ahead queue of buffered multi-record pipe reads persisted before
/// yielding so a crash mid-batch never loses unread records already drained.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingListenerRecords {
    records: std::collections::VecDeque<PendingListenerRecord>,
}

#[allow(dead_code)]
impl PendingListenerRecords {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn total_bytes(&self) -> usize {
        self.records
            .iter()
            .fold(0usize, |acc, r| acc.saturating_add(r.bytes.len()))
    }

    pub fn front(&self) -> Option<&PendingListenerRecord> {
        self.records.front()
    }

    pub fn pop_front(&mut self) -> Option<PendingListenerRecord> {
        self.records.pop_front()
    }

    pub fn iter(&self) -> impl Iterator<Item = &PendingListenerRecord> {
        self.records.iter()
    }

    pub fn clear(&mut self) {
        self.records.clear();
    }

    pub fn push(&mut self, record: PendingListenerRecord) -> Result<()> {
        if self.records.len() >= MAX_PENDING_LISTENER_RECORDS {
            bail!(
                "pending listener record queue exceeds maximum of {MAX_PENDING_LISTENER_RECORDS} records"
            );
        }
        let next_bytes = self
            .total_bytes()
            .checked_add(record.bytes.len())
            .ok_or_else(|| anyhow!("pending listener record queue byte count overflow"))?;
        if next_bytes > MAX_PENDING_LISTENER_BYTES {
            bail!(
                "pending listener record queue exceeds maximum of {MAX_PENDING_LISTENER_BYTES} bytes"
            );
        }
        self.records.push_back(record);
        Ok(())
    }

    /// Atomically append a batch of read-ahead records, leaving the queue
    /// untouched if the batch would exceed either bound.
    pub fn push_batch(
        &mut self,
        batch: impl IntoIterator<Item = PendingListenerRecord>,
    ) -> Result<()> {
        let items: Vec<PendingListenerRecord> = batch.into_iter().collect();
        let next_count = self
            .records
            .len()
            .checked_add(items.len())
            .ok_or_else(|| anyhow!("pending listener record queue length overflow"))?;
        if next_count > MAX_PENDING_LISTENER_RECORDS {
            bail!(
                "pending listener record queue exceeds maximum of {MAX_PENDING_LISTENER_RECORDS} records"
            );
        }
        let batch_bytes = items.iter().try_fold(0usize, |acc, r| {
            acc.checked_add(r.bytes.len())
                .ok_or_else(|| anyhow!("pending listener record queue byte count overflow"))
        })?;
        let next_bytes = self
            .total_bytes()
            .checked_add(batch_bytes)
            .ok_or_else(|| anyhow!("pending listener record queue byte count overflow"))?;
        if next_bytes > MAX_PENDING_LISTENER_BYTES {
            bail!(
                "pending listener record queue exceeds maximum of {MAX_PENDING_LISTENER_BYTES} bytes"
            );
        }
        self.records.extend(items);
        Ok(())
    }

    pub fn validate(&self) -> Result<()> {
        if self.records.len() > MAX_PENDING_LISTENER_RECORDS {
            bail!(
                "pending listener record queue exceeds maximum of {MAX_PENDING_LISTENER_RECORDS} records"
            );
        }
        let total = self.records.iter().try_fold(0usize, |acc, r| {
            acc.checked_add(r.bytes.len())
                .ok_or_else(|| anyhow!("pending listener record queue byte count overflow"))
        })?;
        if total > MAX_PENDING_LISTENER_BYTES {
            bail!(
                "pending listener record queue exceeds maximum of {MAX_PENDING_LISTENER_BYTES} bytes"
            );
        }
        Ok(())
    }
}

/// A local cursor for listener records admitted to a checkpoint. `stream_offset`
/// is the producer byte offset just past the newest admitted record, written in
/// the same journal publish as that record's snapshot. It is recorded for every
/// applet and stdin listener. Only an applet whose manifest declares
/// `replayable_stream` restarts from byte 0, so only that producer has the
/// committed prefix skipped. Live sources resume at their current position, and
/// bytes they read before the event snapshot is published are not recovered.
/// `pending_records` durably holds complete records drained ahead in the same
/// read before their handlers run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ListenerEventCursor {
    pub accepted_sequence: u64,
    pub committed_sequence: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_committed_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero_offset")]
    pub stream_offset: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub producer_cursor: Option<ProducerCursor>,
    #[serde(default, skip_serializing_if = "PendingListenerRecords::is_empty")]
    pub pending_records: PendingListenerRecords,
}

impl ListenerEventCursor {
    fn empty() -> Self {
        Self {
            accepted_sequence: 0,
            committed_sequence: 0,
            pending_sha256: None,
            last_committed_sha256: None,
            stream_offset: 0,
            producer_cursor: None,
            pending_records: PendingListenerRecords::new(),
        }
    }

    /// Highest producer stream offset already durably captured, covering both
    /// the last admitted record and any unread records persisted ahead.
    pub fn durable_stream_offset(&self) -> u64 {
        self.pending_records
            .iter()
            .map(|record| record.stream_offset)
            .max()
            .unwrap_or(0)
            .max(self.stream_offset)
    }
}

fn is_zero_offset(value: &u64) -> bool {
    *value == 0
}

/// Maximum raw payload bytes inlined directly in `journal.json`'s
/// `pending_emission` entry (matching `MAX_PENDING_LISTENER_BYTES`).
pub const MAX_PENDING_EMISSION_BYTES: usize = 4 * 1024 * 1024;

/// Delivery lifecycle state for a service handler's durable emission intent (#538).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EmissionDeliveryState {
    /// Output payload and digest were durably recorded before downstream emission.
    PendingDelivery,
    /// Output was delivered to the downstream sink and committed with `emitted_sha256`.
    Delivered,
}

/// Durable outbox entry persisted before emitting service handler output so a
/// crash between handler completion and downstream delivery can be inspected,
/// recovered, and deduplicated on resume (#538).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingEmission {
    pub sha256: String,
    pub length: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sequence: Option<u64>,
    pub state: EmissionDeliveryState,
    /// Inline output bytes when `bytes.len() <= MAX_PENDING_EMISSION_BYTES`.
    /// Omitted for empty payloads and for oversized payloads backed by `blob`.
    #[serde(default, skip_serializing_if = "Vec::is_empty", with = "bytes_base64")]
    pub bytes: Vec<u8>,
    /// Content-addressed blob backing payloads larger than `MAX_PENDING_EMISSION_BYTES`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    blob: Option<BlobRef>,
}

fn validate_pending_emission(pending: &PendingEmission, mode: &str) -> Result<()> {
    if !mode.starts_with("service:") {
        bail!("checkpoint journal contains a pending emission outside service mode");
    }
    let valid_hash = pending.sha256.len() == 64
        && pending
            .sha256
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase());
    if !valid_hash {
        bail!("checkpoint journal pending emission digest is not a SHA-256 digest");
    }
    if pending.length > MAX_PENDING_EMISSION_BYTES as u64 {
        if pending.blob.is_none() || !pending.bytes.is_empty() {
            bail!("checkpoint journal pending emission exceeds inline byte limit");
        }
    } else if pending.blob.is_none() {
        if pending.bytes.len() as u64 != pending.length {
            bail!("checkpoint journal pending emission byte length mismatch");
        }
        if hex_digest(&pending.bytes) != pending.sha256 {
            bail!("checkpoint journal pending emission digest mismatch");
        }
    }
    if let Some(blob) = &pending.blob {
        if blob.length != pending.length || blob.sha256 != pending.sha256 {
            bail!("checkpoint journal pending emission blob reference mismatch");
        }
    }
    Ok(())
}

/// The version 3 journal body. Completed nodes are not inline: `completed_count`
/// lines of the completed-node log are committed, and `completed_chain` digests them.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct JournalDisk {
    version: u32,
    identity: Identity,
    status: Status,
    completed_count: usize,
    completed_chain: String,
    in_flight: Option<InFlightNode>,
    snapshot: SnapshotRef,
    error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    listener_cursor: Option<ListenerEventCursor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    emitted_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    failure_exit_code: Option<i32>,
}

/// Full on-disk v3–v6 body including optional `pending_emission` (#538).
/// Kept separate from `JournalDisk` so `lane_v3_tests` continues to construct
/// and verify the baseline v3 struct unchanged while reads and writes preserve
/// `pending_emission` with identical canonical field ordering.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct JournalDiskWire {
    version: u32,
    identity: Identity,
    status: Status,
    completed_count: usize,
    completed_chain: String,
    in_flight: Option<InFlightNode>,
    snapshot: SnapshotRef,
    error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    listener_cursor: Option<ListenerEventCursor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    emitted_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    failure_exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending_emission: Option<PendingEmission>,
}

/// Borrow the large snapshot and identity while retaining the on-disk field order.
#[derive(Serialize)]
struct JournalDiskRef<'a> {
    version: u32,
    identity: &'a Identity,
    status: Status,
    completed_count: usize,
    completed_chain: &'a str,
    in_flight: &'a Option<InFlightNode>,
    snapshot: &'a SnapshotRef,
    error: &'a Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    listener_cursor: &'a Option<ListenerEventCursor>,
    #[serde(skip_serializing_if = "Option::is_none")]
    emitted_sha256: &'a Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    failure_exit_code: &'a Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pending_emission: &'a Option<PendingEmission>,
}

/// The envelope around any version's body. The body stays raw, so the checksum is
/// verified against the shape of the version the body declares.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct JournalEnvelope {
    checksum: String,
    data: Box<serde_json::value::RawValue>,
}

#[derive(Deserialize)]
struct JournalVersion {
    version: u32,
}

/// Reference encoder for the envelope layout, used to prove `encode_envelope`
/// writes identical bytes.
#[cfg(all(test, unix))]
#[derive(Serialize)]
struct JournalEnvelopeRef<'a> {
    checksum: String,
    data: &'a JournalDisk,
}

#[derive(Default)]
struct DigestWriter(Sha256);

impl Write for DigestWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct CountingWriter<W> {
    writer: W,
    bytes: usize,
}

impl<W: Write> Write for CountingWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.writer.write(bytes)?;
        self.bytes = self.bytes.saturating_add(written);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

#[cfg_attr(unix, allow(dead_code))]
fn collect_log_blob_refs(
    path: &Path,
    limit: usize,
    retained: &mut std::collections::BTreeSet<String>,
) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).context("inspecting checkpoint reference log"),
    }
    let file = open_regular_readonly(path, "checkpoint reference log")?;
    let mut reader = io::BufReader::new(file);
    let mut line = Vec::new();
    loop {
        line.clear();
        if read_bounded_line(&mut reader, &mut line, limit)? == 0 {
            return Ok(());
        }
        if line.last() != Some(&b'\n') {
            bail!("checkpoint reference log has an incomplete line");
        }
        let value: serde_json::Value = serde_json::from_slice(&line)?;
        collect_value_blob_refs(&value, retained)?;
    }
}

#[cfg(unix)]
fn collect_log_blob_refs_at(
    directory: &File,
    name: &str,
    limit: usize,
    retained: &mut std::collections::BTreeSet<String>,
) -> Result<()> {
    let file = match open_child_at(
        directory,
        std::ffi::OsStr::new(name),
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY,
        0,
    ) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).context("opening checkpoint reference log"),
    };
    if !file.metadata()?.is_file() {
        bail!("checkpoint reference log must be a regular file");
    }
    let mut reader = io::BufReader::new(file);
    let mut line = Vec::new();
    loop {
        line.clear();
        if read_bounded_line(&mut reader, &mut line, limit)? == 0 {
            return Ok(());
        }
        if line.last() != Some(&b'\n') {
            bail!("checkpoint reference log has an incomplete line");
        }
        let value: serde_json::Value = serde_json::from_slice(&line)?;
        collect_value_blob_refs(&value, retained)?;
    }
}

fn collect_value_blob_refs(
    value: &serde_json::Value,
    retained: &mut std::collections::BTreeSet<String>,
) -> Result<()> {
    match value {
        serde_json::Value::Object(fields) => {
            if let (Some(digest), Some(length)) = (fields.get("sha256"), fields.get("length")) {
                let digest = digest
                    .as_str()
                    .context("invalid checkpoint blob reference")?;
                if length.as_u64().is_none()
                    || digest.len() != 64
                    || !digest.bytes().all(|byte| byte.is_ascii_hexdigit())
                {
                    bail!("invalid checkpoint blob reference");
                }
                retained.insert(digest.to_owned());
            }
            for child in fields.values() {
                collect_value_blob_refs(child, retained)?;
            }
        }
        serde_json::Value::Array(items) => {
            for child in items {
                collect_value_blob_refs(child, retained)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// An open checkpoint journal. Holding this value also holds the nonblocking
/// exclusive lock for its entire lifetime.
pub(super) struct Journal {
    directory: PathBuf,
    #[cfg(unix)]
    directory_handle: File,
    blobs_directory: PathBuf,
    #[cfg(unix)]
    blobs_handle: File,
    max_output_bytes: usize,
    retry_uncertain: bool,
    resuming: bool,
    persistence_failed: bool,
    preloaded_state: Option<ExecutionState>,
    data: JournalData,
    /// Chain digest over the committed completed-node log lines.
    completed_chain: String,
    /// Bytes of the completed-node log covered by the committed count.
    completed_log_bytes: u64,
    /// Chain digest over the element log lines of the in-flight node.
    elements_chain: String,
    /// Bytes of the element log covered by the chain.
    elements_bytes: u64,
    /// Complete element lines covered by the chain.
    elements_lines: usize,
    /// The open element log, appended through one handle.
    elements_file: Option<File>,
    /// Element lines written since the last sync.
    elements_dirty: bool,
    /// When the element log was last synced.
    elements_synced_at: std::time::Instant,
    /// Binding references of the last sequential commit.
    element_state_cache: Option<elements::ElementStateCache>,
    /// Producer offset of the record the listener is about to admit. Set by the
    /// listener before each handler run and read by `begin_listener_event_parts`.
    listener_stream_offset: Option<u64>,
    /// The element log replayed at open, held until the runtime takes it.
    element_replay: Option<ElementReplay>,
    /// The cwd the element log last recorded. A commit line whose cwd equals it omits
    /// the field, and the reader restores it (#542). Set by the reader and by each
    /// written commit, and cleared with the log.
    element_cwd_reference: Option<EncodedPath>,
    /// Reused for element and binding JSON; erased after every write, including errors.
    element_buffer: Vec<u8>,
    /// Shared active-process recorder installed while an in-flight node runs on this thread.
    active_recorder: std::sync::Arc<std::sync::Mutex<ActiveJournalRecorder>>,
    _lock: DirectoryLock,
}

impl Journal {
    pub(super) fn cleanup_active_recorder_on_drop(&mut self) {
        if let Ok(mut recorder) = self.active_recorder.lock() {
            recorder.generation = recorder.generation.saturating_add(1);
            recorder.snapshot = None;
            recorder.processes.clear();
        }
        ACTIVE_PROCESS_RECORDER.with(|slot| {
            let matches = slot
                .borrow()
                .as_ref()
                .is_some_and(|current| std::sync::Arc::ptr_eq(current, &self.active_recorder));
            if matches {
                *slot.borrow_mut() = None;
            }
        });
    }
}

impl Journal {
    #[cfg(all(test, unix))]
    pub fn open(
        options: &CheckpointOptions,
        initial_cwd: &Path,
        mode: &str,
        max_output_bytes: usize,
    ) -> Result<Self> {
        Self::open_with_inputs(options, initial_cwd, mode, max_output_bytes, None)
    }

    #[cfg(any(test, feature = "fuzzing"))]
    pub fn open_with_inputs(
        options: &CheckpointOptions,
        initial_cwd: &Path,
        mode: &str,
        max_output_bytes: usize,
        input_signature: Option<super::InputSignatures>,
    ) -> Result<Self> {
        let signature = std::cell::RefCell::new(Some(input_signature));
        Self::open_with_input_key(options, initial_cwd, mode, max_output_bytes, &|_| {
            signature
                .borrow_mut()
                .take()
                .context("input signature requested twice")
        })
    }

    /// Open a journal, computing the input signature with the key policy the stored
    /// journal allows: a resume of a journal that records keyed inputs never creates
    /// a new per-user key. Once the journal is open, its lineage digest goes to the
    /// checkpoint sink of a recording run, if one is installed.
    pub fn open_with_input_key(
        options: &CheckpointOptions,
        initial_cwd: &Path,
        mode: &str,
        max_output_bytes: usize,
        input_signature: &dyn Fn(super::InputKey) -> Result<Option<super::InputSignatures>>,
    ) -> Result<Self> {
        let journal = Self::open_journal(
            options,
            initial_cwd,
            mode,
            max_output_bytes,
            input_signature,
        )?;
        #[cfg(feature = "records")]
        crate::record::announce_checkpoint_open(&journal.lineage_digest()?)?;
        Ok(journal)
    }

    fn open_journal(
        options: &CheckpointOptions,
        initial_cwd: &Path,
        mode: &str,
        max_output_bytes: usize,
        input_signature: &dyn Fn(super::InputKey) -> Result<Option<super::InputSignatures>>,
    ) -> Result<Self> {
        validate_mode(mode)?;
        let program_path = fs::canonicalize(&options.program_path)
            .with_context(|| format!("resolving program {}", options.program_path.display()))?;
        if !program_path.is_file() {
            bail!("checkpoint program path is not a file");
        }
        let initial_cwd = fs::canonicalize(initial_cwd)
            .with_context(|| format!("resolving initial directory {}", initial_cwd.display()))?;
        if !initial_cwd.is_dir() {
            bail!("checkpoint initial directory is not a directory");
        }

        // Normalize trailing separators/dot components before checking the leaf:
        // symlink_metadata("link/") would otherwise follow the link on Unix.
        let requested_directory: PathBuf = options.directory.components().collect();
        #[cfg(unix)]
        let (directory_handle, checkpoint_dir_existed) = {
            let Some((handle, created)) = open_or_create_directory_tree(
                &requested_directory,
                "checkpoint",
                !options.resume,
                0o700,
            )?
            else {
                bail!("checkpoint directory does not exist for resume");
            };
            (handle, !created)
        };
        #[cfg(windows)]
        let checkpoint_dir_existed = fs::symlink_metadata(&requested_directory).is_ok();
        #[cfg(windows)]
        let original = real_directory(&requested_directory, "checkpoint", !options.resume)?;
        let mut recovering_fresh = false;
        if !options.resume && checkpoint_dir_existed {
            if let Err(error) = refuse_nonempty_fresh_directory(&requested_directory) {
                if !fresh_initialization_artifacts_only(&requested_directory, true)? {
                    return Err(error);
                }
                recovering_fresh = true;
            }
        }
        #[cfg(windows)]
        let original_identity = crate::platform::windows::directory_identity(&requested_directory)?;
        let directory = fs::canonicalize(&requested_directory).with_context(|| {
            format!(
                "resolving checkpoint directory {}",
                requested_directory.display()
            )
        })?;
        #[cfg(unix)]
        {
            let resolved = fs::metadata(&directory)?;
            let pinned = directory_handle.metadata()?;
            if !resolved.is_dir()
                || resolved.dev() != pinned.dev()
                || resolved.ino() != pinned.ino()
            {
                bail!("checkpoint directory changed while resolving its path");
            }
        }
        #[cfg(windows)]
        {
            let resolved = real_directory(&directory, "checkpoint", false)?;
            let _ = (original, resolved);
            if crate::platform::windows::directory_identity(&directory)? != original_identity {
                bail!("checkpoint directory changed while resolving its path");
            }
        }
        if options.resume {
            #[cfg(unix)]
            let root_metadata = directory_handle.metadata()?;
            #[cfg(windows)]
            let root_metadata = fs::symlink_metadata(&directory)
                .context("inspecting checkpoint root permissions")?;
            crate::security::verify_private_checkpoint_directory(
                &directory,
                &root_metadata,
                #[cfg(unix)]
                &directory_handle,
            )?;
        }
        if !options.resume && !recovering_fresh {
            #[cfg(unix)]
            directory_handle.set_permissions(fs::Permissions::from_mode(0o700))?;
            #[cfg(not(unix))]
            restrict_directory(&directory)?;
            #[cfg(not(unix))]
            if !checkpoint_dir_existed {
                if let Some(parent) = directory.parent() {
                    sync_directory(parent)?;
                }
            }
        }

        let lock = lock_directory(
            &directory,
            #[cfg(unix)]
            &directory_handle,
        )?;
        let lock_acquired_at = std::time::SystemTime::now();
        let journal_path = directory.join("journal.json");
        let blobs_directory = directory.join("blobs");
        #[cfg(unix)]
        let blobs_handle =
            open_checkpoint_blobs_directory(&directory_handle, &blobs_directory, !options.resume)?;
        if recovering_fresh {
            // Only previously private, initialization-shaped directories can reach here.
            // Recheck after locking, remove old atomic-write leftovers, then refuse if
            // anything else remains. Never modify an unrelated nonempty directory.
            if !fresh_initialization_artifacts_only(&directory, true)? {
                bail!(
                    "checkpoint directory exists and is not empty; choose an absent or empty directory"
                );
            }
            clean_checkpoint_temporaries(
                &directory,
                &blobs_directory,
                #[cfg(unix)]
                &directory_handle,
                #[cfg(unix)]
                &blobs_handle,
                lock_acquired_at,
            );
            if !fresh_initialization_artifacts_only(&directory, false)? {
                bail!(
                    "checkpoint directory exists and is not empty; choose an absent or empty directory"
                );
            }
            #[cfg(unix)]
            directory_handle.set_permissions(fs::Permissions::from_mode(0o700))?;
            #[cfg(not(unix))]
            restrict_directory(&directory)?;
        }
        if options.resume {
            #[cfg(unix)]
            let (mut data, log, pending_emission) =
                read_journal_parts_at_with_emission(&directory_handle, &journal_path)?;
            #[cfg(not(unix))]
            let (mut data, log, pending_emission) =
                read_journal_parts_with_emission(&journal_path)?;
            // Only a legacy journal with an unkeyed digest may need a key created to
            // upgrade it; any other resume reads the existing key or fails naming it.
            let legacy_unkeyed =
                !data.identity.keyed_inputs && data.identity.input_signature.is_some();
            let input_signature = input_signature(if legacy_unkeyed {
                super::InputKey::CreateIfMissing
            } else {
                super::InputKey::Existing
            })?;
            let expected = Identity {
                program_path: EncodedPath::from_path(&program_path),
                initial_cwd: EncodedPath::from_path(&initial_cwd),
                mode: mode.to_owned(),
                input_signature: input_signature.as_ref().map(|s| s.keyed.clone()),
                keyed_inputs: input_signature.is_some(),
            };
            let stored = &mut data.identity;
            let same_place = stored.program_path == expected.program_path
                && stored.initial_cwd == expected.initial_cwd
                && stored.mode == expected.mode;
            // A journal without the keyed marker may match the legacy digest, and the resume
            // rewrites it with the keyed digest. A marked journal never matches the legacy one.
            let legacy_match = match (&input_signature, stored.keyed_inputs) {
                (Some(signatures), false) => {
                    stored.input_signature.as_deref() == Some(signatures.legacy.as_str())
                }
                _ => false,
            };
            let inputs_match = (stored.input_signature == expected.input_signature
                && stored.keyed_inputs == expected.keyed_inputs)
                || legacy_match;
            if !same_place || !inputs_match {
                let mut differs = Vec::new();
                if stored.program_path != expected.program_path {
                    differs.push("program path".to_owned());
                }
                if stored.initial_cwd != expected.initial_cwd {
                    differs.push("working directory".to_owned());
                }
                if stored.mode != expected.mode {
                    differs.push("execution mode".to_owned());
                }
                if !inputs_match {
                    differs.push(if stored.keyed_inputs && expected.keyed_inputs {
                        match crate::agent::what_if_key::key_path() {
                            Ok(path) => format!(
                                "program inputs (or the per-user input key at {} changed since the checkpoint was written)",
                                path.display()
                            ),
                            Err(_) => "program inputs (or the per-user input key changed)"
                                .to_owned(),
                        }
                    } else {
                        "program inputs".to_owned()
                    });
                }
                bail!(
                    "checkpoint belongs to a different program, directory, execution mode, or program inputs: the {} differ",
                    differs.join(", ")
                );
            }
            if legacy_match {
                stored.input_signature = expected.input_signature.clone();
                stored.keyed_inputs = true;
            }
            // Versions 1 and 2 keep completed nodes inline; this resume moves them to the log.
            // Version 3 only needs its version rewritten, since its log already exists.
            let migrate_inline = data.version <= INLINE_JOURNAL_VERSION;
            let migrate_legacy = data.version != JOURNAL_VERSION;
            data.version = JOURNAL_VERSION;
            #[cfg(not(unix))]
            real_directory(&blobs_directory, "checkpoint blob", false)?;
            #[cfg(unix)]
            blobs_handle.set_permissions(fs::Permissions::from_mode(0o700))?;
            #[cfg(not(unix))]
            restrict_directory(&blobs_directory)?;
            // A prior attempt may have installed a blob and failed its directory sync.
            // Make any surviving entries durable before they can be referenced again.
            #[cfg(unix)]
            sync_directory_handle(&blobs_handle)
                .with_context(|| format!("syncing directory {}", blobs_directory.display()))?;
            #[cfg(not(unix))]
            sync_directory(&blobs_directory)?;
            let mut initial_recorder = ActiveJournalRecorder::new(directory.clone());
            initial_recorder.pending_emission = pending_emission;
            let active_recorder = std::sync::Arc::new(std::sync::Mutex::new(initial_recorder));
            let mut journal = Self {
                directory,
                #[cfg(unix)]
                directory_handle,
                blobs_directory,
                #[cfg(unix)]
                blobs_handle,
                max_output_bytes,
                retry_uncertain: options.retry_uncertain,
                resuming: options.resume,
                persistence_failed: false,
                preloaded_state: None,
                data,
                completed_chain: log.chain.clone(),
                completed_log_bytes: log.bytes,
                elements_chain: String::new(),
                elements_bytes: 0,
                elements_lines: 0,
                elements_file: None,
                elements_dirty: false,
                elements_synced_at: std::time::Instant::now(),
                element_state_cache: None,
                element_replay: None,
                element_buffer: Vec::new(),
                element_cwd_reference: None,
                listener_stream_offset: None,
                active_recorder,
                _lock: lock,
            };
            // Fail at open on truncated, missing, oversized, or corrupt state blobs.
            let restored = journal.restored_state()?;
            // Finite resumes and pending service executions need this exact state
            // immediately after compatibility checks. Idle services only validate
            // their previous snapshot before waiting for a new event.
            if journal.data.identity.mode == "finite" || journal.has_pending() {
                journal.preloaded_state = Some(restored);
            }
            if migrate_legacy && migrate_inline {
                // The log is written before the journal that counts its lines, so a
                // crash in between leaves the inline journal valid.
                let (lines, _) = encode_completed_log(&journal.data.completed)?;
                #[cfg(unix)]
                atomic_write_pinned(
                    &journal.directory_handle,
                    &journal.directory,
                    COMPLETED_LOG,
                    "",
                    &lines,
                    "checkpoint.completed_log.migration.write",
                )?;
                #[cfg(not(unix))]
                atomic_write(
                    &journal.directory,
                    COMPLETED_LOG,
                    "",
                    &lines,
                    "checkpoint.completed_log.migration.write",
                )?;
            }
            // A legacy match replaces the stored digest with the keyed one, so the upgrade
            // is written even when the version is already current.
            if migrate_legacy || legacy_match {
                journal.persist()?;
            }
            // Element progress is authoritative only for the in-flight node, so the
            // log is read once here and handed to the runtime at that node.
            journal.load_elements()?;
            // An interrupted element commit can leave binding blobs that no log line names.
            // The directory lock is held and nothing has been appended since the logs were
            // read, so collection can prove each blob unreferenced before deleting it.
            // Finished journals have nothing in flight, so they skip this.
            if !journal.is_finished() {
                journal.collect_unreferenced_blobs();
            }
            clean_checkpoint_temporaries(
                &journal.directory,
                &journal.blobs_directory,
                #[cfg(unix)]
                &journal.directory_handle,
                #[cfg(unix)]
                &journal.blobs_handle,
                lock_acquired_at,
            );
            Ok(journal)
        } else {
            #[cfg(unix)]
            let already_exists = checkpoint_child_exists(&directory_handle, "journal.json")?;
            #[cfg(not(unix))]
            let already_exists = fs::symlink_metadata(&journal_path).is_ok();
            if already_exists {
                bail!("checkpoint already exists; use resume explicitly");
            }
            let input_signature = input_signature(super::InputKey::CreateIfMissing)?;
            #[cfg(not(unix))]
            real_directory(&blobs_directory, "checkpoint blob", true)?;
            #[cfg(unix)]
            blobs_handle.set_permissions(fs::Permissions::from_mode(0o700))?;
            #[cfg(not(unix))]
            restrict_directory(&blobs_directory)?;
            #[cfg(unix)]
            sync_directory_handle(&directory_handle)
                .with_context(|| format!("syncing directory {}", directory.display()))?;
            #[cfg(not(unix))]
            sync_directory(&directory)?;
            let identity = Identity {
                program_path: EncodedPath::from_path(&program_path),
                initial_cwd: EncodedPath::from_path(&initial_cwd),
                mode: mode.to_owned(),
                input_signature: input_signature.as_ref().map(|s| s.keyed.clone()),
                keyed_inputs: input_signature.is_some(),
            };
            let initial = ExecutionState {
                cwd: initial_cwd,
                output: Vec::new(),
                bindings: BTreeMap::new(),
            };
            #[cfg(unix)]
            let snapshot =
                store_snapshot_at(&blobs_directory, &blobs_handle, &initial, max_output_bytes)?;
            #[cfg(not(unix))]
            let snapshot = store_snapshot(&blobs_directory, &initial, max_output_bytes)?;
            let data = JournalData {
                version: JOURNAL_VERSION,
                identity,
                status: if mode == "finite" {
                    Status::Running
                } else {
                    Status::Idle
                },
                completed: Vec::new(),
                in_flight: None,
                snapshot,
                error: None,
                listener_cursor: None,
                emitted_sha256: None,
                failure_exit_code: None,
            };
            let active_recorder = std::sync::Arc::new(std::sync::Mutex::new(
                ActiveJournalRecorder::new(directory.clone()),
            ));
            let mut journal = Self {
                directory,
                #[cfg(unix)]
                directory_handle,
                blobs_directory,
                #[cfg(unix)]
                blobs_handle,
                max_output_bytes,
                retry_uncertain: options.retry_uncertain,
                resuming: options.resume,
                persistence_failed: false,
                preloaded_state: None,
                data,
                completed_chain: chain_start(),
                completed_log_bytes: 0,
                elements_chain: String::new(),
                elements_bytes: 0,
                elements_lines: 0,
                elements_file: None,
                elements_dirty: false,
                elements_synced_at: std::time::Instant::now(),
                element_state_cache: None,
                element_replay: None,
                element_buffer: Vec::new(),
                element_cwd_reference: None,
                listener_stream_offset: None,
                active_recorder,
                _lock: lock,
            };
            journal.persist()?;
            Ok(journal)
        }
    }

    /// The lineage digest of this journal's identity (see `lineage_digest_of`). A run
    /// and each resume of its checkpoint have the same digest; another program path,
    /// working directory, mode or set of inputs has a different one.
    #[cfg(feature = "records")]
    pub fn lineage_digest(&self) -> Result<String> {
        lineage_digest_of(&self.data.identity)
    }

    pub fn completed_nodes(&self) -> &[CompletedNode] {
        &self.data.completed
    }

    pub fn restored_state(&self) -> Result<ExecutionState> {
        #[cfg(unix)]
        return load_snapshot_at(
            &self.blobs_directory,
            &self.blobs_handle,
            &self.data.snapshot,
            self.max_output_bytes,
        );
        #[cfg(not(unix))]
        load_snapshot(
            &self.blobs_directory,
            &self.data.snapshot,
            self.max_output_bytes,
        )
    }

    /// Return the state already verified when resuming, avoiding a second full
    /// read and decode. Later calls reload the current durable snapshot.
    pub fn take_restored_state(&mut self) -> Result<ExecutionState> {
        if let Some(state) = self.preloaded_state.take() {
            Ok(state)
        } else {
            self.restored_state()
        }
    }

    pub fn has_pending(&self) -> bool {
        matches!(
            self.data.status,
            Status::Running | Status::Failed | Status::Interrupted
        ) || self.has_pending_emission()
    }

    pub fn is_finished(&self) -> bool {
        matches!(self.data.status, Status::Completed | Status::Idle)
    }

    /// True after a checkpoint write failed. The caller must stop execution and
    /// leave the last durable in-flight intent untouched rather than recording
    /// a known execution failure over it.
    pub fn persistence_failed(&self) -> bool {
        self.persistence_failed
    }

    /// Refuse to resume while any recorded process from the in-flight node is
    /// verified alive, unless `kill_orphans` is true — in which case terminate
    /// each verified-identity orphan (SIGTERM, `kill_grace`, then SIGKILL) and
    /// durably clear `in_flight.processes`.
    pub fn check_or_kill_active_processes(
        &mut self,
        kill_orphans: bool,
        kill_grace: std::time::Duration,
    ) -> Result<()> {
        let Some(node) = self.data.in_flight.as_ref() else {
            return Ok(());
        };
        if node.processes.is_empty() {
            return Ok(());
        }
        let alive = still_running_processes(&node.processes);
        if alive.is_empty() {
            return Ok(());
        }
        if !kill_orphans {
            bail!("{}", format_still_running_error(&alive));
        }
        for record in &alive {
            terminate_verified_process(record, kill_grace)?;
        }
        let previous = self
            .data
            .in_flight
            .as_mut()
            .map(|node| std::mem::take(&mut node.processes))
            .unwrap_or_default();
        if let Err(error) = self.persist() {
            if let Some(node) = self.data.in_flight.as_mut() {
                node.processes = previous;
            }
            return Err(error);
        }
        Ok(())
    }

    fn install_active_recorder(&self, in_flight: &Option<InFlightNode>) {
        if let Ok(mut recorder) = self.active_recorder.lock() {
            recorder.generation = recorder.generation.saturating_add(1);
            recorder.processes.clear();
            recorder.failed = false;
            let Some(node) = in_flight.clone() else {
                recorder.snapshot = None;
                return;
            };
            #[cfg(unix)]
            if recorder.directory_handle.is_none() {
                match self.directory_handle.try_clone() {
                    Ok(handle) => recorder.directory_handle = Some(handle),
                    Err(_) => {
                        recorder.snapshot = None;
                        return;
                    }
                }
            }
            recorder.processes = node.processes.clone();
            recorder.snapshot = Some(JournalDisk {
                version: JOURNAL_VERSION,
                identity: self.data.identity.clone(),
                status: self.data.status,
                completed_count: self.data.completed.len(),
                completed_chain: self.completed_chain.clone(),
                in_flight: Some(node),
                snapshot: self.data.snapshot.clone(),
                error: self.data.error.clone(),
                listener_cursor: self.data.listener_cursor.clone(),
                emitted_sha256: self.data.emitted_sha256.clone(),
                failure_exit_code: self.data.failure_exit_code,
            });
        }
        ACTIVE_PROCESS_RECORDER.with(|slot| {
            *slot.borrow_mut() = Some(std::sync::Arc::clone(&self.active_recorder));
        });
    }

    fn clear_active_recorder(&self) {
        if let Ok(mut recorder) = self.active_recorder.lock() {
            recorder.generation = recorder.generation.saturating_add(1);
            recorder.snapshot = None;
            recorder.processes.clear();
        }
    }

    fn sync_active_processes(&mut self) {
        let Some(node) = self.data.in_flight.as_mut() else {
            return;
        };
        if let Ok(recorder) = self.active_recorder.lock() {
            if recorder.failed {
                self.persistence_failed = true;
            }
            if recorder.snapshot.is_some() {
                node.processes = recorder.processes.clone();
            }
        }
    }

    #[cfg(test)]
    pub(super) fn set_in_flight_processes_for_test(
        &mut self,
        processes: Vec<ProcessRecord>,
    ) -> Result<()> {
        let node = self
            .data
            .in_flight
            .as_mut()
            .ok_or_else(|| anyhow!("no checkpoint node is in flight"))?;
        node.processes = processes.clone();
        if let Ok(mut recorder) = self.active_recorder.lock() {
            recorder.processes = processes;
        }
        self.persist()
    }

    pub fn ensure_retry_allowed(&self) -> Result<()> {
        let uncertain = matches!(
            self.data.status,
            Status::Interrupted | Status::Running | Status::Failed
        ) && self
            .data
            .in_flight
            .as_ref()
            .is_some_and(|node| !node.retry_safe);
        if uncertain && !self.retry_uncertain {
            // A per-node `committed` or `retry` resolution explicitly allows
            // this node without the bulk `--retry-uncertain` flag (#536).
            if self.node_resolution_allows_retry()? {
                return Ok(());
            }
            // Element (`for each`) nodes resolve per element. Any element
            // resolution for this node lets resume reach the precise per-element
            // gates, which still refuse every uncovered uncertain element by
            // name before it runs; see `elements::check_pending` and
            // `element_may_start`.
            if self.element_resolutions_allow_retry()? {
                return Ok(());
            }
            bail!(
                "checkpoint may contain an interrupted side effect; pass --retry-uncertain to retry"
            );
        }
        Ok(())
    }

    /// Whether a node-level resolution allows the in-flight uncertain node to
    /// be retried or skipped. Element (`for each`) nodes are resolved per
    /// element; a node-level record never covers them, so it authorizes
    /// nothing there however broad its wording. A `committed` record also
    /// allows the retry check because resume completes committed nodes before
    /// any begin path runs; see `apply_committed_node_resolution`. A torn or
    /// duplicate resolutions log is reported as corrupt, never as a missing
    /// override.
    fn node_resolution_allows_retry(&self) -> Result<bool> {
        let Some(node) = self.data.in_flight.as_ref() else {
            return Ok(false);
        };
        if in_flight_is_element_node(self)? {
            return Ok(false);
        }
        let Some(step_id) = node.step_id.as_deref() else {
            return Ok(false);
        };
        let resolutions = resolutions::read_resolutions(&self.directory, self.max_output_bytes)?;
        Ok(resolutions::node_resolution(&resolutions, step_id).is_some())
    }

    /// Whether an element resolution lets resume reach the per-element gates.
    /// Only element (`for each`) nodes resolve per element: the in-flight node
    /// must carry element markers or already hold element-log progress, and at
    /// least one resolution must name one of its elements. A node-level `retry`
    /// record is already honored by `node_resolution_allows_retry`; this covers
    /// only per-element records. Returning true never authorizes an effect by
    /// itself: `elements::for_each_resume`, `check_pending` and
    /// `element_may_start` still refuse every uncovered uncertain element.
    fn element_resolutions_allow_retry(&self) -> Result<bool> {
        let Some(node) = self.data.in_flight.as_ref() else {
            return Ok(false);
        };
        if !in_flight_is_element_node(self)? {
            return Ok(false);
        }
        let Some(step_id) = node.step_id.as_deref() else {
            return Ok(false);
        };
        let resolutions = resolutions::read_resolutions(&self.directory, self.max_output_bytes)?;
        Ok(resolutions
            .iter()
            .any(|record| record.node == step_id && record.element.is_some()))
    }

    /// In-flight node start index, if any. Resume uses it with the program to
    /// tell element loops from plain nodes on pre-marking journals that carry
    /// no `element_kind` marker yet.
    pub(super) fn in_flight_start(&self) -> Option<usize> {
        self.data.in_flight.as_ref().map(|node| node.start)
    }

    /// Refuse a node-level resolution when the program says the in-flight
    /// node is an element loop. The journal marker covers version 6 journals
    /// and the element log covers loops that already began; this covers the
    /// remaining case — a pre-marking loop killed before its first begin, or
    /// a hand-written record — so a node-level `committed` can never silently
    /// skip a whole loop and a node-level `retry` can never be mistaken for
    /// element authorization. Callers compute `is_element_step` from the
    /// program step at [`Self::in_flight_start`].
    pub(super) fn refuse_node_level_resolution_for_element_step(
        &self,
        is_element_step: bool,
    ) -> Result<()> {
        if !is_element_step {
            return Ok(());
        }
        let Some(node) = self.data.in_flight.as_ref() else {
            return Ok(());
        };
        let Some(step_id) = node.step_id.as_deref() else {
            return Ok(());
        };
        let resolutions = resolutions::read_resolutions(&self.directory, self.max_output_bytes)?;
        if resolutions::node_resolution(&resolutions, step_id).is_some() {
            anyhow::bail!(
                "node-level committed resolution is not valid for for-each nodes; resolve each element instead"
            );
        }
        Ok(())
    }

    /// Whether resume is running from an existing checkpoint.
    pub fn is_resuming(&self) -> bool {
        self.resuming
    }

    /// Apply a node-level `committed` resolution by completing the in-flight
    /// node with the operator-supplied output and bindings. Returns true when
    /// a resolution was applied. Element (`for each`) nodes are never completed
    /// this way; they resolve per element.
    pub fn apply_committed_node_resolution(&mut self) -> Result<bool> {
        let step_id = match self.data.in_flight.as_ref() {
            Some(node) => node.step_id.clone(),
            None => return Ok(false),
        };
        let Some(step_id) = step_id else {
            return Ok(false);
        };
        let resolutions = resolutions::read_resolutions(&self.directory, self.max_output_bytes)?;
        let Some(record) = resolutions
            .iter()
            .find(|record| {
                record.node == step_id
                    && record.element.is_none()
                    && record.decision == resolutions::ResolutionDecision::Committed
            })
            .cloned()
        else {
            return Ok(false);
        };
        // A node-level commit cannot stand in for per-element progress. The
        // resolve command refuses this combination; double-check at resume so
        // a hand-written record cannot silently skip a loop. The kind marker
        // catches version 6 loops killed before their first begin, which have
        // no log records yet; pre-marking journals without the marker are
        // caught program-aware in `resume::prepare_with_modules`, which sees
        // the loop step the journal alone cannot name.
        if in_flight_is_element_node(self)? {
            bail!(
                "node-level committed resolution is not valid for for-each nodes; resolve each element instead"
            );
        }
        let output = record.output_bytes(self.max_output_bytes)?;
        let bindings = record.bindings_map(self.max_output_bytes)?;
        let cwd = self.restored_state()?.cwd;
        self.complete_node_parts(
            &cwd,
            &output,
            bindings.iter().map(|(name, value)| (name.as_str(), value)),
        )?;
        Ok(true)
    }

    #[cfg(all(test, unix))]
    pub fn begin_execution(&mut self, state: &ExecutionState) -> Result<()> {
        self.begin_execution_parts(
            &state.cwd,
            &state.output,
            state
                .bindings
                .iter()
                .map(|(name, value)| (name.as_str(), value)),
        )
    }

    pub fn begin_execution_parts<'a>(
        &mut self,
        cwd: &Path,
        output: &[u8],
        bindings: impl IntoIterator<Item = (&'a str, &'a Value)>,
    ) -> Result<()> {
        self.begin_execution_parts_with_listener_event(cwd, output, bindings, None)
    }

    /// Durably admit one listener record and its handler snapshot under a
    /// local monotonic sequence. This cursor does not acknowledge or seek the
    /// upstream producer; bytes consumed before this call are outside it.
    pub fn begin_listener_event_parts<'a>(
        &mut self,
        cwd: &Path,
        output: &[u8],
        bindings: impl IntoIterator<Item = (&'a str, &'a Value)>,
    ) -> Result<()> {
        if !self.data.identity.mode.starts_with("service:") {
            bail!("listener event cursor is only valid for service checkpoints");
        }
        // Offsets are not monotonic across restarts of a live source, which counts from
        // its new stream start, so no ordering check is made here.
        let stream_offset = self
            .listener_stream_offset
            .ok_or_else(|| anyhow!("listener stream offset was not set for this event"))?;
        self.begin_execution_parts_with_listener_event(
            cwd,
            output,
            bindings,
            Some((hex_digest(output), stream_offset)),
        )
    }

    /// Sets the producer offset for the next `begin_listener_event_parts` call.
    pub fn set_listener_stream_offset(&mut self, offset: u64) {
        self.listener_stream_offset = Some(offset);
    }

    pub fn listener_event_cursor(&self) -> Option<ListenerEventCursor> {
        self.data.listener_cursor.clone()
    }

    /// Durably record a typed producer cursor (file tail, journald, or remote).
    #[allow(dead_code)]
    pub fn set_producer_cursor(&mut self, cursor: ProducerCursor) -> Result<()> {
        if !self.data.identity.mode.starts_with("service:") {
            bail!("producer cursor is only valid for service checkpoints");
        }
        cursor.validate()?;
        let previous = self.data.listener_cursor.clone();
        let entry = self
            .data
            .listener_cursor
            .get_or_insert_with(ListenerEventCursor::empty);
        entry.producer_cursor = Some(cursor);
        if let Err(error) = self.persist() {
            self.data.listener_cursor = previous;
            return Err(error);
        }
        Ok(())
    }

    /// Durably enqueue a batch of complete read-ahead records before any
    /// handler in the batch executes.
    pub fn enqueue_pending_listener_records(
        &mut self,
        records: &[PendingListenerRecord],
    ) -> Result<()> {
        if records.is_empty() {
            return Ok(());
        }
        if !self.data.identity.mode.starts_with("service:") {
            bail!("pending listener records are only valid for service checkpoints");
        }
        let previous = self.data.listener_cursor.clone();
        let entry = self
            .data
            .listener_cursor
            .get_or_insert_with(ListenerEventCursor::empty);
        if let Err(error) = entry.pending_records.push_batch(records.iter().cloned()) {
            self.data.listener_cursor = previous;
            return Err(error);
        }
        if let Err(error) = self.persist() {
            self.data.listener_cursor = previous;
            return Err(error);
        }
        Ok(())
    }

    pub fn peek_pending_listener_record(&self) -> Option<PendingListenerRecord> {
        self.data
            .listener_cursor
            .as_ref()
            .and_then(|cursor| cursor.pending_records.front())
            .cloned()
    }

    pub fn pending_listener_record_count(&self) -> usize {
        self.data
            .listener_cursor
            .as_ref()
            .map_or(0, |cursor| cursor.pending_records.len())
    }

    /// Remove and persist removal of the front queued record (used when a
    /// record is skipped without calling `begin_listener_event_parts`).
    pub fn pop_pending_listener_record(&mut self) -> Result<Option<PendingListenerRecord>> {
        let Some(has_front) = self
            .data
            .listener_cursor
            .as_ref()
            .map(|cursor| !cursor.pending_records.is_empty())
        else {
            return Ok(None);
        };
        if !has_front {
            return Ok(None);
        }
        let previous = self.data.listener_cursor.clone();
        let popped = self
            .data
            .listener_cursor
            .as_mut()
            .and_then(|cursor| cursor.pending_records.pop_front());
        if let Err(error) = self.persist() {
            self.data.listener_cursor = previous;
            return Err(error);
        }
        Ok(popped)
    }

    /// Durably clear any remaining read-ahead records on a clean limit stop.
    pub fn clear_pending_listener_records(&mut self) -> Result<()> {
        if self.pending_listener_record_count() == 0 {
            return Ok(());
        }
        let previous = self.data.listener_cursor.clone();
        if let Some(cursor) = self.data.listener_cursor.as_mut() {
            cursor.pending_records.clear();
        }
        if let Err(error) = self.persist() {
            self.data.listener_cursor = previous;
            return Err(error);
        }
        Ok(())
    }

    fn begin_execution_parts_with_listener_event<'a>(
        &mut self,
        cwd: &Path,
        output: &[u8],
        bindings: impl IntoIterator<Item = (&'a str, &'a Value)>,
        listener_event: Option<(String, u64)>,
    ) -> Result<()> {
        if self.data.identity.mode == "finite" {
            bail!("begin_execution is only valid for service checkpoints");
        }
        if self.has_pending_emission() {
            bail!("a pending emission must be delivered before beginning a new handler event");
        }
        self.ensure_retry_allowed()?;
        if self
            .data
            .listener_cursor
            .as_ref()
            .is_some_and(|cursor| cursor.pending_sha256.is_some())
        {
            bail!("a listener event is already pending in the checkpoint");
        }
        let next_listener_sequence = if listener_event.is_some() {
            let accepted = self
                .data
                .listener_cursor
                .as_ref()
                .map_or(0, |cursor| cursor.accepted_sequence);
            Some(
                accepted
                    .checked_add(1)
                    .ok_or_else(|| anyhow!("listener event sequence is exhausted"))?,
            )
        } else {
            None
        };
        let snapshot = store_snapshot_parts(
            &self.blobs_directory,
            #[cfg(unix)]
            &self.blobs_handle,
            cwd,
            output,
            bindings,
            self.max_output_bytes,
            &mut self.element_buffer,
        )?;
        let previous_status = self.data.status;
        let previous_completed = std::mem::take(&mut self.data.completed);
        let previous_chain = std::mem::replace(&mut self.completed_chain, chain_start());
        let previous_log_bytes = std::mem::replace(&mut self.completed_log_bytes, 0);
        let previous_in_flight = self.data.in_flight.take();
        let previous_snapshot = std::mem::replace(&mut self.data.snapshot, snapshot);
        let previous_error = self.data.error.take();
        let previous_listener_cursor = self.data.listener_cursor.clone();
        if let Some((event_digest, stream_offset)) = listener_event {
            let cursor = self
                .data
                .listener_cursor
                .get_or_insert_with(ListenerEventCursor::empty);
            cursor.accepted_sequence = next_listener_sequence.expect("listener sequence prepared");
            cursor.pending_sha256 = Some(event_digest);
            cursor.stream_offset = stream_offset;
            if cursor
                .pending_records
                .front()
                .is_some_and(|head| head.stream_offset == stream_offset && head.bytes == output)
            {
                cursor.pending_records.pop_front();
            }
        }
        self.data.status = Status::Running;
        if let Err(error) = self.persist() {
            self.data.status = previous_status;
            self.data.completed = previous_completed;
            self.completed_chain = previous_chain;
            self.completed_log_bytes = previous_log_bytes;
            self.data.in_flight = previous_in_flight;
            self.data.snapshot = previous_snapshot;
            self.data.error = previous_error;
            self.data.listener_cursor = previous_listener_cursor;
            return Err(error);
        }
        self.preloaded_state = None;
        Ok(())
    }

    /// Begin a node without a step id. Only tests use it; the runtime records ids.
    #[cfg(test)]
    /// Begin a node without a step id. Only tests use it; the runtime records ids.
    #[cfg(test)]
    pub fn begin_node(
        &mut self,
        fingerprint: &str,
        start: usize,
        end: usize,
        line: usize,
        cwd_before: &Path,
        retry_safe: bool,
    ) -> Result<()> {
        self.begin_node_record(NodeBegin {
            fingerprint,
            start,
            end,
            line,
            cwd_before,
            retry_safe,
            step_id: None,
            element_kind: None,
        })
    }

    /// Begin a node: its identity, its span, and the id of its first step, which resume
    /// uses to match the node to its statement.
    pub fn begin_node_record(&mut self, node: NodeBegin<'_>) -> Result<()> {
        let NodeBegin {
            fingerprint,
            start,
            end,
            line,
            cwd_before,
            retry_safe,
            step_id,
            element_kind,
        } = node;
        if start >= end {
            bail!("checkpoint node must cover at least one step");
        }
        if !self.has_pending() {
            bail!("checkpoint is not in a running execution");
        }
        if self.data.in_flight.is_some() {
            self.ensure_retry_allowed()?;
        }
        // Issue #536: a refused resume must not orphan pre-edit element
        // resolutions. When resuming the same element loop with a changed
        // program identity, the old step id keys existing per-element records.
        // Persisting the new id before the resume is known to succeed would
        // orphan those records, so restoring the program would leave the
        // journal under the edited id and the follow-up resolve refused with
        // "no unfinished node". Fail closed here, before mutating or
        // persisting, when the element log already holds progress or the old
        // id already has resolutions. Bulk retry does not bypass this: it
        // authorizes rerunning uncertain work, not changing the list.
        if self.resuming {
            if let Some(old) = self.data.in_flight.as_ref() {
                if old.start == start && (old.fingerprint != fingerprint || old.step_id != step_id)
                {
                    let progress = has_element_progress(&self.directory)?;
                    let has_records = match &old.step_id {
                        Some(id) => {
                            resolutions::read_resolutions(&self.directory, self.max_output_bytes)?
                                .iter()
                                .any(|record| record.node.as_str() == id.as_str())
                        }
                        None => false,
                    };
                    if progress || has_records {
                        bail!(
                            "checkpoint program changed at the in-flight step; restore the program or use a fresh checkpoint"
                        );
                    }
                }
            }
        }
        // Issue #709: a node-level `retry` resolution authorizes exactly one
        // attempt. Re-beginning the in-flight uncertain node is that attempt
        // starting, so consume its record durably before the new in-flight
        // state is persisted and before any effect runs; a later failure
        // then needs a fresh decision. The bulk `--retry-uncertain` flag
        // does not spend a per-node record, element nodes resolve (and
        // consume) per element, and `committed` records are never consumed.
        if self.resuming && !self.retry_uncertain && element_kind.is_none() {
            let retry_step = self.data.in_flight.as_ref().and_then(|old| {
                (old.start == start && !old.retry_safe && old.step_id == step_id)
                    .then(|| old.step_id.clone())
                    .flatten()
            });
            if let Some(id) = retry_step {
                if !in_flight_is_element_node(self)? {
                    resolutions::consume_retry_resolution(
                        &self.directory,
                        &id,
                        None,
                        self.max_output_bytes,
                    )?;
                }
            }
        }
        let previous_status = self.data.status;
        let previous_error = self.data.error.take();
        // A node re-begun at the step where the in-flight node started is the same loop
        // resumed, possibly with an edited body or appended entries. Its element log
        // keeps the identity it was written under, so committed elements stay
        // committed across any number of resumes; `verify_commits` still refuses a
        // committed element whose list entry changed. The sequential loop takes its
        // replay before this call and the parallel one after, so this does not
        // depend on the replay.
        let same_element_node = self
            .data
            .in_flight
            .as_ref()
            .is_some_and(|node| node.start == start);
        let element_fingerprint = self
            .data
            .in_flight
            .as_ref()
            .filter(|_| same_element_node)
            .map_or_else(
                || fingerprint.to_owned(),
                |node| {
                    node.element_fingerprint
                        .clone()
                        .unwrap_or_else(|| node.fingerprint.clone())
                },
            );
        let element_start = self
            .data
            .in_flight
            .as_ref()
            .filter(|_| same_element_node)
            .and_then(|node| node.element_start)
            .unwrap_or(start);
        let element_end = self
            .data
            .in_flight
            .as_ref()
            .filter(|_| same_element_node)
            .and_then(|node| node.element_end)
            .unwrap_or(end);
        let previous_in_flight = self.data.in_flight.replace(InFlightNode {
            fingerprint: fingerprint.to_owned(),
            element_fingerprint: Some(element_fingerprint),
            element_start: Some(element_start),
            element_end: Some(element_end),
            start,
            end,
            line,
            cwd_before: EncodedPath::from_path(cwd_before),
            retry_safe,
            elements: None,
            step_id,
            element_kind,
            processes: Vec::new(),
        });
        // Re-beginning the same node on resume keeps the element records that were
        // replayed at open. A different node starts an empty element log.
        let identity_changed = previous_in_flight.as_ref().is_none_or(|node| {
            node.fingerprint != fingerprint || node.start != start || node.end != end
        });
        if identity_changed && !same_element_node {
            if let Err(error) = self.reset_elements(fingerprint, start, end, true) {
                self.data.in_flight = previous_in_flight;
                self.data.status = previous_status;
                self.data.error = previous_error;
                return Err(error);
            }
        }
        self.data.status = Status::Running;
        if let Err(error) = self.persist() {
            self.data.status = previous_status;
            self.data.error = previous_error;
            self.data.in_flight = previous_in_flight;
            return Err(error);
        }
        let active_in_flight = self.data.in_flight.clone().map(|mut node| {
            node.elements = (self.elements_lines > 0).then(|| elements::ElementAnchor {
                lines: self.elements_lines,
                chain: self.elements_chain.clone(),
            });
            node
        });
        self.install_active_recorder(&active_in_flight);
        Ok(())
    }

    #[cfg(all(test, unix))]
    pub fn complete_node(&mut self, state: &ExecutionState) -> Result<()> {
        self.complete_node_parts(
            &state.cwd,
            &state.output,
            state
                .bindings
                .iter()
                .map(|(name, value)| (name.as_str(), value)),
        )
    }

    pub fn complete_node_parts<'a>(
        &mut self,
        cwd: &Path,
        output: &[u8],
        bindings: impl IntoIterator<Item = (&'a str, &'a Value)>,
    ) -> Result<()> {
        let completed = self
            .data
            .in_flight
            .as_ref()
            .ok_or_else(|| anyhow!("no checkpoint node is in flight"))?;
        let completed = completed.completed();
        // Flush any deferred element records before committing the node snapshot
        // and completed-node log line (#543). `persist()` also calls this, which
        // is a no-op once clean.
        if let Err(error) = self.sync_elements() {
            self.persistence_failed = true;
            return Err(error);
        }
        let snapshot = match store_snapshot_parts(
            &self.blobs_directory,
            #[cfg(unix)]
            &self.blobs_handle,
            cwd,
            output,
            bindings,
            self.max_output_bytes,
            &mut self.element_buffer,
        ) {
            Ok(snapshot) => snapshot,
            Err(error) => {
                // The node has already run. Keep the durable in-flight record so resume
                // can apply the retry policy instead of claiming a known failure.
                self.persistence_failed = true;
                return Err(error);
            }
        };
        let line = serde_json::to_vec(&completed).context("encoding completed node")?;
        let previous_chain = self.completed_chain.clone();
        let previous_log_bytes = self.completed_log_bytes;
        if let Err(error) = self.append_completed_line(&line) {
            // The node ran but its record is not committed; keep the durable in-flight record.
            self.persistence_failed = true;
            return Err(error);
        }
        let previous_completed_len = self.data.completed.len();
        self.data.completed.push(completed);
        self.completed_chain = chain_step(&previous_chain, &line);
        self.completed_log_bytes = previous_log_bytes + line.len() as u64 + 1;
        let previous_in_flight = self.data.in_flight.take();
        let previous_snapshot = std::mem::replace(&mut self.data.snapshot, snapshot);
        let previous_error = self.data.error.take();
        if let Err(error) = self.persist() {
            // The node ran and its completed record is staged, but the journal
            // is not durably updated. Keep the in-flight intent and gate resume
            // on the uncertain-retry policy, like the branches above, instead
            // of letting the caller record a known failure over it.
            self.persistence_failed = true;
            self.data.completed.truncate(previous_completed_len);
            self.completed_chain = previous_chain;
            self.completed_log_bytes = previous_log_bytes;
            self.data.in_flight = previous_in_flight;
            self.data.snapshot = previous_snapshot;
            self.data.error = previous_error;
            return Err(error);
        }
        self.preloaded_state = None;
        self.clear_active_recorder();
        // The durable snapshot supersedes this node's element log. A crash before
        // this truncation leaves its references intact for the collector to retain.
        let _ = self.reset_elements("", 0, 0, false);
        self.collect_unreferenced_blobs();
        Ok(())
    }

    pub fn fail(&mut self, message: &str, cancelled: bool) -> Result<()> {
        self.fail_with_exit_code(message, cancelled, None)
    }

    /// Record a failure, with the exit status of the native command that failed when
    /// it exited with one. `repair --suggest` reads the status to tell a transient
    /// exit from other failures; the message is unchanged.
    pub fn fail_with_exit_code(
        &mut self,
        message: &str,
        cancelled: bool,
        exit_code: Option<i32>,
    ) -> Result<()> {
        if self.persistence_failed {
            bail!(
                "checkpoint persistence failed after a node ran; preserving its durable in-flight record: {message}"
            );
        }
        let previous_status = self.data.status;
        let previous_error = self.data.error.replace(message.to_owned());
        let previous_exit_code = std::mem::replace(&mut self.data.failure_exit_code, exit_code);
        self.data.status = if cancelled {
            Status::Interrupted
        } else {
            Status::Failed
        };
        if let Err(error) = self.persist() {
            self.data.status = previous_status;
            self.data.error = previous_error;
            self.data.failure_exit_code = previous_exit_code;
            return Err(error);
        }
        Ok(())
    }

    /// Revoke the in-flight node's retry safety before cleanup outside it
    /// performs an effect (#707). The cleanup is not journaled, so a resume
    /// runs it again; the node's own retry safety must not vouch for it.
    /// Persisting first also gates a crash during the cleanup. No in-flight
    /// node, or one already not retry-safe, needs no write.
    pub fn mark_in_flight_not_retry_safe(&mut self) -> Result<()> {
        let Some(node) = self.data.in_flight.as_mut() else {
            return Ok(());
        };
        if !node.retry_safe {
            return Ok(());
        }
        node.retry_safe = false;
        if let Err(error) = self.persist() {
            if let Some(node) = self.data.in_flight.as_mut() {
                node.retry_safe = true;
            }
            return Err(error);
        }
        Ok(())
    }

    /// An explicit resume may remove the unfinished suffix entirely. The
    /// completed prefix was validated by the runtime before calling this.
    pub fn discard_removed_tail(&mut self) -> Result<()> {
        if self.data.in_flight.is_none() {
            return Ok(());
        }
        if !self.resuming {
            bail!("only an explicit resume can discard an unfinished node");
        }
        self.ensure_retry_allowed()?;
        let previous_status = self.data.status;
        let previous_error = self.data.error.take();
        let previous_in_flight = self.data.in_flight.take();
        self.data.status = Status::Running;
        if let Err(error) = self.persist() {
            self.data.status = previous_status;
            self.data.error = previous_error;
            self.data.in_flight = previous_in_flight;
            return Err(error);
        }
        self.clear_active_recorder();
        Ok(())
    }

    fn pending_emission_cloned(&self) -> Option<PendingEmission> {
        self.active_recorder
            .lock()
            .ok()
            .and_then(|recorder| recorder.pending_emission.clone())
    }

    fn set_pending_emission_mem(
        &self,
        next: Option<PendingEmission>,
    ) -> Result<Option<PendingEmission>> {
        let mut recorder = self
            .active_recorder
            .lock()
            .map_err(|_| anyhow!("checkpoint active recorder lock is poisoned"))?;
        Ok(std::mem::replace(&mut recorder.pending_emission, next))
    }

    fn take_pending_emission_mem(&self) -> Result<Option<PendingEmission>> {
        self.set_pending_emission_mem(None)
    }

    /// Return the durable pending emission intent for the current service handler, if any.
    pub fn pending_emission(&self) -> Option<PendingEmission> {
        self.pending_emission_cloned()
    }

    /// True when the journal holds a `pending_emission` entry.
    pub fn has_pending_emission(&self) -> bool {
        self.active_recorder
            .lock()
            .ok()
            .is_some_and(|recorder| recorder.pending_emission.is_some())
    }

    /// True when the journal's `pending_emission` matches the exact length and SHA-256 of `output`.
    #[allow(dead_code)]
    pub fn pending_emission_matches(&self, output: &[u8]) -> bool {
        let digest = hex_digest(output);
        self.active_recorder
            .lock()
            .ok()
            .and_then(|recorder| {
                recorder.pending_emission.as_ref().map(|pending| {
                    pending.length == output.len() as u64 && pending.sha256 == digest
                })
            })
            .unwrap_or(false)
    }

    /// Read and integrity-check the payload bytes of the durable `pending_emission`.
    /// Returns `Ok(None)` when no pending emission is recorded.
    pub fn pending_emission_bytes(&self) -> Result<Option<Vec<u8>>> {
        let Some(pending) = self.pending_emission_cloned() else {
            return Ok(None);
        };
        let bytes = if let Some(blob) = &pending.blob {
            #[cfg(unix)]
            {
                load_blob_at(
                    &self.blobs_directory,
                    &self.blobs_handle,
                    blob,
                    self.max_output_bytes,
                )?
            }
            #[cfg(not(unix))]
            {
                load_blob(&self.blobs_directory, blob, self.max_output_bytes)?
            }
        } else {
            pending.bytes
        };
        if bytes.len() as u64 != pending.length {
            bail!("checkpoint journal pending emission byte length mismatch");
        }
        if hex_digest(&bytes) != pending.sha256 {
            bail!("checkpoint journal pending emission digest mismatch");
        }
        Ok(Some(bytes))
    }

    /// Durably record service handler output bytes, length, SHA-256 digest, and
    /// optional listener sequence in `journal.json` with state `pending_delivery`
    /// BEFORE emitting to stdout or a downstream sink (#538).
    pub fn record_pending_emission(&mut self, output: &[u8]) -> Result<()> {
        if self.data.identity.mode == "finite" {
            bail!("pending emissions are only valid for service checkpoints");
        }
        if self.data.in_flight.is_some() {
            bail!("cannot record pending emission while a checkpoint node is in flight");
        }
        if output.len() > self.max_output_bytes {
            bail!(
                "pending emission exceeds maximum output size of {} bytes",
                self.max_output_bytes
            );
        }
        let digest = hex_digest(output);
        if self.data.emitted_sha256.as_deref() == Some(digest.as_str()) {
            bail!("output was already delivered for this handler run");
        }
        if let Some(existing) = self.pending_emission_cloned() {
            if existing.state == EmissionDeliveryState::PendingDelivery
                && existing.sha256 == digest
                && existing.length == output.len() as u64
            {
                return Ok(());
            }
            bail!("a different pending emission is already recorded in the checkpoint");
        }
        let (bytes, blob) = if output.len() <= MAX_PENDING_EMISSION_BYTES {
            (output.to_vec(), None)
        } else {
            #[cfg(unix)]
            let reference = store_blob_at(
                &self.blobs_directory,
                &self.blobs_handle,
                output,
                self.max_output_bytes,
            )?;
            #[cfg(not(unix))]
            let reference = store_blob(&self.blobs_directory, output, self.max_output_bytes)?;
            (Vec::new(), Some(reference))
        };
        let sequence = self
            .data
            .listener_cursor
            .as_ref()
            .filter(|cursor| cursor.accepted_sequence > 0)
            .map(|cursor| cursor.accepted_sequence);
        let entry = PendingEmission {
            sha256: digest,
            length: output.len() as u64,
            sequence,
            state: EmissionDeliveryState::PendingDelivery,
            bytes,
            blob,
        };
        let previous = self.set_pending_emission_mem(Some(entry))?;
        if let Err(error) = self.persist() {
            let _ = self.set_pending_emission_mem(previous);
            return Err(error);
        }
        Ok(())
    }

    /// Atomically clear `pending_emission` and record `emitted_sha256` in a
    /// single durable `journal.json` write after downstream delivery succeeds (#538).
    /// Fails closed if an active `pending_emission` exists for a different payload.
    pub fn mark_emission_delivered(&mut self, output: &[u8]) -> Result<()> {
        if self.data.identity.mode == "finite" {
            bail!("output markers are only valid for service checkpoints");
        }
        if self.data.in_flight.is_some() {
            bail!("cannot record output while a checkpoint node is in flight");
        }
        let digest = hex_digest(output);
        if let Some(pending) = self.pending_emission_cloned() {
            if pending.sha256 != digest || pending.length != output.len() as u64 {
                bail!("delivered output does not match pending emission");
            }
        }
        let previous_pending = self.take_pending_emission_mem()?;
        let previous_emitted = self.data.emitted_sha256.replace(digest);
        if let Err(error) = self.persist() {
            let _ = self.set_pending_emission_mem(previous_pending);
            self.data.emitted_sha256 = previous_emitted;
            return Err(error);
        }
        Ok(())
    }

    /// Record that the service handler's output was delivered. Delegates to
    /// [`Self::mark_emission_delivered`] so any staged `pending_emission` is
    /// atomically cleared in the same journal write.
    #[allow(dead_code)]
    pub fn record_emitted(&mut self, output: &[u8]) -> Result<()> {
        self.mark_emission_delivered(output)
    }

    /// True when the durable output marker names exactly this output.
    pub fn emitted_matches(&self, output: &[u8]) -> bool {
        self.data.emitted_sha256.as_deref() == Some(hex_digest(output).as_str())
    }

    /// True when the service handler has already durably committed output delivery.
    pub fn has_emitted_marker(&self) -> bool {
        self.data.emitted_sha256.is_some()
    }

    pub fn finish(&mut self) -> Result<()> {
        if self.data.in_flight.is_some() {
            bail!("cannot finish with a checkpoint node in flight");
        }
        if self
            .pending_emission_cloned()
            .is_some_and(|pending| pending.state == EmissionDeliveryState::PendingDelivery)
        {
            bail!("cannot finish with an undelivered pending emission");
        }
        let listener_commit = match self.data.listener_cursor.as_ref() {
            Some(cursor) if cursor.pending_sha256.is_some() => {
                let sequence = cursor.accepted_sequence;
                if sequence != cursor.committed_sequence.saturating_add(1) {
                    bail!("listener event cursor sequence is inconsistent");
                }
                Some((
                    sequence,
                    cursor.pending_sha256.clone().expect("checked some"),
                ))
            }
            Some(cursor) if cursor.accepted_sequence != cursor.committed_sequence => {
                bail!("listener event cursor is missing a pending digest");
            }
            _ => None,
        };
        let previous_status = self.data.status;
        let previous_error = self.data.error.take();
        let previous_listener_cursor = self.data.listener_cursor.clone();
        let previous_emitted = self.data.emitted_sha256.take();
        let previous_pending = self.take_pending_emission_mem()?;
        if let (Some((sequence, digest)), Some(cursor)) =
            (listener_commit, self.data.listener_cursor.as_mut())
        {
            cursor.committed_sequence = sequence;
            cursor.last_committed_sha256 = Some(digest);
            cursor.pending_sha256 = None;
        }
        self.data.status = if self.data.identity.mode == "finite" {
            Status::Completed
        } else {
            Status::Idle
        };
        if let Err(error) = self.persist() {
            self.data.status = previous_status;
            self.data.error = previous_error;
            self.data.listener_cursor = previous_listener_cursor;
            self.data.emitted_sha256 = previous_emitted;
            let _ = self.set_pending_emission_mem(previous_pending);
            return Err(error);
        }
        self.collect_unreferenced_blobs();
        Ok(())
    }

    #[cfg(not(unix))]
    fn collect_unreferenced_blobs(&self) {
        let mut retained = std::collections::BTreeSet::new();
        retained.insert(self.data.snapshot.output.sha256.clone());
        for blob in self.data.snapshot.bindings.values() {
            retained.insert(blob.sha256.clone());
        }
        if let Some(cache) = self.element_state_cache.as_ref() {
            for blob in cache.refs.values() {
                retained.insert(blob.sha256.clone());
            }
        }
        if let Some(pending) = self.pending_emission_cloned() {
            if let Some(blob) = pending.blob {
                retained.insert(blob.sha256);
            }
        }
        // Scan every retained line before deleting anything. If a log cannot be
        // read completely, collection withholds deletion rather than guessing.
        for name in [COMPLETED_LOG, "elements.jsonl"] {
            let limit = if name == COMPLETED_LOG {
                MAX_CHECKPOINT_LOG_LINE
            } else {
                elements::element_line_limit(self.max_output_bytes)
            };
            if let Err(error) =
                collect_log_blob_refs(&self.directory.join(name), limit, &mut retained)
            {
                eprintln!("warning: checkpoint blob collection skipped: {error:#}");
                return;
            }
        }
        let entries = match fs::read_dir(&self.blobs_directory) {
            Ok(entries) => entries,
            Err(error) => {
                eprintln!("warning: checkpoint blob collection skipped: {error}");
                return;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    eprintln!("warning: checkpoint blob collection skipped an entry: {error}");
                    continue;
                }
            };
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if name.len() != 64
                || !name.bytes().all(|byte| byte.is_ascii_hexdigit())
                || retained.contains(name)
            {
                continue;
            }
            if entry.file_type().is_ok_and(|kind| kind.is_file()) {
                #[cfg(feature = "failpoints")]
                if let Err(error) = crate::failpoint::hit("checkpoint.blob_gc.remove") {
                    eprintln!("warning: checkpoint blob collection stopped: {error}");
                    return;
                }
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    #[cfg(unix)]
    fn collect_unreferenced_blobs(&self) {
        let mut retained = std::collections::BTreeSet::new();
        retained.insert(self.data.snapshot.output.sha256.clone());
        for blob in self.data.snapshot.bindings.values() {
            retained.insert(blob.sha256.clone());
        }
        if let Some(cache) = self.element_state_cache.as_ref() {
            for blob in cache.refs.values() {
                retained.insert(blob.sha256.clone());
            }
        }
        if let Some(pending) = self.pending_emission_cloned() {
            if let Some(blob) = pending.blob {
                retained.insert(blob.sha256);
            }
        }
        for name in [COMPLETED_LOG, "elements.jsonl"] {
            let limit = if name == COMPLETED_LOG {
                MAX_CHECKPOINT_LOG_LINE
            } else {
                elements::element_line_limit(self.max_output_bytes)
            };
            if let Err(error) =
                collect_log_blob_refs_at(&self.directory_handle, name, limit, &mut retained)
            {
                eprintln!("warning: checkpoint blob collection skipped: {error:#}");
                return;
            }
        }
        let names = match pinned_directory_names(&self.blobs_handle) {
            Ok(names) => names,
            Err(error) => {
                eprintln!("warning: checkpoint blob collection skipped: {error}");
                return;
            }
        };
        for name in names {
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if name_str.len() != 64
                || !name_str.bytes().all(|byte| byte.is_ascii_hexdigit())
                || retained.contains(name_str)
            {
                continue;
            }
            let file = match open_child_at(
                &self.blobs_handle,
                &name,
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY,
                0,
            ) {
                Ok(file) => file,
                Err(_) => continue,
            };
            if !file.metadata().is_ok_and(|metadata| metadata.is_file()) {
                continue;
            }
            #[cfg(feature = "failpoints")]
            if let Err(error) = crate::failpoint::hit("checkpoint.blob_gc.remove") {
                eprintln!("warning: checkpoint blob collection stopped: {error}");
                return;
            }
            unlink_at(&self.blobs_handle, &name);
        }
    }

    /// Append one completed-node line. Bytes past the committed prefix, left by an
    /// earlier failed append, are discarded first.
    fn append_completed_line(&mut self, line: &[u8]) -> Result<()> {
        #[cfg(feature = "failpoints")]
        crate::failpoint::hit("checkpoint.append")?;
        #[cfg(unix)]
        let mut file = open_regular_at(
            &self.directory_handle,
            COMPLETED_LOG,
            "checkpoint completed log",
            true,
        )?;
        #[cfg(not(unix))]
        let mut file = open_regular(
            &self.directory.join(COMPLETED_LOG),
            "checkpoint completed log",
            true,
        )?;
        restrict_file(&file)?;
        #[cfg(feature = "failpoints")]
        crate::failpoint::hit("checkpoint.append.truncate")?;
        file.set_len(self.completed_log_bytes)
            .context("truncating checkpoint completed log")?;
        file.seek(SeekFrom::Start(self.completed_log_bytes))
            .context("seeking checkpoint completed log")?;
        #[cfg(feature = "failpoints")]
        crate::failpoint::write_all("checkpoint.append.write", &mut file, line)?;
        #[cfg(not(feature = "failpoints"))]
        file.write_all(line)?;
        file.write_all(b"\n")
            .and_then(|()| {
                #[cfg(feature = "failpoints")]
                crate::failpoint::hit("checkpoint.append.sync")?;
                sync_file_data(&file)
            })
            .context("appending checkpoint completed node")
    }

    fn persist(&mut self) -> Result<()> {
        // Element commits are group-synced. The journal may name them as its anchor,
        // so they reach disk before the journal does.
        self.sync_elements()?;
        // Hash the borrowed body before streaming the same serialization into the
        // atomic replacement file, without materializing either full JSON buffer.
        // The anchor is what the element log holds now, which is the state this write
        // makes durable. Later element commits lag behind it until the next write.
        self.sync_active_processes();
        let in_flight = self.data.in_flight.clone().map(|mut node| {
            node.elements = (self.elements_lines > 0).then(|| elements::ElementAnchor {
                lines: self.elements_lines,
                chain: self.elements_chain.clone(),
            });
            node
        });
        let pending_emission = self.pending_emission_cloned();
        let body = JournalDiskRef {
            version: JOURNAL_VERSION,
            identity: &self.data.identity,
            status: self.data.status,
            completed_count: self.data.completed.len(),
            completed_chain: &self.completed_chain,
            in_flight: &in_flight,
            snapshot: &self.data.snapshot,
            error: &self.data.error,
            listener_cursor: &self.data.listener_cursor,
            emitted_sha256: &self.data.emitted_sha256,
            failure_exit_code: &self.data.failure_exit_code,
            pending_emission: &pending_emission,
        };
        if let Err(error) = write_envelope(
            &self.directory,
            #[cfg(unix)]
            &self.directory_handle,
            &body,
            "checkpoint journal",
            "checkpoint.journal.body.write",
            Some("checkpoint.journal.header.write"),
        ) {
            self.persistence_failed = true;
            return Err(error);
        }
        Ok(())
    }
}

fn write_envelope(
    directory: &Path,
    #[cfg(unix)] pinned_directory: &File,
    body: &impl Serialize,
    label: &str,
    write_point: &'static str,
    header_point: Option<&'static str>,
) -> Result<()> {
    #[cfg(not(feature = "failpoints"))]
    let _ = write_point;
    let mut digest = DigestWriter::default();
    let mut counter = CountingWriter {
        writer: &mut digest,
        bytes: 0,
    };
    serde_json::to_writer(&mut counter, body).with_context(|| format!("encoding {label}"))?;
    // The envelope adds exactly 23 framing bytes and 64 checksum bytes.
    if counter.bytes > 16 * 1024 * 1024 - 87 {
        bail!("{label} exceeds 16 MiB");
    }
    let buffer_capacity = (counter.bytes + 87).min(8192);
    let checksum = format!("{:x}", digest.0.finalize());
    let write_envelope = |file: &mut File, _: &[u8]| {
        // A second serialization pass avoids both journal-sized byte buffers.
        // The borrowed body cannot change between the digest and write passes.
        if let Some(header_point) = header_point {
            #[cfg(feature = "failpoints")]
            crate::failpoint::write_all(header_point, file, br#"{"checksum":""#)?;
            #[cfg(not(feature = "failpoints"))]
            {
                let _ = header_point;
                file.write_all(br#"{"checksum":""#)?;
            }
        }
        #[cfg(feature = "failpoints")]
        let mut writer = io::BufWriter::with_capacity(
            buffer_capacity,
            crate::failpoint::Writer::new(write_point, &mut *file),
        );
        #[cfg(not(feature = "failpoints"))]
        let mut writer = io::BufWriter::with_capacity(buffer_capacity, &mut *file);
        if header_point.is_none() {
            writer.write_all(br#"{"checksum":""#)?;
        }
        writer.write_all(checksum.as_bytes())?;
        writer.write_all(br#"","data":"#)?;
        serde_json::to_writer(&mut writer, body).map_err(io::Error::other)?;
        writer.write_all(b"}")?;
        writer.flush()?;
        drop(writer);
        sync_file(file)
    };
    #[cfg(unix)]
    atomic_write_with_pinned(
        pinned_directory,
        directory,
        "journal",
        "json",
        &[],
        write_envelope,
    )
    .with_context(|| format!("persisting {label}"))?;
    #[cfg(not(unix))]
    atomic_write_with(directory, "journal", "json", &[], write_envelope)
        .with_context(|| format!("persisting {label}"))?;
    Ok(())
}

/// The exclusive lock of a checkpoint directory, held for as long as its journal is open.
///
/// On Unix the lock is a `flock` on an open file description. A `fork` copies that
/// description into the child, and the lock stays held until every copy closes. Closing
/// this descriptor alone can therefore leave the directory locked while a child forked
/// just before the drop has not yet exec'd, and a reopen in that window fails with
/// "already locked". Dropping the guard releases the lock explicitly, whichever copies
/// are still open.
struct DirectoryLock(#[cfg_attr(not(unix), allow(dead_code))] File);

impl Drop for DirectoryLock {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            // SAFETY: LOCK_UN takes a descriptor and an operation and reads no memory; the
            // descriptor belongs to `self.0`, which is still open during this call.
            unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
        }
    }
}

/// Take the exclusive lock of a checkpoint directory. Every journal mode, program or
/// graph, holds it for as long as the journal is open.
fn lock_directory(directory: &Path, #[cfg(unix)] pinned_directory: &File) -> Result<DirectoryLock> {
    #[cfg(not(unix))]
    let lock_path = directory.join("lock");
    #[cfg(unix)]
    let lock = open_child_at(
        pinned_directory,
        std::ffi::OsStr::new("lock"),
        libc::O_RDWR | libc::O_CREAT | libc::O_NONBLOCK | libc::O_NOCTTY,
        0o600,
    )
    .context("opening checkpoint lock relative to pinned directory")?;
    #[cfg(not(unix))]
    let lock = open_regular(&lock_path, "checkpoint lock", true)?;
    restrict_file(&lock)?;
    #[cfg(windows)]
    crate::platform::windows::lock(&lock)?;
    #[cfg(unix)]
    // SAFETY: `lock` is an open File that this function keeps alive and returns on success, so the
    // descriptor is valid for the call. flock takes only an fd and flags, with no pointers, and
    // its result is checked on the next lines.
    let lock_result = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    #[cfg(unix)]
    if lock_result == -1 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::EWOULDBLOCK) {
            bail!("checkpoint is already locked: {}", directory.display());
        }
        return Err(error).context("locking checkpoint");
    }
    Ok(DirectoryLock(lock))
}

/// Whether the in-flight node tracks per-element records: a `for each` loop
/// or a `parallel for each` group. Version 6 journals mark the kind on the
/// node itself; older journals fall back to element-log records, so a
/// pre-marking loop killed before its first begin looks like a plain node and
/// its elements resolve as retry (explicit future authorization) rather than
/// by node-level records. Fails closed on a damaged element log.
pub(super) fn in_flight_is_element_node(journal: &Journal) -> Result<bool> {
    if journal
        .data
        .in_flight
        .as_ref()
        .is_some_and(|node| node.element_kind.is_some())
    {
        return Ok(true);
    }
    has_element_progress(&journal.directory)
}

/// Whether the checkpoint holds any element-log progress for its in-flight
/// node. A node-level committed resolution never covers element progress.
fn has_element_progress(directory: &Path) -> Result<bool> {
    let path = directory.join("elements.jsonl");
    match fs::symlink_metadata(&path) {
        Ok(metadata) => {
            if !metadata.is_file() || metadata.file_type().is_symlink() {
                bail!("checkpoint element log must be a regular file");
            }
            Ok(metadata.len() > 0)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).context("inspecting checkpoint element log"),
    }
}

/// A status probe of the checkpoint lock. When the lock was free, the probe
/// keeps holding it until dropped, so a status snapshot read under the probe
/// cannot race a writer that starts after the probe. When another process
/// already holds the lock, `held` is true and the probe holds nothing.
#[cfg(all(feature = "agent-advisory", not(target_arch = "wasm32")))]
pub(crate) struct StatusLockProbe {
    _file: Option<File>,
    pub(crate) held: bool,
}

/// Probe the existing lock without creating files or changing permissions. All
/// errors other than lock contention are reported rather than treated as unlocked.
#[cfg(all(feature = "agent-advisory", not(target_arch = "wasm32")))]
pub(crate) fn probe_directory_lock(directory: &Path) -> Result<StatusLockProbe> {
    let path = directory.join("lock");
    match fs::symlink_metadata(&path) {
        Ok(metadata) if !metadata.is_file() || metadata.file_type().is_symlink() => {
            bail!("checkpoint lock must be a regular file");
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(StatusLockProbe {
                _file: None,
                held: false,
            });
        }
        Err(error) => return Err(error).context("inspecting checkpoint lock"),
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::*;
        options
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE);
    }
    let file = options
        .open(&path)
        .context("opening checkpoint lock for status")?;
    if !file.metadata()?.is_file() {
        bail!("checkpoint lock must be a regular file");
    }
    #[cfg(windows)]
    {
        if crate::platform::windows::is_reparse(&file.metadata()?) {
            bail!("checkpoint lock cannot be a reparse point");
        }
        match crate::platform::windows::lock(&file) {
            Ok(()) => Ok(StatusLockProbe {
                _file: Some(file),
                held: false,
            }),
            Err(error)
                if error
                    .downcast_ref::<io::Error>()
                    .and_then(io::Error::raw_os_error)
                    == Some(windows_sys::Win32::Foundation::ERROR_LOCK_VIOLATION as i32) =>
            {
                Ok(StatusLockProbe {
                    _file: None,
                    held: true,
                })
            }
            Err(error) => Err(error).context("probing checkpoint lock"),
        }
    }
    #[cfg(unix)]
    {
        // SAFETY: file is a live descriptor. flock takes only descriptor and flags,
        // and closing file releases a successful nonblocking probe's lock; on
        // success the file moves into the returned probe so the lock stays held.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(StatusLockProbe {
                _file: Some(file),
                held: false,
            });
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::EWOULDBLOCK) {
            Ok(StatusLockProbe {
                _file: None,
                held: true,
            })
        } else {
            Err(error).context("probing checkpoint lock")
        }
    }
}

/// Whether another process holds the checkpoint lock, releasing the probe
/// immediately. Callers that read checkpoint state afterwards must use
/// [`probe_directory_lock`] and keep the probe alive across those reads.
#[cfg(all(test, feature = "agent-advisory", not(target_arch = "wasm32")))]
pub(crate) fn directory_lock_held(directory: &Path) -> Result<bool> {
    Ok(probe_directory_lock(directory)?.held)
}

/// The checkpoint's exclusive lock, held while a resolution is validated and
/// appended, and while a repair reads state, plans and commits. End-to-end:
/// the running program holds this same `lock` file from `Journal::open` (via
/// `lock_directory`) until the journal drops, covering the whole resume;
/// resolve holds it here across journal validation, element-log reads, and
/// the resolutions append; repair holds it here via
/// `repair::acquire_repair_lock` across its read, check and commit; status
/// probes it without creating it. Dropping the guard releases the lock
/// (closing the descriptor releases flock on Unix and LockFileEx on
/// Windows), so concurrent resolves and repairs serialize on it: exactly one
/// read-check-write runs at a time, and a resume holding the journal lock
/// makes resolve and repair fail with `locked` instead of racing it. The
/// concurrency test covers `append_resolution`; the `checkpoint resolve` CLI
/// path holds this same guard across its wider validation in
/// `agent::checkpoint::resolve_uncertain`.
#[cfg(any(
    test,
    all(
        any(feature = "agent-advisory", feature = "records"),
        not(target_arch = "wasm32")
    )
))]
pub(crate) struct ResolveLock {
    _file: File,
}

/// Acquire the checkpoint's exclusive lock for one resolution or repair.
/// Fails closed with `locked` when a run or resume holds the journal lock
/// for the whole resume, and for any other lock error. The lock file is
/// created when absent so two resolves or repairs serialize even on a
/// checkpoint no process currently holds; status never creates it (it
/// probes only), so `lock_file_present` plus `lock_held` tells a live
/// resume apart from an idle checkpoint.
#[cfg(any(
    test,
    all(
        any(feature = "agent-advisory", feature = "records"),
        not(target_arch = "wasm32")
    )
))]
pub(crate) fn acquire_resolve_lock(directory: &Path) -> Result<ResolveLock> {
    let path = directory.join("lock");
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY);
        options.mode(0o600);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::{Foundation::*, Storage::FileSystem::*};
        // `restrict_file` calls SetSecurityInfo, which needs WRITE_DAC on the
        // handle; a plain read/write open fails with Access denied on Windows.
        options
            .access_mode(GENERIC_READ | GENERIC_WRITE | WRITE_DAC | READ_CONTROL)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE);
    }
    let file = options
        .open(&path)
        .context("opening checkpoint lock for resolve or repair")?;
    if !file.metadata()?.is_file() {
        bail!("checkpoint lock must be a regular file");
    }
    #[cfg(windows)]
    {
        if crate::platform::windows::is_reparse(&file.metadata()?) {
            bail!("checkpoint lock cannot be a reparse point");
        }
    }
    restrict_file(&file)?;
    #[cfg(windows)]
    {
        match crate::platform::windows::lock(&file) {
            Ok(()) => {}
            Err(error)
                if error
                    .downcast_ref::<io::Error>()
                    .and_then(io::Error::raw_os_error)
                    == Some(windows_sys::Win32::Foundation::ERROR_LOCK_VIOLATION as i32) =>
            {
                bail!(
                    "checkpoint is locked by a running process; stop it before resolving or repairing"
                );
            }
            Err(error) => return Err(error).context("locking checkpoint for resolve or repair"),
        }
    }
    #[cfg(unix)]
    {
        // SAFETY: file is a live descriptor kept alive by the returned guard.
        // flock takes only descriptor and flags; dropping the guard closes the
        // descriptor and releases the lock.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == -1 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::EWOULDBLOCK) {
                bail!(
                    "checkpoint is locked by a running process; stop it before resolving or repairing"
                );
            }
            return Err(error).context("locking checkpoint for resolve or repair");
        }
    }
    Ok(ResolveLock { _file: file })
}

/// Assemble `{"checksum":…,"data":…}` exactly as `JournalEnvelopeRef` serializes
/// it, around data that is already encoded. The checksum is lowercase hex, so it
/// needs no JSON escaping.
#[cfg(test)]
fn encode_envelope(checksum: &str, data: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(checksum.len() + data.len() + 32);
    bytes.extend_from_slice(br#"{"checksum":""#);
    bytes.extend_from_slice(checksum.as_bytes());
    bytes.extend_from_slice(br#"","data":"#);
    bytes.extend_from_slice(data);
    bytes.push(b'}');
    bytes
}

#[cfg(not(unix))]
fn real_directory(path: &Path, label: &str, create: bool) -> Result<fs::Metadata> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if create && error.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(path)
                .with_context(|| format!("creating {label} directory {}", path.display()))?;
            fs::symlink_metadata(path)?
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("reading {label} directory {}", path.display()));
        }
    };
    #[cfg(windows)]
    if crate::platform::windows::is_reparse(&metadata) {
        bail!("checkpoint directory cannot be a reparse point");
    }
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        bail!("{label} path must be a real directory");
    }
    Ok(metadata)
}

fn open_regular(path: &Path, label: &str, create: bool) -> Result<File> {
    open_regular_with_permissions(path, label, create, true)
}

#[cfg(unix)]
pub(crate) fn open_regular_at(
    directory: &File,
    name: &str,
    label: &str,
    create: bool,
) -> Result<File> {
    let flags = if create {
        libc::O_RDWR | libc::O_CREAT
    } else {
        libc::O_RDONLY
    };
    let file = open_child_at(
        directory,
        std::ffi::OsStr::new(name),
        flags | libc::O_NONBLOCK | libc::O_NOCTTY,
        0o600,
    )
    .with_context(|| format!("opening {label} relative to checkpoint directory"))?;
    if !file.metadata()?.is_file() {
        bail!("{label} must be a regular file");
    }
    restrict_file(&file)?;
    Ok(file)
}

#[cfg(unix)]
pub(super) fn checkpoint_child_exists(directory: &File, name: &str) -> Result<bool> {
    match open_child_at(
        directory,
        std::ffi::OsStr::new(name),
        libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOCTTY,
        0,
    ) {
        Ok(file) if file.metadata()?.is_file() => Ok(true),
        Ok(_) => bail!("checkpoint state entry {name} must be a regular file"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("checking checkpoint state entry {name}")),
    }
}

#[cfg_attr(unix, allow(dead_code))]
fn open_regular_readonly(path: &Path, label: &str) -> Result<File> {
    open_regular_with_permissions(path, label, false, false)
}

fn open_regular_with_permissions(
    path: &Path,
    label: &str,
    create: bool,
    change_permissions: bool,
) -> Result<File> {
    // Reject known special files before open; recheck the opened descriptor too.
    if let Ok(metadata) = fs::symlink_metadata(path) {
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            bail!("{label} must be a regular file");
        }
    }
    let mut options = crate::platform::private_options();
    options
        .read(true)
        .write(create)
        .create(create)
        .truncate(false);
    #[cfg(not(windows))]
    let _ = change_permissions;
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::{Foundation::*, Storage::FileSystem::*};
        options
            .access_mode(
                GENERIC_READ
                    | if change_permissions {
                        WRITE_DAC | READ_CONTROL
                    } else {
                        0
                    }
                    | if create { GENERIC_WRITE } else { 0 },
            )
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE);
    }
    let file = options
        .open(path)
        .with_context(|| format!("opening {label} {}", path.display()))?;
    #[cfg(windows)]
    if crate::platform::windows::is_reparse(&file.metadata()?) {
        bail!("checkpoint file cannot be a reparse point");
    }
    if !file.metadata()?.is_file() {
        bail!("{label} must be a regular file");
    }
    Ok(file)
}

fn validate_mode(mode: &str) -> Result<()> {
    if mode != "finite" && !mode.starts_with("service:") {
        bail!("checkpoint mode must be `finite` or `service:<trigger hash>`");
    }
    if mode.starts_with("service:") && mode.len() == "service:".len() {
        bail!("service checkpoint mode requires a trigger hash");
    }
    Ok(())
}

/// What a structured repair needs from a checkpoint's verified journal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepairState {
    /// `failed`, `interrupted`, `running`, `completed` or `idle`.
    pub status: &'static str,
    /// The program file the checkpoint was started from.
    pub program_path: PathBuf,
    /// Top-level steps covered by completed nodes. Steps from this index on are the
    /// failed or unexecuted suffix that a repair may change.
    pub completed_steps: usize,
    /// The step that was running when a failed checkpoint stopped. `None` when no
    /// step was in flight, and for every status other than `failed`.
    pub failed_step: Option<FailedStep>,
}

/// The step a failed checkpoint stopped on, as its journal recorded it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FailedStep {
    /// The step's first physical source line.
    pub line: usize,
    /// Whether running the step again repeats no effect the journal cannot see.
    pub retry_safe: bool,
    /// The exit status of the native command, when it failed with one.
    pub exit_code: Option<i32>,
}

/// Test fixture for repair suggestions: writes `main.program` under `root`, then a
/// checkpoint whose one step, at line 1, failed with the given retry safety and exit
/// status. Returns the checkpoint directory.
// Its only caller is the repair module, which exists only with the records feature.
#[cfg(all(test, feature = "records"))]
pub(crate) fn failed_checkpoint_fixture(
    root: &Path,
    retry_safe: bool,
    exit_code: Option<i32>,
) -> PathBuf {
    let program_path = root.join("main.program");
    fs::write(&program_path, "run \"false\"\n").unwrap();
    let cwd = root.join("work");
    fs::create_dir_all(&cwd).unwrap();
    let options = CheckpointOptions {
        directory: root.join("checkpoint"),
        program_path,
        resume: false,
        retry_uncertain: false,
    };
    let mut journal = Journal::open_with_inputs(&options, &cwd, "finite", 1024, None).unwrap();
    journal
        .begin_node("fingerprint", 0, 1, 1, &cwd, retry_safe)
        .unwrap();
    journal
        .fail_with_exit_code("step failed", false, exit_code)
        .unwrap();
    drop(journal);
    options.directory
}

/// Read a checkpoint's journal, verifying its checksum, for `execute repair`. The
/// journal is only read; repairs never modify it.
pub fn read_repair_state(directory: &Path) -> Result<RepairState> {
    let data = read_journal(&directory.join("journal.json"))?;
    let status = match data.status {
        Status::Running => "running",
        Status::Failed => "failed",
        Status::Interrupted => "interrupted",
        Status::Completed => "completed",
        Status::Idle => "idle",
    };
    let failed_step = match (data.status, &data.in_flight) {
        (Status::Failed, Some(node)) => Some(FailedStep {
            line: node.line,
            retry_safe: node.retry_safe,
            exit_code: data.failure_exit_code,
        }),
        _ => None,
    };
    Ok(RepairState {
        status,
        program_path: data.identity.program_path.to_path(),
        completed_steps: data
            .completed
            .iter()
            .map(|node| node.end)
            .max()
            .unwrap_or(0),
        failed_step,
    })
}

fn read_journal(path: &Path) -> Result<JournalData> {
    read_journal_parts(path).map(|(data, _)| data)
}

/// The completed-node log that a journal's committed count and chain describe.
struct CompletedLog {
    chain: String,
    bytes: u64,
}

/// Fuzz entry: decode a checkpoint journal file and discard the parsed data.
#[cfg(feature = "fuzzing")]
pub(crate) fn fuzz_read_journal(path: &Path) -> Result<()> {
    read_journal_parts(path).map(|_| ())
}

fn read_journal_parts(path: &Path) -> Result<(JournalData, CompletedLog)> {
    read_journal_parts_with_emission(path).map(|(data, log, _)| (data, log))
}

fn read_journal_parts_with_emission(
    path: &Path,
) -> Result<(JournalData, CompletedLog, Option<PendingEmission>)> {
    #[cfg(unix)]
    {
        let parent = path
            .parent()
            .context("checkpoint journal has no directory")?;
        let pinned = open_pinned_directory(parent)?;
        read_journal_parts_at_with_emission(&pinned, path)
    }
    #[cfg(not(unix))]
    {
        let file = open_journal_for_read(path)?;
        read_journal_parts_file_with_emission(file, path)
    }
}

#[cfg(unix)]
fn read_journal_parts_at_with_emission(
    directory: &File,
    path: &Path,
) -> Result<(JournalData, CompletedLog, Option<PendingEmission>)> {
    let name = path
        .file_name()
        .context("checkpoint journal has no file name")?;
    let file = open_journal_for_read_at(directory, name)?;
    read_journal_parts_file_with_emission(file, path, Some(directory))
}

fn read_journal_parts_file_with_emission(
    file: File,
    path: &Path,
    #[cfg(unix)] pinned_directory: Option<&File>,
) -> Result<(JournalData, CompletedLog, Option<PendingEmission>)> {
    #[cfg(unix)]
    let _ = path;
    restrict_file(&file)?;
    let mut bytes = Vec::new();
    file.take(16 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > 16 * 1024 * 1024 {
        bail!("checkpoint journal is too large");
    }
    let envelope: JournalEnvelope =
        serde_json::from_slice(&bytes).context("checkpoint journal is malformed or corrupt")?;
    let body = envelope.data.get();
    let version = serde_json::from_str::<JournalVersion>(body)
        .context("checkpoint journal is malformed or corrupt")?
        .version;
    if is_graph_body(body) {
        bail!(
            "this checkpoint holds a graph run; resume it with `execute resume GRAPH --checkpoint DIR`"
        );
    }
    let (data, log, pending_emission) = if version == LEGACY_JOURNAL_VERSION
        || version == INLINE_JOURNAL_VERSION
    {
        let data: JournalData =
            serde_json::from_str(body).context("checkpoint journal is malformed or corrupt")?;
        if serialized_digest(&data)? != envelope.checksum {
            bail!("checkpoint journal checksum mismatch");
        }
        let (_, log) = encode_completed_log(&data.completed)?;
        (data, log, None)
    } else if version == SEGMENTED_JOURNAL_VERSION
        || version == ELEMENTS_JOURNAL_VERSION
        || version == STEP_ID_JOURNAL_VERSION
        || version == JOURNAL_VERSION
    {
        let disk: JournalDiskWire =
            serde_json::from_str(body).context("checkpoint journal is malformed or corrupt")?;
        if serialized_digest(&disk)? != envelope.checksum {
            bail!("checkpoint journal checksum mismatch");
        }
        #[cfg(not(unix))]
        let directory = path
            .parent()
            .context("checkpoint journal has no directory")?;
        #[cfg(unix)]
        let (completed, log) = read_completed_log_at(
            pinned_directory.context("checkpoint directory is not pinned")?,
            disk.completed_count,
            &disk.completed_chain,
        )?;
        #[cfg(not(unix))]
        let (completed, log) =
            read_completed_log(directory, disk.completed_count, &disk.completed_chain)?;
        let data = JournalData {
            version: disk.version,
            identity: disk.identity,
            status: disk.status,
            completed,
            in_flight: disk.in_flight,
            snapshot: disk.snapshot,
            error: disk.error,
            listener_cursor: disk.listener_cursor,
            emitted_sha256: disk.emitted_sha256,
            failure_exit_code: disk.failure_exit_code,
        };
        (data, log, disk.pending_emission)
    } else {
        bail!(
                "unsupported checkpoint version {version}; this build reads versions {LEGACY_JOURNAL_VERSION} through {JOURNAL_VERSION}"
            );
    };
    if let Some(pending) = &pending_emission {
        validate_pending_emission(pending, &data.identity.mode)?;
    }
    if let Some(digest) = &data.emitted_sha256 {
        if !data.identity.mode.starts_with("service:") {
            bail!("checkpoint journal contains an output marker outside service mode");
        }
        if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            bail!("checkpoint journal output marker is not a SHA-256 digest");
        }
    }
    if let Some(cursor) = &data.listener_cursor {
        if !data.identity.mode.starts_with("service:") {
            bail!("checkpoint journal contains a listener cursor outside service mode");
        }
        let pending = cursor.pending_sha256.as_deref();
        let last = cursor.last_committed_sha256.as_deref();
        let valid_hash = |hash: &str| {
            hash.len() == 64
                && hash
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        };
        let consistent = if cursor.accepted_sequence == cursor.committed_sequence {
            pending.is_none()
        } else {
            cursor.accepted_sequence == cursor.committed_sequence.saturating_add(1)
                && pending.is_some()
        };
        if !consistent
            || pending.is_some_and(|hash| !valid_hash(hash))
            || last.is_some_and(|hash| !valid_hash(hash))
            || (cursor.committed_sequence == 0) != last.is_none()
        {
            bail!("checkpoint journal contains an invalid listener event cursor");
        }
        if let Some(producer_cursor) = &cursor.producer_cursor {
            producer_cursor
                .validate()
                .context("checkpoint journal contains an invalid producer cursor")?;
        }
        cursor
            .pending_records
            .validate()
            .context("checkpoint journal contains an invalid pending listener record queue")?;
    }
    if data.completed.iter().any(|node| node.start >= node.end) {
        bail!("checkpoint journal contains an invalid completed node range");
    }
    if data
        .in_flight
        .as_ref()
        .is_some_and(|node| node.start >= node.end)
    {
        bail!("checkpoint journal contains an invalid in-flight node range");
    }
    Ok((data, log, pending_emission))
}

#[cfg_attr(unix, allow(dead_code))]
pub(super) fn open_journal_for_read(path: &Path) -> Result<File> {
    for attempt in 0..6 {
        match open_regular(path, "checkpoint journal", false) {
            Ok(file) => return Ok(file),
            Err(error) => {
                let missing = error.chain().any(|cause| {
                    cause
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
                });
                if !missing || attempt == 5 {
                    return Err(error);
                }
                std::thread::sleep(std::time::Duration::from_millis(5 << attempt));
            }
        }
    }
    bail!("checkpoint journal could not be opened after retries")
}

#[cfg(unix)]
pub(crate) fn open_journal_for_read_at(directory: &File, name: &std::ffi::OsStr) -> Result<File> {
    for attempt in 0..6 {
        match open_child_at(
            directory,
            name,
            libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOCTTY,
            0,
        ) {
            Ok(file) if file.metadata()?.is_file() => return Ok(file),
            Ok(_) => bail!("checkpoint journal must be a regular file"),
            Err(error) => {
                if error.kind() != io::ErrorKind::NotFound || attempt == 5 {
                    return Err(error)
                        .context("opening checkpoint journal relative to pinned directory");
                }
                std::thread::sleep(std::time::Duration::from_millis(5 << attempt));
            }
        }
    }
    bail!("checkpoint journal could not be opened after retries")
}

const COMPLETED_CHAIN_START: &str = "execute-checkpoint-completed-log/v3";

fn chain_start() -> String {
    hex_digest(COMPLETED_CHAIN_START.as_bytes())
}

/// Each line extends the chain with its own bytes, so a log that disagrees with
/// the journal's count or digest is detected.
fn chain_step(previous: &str, line: &[u8]) -> String {
    let mut digest = Sha256::new();
    digest.update(previous.as_bytes());
    digest.update(b"\n");
    digest.update(line);
    format!("{:x}", digest.finalize())
}

/// Encode completed nodes as the log lines a fresh log would hold.
fn encode_completed_log(nodes: &[CompletedNode]) -> Result<(Vec<u8>, CompletedLog)> {
    let mut bytes = Vec::new();
    let mut chain = chain_start();
    for node in nodes {
        let line = serde_json::to_vec(node).context("encoding completed node")?;
        chain = chain_step(&chain, &line);
        bytes.extend_from_slice(&line);
        bytes.push(b'\n');
    }
    let length = bytes.len() as u64;
    Ok((
        bytes,
        CompletedLog {
            chain,
            bytes: length,
        },
    ))
}

/// Read the committed prefix of the log. Lines past `count` are uncommitted and
/// ignored; the prefix must match the journal's chain exactly.
/// Fuzz entry: write `bytes` as the completed-node log in `directory` and decode it as
/// the lines it holds. The chain check runs after every line is parsed.
#[cfg(feature = "fuzzing")]
pub(crate) fn fuzz_read_completed_log(directory: &Path, bytes: &[u8]) -> Result<()> {
    fs::write(directory.join(COMPLETED_LOG), bytes)?;
    let count = bytes.iter().filter(|byte| **byte == b'\n').count();
    read_completed_log(directory, count, &chain_start()).map(|_| ())
}

#[cfg(feature = "fuzzing")]
pub(crate) use elements::fuzz_replay_element_log;

#[cfg_attr(unix, allow(dead_code))]
fn read_completed_log(
    directory: &Path,
    count: usize,
    expected_chain: &str,
) -> Result<(Vec<CompletedNode>, CompletedLog)> {
    #[cfg(unix)]
    {
        let pinned = open_pinned_directory(directory)?;
        read_completed_log_at(&pinned, count, expected_chain)
    }
    #[cfg(not(unix))]
    {
        if count == 0 {
            return empty_completed_log(expected_chain);
        }
        let file = open_regular(
            &directory.join(COMPLETED_LOG),
            "checkpoint completed log",
            false,
        )
        .context("checkpoint completed log is missing")?;
        read_completed_log_file(file, count, expected_chain)
    }
}

#[cfg(unix)]
fn read_completed_log_at(
    directory: &File,
    count: usize,
    expected_chain: &str,
) -> Result<(Vec<CompletedNode>, CompletedLog)> {
    if count == 0 {
        return empty_completed_log(expected_chain);
    }
    let file = open_regular_at(directory, COMPLETED_LOG, "checkpoint completed log", false)
        .context("checkpoint completed log is missing")?;
    read_completed_log_file(file, count, expected_chain)
}

fn empty_completed_log(expected_chain: &str) -> Result<(Vec<CompletedNode>, CompletedLog)> {
    if expected_chain != chain_start() {
        bail!("checkpoint completed log checksum mismatch");
    }
    Ok((
        Vec::new(),
        CompletedLog {
            chain: chain_start(),
            bytes: 0,
        },
    ))
}

fn read_completed_log_file(
    file: File,
    count: usize,
    expected_chain: &str,
) -> Result<(Vec<CompletedNode>, CompletedLog)> {
    let mut reader = io::BufReader::new(file);
    let mut nodes = Vec::with_capacity(count.min(4096));
    let mut chain = chain_start();
    let mut bytes = 0u64;
    let mut line = Vec::new();
    for _ in 0..count {
        line.clear();
        if read_bounded_line(&mut reader, &mut line, MAX_CHECKPOINT_LOG_LINE).map_err(|error| {
            anyhow!("checkpoint completed log line is too long or unreadable: {error}")
        })? == 0
            || line.last() != Some(&b'\n')
        {
            bail!("checkpoint completed log is shorter than its journal records");
        }
        line.pop();
        chain = chain_step(&chain, &line);
        let node: CompletedNode = serde_json::from_slice(&line)
            .context("checkpoint completed log is malformed or corrupt")?;
        if node.start >= node.end {
            bail!("checkpoint completed log contains an invalid completed node range");
        }
        nodes.push(node);
        bytes += line.len() as u64 + 1;
    }
    if chain != expected_chain {
        bail!("checkpoint completed log checksum mismatch");
    }
    Ok((nodes, CompletedLog { chain, bytes }))
}

/// A fresh run may use an absent or empty directory only (#166). An existing
/// checkpoint is named as such so the caller is pointed at resume; any other
/// non-empty directory is refused before it is locked, written or made private.
pub(super) fn refuse_nonempty_fresh_directory(directory: &Path) -> Result<()> {
    if fs::symlink_metadata(directory.join("journal.json")).is_ok() {
        bail!("checkpoint already exists; use resume explicitly");
    }
    let mut entries = fs::read_dir(directory).context("reading existing checkpoint directory")?;
    if entries
        .next()
        .transpose()
        .context("reading existing checkpoint directory")?
        .is_some()
    {
        bail!("checkpoint directory exists and is not empty; choose an absent or empty directory");
    }
    Ok(())
}

/// Read one line into `line`, newline included, refusing a line longer than
/// `max_bytes` before buffering more than one byte past it. Returns the bytes read;
/// a final line without a newline is returned as is for the caller to treat as torn.
pub(crate) fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    line: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<usize> {
    line.clear();
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(line.len());
        }
        let end = available
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(available.len(), |index| index + 1);
        if line.len().saturating_add(end) > max_bytes.saturating_add(1) {
            bail!("checkpoint log line is too long");
        }
        line.extend_from_slice(&available[..end]);
        let complete = available[end - 1] == b'\n';
        reader.consume(end);
        if complete {
            if line.len().saturating_sub(1) > max_bytes {
                bail!("checkpoint log line is too long");
            }
            return Ok(line.len());
        }
        if line.len() > max_bytes {
            bail!("checkpoint log line is too long");
        }
    }
}

#[cfg(not(unix))]
fn store_snapshot(
    blobs_directory: &Path,
    state: &ExecutionState,
    max_output_bytes: usize,
) -> Result<SnapshotRef> {
    store_snapshot_parts(
        blobs_directory,
        &state.cwd,
        &state.output,
        state
            .bindings
            .iter()
            .map(|(name, value)| (name.as_str(), value)),
        max_output_bytes,
        &mut Vec::new(),
    )
}

#[cfg(unix)]
fn store_snapshot_at(
    blobs_directory: &Path,
    pinned: &File,
    state: &ExecutionState,
    max_output_bytes: usize,
) -> Result<SnapshotRef> {
    store_snapshot_parts(
        blobs_directory,
        pinned,
        &state.cwd,
        &state.output,
        state
            .bindings
            .iter()
            .map(|(name, value)| (name.as_str(), value)),
        max_output_bytes,
        &mut Vec::new(),
    )
}

fn store_snapshot_parts<'a>(
    blobs_directory: &Path,
    #[cfg(unix)] blobs_handle: &File,
    cwd: &Path,
    output_bytes: &[u8],
    bindings: impl IntoIterator<Item = (&'a str, &'a Value)>,
    max_output_bytes: usize,
    buffer: &mut Vec<u8>,
) -> Result<SnapshotRef> {
    if output_bytes.len() > max_output_bytes {
        bail!("checkpoint output exceeds maximum of {max_output_bytes} bytes");
    }
    #[cfg(unix)]
    let output = store_blob_at(
        blobs_directory,
        blobs_handle,
        output_bytes,
        max_output_bytes,
    )?;
    #[cfg(not(unix))]
    let output = store_blob(blobs_directory, output_bytes, max_output_bytes)?;
    let mut binding_refs = BTreeMap::new();
    for (name, value) in bindings {
        if value_size(value) > max_output_bytes {
            bail!("checkpoint binding {name:?} exceeds maximum of {max_output_bytes} bytes");
        }
        let encoded_limit = max_output_bytes.saturating_mul(6).saturating_add(16);
        #[cfg(unix)]
        let reference =
            store_value_blob_at(blobs_directory, blobs_handle, value, encoded_limit, buffer);
        #[cfg(not(unix))]
        let reference = store_value_blob(blobs_directory, value, encoded_limit, buffer);
        binding_refs.insert(
            name.to_owned(),
            reference.with_context(|| format!("encoding checkpoint binding {name:?}"))?,
        );
    }
    Ok(SnapshotRef {
        cwd: EncodedPath::from_path(cwd),
        output,
        bindings: binding_refs,
    })
}

fn store_value_blob(
    directory: &Path,
    value: &Value,
    limit: usize,
    buffer: &mut Vec<u8>,
) -> Result<BlobRef> {
    buffer.clear();
    let result = serde_json::to_writer(&mut *buffer, value)
        .map_err(anyhow::Error::from)
        .and_then(|()| store_blob(directory, buffer, limit));
    buffer.fill(0);
    buffer.clear();
    result
}

#[cfg(unix)]
fn store_value_blob_at(
    directory: &Path,
    pinned: &File,
    value: &Value,
    limit: usize,
    buffer: &mut Vec<u8>,
) -> Result<BlobRef> {
    buffer.clear();
    let result = serde_json::to_writer(&mut *buffer, value)
        .map_err(anyhow::Error::from)
        .and_then(|()| store_blob_at(directory, pinned, buffer, limit));
    buffer.fill(0);
    buffer.clear();
    result
}

#[cfg_attr(unix, allow(dead_code))]
fn load_snapshot(
    blobs_directory: &Path,
    snapshot: &SnapshotRef,
    max_output_bytes: usize,
) -> Result<ExecutionState> {
    let output = load_blob(blobs_directory, &snapshot.output, max_output_bytes)?;
    let encoded_limit = max_output_bytes.saturating_mul(6).saturating_add(16);
    let mut bindings = BTreeMap::new();
    for (name, reference) in &snapshot.bindings {
        let bytes = load_blob(blobs_directory, reference, encoded_limit)
            .with_context(|| format!("loading checkpoint binding {name:?}"))?;
        let value: Value = serde_json::from_slice(&bytes)
            .with_context(|| format!("decoding checkpoint binding {name:?}"))?;
        if value_size(&value) > max_output_bytes {
            bail!("checkpoint binding {name:?} exceeds maximum of {max_output_bytes} bytes");
        }
        bindings.insert(name.clone(), value);
    }
    Ok(ExecutionState {
        cwd: snapshot.cwd.to_path(),
        output,
        bindings,
    })
}

#[cfg(unix)]
fn load_snapshot_at(
    blobs_directory: &Path,
    pinned: &File,
    snapshot: &SnapshotRef,
    max_output_bytes: usize,
) -> Result<ExecutionState> {
    let output = load_blob_at(blobs_directory, pinned, &snapshot.output, max_output_bytes)?;
    let encoded_limit = max_output_bytes.saturating_mul(6).saturating_add(16);
    let mut bindings = BTreeMap::new();
    for (name, reference) in &snapshot.bindings {
        let bytes = load_blob_at(blobs_directory, pinned, reference, encoded_limit)
            .with_context(|| format!("loading checkpoint binding {name:?}"))?;
        let value: Value = serde_json::from_slice(&bytes)
            .with_context(|| format!("decoding checkpoint binding {name:?}"))?;
        if value_size(&value) > max_output_bytes {
            bail!("checkpoint binding {name:?} exceeds maximum of {max_output_bytes} bytes");
        }
        bindings.insert(name.clone(), value);
    }
    Ok(ExecutionState {
        cwd: snapshot.cwd.to_path(),
        output,
        bindings,
    })
}

/// Raw byte size for a captured output field whose encoding is declared next
/// to it. Invalid encodings fall back to ordinary value sizing.
fn encoded_byte_field_size(record: &BTreeMap<String, Value>, key: &str) -> Option<usize> {
    let encoding = match key {
        "output" => "output_encoding",
        "stderr" => "stderr_encoding",
        _ => return None,
    };
    match (record.get(encoding), record.get(key)) {
        (Some(Value::String(encoding)), Some(Value::List(items))) if encoding == "u8_array" => {
            Some(byte_array_size(items))
        }
        (Some(Value::String(encoding)), Some(Value::String(value))) if encoding == "utf8" => {
            Some(value.len())
        }
        (Some(Value::String(encoding)), Some(Value::String(value))) if encoding == "base64" => {
            base64_decoded_size(value)
        }
        _ => None,
    }
}

fn base64_decoded_size(value: &str) -> Option<usize> {
    let bytes = value.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return None;
    }
    let padding = if bytes.ends_with(b"==") {
        2
    } else if bytes.ends_with(b"=") {
        1
    } else {
        0
    };
    if bytes[..bytes.len().saturating_sub(padding)]
        .iter()
        .any(|byte| !byte.is_ascii_alphanumeric() && !matches!(*byte, b'+' | b'/'))
        || (padding > 0
            && bytes[bytes.len() - padding..]
                .iter()
                .any(|byte| *byte != b'='))
        || (padding == 1 && bytes.len() >= 2 && bytes[bytes.len() - 2] == b'=')
    {
        return None;
    }
    bytes
        .len()
        .checked_div(4)?
        .checked_mul(3)?
        .checked_sub(padding)
}

/// A `u8_array` holds one byte per item, so each integer in 0..=255 counts as one
/// byte. Any other item keeps its ordinary size, so a record that only claims the
/// encoding cannot hide a larger value from the snapshot limit.
fn byte_array_size(items: &[Value]) -> usize {
    items.iter().fold(0usize, |size, item| {
        size.saturating_add(match item {
            Value::Integer(0..=255) => 1,
            other => value_size(other),
        })
    })
}

fn value_size(value: &Value) -> usize {
    match value {
        Value::String(value) | Value::Reference(value) => value.len(),
        Value::Integer(_) => std::mem::size_of::<i64>(),
        Value::Bool(_) => 1,
        Value::Null => 0,
        Value::Number(value) => value.to_string().len(),
        Value::Record(values) => values.iter().fold(
            std::mem::size_of::<BTreeMap<String, Value>>(),
            |size, (key, value)| {
                let field_size =
                    encoded_byte_field_size(values, key).unwrap_or_else(|| value_size(value));
                size.saturating_add(std::mem::size_of::<String>())
                    .saturating_add(std::mem::size_of::<Value>())
                    .saturating_add(key.len())
                    .saturating_add(field_size)
            },
        ),
        Value::List(values) => {
            values
                .iter()
                .fold(std::mem::size_of::<Vec<Value>>(), |size, item| {
                    size.saturating_add(std::mem::size_of::<Value>())
                        .saturating_add(value_size(item))
                })
        }
    }
}

fn store_blob(directory: &Path, bytes: &[u8], limit: usize) -> Result<BlobRef> {
    if bytes.len() > limit {
        bail!("checkpoint blob exceeds maximum of {limit} bytes");
    }
    let digest = hex_digest(bytes);
    let path = directory.join(&digest);
    if path.exists() {
        let reference = BlobRef {
            sha256: digest,
            length: bytes.len().try_into()?,
        };
        verify_existing_blob(directory, &reference, bytes, limit)?;
        return Ok(reference);
    }
    let write_point = if bytes.is_empty() {
        "checkpoint.atomic.write"
    } else {
        "checkpoint.blob.write"
    };
    atomic_write(directory, &digest, "blob", bytes, write_point)?;
    Ok(BlobRef {
        sha256: digest,
        length: bytes.len().try_into()?,
    })
}

#[cfg(unix)]
fn store_blob_at(directory: &Path, pinned: &File, bytes: &[u8], limit: usize) -> Result<BlobRef> {
    if bytes.len() > limit {
        bail!("checkpoint blob exceeds maximum of {limit} bytes");
    }
    let digest = hex_digest(bytes);
    match open_child_at(
        pinned,
        std::ffi::OsStr::new(&digest),
        libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOCTTY,
        0,
    ) {
        Ok(file) => {
            if !file.metadata()?.is_file() {
                bail!("checkpoint blob must be a regular file");
            }
            let mut existing = Vec::new();
            file.take(limit.saturating_add(1).try_into().unwrap_or(u64::MAX))
                .read_to_end(&mut existing)?;
            if existing.len() > limit || existing != bytes || hex_digest(&existing) != digest {
                bail!(
                    "checkpoint blob collision or corruption at {}",
                    directory.join(&digest).display()
                );
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let write_point = if bytes.is_empty() {
                "checkpoint.atomic.write"
            } else {
                "checkpoint.blob.write"
            };
            atomic_write_pinned(pinned, directory, &digest, "blob", bytes, write_point)?;
        }
        Err(error) => {
            return Err(error).context("opening checkpoint blob relative to pinned directory");
        }
    }
    Ok(BlobRef {
        sha256: digest,
        length: bytes.len().try_into()?,
    })
}

fn verify_existing_blob(
    directory: &Path,
    reference: &BlobRef,
    expected: &[u8],
    limit: usize,
) -> Result<()> {
    if reference.length > limit.try_into()? {
        bail!("checkpoint blob exceeds maximum of {limit} bytes");
    }
    let path = directory.join(&reference.sha256);
    let file = open_regular(&path, "checkpoint blob", false)?;
    if file.metadata()?.len() != reference.length {
        bail!("checkpoint blob length mismatch at {}", path.display());
    }

    let read_limit = limit.saturating_add(1).try_into().unwrap_or(u64::MAX);
    let mut file = file.take(read_limit);
    let mut digest = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    let mut offset = 0usize;
    let mut matches_expected = true;
    loop {
        let count = match file.read(&mut buffer) {
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        };
        if count == 0 {
            break;
        }
        let Some(end) = offset.checked_add(count) else {
            bail!("checkpoint blob exceeds maximum of {limit} bytes");
        };
        if end > limit {
            bail!("checkpoint blob exceeds maximum of {limit} bytes");
        }
        digest.update(&buffer[..count]);
        if expected.get(offset..end) != Some(&buffer[..count]) {
            matches_expected = false;
        }
        offset = end;
    }
    if offset as u64 != reference.length || format!("{:x}", digest.finalize()) != reference.sha256 {
        bail!("checkpoint blob checksum mismatch at {}", path.display());
    }
    if !matches_expected {
        bail!(
            "checkpoint blob collision or corruption at {}",
            path.display()
        );
    }
    Ok(())
}

fn load_blob(directory: &Path, reference: &BlobRef, limit: usize) -> Result<Vec<u8>> {
    if reference.length > limit.try_into()? {
        bail!("checkpoint blob exceeds maximum of {limit} bytes");
    }
    if reference.sha256.len() != 64
        || !reference
            .sha256
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    {
        bail!("checkpoint contains an invalid blob digest");
    }
    let path = directory.join(&reference.sha256);
    let file = open_regular(&path, "checkpoint blob", false)?;
    if file.metadata()?.len() != reference.length {
        bail!("checkpoint blob length mismatch at {}", path.display());
    }
    let mut bytes = Vec::with_capacity(reference.length.try_into()?);
    file.take(limit.saturating_add(1).try_into().unwrap_or(u64::MAX))
        .read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        bail!("checkpoint blob exceeds maximum of {limit} bytes");
    }
    if bytes.len() as u64 != reference.length || hex_digest(&bytes) != reference.sha256 {
        bail!("checkpoint blob checksum mismatch at {}", path.display());
    }
    Ok(bytes)
}

#[cfg(unix)]
fn load_blob_at(
    directory: &Path,
    pinned: &File,
    reference: &BlobRef,
    limit: usize,
) -> Result<Vec<u8>> {
    if reference.length > limit.try_into()? {
        bail!("checkpoint blob exceeds maximum of {limit} bytes");
    }
    if reference.sha256.len() != 64
        || !reference
            .sha256
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    {
        bail!("checkpoint contains an invalid blob digest");
    }
    let file = open_regular_at(pinned, &reference.sha256, "checkpoint blob", false)?;
    if file.metadata()?.len() != reference.length {
        bail!(
            "checkpoint blob length mismatch at {}",
            directory.join(&reference.sha256).display()
        );
    }
    let mut bytes = Vec::with_capacity(reference.length.try_into()?);
    file.take(limit.saturating_add(1).try_into().unwrap_or(u64::MAX))
        .read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        bail!("checkpoint blob exceeds maximum of {limit} bytes");
    }
    if bytes.len() as u64 != reference.length || hex_digest(&bytes) != reference.sha256 {
        bail!(
            "checkpoint blob checksum mismatch at {}",
            directory.join(&reference.sha256).display()
        );
    }
    Ok(bytes)
}

fn checkpoint_temporary_name(name: &std::ffi::OsStr, blob_folder: bool) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    let Some(base) = name.strip_prefix('.').and_then(|s| s.strip_suffix(".tmp")) else {
        return false;
    };
    let mut parts = base.rsplitn(3, '-');
    let (Some(counter), Some(pid), Some(stem)) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    !counter.is_empty()
        && !pid.is_empty()
        && counter.bytes().all(|b| b.is_ascii_digit())
        && pid.bytes().all(|b| b.is_ascii_digit())
        && if blob_folder {
            stem.len() == 64 && stem.bytes().all(|b| b.is_ascii_hexdigit())
        } else {
            stem == "journal" || stem == COMPLETED_LOG || stem == resolutions::RESOLUTIONS_LOG
        }
}

// An interrupted fresh initialization may leave the lock, the initial empty-output
// blob, and recognized atomic-write files. Keep the general nonempty
// directory refusal for every other case. Windows has its own implementation below.
#[cfg(unix)]
fn fresh_initialization_artifacts_only(directory: &Path, allow_temps: bool) -> Result<bool> {
    let metadata = fs::symlink_metadata(directory)?;
    if !metadata.is_dir()
        || metadata.file_type().is_symlink()
        || metadata.uid() != crate::platform::unix_ffi::effective_uid()
        || metadata.mode() & 0o077 != 0
    {
        return Ok(false);
    }
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let kind = entry.file_type()?;
        if name == "lock" && kind.is_file() {
            continue;
        }
        if name == "blobs" && kind.is_dir() {
            for blob in fs::read_dir(entry.path())? {
                let blob = blob?;
                let kind = blob.file_type()?;
                let name = blob.file_name();
                let initial_empty_blob = kind.is_file()
                    && name == std::ffi::OsStr::new(&hex_digest(b""))
                    && blob.metadata()?.len() == 0;
                let temporary =
                    allow_temps && kind.is_file() && checkpoint_temporary_name(&name, true);
                if !initial_empty_blob && !temporary {
                    return Ok(false);
                }
            }
            continue;
        }
        if allow_temps && kind.is_file() && checkpoint_temporary_name(&name, false) {
            continue;
        }
        return Ok(false);
    }
    Ok(true)
}

// Windows has no owner or mode check, so every entry is judged by its file type instead.
// Reparse points (symlinks, junctions, mount points) are refused at each level, and the
// accepted shape is the same as on Unix: the lock, the initial empty blob, and recognised
// atomic-write temporaries when `allow_temps` is set. The caller holds the checkpoint lock
// when it removes those temporaries.
#[cfg(windows)]
fn fresh_initialization_artifacts_only(directory: &Path, allow_temps: bool) -> Result<bool> {
    let plain = |metadata: &fs::Metadata| {
        !metadata.file_type().is_symlink() && !crate::platform::windows::is_reparse(metadata)
    };
    let metadata = fs::symlink_metadata(directory)?;
    if !metadata.is_dir() || !plain(&metadata) {
        return Ok(false);
    }
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let metadata = fs::symlink_metadata(entry.path())?;
        if !plain(&metadata) {
            return Ok(false);
        }
        if name == "lock" && metadata.is_file() {
            continue;
        }
        if name == "blobs" && metadata.is_dir() {
            for blob in fs::read_dir(entry.path())? {
                let blob = blob?;
                let name = blob.file_name();
                let metadata = fs::symlink_metadata(blob.path())?;
                if !plain(&metadata) {
                    return Ok(false);
                }
                let initial_empty_blob = metadata.is_file()
                    && name == std::ffi::OsStr::new(&hex_digest(b""))
                    && metadata.len() == 0;
                let temporary =
                    allow_temps && metadata.is_file() && checkpoint_temporary_name(&name, true);
                if !initial_empty_blob && !temporary {
                    return Ok(false);
                }
            }
            continue;
        }
        if allow_temps && metadata.is_file() && checkpoint_temporary_name(&name, false) {
            continue;
        }
        return Ok(false);
    }
    Ok(true)
}

#[cfg(not(any(unix, windows)))]
fn fresh_initialization_artifacts_only(_directory: &Path, _allow_temps: bool) -> Result<bool> {
    Ok(false)
}

/// Remove only our recognized atomic-write leftovers while holding the checkpoint lock.
#[cfg(not(unix))]
fn clean_checkpoint_temporaries(directory: &Path, blobs: &Path, acquired: std::time::SystemTime) {
    for (folder, blob_folder) in [(directory, false), (blobs, true)] {
        let entries = match fs::read_dir(folder) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound && blob_folder => continue,
            Err(error) => {
                eprintln!("warning: checkpoint temporary cleanup skipped: {error}");
                continue;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    eprintln!("warning: checkpoint temporary cleanup skipped an entry: {error}");
                    continue;
                }
            };
            if !checkpoint_temporary_name(&entry.file_name(), blob_folder) {
                continue;
            }
            let metadata = match fs::symlink_metadata(entry.path()) {
                Ok(metadata) => metadata,
                Err(_) => continue,
            };
            if !metadata.file_type().is_file()
                || metadata
                    .modified()
                    .map_or(true, |modified| modified > acquired)
            {
                continue;
            }
            if let Err(error) = fs::remove_file(entry.path()) {
                eprintln!(
                    "warning: checkpoint temporary cleanup failed for {}: {error}",
                    entry.path().display()
                );
            }
        }
    }
}

#[cfg(unix)]
fn clean_checkpoint_temporaries(
    directory: &Path,
    blobs: &Path,
    directory_handle: &File,
    blobs_handle: &File,
    acquired: std::time::SystemTime,
) {
    for (handle, blob_folder) in [(directory_handle, false), (blobs_handle, true)] {
        let names = match pinned_directory_names(handle) {
            Ok(names) => names,
            Err(error) => {
                eprintln!("warning: checkpoint temporary cleanup skipped: {error}");
                continue;
            }
        };
        for name in names {
            if !checkpoint_temporary_name(&name, blob_folder) {
                continue;
            }
            let Some(name_text) = name.to_str() else {
                continue;
            };
            let file = match open_child_at(
                handle,
                &name,
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY,
                0,
            ) {
                Ok(file) => file,
                Err(_) => continue,
            };
            let Ok(metadata) = file.metadata() else {
                continue;
            };
            if !metadata.is_file() || metadata.modified().map_or(true, |time| time > acquired) {
                continue;
            }
            unlink_at(handle, std::ffi::OsStr::new(name_text));
        }
    }
    let _ = (directory, blobs);
}

#[cfg(unix)]
pub(crate) fn pinned_directory_names(directory: &File) -> io::Result<Vec<std::ffi::OsString>> {
    use std::ffi::CStr;
    use std::os::fd::IntoRawFd;
    use std::os::unix::ffi::OsStringExt;
    // openat(".") gets an independent directory stream; dup would share the
    // directory offset with the pinned descriptor and make later scans empty.
    let stream = open_child_at(
        directory,
        std::ffi::OsStr::new("."),
        libc::O_RDONLY | libc::O_DIRECTORY,
        0,
    )?;
    let stream_fd = stream.into_raw_fd();
    // SAFETY: stream_fd is an owned descriptor for the open directory.
    let listing = unsafe { libc::fdopendir(stream_fd) };
    if listing.is_null() {
        let error = io::Error::last_os_error();
        // SAFETY: fdopendir failed and did not consume stream_fd.
        unsafe {
            libc::close(stream_fd);
        }
        return Err(error);
    }
    let mut names = Vec::new();
    loop {
        // SAFETY: listing remains live and returned entries stay valid until next call.
        let entry = unsafe { libc::readdir(listing) };
        if entry.is_null() {
            break;
        }
        // SAFETY: d_name is nul-terminated in the live dirent.
        let bytes = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
        if bytes != b"." && bytes != b".." {
            names.push(std::ffi::OsString::from_vec(bytes.to_vec()));
        }
    }
    // SAFETY: listing was returned by fdopendir and is closed exactly once.
    unsafe {
        libc::closedir(listing);
    }
    Ok(names)
}

fn atomic_write(
    directory: &Path,
    stem: &str,
    suffix: &str,
    bytes: &[u8],
    write_point: &'static str,
) -> Result<()> {
    #[cfg(not(feature = "failpoints"))]
    let _ = write_point;
    atomic_write_with(directory, stem, suffix, bytes, |file, bytes| {
        #[cfg(feature = "failpoints")]
        crate::failpoint::write_all(write_point, file, bytes)?;
        #[cfg(not(feature = "failpoints"))]
        file.write_all(bytes)?;
        #[cfg(feature = "failpoints")]
        crate::failpoint::hit("checkpoint.atomic.sync")?;
        sync_file(file)
    })
}

#[cfg(unix)]
fn atomic_write_pinned(
    pinned_directory: &File,
    directory: &Path,
    stem: &str,
    suffix: &str,
    bytes: &[u8],
    write_point: &'static str,
) -> Result<()> {
    atomic_write_with_pinned(
        pinned_directory,
        directory,
        stem,
        suffix,
        bytes,
        |file, bytes| {
            #[cfg(feature = "failpoints")]
            crate::failpoint::write_all(write_point, file, bytes)?;
            #[cfg(not(feature = "failpoints"))]
            {
                let _ = write_point;
                file.write_all(bytes)?;
            }
            #[cfg(feature = "failpoints")]
            crate::failpoint::hit("checkpoint.atomic.sync")?;
            sync_file(file)
        },
    )
}

fn atomic_write_with(
    directory: &Path,
    stem: &str,
    suffix: &str,
    bytes: &[u8],
    write_and_sync: impl FnOnce(&mut File, &[u8]) -> io::Result<()>,
) -> Result<()> {
    #[cfg(unix)]
    {
        let pinned_directory = open_pinned_directory(directory)?;
        atomic_write_with_pinned(
            &pinned_directory,
            directory,
            stem,
            suffix,
            bytes,
            write_and_sync,
        )
    }
    #[cfg(not(unix))]
    {
        atomic_write_with_pinned(directory, stem, suffix, bytes, write_and_sync)
    }
}

#[cfg(unix)]
fn atomic_write_with_pinned(
    pinned_directory: &File,
    directory: &Path,
    stem: &str,
    suffix: &str,
    bytes: &[u8],
    write_and_sync: impl FnOnce(&mut File, &[u8]) -> io::Result<()>,
) -> Result<()> {
    atomic_write_with_inner(
        Some(pinned_directory),
        directory,
        stem,
        suffix,
        bytes,
        write_and_sync,
    )
}

#[cfg(not(unix))]
fn atomic_write_with_pinned(
    directory: &Path,
    stem: &str,
    suffix: &str,
    bytes: &[u8],
    write_and_sync: impl FnOnce(&mut File, &[u8]) -> io::Result<()>,
) -> Result<()> {
    atomic_write_with_inner(directory, stem, suffix, bytes, write_and_sync)
}

fn atomic_write_with_inner(
    #[cfg(unix)] pinned_directory: Option<&File>,
    directory: &Path,
    stem: &str,
    suffix: &str,
    bytes: &[u8],
    write_and_sync: impl FnOnce(&mut File, &[u8]) -> io::Result<()>,
) -> Result<()> {
    #[cfg(feature = "failpoints")]
    crate::failpoint::hit("checkpoint.atomic")?;
    let target = if suffix == "json" {
        directory.join(format!("{stem}.{suffix}"))
    } else {
        directory.join(stem)
    };
    let mut temporary = None;
    for _ in 0..100 {
        let number = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = directory.join(format!(".{stem}-{}-{number}.tmp", std::process::id()));
        #[cfg(unix)]
        let opened = open_child_at(
            pinned_directory.expect("pinned checkpoint directory"),
            path.file_name().expect("checkpoint temporary basename"),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
            0o600,
        );
        #[cfg(not(unix))]
        let opened = crate::platform::private_options()
            .write(true)
            .create_new(true)
            .open(&path);
        match opened {
            Ok(mut file) => {
                let write_result = write_and_sync(&mut file, bytes);
                #[cfg(feature = "failpoints")]
                let write_result =
                    write_result.and_then(|()| crate::failpoint::hit("checkpoint.atomic.synced"));
                if let Err(error) = write_result {
                    // Close before unlinking so cleanup also works on Windows.
                    drop(file);
                    #[cfg(unix)]
                    unlink_at(
                        pinned_directory.expect("pinned checkpoint directory"),
                        path.file_name().expect("checkpoint temporary basename"),
                    );
                    #[cfg(not(unix))]
                    let _ = fs::remove_file(&path);
                    return Err(error).with_context(|| {
                        format!("writing checkpoint temporary {}", path.display())
                    });
                }
                temporary = Some(path);
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error).context("creating checkpoint temporary file"),
        }
    }
    let temporary =
        temporary.ok_or_else(|| anyhow!("could not allocate checkpoint temporary file"))?;
    #[cfg(feature = "failpoints")]
    crate::failpoint::hit("checkpoint.atomic.rename")?;
    #[cfg(unix)]
    let publish = rename_at(
        pinned_directory.expect("pinned checkpoint directory"),
        temporary
            .file_name()
            .expect("checkpoint temporary basename"),
        target.file_name().expect("checkpoint target basename"),
    );
    #[cfg(not(unix))]
    let publish = crate::platform::replace_file(&temporary, &target);
    #[cfg(unix)]
    if let Err(error) = publish {
        unlink_at(
            pinned_directory.expect("pinned checkpoint directory"),
            temporary
                .file_name()
                .expect("checkpoint temporary basename"),
        );
        return Err(error)
            .with_context(|| format!("publishing checkpoint file {}", target.display()));
    }
    #[cfg(not(unix))]
    if let Err(error) = publish {
        if error.published {
            // The temporary is gone: the rename succeeded and only the
            // durability flush failed. Do not unlink and do not report a
            // failed publish; resume may observe the new data. Keep the typed
            // `ReplaceError` in the error chain (instead of only its message)
            // so callers can detect the published-but-unsynced effect
            // programmatically, matching the applet `uncertain_effect` path.
            return Err(error).with_context(|| {
                format!(
                    "published checkpoint file {} but its directory entry may not be on disk; effect is uncertain",
                    target.display()
                )
            });
        }
        let _ = fs::remove_file(&temporary);
        return Err(error.error)
            .with_context(|| format!("publishing checkpoint file {}", target.display()));
    }
    #[cfg(feature = "failpoints")]
    crate::failpoint::hit("checkpoint.atomic.renamed")?;
    #[cfg(unix)]
    {
        #[cfg(feature = "failpoints")]
        crate::failpoint::hit("checkpoint.atomic.directory_sync")?;
        sync_directory_handle(pinned_directory.expect("pinned checkpoint directory"))
            .with_context(|| {
                format!(
                    "syncing directory {} after publishing {}",
                    directory.display(),
                    target.display()
                )
            })?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        sync_directory(directory)
    }
}

#[cfg(unix)]
pub(crate) fn open_pinned_directory(directory: &Path) -> Result<File> {
    open_pinned_directory_with_path(directory).map(|(directory, _canonical)| directory)
}

#[cfg(unix)]
pub(crate) fn open_pinned_directory_with_path(directory: &Path) -> Result<(File, PathBuf)> {
    let expected = fs::symlink_metadata(directory)?;
    open_pinned_directory_expected_with_path(directory, &expected)
}

/// Open an existing directory tree or create its missing suffix relative to a
/// pinned existing ancestor. The returned bool says whether this call created
/// the final directory. Path-based recursive creation followed by a first stat
/// can adopt a replacement parent; this helper pins before making anything.
#[cfg(unix)]
pub(crate) fn open_or_create_directory_tree(
    path: &Path,
    label: &str,
    create: bool,
    mode: libc::mode_t,
) -> Result<Option<(File, bool)>> {
    open_or_create_directory_tree_with_hook(path, label, create, mode, || {})
}

#[cfg(unix)]
fn open_or_create_directory_tree_with_hook(
    path: &Path,
    label: &str,
    create: bool,
    mode: libc::mode_t,
    after_ancestor_pin: impl FnOnce(),
) -> Result<Option<(File, bool)>> {
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;

    let requested = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let initial_leaf = match fs::symlink_metadata(&requested) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                bail!("{label} path must be a real directory");
            }
            Some(metadata)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound && !create => return Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error).with_context(|| format!("checking {label} directory")),
    };

    // Pin the parent of an existing leaf, rather than the leaf itself, so the
    // descriptor-relative walk can revalidate that leaf after the pin.
    let mut ancestor = if initial_leaf.is_some() {
        requested
            .parent()
            .map(Path::to_path_buf)
            .filter(|parent| parent != &requested)
            .unwrap_or_else(|| requested.clone())
    } else {
        requested.clone()
    };
    let ancestor_metadata = loop {
        match fs::symlink_metadata(&ancestor) {
            Ok(metadata) => {
                if ancestor == requested && initial_leaf.is_none() {
                    bail!("{label} directory appeared while it was being validated");
                }
                if ancestor == requested && metadata.file_type().is_symlink() {
                    bail!("{label} path cannot be a symbolic link");
                }
                if metadata.file_type().is_symlink() {
                    bail!("{label} directory ancestor cannot be a symbolic link");
                }
                break metadata;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound && create => {
                let Some(parent) = ancestor.parent() else {
                    bail!("{label} path has no existing ancestor");
                };
                if parent == ancestor {
                    bail!("{label} path has no existing ancestor");
                }
                ancestor = parent.to_path_buf();
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error).with_context(|| format!("finding {label} directory ancestor"))
            }
        }
    };

    // An existing final leaf was inspected above without following a symlink.
    // For a missing suffix, metadata follows a symlink ancestor intentionally,
    // matching normal path semantics before pinning its canonical target.
    let expected = fs::metadata(&ancestor)?;
    if !expected.is_dir() {
        bail!("{label} directory ancestor is not a directory");
    }
    if ancestor_metadata.dev() != expected.dev() || ancestor_metadata.ino() != expected.ino() {
        bail!("{label} directory ancestor changed while validating it");
    }
    if ancestor == requested {
        if let Some(initial) = initial_leaf.as_ref() {
            if initial.dev() != expected.dev() || initial.ino() != expected.ino() {
                bail!("{label} directory changed while validating it");
            }
        }
    }
    let canonical_ancestor = fs::canonicalize(&ancestor)?;
    let mut directory = open_pinned_directory_expected(&canonical_ancestor, &expected)?;
    after_ancestor_pin();

    let suffix = requested
        .strip_prefix(&ancestor)
        .with_context(|| format!("{label} directory suffix is outside its ancestor"))?;
    let components: Vec<_> = suffix.components().collect();
    if components.is_empty() {
        return Ok(Some((directory, false)));
    }

    let mut created_leaf = false;
    for (index, component) in components.iter().enumerate() {
        match component {
            std::path::Component::RootDir | std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                directory = open_child_at(
                    &directory,
                    std::ffi::OsStr::new(".."),
                    libc::O_RDONLY | libc::O_DIRECTORY,
                    0,
                )?;
            }
            std::path::Component::Normal(name) => {
                let c_name = std::ffi::CString::new(name.as_bytes())?;
                let created =
                    // SAFETY: directory is a live descriptor and c_name is a valid,
                    // nul-terminated single path component for this mkdirat call.
                    unsafe { libc::mkdirat(directory.as_raw_fd(), c_name.as_ptr(), mode) } == 0;
                if !created {
                    let error = io::Error::last_os_error();
                    if error.kind() != io::ErrorKind::AlreadyExists {
                        return Err(error)
                            .with_context(|| format!("creating {label} directory component"));
                    }
                    if initial_leaf.is_none() && index + 1 == components.len() {
                        bail!("{label} directory appeared while it was being created");
                    }
                } else {
                    if initial_leaf.is_some() && index + 1 == components.len() {
                        // The validated leaf disappeared. Leave the new empty
                        // directory in place rather than unlinking a name that
                        // an attacker could replace before cleanup.
                        bail!("{label} directory disappeared while it was being opened");
                    }
                    sync_directory_handle(&directory)
                        .with_context(|| format!("syncing {label} directory parent"))?;
                }
                directory = open_child_at(&directory, name, libc::O_RDONLY | libc::O_DIRECTORY, 0)?;
                if index + 1 == components.len() {
                    created_leaf = created;
                    if let Some(initial) = initial_leaf.as_ref() {
                        let actual = directory.metadata()?;
                        if initial.dev() != actual.dev() || initial.ino() != actual.ino() {
                            bail!("{label} directory changed while opening it");
                        }
                    }
                }
            }
            std::path::Component::Prefix(_) => {
                bail!("{label} directory path contains an unsupported prefix")
            }
        }
    }
    if !directory.metadata()?.is_dir() {
        bail!("{label} path is not a directory");
    }
    Ok(Some((directory, created_leaf)))
}

#[cfg(unix)]
fn open_checkpoint_blobs_directory(checkpoint: &File, path: &Path, create: bool) -> Result<File> {
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    let name = std::ffi::CString::new(b"blobs".as_slice())?;
    if create {
        // SAFETY: checkpoint is a live directory descriptor; name is a fixed
        // single component and mkdirat creates only within that directory.
        if unsafe { libc::mkdirat(checkpoint.as_raw_fd(), name.as_ptr(), 0o700) } != 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::AlreadyExists {
                return Err(error).context("creating checkpoint blob directory");
            }
        }
    }
    let expected = fs::symlink_metadata(path)?;
    if !expected.is_dir() || expected.file_type().is_symlink() {
        bail!("checkpoint blob path must be a real directory");
    }
    let directory = open_child_at(
        checkpoint,
        std::ffi::OsStr::from_bytes(b"blobs"),
        libc::O_RDONLY | libc::O_DIRECTORY,
        0,
    )?;
    let actual = directory.metadata()?;
    if !actual.is_dir() || expected.dev() != actual.dev() || expected.ino() != actual.ino() {
        bail!("checkpoint blob directory changed while opening it");
    }
    Ok(directory)
}

#[cfg(unix)]
pub(crate) fn open_pinned_directory_expected(
    directory: &Path,
    expected: &fs::Metadata,
) -> Result<File> {
    open_pinned_directory_expected_with_path(directory, expected)
        .map(|(directory, _canonical)| directory)
}

#[cfg(unix)]
pub(crate) fn open_pinned_directory_expected_with_path(
    directory: &Path,
    expected: &fs::Metadata,
) -> Result<(File, PathBuf)> {
    use std::os::unix::fs::OpenOptionsExt;
    if !expected.is_dir() {
        bail!("state path is not a real directory");
    }
    // Resolve user supplied aliases once, then walk the canonical absolute path
    // one descriptor at a time. Once an ancestor has been opened, renaming or
    // replacing its pathname cannot redirect the remaining lookups through it.
    let canonical = fs::canonicalize(directory)?;
    if !canonical.is_absolute() {
        bail!("state directory did not resolve to an absolute path");
    }
    let mut options = fs::OpenOptions::new();
    options
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC);
    let mut file = options.open("/")?;
    for component in canonical.components() {
        match component {
            std::path::Component::RootDir | std::path::Component::CurDir => {}
            std::path::Component::Normal(name) => {
                file = open_child_at(&file, name, libc::O_RDONLY | libc::O_DIRECTORY, 0)?;
            }
            std::path::Component::ParentDir | std::path::Component::Prefix(_) => {
                bail!("state directory path is not canonical")
            }
        }
    }
    let actual = file.metadata()?;
    if !actual.is_dir() || expected.dev() != actual.dev() || expected.ino() != actual.ino() {
        bail!("state directory changed while opening it");
    }
    Ok((file, canonical))
}

#[cfg(unix)]
pub(crate) fn open_child_at(
    directory: &File,
    name: &std::ffi::OsStr,
    flags: i32,
    mode: libc::mode_t,
) -> io::Result<File> {
    use std::os::fd::FromRawFd;
    use std::os::unix::ffi::OsStrExt;
    let name = std::ffi::CString::new(name.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid checkpoint file name"))?;
    // SAFETY: directory is a live descriptor and name is a nul-terminated single
    // path component; openat reads only that CString.
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            mode as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat returned a new owned descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

#[cfg(unix)]
pub(crate) fn rename_at(
    directory: &File,
    from: &std::ffi::OsStr,
    to: &std::ffi::OsStr,
) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let from = std::ffi::CString::new(from.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid source name"))?;
    let to = std::ffi::CString::new(to.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid target name"))?;
    // SAFETY: both names are single path components and directory is live.
    if unsafe {
        libc::renameat(
            directory.as_raw_fd(),
            from.as_ptr(),
            directory.as_raw_fd(),
            to.as_ptr(),
        )
    } == 0
    {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(unix)]
pub(crate) fn unlink_at(directory: &File, name: &std::ffi::OsStr) {
    use std::os::unix::ffi::OsStrExt;
    if let Ok(name) = std::ffi::CString::new(name.as_bytes()) {
        // SAFETY: name is a single path component and directory is live.
        unsafe {
            libc::unlinkat(directory.as_raw_fd(), name.as_ptr(), 0);
        }
    }
}

/// Flush file contents using the platform checkpoint durability contract:
/// macOS `fcntl(fd, F_FULLFSYNC, 0)` (fail-closed if unsupported), `sync_data`
/// elsewhere.
pub(super) fn sync_file_data(file: &File) -> io::Result<()> {
    #[cfg(unix)]
    {
        publish::sync_unix_file(file, publish::SyncTarget::FileData)
            .map(|_| ())
            .map_err(io::Error::from)
    }
    #[cfg(not(unix))]
    {
        file.sync_data()
    }
}

/// Flush file contents and metadata using the platform checkpoint durability
/// contract: macOS `fcntl(fd, F_FULLFSYNC, 0)` (fail-closed if unsupported),
/// `sync_all` elsewhere.
pub(super) fn sync_file(file: &File) -> io::Result<()> {
    #[cfg(unix)]
    {
        publish::sync_unix_file(file, publish::SyncTarget::File)
            .map(|_| ())
            .map_err(io::Error::from)
    }
    #[cfg(not(unix))]
    {
        file.sync_all()
    }
}

/// Flush an open directory descriptor using the platform checkpoint durability
/// contract: macOS `fcntl(fd, F_FULLFSYNC, 0)` (fail-closed if unsupported),
/// `sync_all` on other Unix targets.
#[cfg(unix)]
pub(super) fn sync_directory_handle(directory: &File) -> io::Result<()> {
    publish::sync_unix_file(directory, publish::SyncTarget::Directory)
        .map(|_| ())
        .map_err(io::Error::from)
}

#[cfg(unix)]
fn sync_directory(directory: &Path) -> Result<()> {
    #[cfg(feature = "failpoints")]
    crate::failpoint::hit("checkpoint.atomic.directory_sync")?;
    let file = File::open(directory)
        .with_context(|| format!("opening directory {} for sync", directory.display()))?;
    sync_directory_handle(&file)
        .with_context(|| format!("syncing directory {}", directory.display()))
}

fn hex_digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn serialized_digest<T: Serialize>(value: &T) -> Result<String> {
    let mut digest = DigestWriter::default();
    serde_json::to_writer(&mut digest, value)?;
    Ok(format!("{:x}", digest.0.finalize()))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn creation_after_parent_swap_stays_under_pinned_ancestor() {
        let temp = tempdir().unwrap();
        let parent = temp.path().join("parent");
        fs::create_dir(&parent).unwrap();
        let requested = parent.join("nested/checkpoint");
        let displaced = temp.path().join("displaced-parent");

        let (pinned, created) =
            open_or_create_directory_tree_with_hook(&requested, "checkpoint", true, 0o700, || {
                fs::rename(&parent, &displaced).unwrap();
                fs::create_dir(&parent).unwrap();
            })
            .unwrap()
            .unwrap();

        assert!(created);
        assert!(pinned.metadata().unwrap().is_dir());
        assert!(displaced.join("nested/checkpoint").is_dir());
        assert!(!requested.exists());
    }

    #[test]
    fn directory_appearing_during_creation_is_rejected() {
        let temp = tempdir().unwrap();
        let parent = temp.path().join("parent");
        fs::create_dir(&parent).unwrap();
        let requested = parent.join("nested/checkpoint");

        let result =
            open_or_create_directory_tree_with_hook(&requested, "checkpoint", true, 0o700, || {
                fs::create_dir_all(&requested).unwrap();
            });

        assert!(result.is_err());
        assert!(requested.is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn symlink_ancestor_is_rejected_before_creating_missing_suffix() {
        use std::os::unix::fs::symlink;

        let temp = tempdir().unwrap();
        let target = temp.path().join("target");
        fs::create_dir(&target).unwrap();
        let alias = temp.path().join("alias");
        symlink(&target, &alias).unwrap();
        let requested = alias.join("new-checkpoint");

        assert!(open_or_create_directory_tree(&requested, "checkpoint", true, 0o700).is_err());
        assert!(!target.join("new-checkpoint").exists());
    }

    #[cfg(unix)]
    #[test]
    fn intermediate_symlink_parent_swap_cannot_redirect_creation() {
        use std::os::unix::fs::symlink;

        let temp = tempdir().unwrap();
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        fs::create_dir_all(first.join("sub")).unwrap();
        fs::create_dir_all(second.join("sub")).unwrap();
        let alias = temp.path().join("alias");
        symlink(&first, &alias).unwrap();
        let requested = alias.join("sub/new-checkpoint");

        let (pinned, created) =
            open_or_create_directory_tree_with_hook(&requested, "checkpoint", true, 0o700, || {
                fs::remove_file(&alias).unwrap();
                symlink(&second, &alias).unwrap();
            })
            .unwrap()
            .unwrap();

        assert!(created);
        assert!(pinned.metadata().unwrap().is_dir());
        assert!(first.join("sub/new-checkpoint").is_dir());
        assert!(!second.join("sub/new-checkpoint").exists());
    }

    #[test]
    fn existing_leaf_replacement_after_parent_pin_is_rejected() {
        let temp = tempdir().unwrap();
        let parent = temp.path().join("parent");
        let requested = parent.join("checkpoint");
        fs::create_dir_all(&requested).unwrap();
        let displaced_leaf = temp.path().join("displaced-checkpoint");

        let result =
            open_or_create_directory_tree_with_hook(&requested, "checkpoint", true, 0o700, || {
                fs::rename(&requested, &displaced_leaf).unwrap();
                fs::create_dir(&requested).unwrap();
            });

        assert!(result.is_err());
        assert!(displaced_leaf.is_dir());
        assert!(requested.is_dir());
    }

    #[test]
    fn fresh_checkpoint_refuses_nonempty_existing_directory_without_chmod() {
        let (_temp, options, cwd) = setup();
        fs::create_dir(&options.directory).unwrap();
        fs::write(options.directory.join("keep.txt"), b"keep").unwrap();
        fs::set_permissions(&options.directory, fs::Permissions::from_mode(0o755)).unwrap();
        let error = Journal::open(&options, &cwd, "finite", 1024)
            .err()
            .expect("a non-empty directory is refused for a fresh run");
        assert!(format!("{error:#}").contains("not empty"));
        assert_eq!(
            fs::metadata(&options.directory)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        assert_eq!(
            fs::read(options.directory.join("keep.txt")).unwrap(),
            b"keep"
        );
    }

    #[cfg(unix)]
    #[test]
    fn resume_rejects_checkpoint_root_readable_by_other_users_without_chmod() {
        let (_temp, mut options, cwd) = setup();
        drop(Journal::open(&options, &cwd, "finite", 1024).unwrap());
        fs::set_permissions(&options.directory, fs::Permissions::from_mode(0o755)).unwrap();
        let journal_before = fs::read(options.directory.join("journal.json")).unwrap();
        options.resume = true;

        let error = Journal::open(&options, &cwd, "finite", 1024)
            .err()
            .expect("resume must reject a public checkpoint root");
        assert!(format!("{error:#}").contains("must be owned by the current user and private"));
        assert_eq!(
            fs::metadata(&options.directory)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755,
            "refusal must not silently change the existing root"
        );
        assert_eq!(
            fs::read(options.directory.join("journal.json")).unwrap(),
            journal_before,
            "refusal must happen before reading or rewriting journal state"
        );
    }

    #[cfg(unix)]
    #[test]
    fn resume_accepts_a_private_checkpoint_root() {
        let (_temp, mut options, cwd) = setup();
        drop(Journal::open(&options, &cwd, "finite", 1024).unwrap());
        options.resume = true;
        let journal = Journal::open(&options, &cwd, "finite", 1024)
            .expect("a normal private checkpoint remains resumable");
        drop(journal);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn resume_rejects_checkpoint_root_with_an_extended_acl() {
        use std::process::Command;

        let (_temp, mut options, cwd) = setup();
        drop(Journal::open(&options, &cwd, "finite", 1024).unwrap());
        let acl = Command::new("setfacl")
            .args(["-m", "u:65534:rwx,m::---"])
            .arg(&options.directory)
            .status();
        let Ok(status) = acl else {
            // Some minimal Linux environments omit the optional ACL utility.
            return;
        };
        if !status.success() {
            return;
        }
        options.resume = true;
        let error = Journal::open(&options, &cwd, "finite", 1024)
            .err()
            .expect("an ACL-bearing root must not be resumed");
        assert!(format!("{error:#}").contains("extended ACL"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn resume_rejects_checkpoint_root_with_a_macos_acl() {
        use std::process::Command;

        let (_temp, mut options, cwd) = setup();
        drop(Journal::open(&options, &cwd, "finite", 1024).unwrap());
        let acl = Command::new("chmod")
            .args([
                "+a",
                "everyone allow list,search,add_file,add_subdirectory,delete_child",
            ])
            .arg(&options.directory)
            .status();
        let Ok(status) = acl else {
            return;
        };
        if !status.success() {
            return;
        }
        assert_eq!(
            fs::metadata(&options.directory)
                .unwrap()
                .permissions()
                .mode()
                & 0o077,
            0,
            "the test must exercise ACL access that mode bits do not reveal"
        );
        options.resume = true;
        let error = Journal::open(&options, &cwd, "finite", 1024)
            .err()
            .expect("a macOS ACL on the root must not be resumed");
        assert!(format!("{error:#}").contains("extended ACL"));
    }

    #[cfg(unix)]
    #[test]
    fn resume_rejects_a_foreign_owned_checkpoint_root_when_chown_is_available() {
        use std::os::unix::ffi::OsStrExt;

        let (_temp, mut options, cwd) = setup();
        drop(Journal::open(&options, &cwd, "finite", 1024).unwrap());
        let path = std::ffi::CString::new(options.directory.as_os_str().as_bytes()).unwrap();
        // SAFETY: the C path is NUL-terminated and valid for the duration of chown.
        let changed = unsafe { libc::chown(path.as_ptr(), 65534, u32::MAX) } == 0;
        if !changed {
            // Changing ownership needs privileges. Leave this regression active on
            // privileged builders while keeping ordinary developer runs portable.
            return;
        }
        options.resume = true;
        let error = Journal::open(&options, &cwd, "finite", 1024)
            .err()
            .expect("a root owned by another uid must not be resumed");
        assert_eq!(
            // SAFETY: as the owner-changing privileged test process, restoring the
            // original owner allows TempDir to clean up normally.
            unsafe { libc::chown(path.as_ptr(), libc::geteuid(), u32::MAX) },
            0
        );
        assert!(format!("{error:#}").contains("must be owned by the current user"));
    }

    #[test]
    fn fresh_open_recovers_private_interrupted_initialization() {
        let (_temp, options, cwd) = setup();
        fs::create_dir(&options.directory).unwrap();
        fs::set_permissions(&options.directory, fs::Permissions::from_mode(0o700)).unwrap();
        fs::create_dir(options.directory.join("blobs")).unwrap();
        let initial_blob = options.directory.join("blobs").join(hex_digest(b""));
        fs::write(&initial_blob, b"").unwrap();
        let stale_journal = options.directory.join(".journal-123-7.tmp");
        let stale_blob = options
            .directory
            .join("blobs")
            .join(format!(".{}-123-8.tmp", "a".repeat(64)));
        fs::write(&stale_journal, b"incomplete").unwrap();
        fs::write(&stale_blob, b"incomplete").unwrap();
        let directory_handle = open_pinned_directory(&options.directory).unwrap();
        let held = lock_directory(&options.directory, &directory_handle).unwrap();
        assert!(Journal::open(&options, &cwd, "finite", 1024).is_err());
        assert!(stale_journal.exists());
        assert!(stale_blob.exists());
        drop(held);
        let journal = Journal::open(&options, &cwd, "finite", 1024).unwrap();
        assert!(!stale_journal.exists());
        assert!(!stale_blob.exists());
        assert!(initial_blob.is_file());
        assert!(options.directory.join("journal.json").is_file());
        drop(journal);
    }

    #[test]
    fn fresh_open_does_not_clean_in_unrelated_nonempty_directory() {
        let (_temp, options, cwd) = setup();
        fs::create_dir(&options.directory).unwrap();
        fs::set_permissions(&options.directory, fs::Permissions::from_mode(0o700)).unwrap();
        let stale = options.directory.join(".journal-123-7.tmp");
        let unrelated = options.directory.join("keep.txt");
        fs::write(&stale, b"keep too").unwrap();
        fs::write(&unrelated, b"keep").unwrap();
        assert!(Journal::open(&options, &cwd, "finite", 1024).is_err());
        assert_eq!(fs::read(stale).unwrap(), b"keep too");
        assert_eq!(fs::read(unrelated).unwrap(), b"keep");
        assert!(!options.directory.join("lock").exists());
    }

    #[test]
    fn resume_removes_only_stale_checkpoint_temporaries_under_lock() {
        let (_temp, mut options, cwd) = setup();
        let journal = Journal::open(&options, &cwd, "finite", 1024).unwrap();
        drop(journal);
        let stale_journal = options.directory.join(".journal-123-7.tmp");
        let stale_completed = options.directory.join(".completed.jsonl-123-8.tmp");
        let stale_blob = options
            .directory
            .join("blobs")
            .join(format!(".{}-123-9.tmp", "a".repeat(64)));
        let unrelated = options.directory.join(".notes-123-7.tmp");
        for path in [&stale_journal, &stale_completed, &stale_blob, &unrelated] {
            fs::write(path, b"old").unwrap();
        }
        let future = options.directory.join(".journal-123-10.tmp");
        let file = File::create(&future).unwrap();
        file.set_times(
            std::fs::FileTimes::new()
                .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(60)),
        )
        .unwrap();
        options.resume = true;
        let directory_handle = open_pinned_directory(&options.directory).unwrap();
        let held = lock_directory(&options.directory, &directory_handle).unwrap();
        assert!(Journal::open(&options, &cwd, "finite", 1024).is_err());
        assert!(
            stale_journal.exists(),
            "cleanup must not run without the lock"
        );
        drop(held);
        let resumed = Journal::open(&options, &cwd, "finite", 1024).unwrap();
        assert!(future.exists(), "newer temporary must not be removed");
        assert!(!stale_journal.exists());
        assert!(!stale_completed.exists());
        assert!(!stale_blob.exists());
        assert_eq!(fs::read(unrelated).unwrap(), b"old");
        drop(resumed);
    }

    #[test]
    fn failed_non_retry_safe_checkpoint_requires_uncertain_retry() {
        let (_temp, options, cwd) = setup();
        let mut journal = Journal::open(&options, &cwd, "finite", 1024).unwrap();
        journal
            .begin_node("fingerprint", 0, 1, 1, &cwd, false)
            .unwrap();
        journal.fail("failed command", false).unwrap();
        assert!(journal.ensure_retry_allowed().is_err());
    }

    fn setup() -> (tempfile::TempDir, CheckpointOptions, PathBuf) {
        let temp = tempdir().unwrap();
        let program_path = temp.path().join("flow.txt");
        fs::write(&program_path, "workflow").unwrap();
        let initial_cwd = temp.path().join("work");
        fs::create_dir(&initial_cwd).unwrap();
        let options = CheckpointOptions {
            directory: temp.path().join("checkpoint"),
            program_path,
            resume: false,
            retry_uncertain: false,
        };
        (temp, options, initial_cwd)
    }

    fn state(cwd: &Path, output: &[u8], binding: &str) -> ExecutionState {
        ExecutionState {
            cwd: fs::canonicalize(cwd).unwrap(),
            output: output.to_vec(),
            bindings: BTreeMap::from([("result".to_owned(), Value::String(binding.to_owned()))]),
        }
    }

    fn obstruct_journal_target(options: &CheckpointOptions) -> JournalData {
        let journal_path = options.directory.join("journal.json");
        let backup_path = options.directory.join("journal-before-failed-write.json");
        fs::copy(&journal_path, &backup_path).unwrap();
        let previous = read_journal(&backup_path).unwrap();
        fs::remove_file(&journal_path).unwrap();
        fs::create_dir(&journal_path).unwrap();
        previous
    }

    #[test]
    fn checkpoint_file_open_rejects_symlinks_and_special_files_without_blocking() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("target");
        fs::write(&target, b"unchanged").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
        let link = temp.path().join("link");
        symlink(&target, &link).unwrap();
        assert!(open_regular(&link, "checkpoint file", true).is_err());
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o644
        );
        assert_eq!(fs::read(&target).unwrap(), b"unchanged");
        let fifo = temp.path().join("fifo");
        let name = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: `name` is a NUL-terminated CString that lives through the call, so `as_ptr` is a
        // valid path. mkfifo only reads the path. `fifo` is a new name inside the private temp
        // directory created above, and the result is asserted.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert!(open_regular(&fifo, "checkpoint file", true).is_err());
        assert!(open_regular(temp.path(), "checkpoint file", false).is_err());
        let mut regular = open_regular(&target, "checkpoint file", false).unwrap();
        let mut bytes = Vec::new();
        regular.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"unchanged");
    }

    #[test]
    fn listener_event_cursor_is_persisted_before_handler_and_committed_after_emit() {
        let (_temp, mut options, cwd) = setup();
        let trigger_hash = "0123456789abcdef";
        let mut journal =
            Journal::open(&options, &cwd, &format!("service:{trigger_hash}"), 1024).unwrap();
        let event = b"event one\n";
        let event_digest = hex_digest(event);
        let binding = Value::String(String::from_utf8(event.to_vec()).unwrap());
        journal.set_listener_stream_offset(event.len() as u64);
        journal
            .begin_listener_event_parts(&cwd, event, [("event", &binding)])
            .unwrap();
        let cursor = journal.listener_event_cursor().unwrap();
        assert_eq!(cursor.accepted_sequence, 1);
        assert_eq!(cursor.committed_sequence, 0);
        assert_eq!(cursor.stream_offset, event.len() as u64);
        assert_eq!(
            cursor.pending_sha256.as_deref(),
            Some(event_digest.as_str())
        );
        assert!(journal
            .begin_execution_parts(&cwd, b"wrong next run", std::iter::empty())
            .is_err());
        drop(journal);

        // A crash after durable admission restores the exact pending event.
        options.resume = true;
        let mut resumed =
            Journal::open(&options, &cwd, &format!("service:{trigger_hash}"), 1024).unwrap();
        let restored = resumed.take_restored_state().unwrap();
        assert_eq!(restored.output, event);
        assert_eq!(restored.bindings.get("event"), Some(&binding));
        let cursor = resumed.listener_event_cursor().unwrap();
        assert_eq!(cursor.accepted_sequence, 1);
        assert_eq!(cursor.committed_sequence, 0);
        assert_eq!(cursor.stream_offset, event.len() as u64);

        // The completed handler and successful sink delivery advance the
        // local cursor together when finish persists the idle checkpoint.
        resumed.begin_node("handler", 0, 1, 1, &cwd, true).unwrap();
        resumed
            .complete_node(&state(&cwd, b"handled", "handled"))
            .unwrap();
        resumed.finish().unwrap();
        let cursor = resumed.listener_event_cursor().unwrap();
        assert_eq!(cursor.accepted_sequence, 1);
        assert_eq!(cursor.committed_sequence, 1);
        assert!(cursor.pending_sha256.is_none());
        assert_eq!(
            cursor.last_committed_sha256.as_deref(),
            Some(event_digest.as_str())
        );
    }

    #[test]
    fn checkpoint_v1_without_cursor_migrates_to_v2_on_explicit_resume() {
        let (_temp, mut options, cwd) = setup();
        let journal = Journal::open(&options, &cwd, "finite", 1024).unwrap();
        drop(journal);
        let journal_path = options.directory.join("journal.json");
        let mut legacy = read_journal(&journal_path).unwrap();
        legacy.version = LEGACY_JOURNAL_VERSION;
        write_inline_journal(&journal_path, &legacy);

        options.resume = true;
        let journal = Journal::open(&options, &cwd, "finite", 1024).unwrap();
        assert_eq!(journal.data.version, JOURNAL_VERSION);
        assert_eq!(journal.listener_event_cursor(), None);
        let persisted = read_journal(&options.directory.join("journal.json")).unwrap();
        assert_eq!(persisted.version, JOURNAL_VERSION);
    }

    #[test]
    fn inline_v2_completed_nodes_migrate_to_the_log_and_survive_reopen() {
        let (_temp, mut options, cwd) = setup();
        let journal = Journal::open(&options, &cwd, "finite", 1024).unwrap();
        drop(journal);
        let journal_path = options.directory.join("journal.json");
        let mut inline = read_journal(&journal_path).unwrap();
        inline.version = INLINE_JOURNAL_VERSION;
        inline.completed = vec![
            CompletedNode {
                fingerprint: "first".to_owned(),
                start: 0,
                end: 1,
                cwd_before: cwd.clone(),
                step_id: None,
                line: None,
            },
            CompletedNode {
                fingerprint: "second".to_owned(),
                start: 1,
                end: 2,
                cwd_before: cwd.clone(),
                step_id: None,
                line: None,
            },
        ];
        write_inline_journal(&journal_path, &inline);

        options.resume = true;
        let journal = Journal::open(&options, &cwd, "finite", 1024).unwrap();
        assert_eq!(journal.completed_nodes().len(), 2);
        assert_eq!(journal.completed_nodes()[1].fingerprint, "second");
        drop(journal);
        let log = fs::read_to_string(options.directory.join(COMPLETED_LOG)).unwrap();
        assert_eq!(log.lines().count(), 2);
        let reopened = Journal::open(&options, &cwd, "finite", 1024).unwrap();
        assert_eq!(reopened.completed_nodes().len(), 2);
        assert_eq!(reopened.completed_nodes()[0].fingerprint, "first");
    }

    #[test]
    fn unknown_checkpoint_version_is_refused_with_a_version_message() {
        let (_temp, mut options, cwd) = setup();
        let journal = Journal::open(&options, &cwd, "finite", 1024).unwrap();
        drop(journal);
        let journal_path = options.directory.join("journal.json");
        let mut future = read_journal(&journal_path).unwrap();
        future.version = JOURNAL_VERSION + 1;
        write_inline_journal(&journal_path, &future);

        options.resume = true;
        let error = Journal::open(&options, &cwd, "finite", 1024)
            .err()
            .expect("a future checkpoint version must be refused");
        assert!(
            error.to_string().contains(&format!(
                "unsupported checkpoint version {}",
                JOURNAL_VERSION + 1
            )),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn listener_cursor_is_rejected_outside_service_checkpoints() {
        let (_temp, options, cwd) = setup();
        let mut journal = Journal::open(&options, &cwd, "finite", 1024).unwrap();
        journal.data.listener_cursor = Some(ListenerEventCursor::empty());
        journal.persist().unwrap();
        assert!(read_journal(&options.directory.join("journal.json")).is_err());
    }

    #[test]
    fn file_tail_cursor_resumes_offset_and_resets_on_rotation_or_truncation() {
        let mut cursor = FileTailCursor::new(10, 200, 128);
        assert!(cursor.matches_file(10, 200));
        assert_eq!(
            cursor.resume_offset(10, 200, 256),
            FileTailResume::Resume { offset: 128 }
        );
        assert_eq!(
            cursor.resume_offset(10, 200, 128),
            FileTailResume::Resume { offset: 128 }
        );
        assert_eq!(
            cursor.resume_offset(10, 200, 64),
            FileTailResume::Truncated { reset_offset: 0 }
        );
        assert_eq!(
            cursor.resume_offset(10, 201, 256),
            FileTailResume::Rotated { reset_offset: 0 }
        );
        assert_eq!(
            cursor.resume_offset(11, 200, 256),
            FileTailResume::Rotated { reset_offset: 0 }
        );
        cursor.advance(32).unwrap();
        assert_eq!(cursor.byte_offset, 160);
        cursor.reset_to_file(10, 201, 0);
        assert_eq!(cursor, FileTailCursor::new(10, 201, 0));

        // Persist and reload inside a service checkpoint journal.
        let (_temp, mut options, cwd) = setup();
        let mut journal = Journal::open(&options, &cwd, "service:filetail", 1024).unwrap();
        journal
            .set_producer_cursor(ProducerCursor::FileTail(FileTailCursor::new(10, 201, 42)))
            .unwrap();
        drop(journal);
        options.resume = true;
        let reopened = Journal::open(&options, &cwd, "service:filetail", 1024).unwrap();
        assert_eq!(
            reopened.listener_event_cursor().unwrap().producer_cursor,
            Some(ProducerCursor::FileTail(FileTailCursor::new(10, 201, 42)))
        );
    }

    #[test]
    fn journald_cursor_validates_bounds_and_persists_with_redacted_debug() {
        assert!(JournaldCursor::new("").is_err());
        assert!(JournaldCursor::new("   ").is_err());
        assert!(JournaldCursor::new("s=abc\ndef").is_err());
        assert!(JournaldCursor::new("s=abc\rdef").is_err());
        assert!(JournaldCursor::new("s=abc\0def").is_err());
        assert!(JournaldCursor::new("a".repeat(MAX_JOURNALD_CURSOR_BYTES + 1)).is_err());

        let token = "s=1234;i=56;b=7890;m=1;t=2;x=3";
        let cursor = JournaldCursor::new(token).unwrap();
        assert_eq!(cursor.as_str(), token);
        let debug = format!("{cursor:?}");
        assert!(debug.contains("<redacted>") && !debug.contains(token));

        let encoded = serde_json::to_string(&cursor).unwrap();
        let decoded: JournaldCursor = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, cursor);
        assert!(serde_json::from_str::<JournaldCursor>("\"\"").is_err());

        // Persist and reload inside a service checkpoint journal.
        let (_temp, mut options, cwd) = setup();
        let mut journal = Journal::open(&options, &cwd, "service:journald", 1024).unwrap();
        journal
            .set_producer_cursor(ProducerCursor::Journald(cursor.clone()))
            .unwrap();
        drop(journal);
        options.resume = true;
        let reopened = Journal::open(&options, &cwd, "service:journald", 1024).unwrap();
        assert_eq!(
            reopened.listener_event_cursor().unwrap().producer_cursor,
            Some(ProducerCursor::Journald(cursor))
        );
    }

    #[test]
    fn pending_listener_records_persist_atomically_and_enforce_bounds() {
        let mut queue = PendingListenerRecords::new();
        let batch = vec![
            PendingListenerRecord {
                stream_offset: 6,
                bytes: b"rec-1\n".to_vec(),
            },
            PendingListenerRecord {
                stream_offset: 12,
                bytes: b"rec-2\n".to_vec(),
            },
            PendingListenerRecord {
                stream_offset: 18,
                bytes: b"rec-3\n".to_vec(),
            },
        ];
        queue.push_batch(batch.clone()).unwrap();
        assert_eq!(queue.len(), 3);
        assert_eq!(queue.total_bytes(), 18);

        // Overflow batch leaves existing queue untouched.
        let too_many = (0..=MAX_PENDING_LISTENER_RECORDS).map(|i| PendingListenerRecord {
            stream_offset: i as u64,
            bytes: b"x".to_vec(),
        });
        assert!(queue.push_batch(too_many).is_err());
        assert_eq!(queue.len(), 3);

        // Journal integration: persist batch, admit r1 (pops r1 atomically), reopen.
        let (_temp, mut options, cwd) = setup();
        let mut journal = Journal::open(&options, &cwd, "service:pipebatch", 1024).unwrap();
        journal.enqueue_pending_listener_records(&batch).unwrap();
        assert_eq!(
            journal
                .listener_event_cursor()
                .unwrap()
                .durable_stream_offset(),
            18
        );
        let binding = Value::String("rec-1\n".to_owned());
        journal.set_listener_stream_offset(6);
        journal
            .begin_listener_event_parts(&cwd, b"rec-1\n", [("event", &binding)])
            .unwrap();
        assert_eq!(journal.pending_listener_record_count(), 2);
        drop(journal);

        options.resume = true;
        let resumed = Journal::open(&options, &cwd, "service:pipebatch", 1024).unwrap();
        assert!(resumed.has_pending());
        let cursor = resumed.listener_event_cursor().unwrap();
        assert_eq!(cursor.durable_stream_offset(), 18);
        assert_eq!(cursor.pending_records.len(), 2);
        assert_eq!(cursor.pending_records.front().unwrap().bytes, b"rec-2\n");
    }

    #[test]
    fn legacy_listener_cursor_json_without_new_fields_deserializes() {
        let legacy = r#"{"accepted_sequence":1,"committed_sequence":1,"last_committed_sha256":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","stream_offset":9}"#;
        let parsed: ListenerEventCursor = serde_json::from_str(legacy).unwrap();
        assert_eq!(parsed.stream_offset, 9);
        assert_eq!(parsed.producer_cursor, None);
        assert!(parsed.pending_records.is_empty());
        let reencoded = serde_json::to_string(&parsed).unwrap();
        assert!(!reencoded.contains("producer_cursor"));
        assert!(!reencoded.contains("pending_records"));
    }

    #[test]
    fn finite_journal_restores_completed_snapshot_and_refuses_implicit_reuse() {
        let (_temp, mut options, cwd) = setup();
        let mut journal = Journal::open(&options, &cwd, "finite", 1024).unwrap();
        assert!(journal.has_pending());
        assert_eq!(
            journal.restored_state().unwrap(),
            ExecutionState {
                cwd: fs::canonicalize(&cwd).unwrap(),
                output: Vec::new(),
                bindings: BTreeMap::new(),
            }
        );
        journal.begin_node("node-1", 0, 2, 1, &cwd, true).unwrap();
        let completed_state = state(&cwd, b"saved bytes", "named bytes");
        journal.complete_node(&completed_state).unwrap();
        journal.finish().unwrap();
        assert!(journal.is_finished());
        assert_eq!(journal.completed_nodes().len(), 1);
        assert_eq!(journal.restored_state().unwrap(), completed_state);
        drop(journal);

        assert!(Journal::open(&options, &cwd, "finite", 1024).is_err());
        options.resume = true;
        let resumed = Journal::open(&options, &cwd, "finite", 1024).unwrap();
        assert!(resumed.is_finished());
        assert_eq!(resumed.restored_state().unwrap(), completed_state);
    }

    /// Write a version 1 or 2 journal with completed nodes inline.
    fn write_inline_journal(path: &Path, data: &JournalData) {
        let body = serde_json::to_vec(data).unwrap();
        fs::write(path, encode_envelope(&hex_digest(&body), &body)).unwrap();
    }

    fn input_signatures(keyed: &str, legacy: &str) -> super::super::InputSignatures {
        super::super::InputSignatures {
            keyed: keyed.to_owned(),
            legacy: legacy.to_owned(),
        }
    }

    /// A journal as the previous build wrote it: the unkeyed digest and no keyed marker.
    /// It goes through the journal's own writer, `persist`, like every other journal.
    fn write_legacy_journal(options: &CheckpointOptions, cwd: &Path) {
        let mut journal = Journal::open_with_inputs(
            options,
            cwd,
            "finite",
            1024,
            Some(input_signatures(
                "inputs-v2:keyed-now",
                "inputs-v1:unkeyed-then",
            )),
        )
        .unwrap();
        journal.data.identity.input_signature = Some("inputs-v1:unkeyed-then".to_owned());
        journal.data.identity.keyed_inputs = false;
        journal.persist().unwrap();
    }

    #[test]
    fn a_legacy_journal_matches_its_unkeyed_digest_once_and_migrates_to_the_keyed_form() {
        let (_temp, mut options, cwd) = setup();
        write_legacy_journal(&options, &cwd);

        options.resume = true;
        let journal = Journal::open_with_inputs(
            &options,
            &cwd,
            "finite",
            1024,
            Some(input_signatures(
                "inputs-v2:keyed-now",
                "inputs-v1:unkeyed-then",
            )),
        )
        .unwrap();
        drop(journal);
        let persisted = read_journal(&options.directory.join("journal.json")).unwrap();
        assert_eq!(
            persisted.identity.input_signature.as_deref(),
            Some("inputs-v2:keyed-now")
        );
        assert!(persisted.identity.keyed_inputs);
    }

    #[test]
    fn a_legacy_digest_is_refused_for_a_keyed_journal_and_for_changed_inputs() {
        // A journal that is marked keyed never matches the legacy digest, even if it carries it.
        let (_temp, mut options, cwd) = setup();
        let mut journal = Journal::open_with_inputs(
            &options,
            &cwd,
            "finite",
            1024,
            Some(input_signatures(
                "inputs-v2:keyed-now",
                "inputs-v1:unkeyed-then",
            )),
        )
        .unwrap();
        journal.data.identity.input_signature = Some("inputs-v1:unkeyed-then".to_owned());
        journal.persist().unwrap();
        drop(journal);
        options.resume = true;
        assert!(Journal::open_with_inputs(
            &options,
            &cwd,
            "finite",
            1024,
            Some(input_signatures(
                "inputs-v2:keyed-now",
                "inputs-v1:unkeyed-then"
            )),
        )
        .is_err());

        // An unmarked legacy journal does not match changed inputs either.
        let (_temp, mut options, cwd) = setup();
        write_legacy_journal(&options, &cwd);
        options.resume = true;
        assert!(Journal::open_with_inputs(
            &options,
            &cwd,
            "finite",
            1024,
            Some(input_signatures("inputs-v2:other", "inputs-v1:other")),
        )
        .is_err());
    }

    #[test]
    fn persisted_checksum_matches_canonical_journal_data() {
        let (_temp, options, cwd) = setup();
        let _journal = Journal::open(&options, &cwd, "finite", 1024).unwrap();
        let bytes = fs::read(options.directory.join("journal.json")).unwrap();
        let envelope: JournalEnvelope = serde_json::from_slice(&bytes).unwrap();
        let body: JournalDisk = serde_json::from_str(envelope.data.get()).unwrap();
        let canonical = serde_json::to_vec(&body).unwrap();
        assert_eq!(envelope.checksum, hex_digest(&canonical));
        let reference = serde_json::to_vec(&JournalEnvelopeRef {
            checksum: envelope.checksum.clone(),
            data: &body,
        })
        .unwrap();
        assert_eq!(bytes, reference, "envelope layout must not change");
    }

    #[test]
    fn existing_blob_reuse_streams_and_still_detects_corruption() {
        let temp = tempdir().unwrap();
        let directory = temp.path().join("blobs");
        fs::create_dir(&directory).unwrap();
        let bytes = b"content-addressed payload";
        let first = store_blob(&directory, bytes, 1024).unwrap();
        let second = store_blob(&directory, bytes, 1024).unwrap();
        assert_eq!(first, second);

        let path = directory.join(&first.sha256);
        fs::write(&path, b"corrupt-addressed payload").unwrap();
        let error = store_blob(&directory, bytes, 1024).unwrap_err();
        assert!(format!("{error:#}").contains("checksum mismatch"));
    }

    #[test]
    fn completing_a_resumed_node_invalidates_the_preloaded_snapshot() {
        let (_temp, mut options, cwd) = setup();
        let mut journal = Journal::open(&options, &cwd, "finite", 1024).unwrap();
        let first = state(&cwd, b"first", "binding one");
        journal.begin_node("first", 0, 1, 1, &cwd, true).unwrap();
        journal.complete_node(&first).unwrap();
        journal.begin_node("second", 1, 2, 2, &cwd, true).unwrap();
        drop(journal);

        options.resume = true;
        let mut journal = Journal::open(&options, &cwd, "finite", 1024).unwrap();
        assert!(journal.preloaded_state.is_some());
        let second = state(&cwd, b"second", "binding two");
        journal.complete_node(&second).unwrap();
        assert_eq!(journal.take_restored_state().unwrap(), second);
    }

    #[test]
    fn begin_node_persist_failure_restores_completed_prefix() {
        let (_temp, options, cwd) = setup();
        let mut journal = Journal::open(&options, &cwd, "finite", 1024).unwrap();
        let completed = state(&cwd, b"prefix output", "prefix binding");
        journal.begin_node("prefix", 0, 1, 1, &cwd, true).unwrap();
        journal.complete_node(&completed).unwrap();
        let prefix = journal.completed_nodes().to_vec();

        let durable = obstruct_journal_target(&options);
        assert_eq!(durable.completed, prefix);
        assert!(durable.in_flight.is_none());
        assert!(journal.begin_node("next", 1, 2, 2, &cwd, false).is_err());

        assert!(journal.persistence_failed());
        assert_eq!(journal.data.status, durable.status);
        assert_eq!(journal.data.error, durable.error);
        assert_eq!(journal.data.in_flight, durable.in_flight);
        assert_eq!(journal.completed_nodes(), prefix);
        assert_eq!(journal.restored_state().unwrap(), completed);
    }

    #[test]
    fn complete_node_persist_failure_preserves_prefix_and_uncertain_intent() {
        let (_temp, options, cwd) = setup();
        let mut journal = Journal::open(&options, &cwd, "finite", 1024).unwrap();
        let completed = state(&cwd, b"prefix output", "prefix binding");
        journal.begin_node("prefix", 0, 1, 1, &cwd, true).unwrap();
        journal.complete_node(&completed).unwrap();
        journal
            .begin_node("uncertain effect", 1, 2, 2, &cwd, false)
            .unwrap();
        let prefix = journal.completed_nodes().to_vec();
        let intent = journal.data.in_flight.clone().unwrap();

        let durable = obstruct_journal_target(&options);
        assert_eq!(durable.completed, prefix);
        assert_eq!(durable.in_flight.as_ref(), Some(&intent));
        assert!(journal
            .complete_node(&state(&cwd, b"effect output", "effect binding"))
            .is_err());

        assert!(journal.persistence_failed());
        assert_eq!(journal.data.status, durable.status);
        assert_eq!(journal.data.error, durable.error);
        assert_eq!(journal.completed_nodes(), prefix);
        assert_eq!(journal.data.in_flight.as_ref(), Some(&intent));
        assert_eq!(journal.restored_state().unwrap(), completed);
        assert!(journal.ensure_retry_allowed().is_err());
        // Resume stays gated on `--retry-uncertain`, and recording a known
        // failure over the uncertain intent is refused while persistence is
        // known-bad: the durable error must stay untouched.
        assert!(journal.fail("command returned nonzero", false).is_err());
        assert_eq!(journal.data.error, durable.error);
        assert_eq!(journal.data.in_flight.as_ref(), Some(&intent));
    }

    #[test]
    fn fail_persist_failure_restores_running_uncertain_intent() {
        let (_temp, options, cwd) = setup();
        let mut journal = Journal::open(&options, &cwd, "finite", 1024).unwrap();
        journal
            .begin_node("uncertain effect", 0, 1, 1, &cwd, false)
            .unwrap();
        let intent = journal.data.in_flight.clone().unwrap();

        let durable = obstruct_journal_target(&options);
        assert_eq!(durable.status, Status::Running);
        assert!(durable.error.is_none());
        assert_eq!(durable.in_flight.as_ref(), Some(&intent));
        assert!(journal.fail("cancelled", true).is_err());

        assert!(journal.persistence_failed());
        assert_eq!(journal.data.status, Status::Running);
        assert!(journal.data.error.is_none());
        assert_eq!(journal.data.in_flight.as_ref(), Some(&intent));
        assert!(journal.ensure_retry_allowed().is_err());
    }

    #[test]
    fn finish_persist_failure_restores_running_completed_prefix() {
        let (_temp, options, cwd) = setup();
        let mut journal = Journal::open(&options, &cwd, "finite", 1024).unwrap();
        let completed = state(&cwd, b"prefix output", "prefix binding");
        journal.begin_node("prefix", 0, 1, 1, &cwd, true).unwrap();
        journal.complete_node(&completed).unwrap();
        let prefix = journal.completed_nodes().to_vec();

        let durable = obstruct_journal_target(&options);
        assert_eq!(durable.status, Status::Running);
        assert_eq!(durable.completed, prefix);
        assert!(journal.finish().is_err());

        assert!(journal.persistence_failed());
        assert_eq!(journal.data.status, Status::Running);
        assert_eq!(journal.data.error, durable.error);
        assert_eq!(journal.completed_nodes(), prefix);
        assert_eq!(journal.restored_state().unwrap(), completed);
    }

    #[test]
    fn begin_execution_persist_failure_restores_idle_service_snapshot() {
        let (_temp, options, cwd) = setup();
        let mut journal = Journal::open(&options, &cwd, "service:trigger-hash", 1024).unwrap();
        let completed = state(&cwd, b"previous event", "previous binding");
        journal.begin_execution(&completed).unwrap();
        journal.begin_node("handler", 0, 1, 1, &cwd, true).unwrap();
        journal.complete_node(&completed).unwrap();
        journal.finish().unwrap();
        let prefix = journal.completed_nodes().to_vec();

        let durable = obstruct_journal_target(&options);
        assert_eq!(durable.status, Status::Idle);
        assert_eq!(durable.completed, prefix);
        assert!(durable.in_flight.is_none());
        let next_event = state(&cwd, b"next event", "next binding");
        assert!(journal.begin_execution(&next_event).is_err());

        assert!(journal.persistence_failed());
        assert_eq!(journal.data.status, Status::Idle);
        assert_eq!(journal.data.error, durable.error);
        assert_eq!(journal.data.in_flight, durable.in_flight);
        assert_eq!(journal.completed_nodes(), prefix);
        assert_eq!(journal.restored_state().unwrap(), completed);
    }

    #[test]
    fn completed_node_preserves_non_utf8_unix_working_directory() {
        use std::os::unix::ffi::OsStringExt;

        let cwd = PathBuf::from(std::ffi::OsString::from_vec(b"work-\xff".to_vec()));
        let node = CompletedNode {
            fingerprint: "non-utf8".to_owned(),
            start: 0,
            end: 1,
            cwd_before: cwd.clone(),
            step_id: None,
            line: None,
        };
        let serialized = serde_json::to_vec(&node).unwrap();
        let restored: CompletedNode = serde_json::from_slice(&serialized).unwrap();
        assert_eq!(restored.cwd_before, cwd);
    }

    #[test]
    fn lock_is_exclusive_and_identity_must_match() {
        let (_temp, mut options, cwd) = setup();
        let journal = Journal::open(&options, &cwd, "finite", 1024).unwrap();
        options.resume = true;
        assert!(Journal::open(&options, &cwd, "finite", 1024).is_err());
        drop(journal);
        assert!(Journal::open(&options, &cwd, "service:other", 1024).is_err());
        assert!(Journal::open(&options, &cwd, "finite", 1024).is_ok());
    }

    #[test]
    fn interrupted_unsafe_node_requires_explicit_retry() {
        let (_temp, mut options, cwd) = setup();
        let mut journal = Journal::open(&options, &cwd, "finite", 1024).unwrap();
        journal.begin_node("effect", 0, 1, 1, &cwd, false).unwrap();
        journal.fail("interrupted", true).unwrap();
        drop(journal);

        options.resume = true;
        let journal = Journal::open(&options, &cwd, "finite", 1024).unwrap();
        assert!(journal.ensure_retry_allowed().is_err());
        drop(journal);

        options.retry_uncertain = true;
        let journal = Journal::open(&options, &cwd, "finite", 1024).unwrap();
        assert!(journal.ensure_retry_allowed().is_ok());

        drop(journal);
        let (_temp, mut running_options, running_cwd) = setup();
        let mut journal = Journal::open(&running_options, &running_cwd, "finite", 1024).unwrap();
        journal
            .begin_node("crash-window", 0, 1, 1, &running_cwd, false)
            .unwrap();
        drop(journal); // A process crash leaves durable status Running.
        running_options.resume = true;
        let journal = Journal::open(&running_options, &running_cwd, "finite", 1024).unwrap();
        assert!(journal.ensure_retry_allowed().is_err());
    }

    #[test]
    fn interruption_without_unsafe_in_flight_node_needs_no_override() {
        let (_temp, mut options, cwd) = setup();
        let mut journal = Journal::open(&options, &cwd, "finite", 1024).unwrap();
        journal.fail("cancelled between nodes", true).unwrap();
        drop(journal);

        options.resume = true;
        let journal = Journal::open(&options, &cwd, "finite", 1024).unwrap();
        assert!(journal.ensure_retry_allowed().is_ok());
        drop(journal);

        options.retry_uncertain = false;
        let mut journal = Journal::open(&options, &cwd, "finite", 1024).unwrap();
        journal
            .begin_node("read-only", 0, 1, 1, &cwd, true)
            .unwrap();
        journal.fail("cancelled read-only node", true).unwrap();
        assert!(journal.ensure_retry_allowed().is_ok());
    }

    #[test]
    fn in_flight_process_records_round_trip_through_the_journal() {
        let (_temp, options, cwd) = setup();
        let mut journal = Journal::open(&options, &cwd, "finite", 1024).unwrap();
        journal.begin_node("sleep", 0, 1, 1, &cwd, false).unwrap();
        let record = ProcessRecord {
            pid: 4242,
            process_group: Some(4242),
            boot_id: Some("boot-a".to_owned()),
            start_time: Some(918_273),
            step_id: None,
        };
        journal
            .set_in_flight_processes_for_test(vec![record.clone()])
            .unwrap();
        drop(journal);

        let durable = read_journal(&options.directory.join("journal.json")).unwrap();
        assert_eq!(durable.in_flight.unwrap().processes, vec![record]);
    }

    #[test]
    fn in_flight_node_without_processes_writes_no_processes_key() {
        let (_temp, options, cwd) = setup();
        let mut journal = Journal::open(&options, &cwd, "finite", 1024).unwrap();
        journal.begin_node("sleep", 0, 1, 1, &cwd, false).unwrap();
        drop(journal);

        let bytes = fs::read(options.directory.join("journal.json")).unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains("processes"));
        let durable = read_journal(&options.directory.join("journal.json")).unwrap();
        assert!(durable.in_flight.unwrap().processes.is_empty());
    }

    #[test]
    fn failed_completion_persistence_keeps_durable_in_flight_intent() {
        let (_temp, mut options, cwd) = setup();
        // Keep the journal's output cap small so snapshot creation fails after the
        // node ran, before complete_node can clear its in-flight record.
        let mut journal = Journal::open(&options, &cwd, "finite", 2).unwrap();
        journal
            .begin_node("external-effect", 0, 1, 1, &cwd, false)
            .unwrap();
        assert!(journal
            .complete_node(&state(&cwd, b"too large", "x"))
            .is_err());
        assert!(journal.fail("completion failed", false).is_err());
        drop(journal);

        options.resume = true;
        let journal = Journal::open(&options, &cwd, "finite", 2).unwrap();
        assert_eq!(journal.data.status, Status::Running);
        assert_eq!(
            journal
                .data
                .in_flight
                .as_ref()
                .map(|node| node.fingerprint.as_str()),
            Some("external-effect")
        );
    }

    #[test]
    fn known_failure_without_retry_safety_needs_the_uncertain_override() {
        let (_temp, mut options, cwd) = setup();
        let mut journal = Journal::open(&options, &cwd, "finite", 1024).unwrap();
        journal.begin_node("effect", 0, 1, 1, &cwd, false).unwrap();
        journal.fail("command returned nonzero", false).unwrap();
        drop(journal);

        options.resume = true;
        let journal = Journal::open(&options, &cwd, "finite", 1024).unwrap();
        assert!(journal.ensure_retry_allowed().is_err());
        drop(journal);

        options.retry_uncertain = true;
        let journal = Journal::open(&options, &cwd, "finite", 1024).unwrap();
        assert!(journal.ensure_retry_allowed().is_ok());
    }

    #[test]
    fn service_execution_resets_per_event_journal_and_returns_idle() {
        let (_temp, mut options, cwd) = setup();
        let mut journal = Journal::open(&options, &cwd, "service:trigger-hash", 1024).unwrap();
        assert!(journal.is_finished());
        let event = state(&cwd, b"event\n", "event\n");
        journal.begin_execution(&event).unwrap();
        journal.begin_node("handler", 0, 1, 3, &cwd, true).unwrap();
        let completed = state(&cwd, b"handled\n", "event\n");
        journal.complete_node(&completed).unwrap();
        journal.finish().unwrap();
        assert!(journal.is_finished());
        assert_eq!(journal.completed_nodes().len(), 1);
        assert_eq!(journal.restored_state().unwrap(), completed);
        drop(journal);

        options.resume = true;
        let journal = Journal::open(&options, &cwd, "service:trigger-hash", 1024).unwrap();
        assert!(journal.is_finished());
        assert_eq!(journal.completed_nodes().len(), 1);
    }

    #[test]
    fn service_finish_collects_old_event_blobs_but_keeps_current_snapshot() {
        let (_temp, options, cwd) = setup();
        let mut journal = Journal::open(&options, &cwd, "service:trigger-hash", 1024).unwrap();
        let first = state(&cwd, b"first event output", "first event binding");
        journal.begin_execution(&first).unwrap();
        journal
            .begin_node("handler-1", 0, 1, 1, &cwd, true)
            .unwrap();
        journal.complete_node(&first).unwrap();
        journal.finish().unwrap();
        let old_output = journal.data.snapshot.output.sha256.clone();
        let old_binding = journal.data.snapshot.bindings["result"].sha256.clone();

        let second = state(&cwd, b"second event output", "second event binding");
        journal.begin_execution(&second).unwrap();
        journal
            .begin_node("handler-2", 0, 1, 1, &cwd, true)
            .unwrap();
        journal.complete_node(&second).unwrap();
        journal.finish().unwrap();

        let current_output = journal.data.snapshot.output.sha256.clone();
        let current_binding = journal.data.snapshot.bindings["result"].sha256.clone();
        assert!(!journal.blobs_directory.join(old_output).exists());
        assert!(!journal.blobs_directory.join(old_binding).exists());
        assert!(journal.blobs_directory.join(current_output).is_file());
        assert!(journal.blobs_directory.join(current_binding).is_file());
        assert_eq!(journal.restored_state().unwrap(), second);
    }

    #[test]
    fn corrupt_journal_is_reported() {
        let (_temp, mut options, cwd) = setup();
        let mut journal = Journal::open(&options, &cwd, "finite", 1024).unwrap();
        journal.begin_node("node", 0, 1, 1, &cwd, true).unwrap();
        journal
            .complete_node(&state(&cwd, b"output", "binding"))
            .unwrap();
        let directory = options.directory.clone();
        drop(journal);

        let journal_path = directory.join("journal.json");
        let mut bytes = fs::read(&journal_path).unwrap();
        bytes[0] ^= 1;
        fs::write(&journal_path, bytes).unwrap();
        options.resume = true;
        assert!(Journal::open(&options, &cwd, "finite", 1024).is_err());
    }

    #[test]
    fn corrupt_blob_is_reported() {
        let (_temp, mut options, cwd) = setup();
        let mut journal = Journal::open(&options, &cwd, "finite", 1024).unwrap();
        journal.begin_node("node", 0, 1, 1, &cwd, true).unwrap();
        journal
            .complete_node(&state(&cwd, b"output", "binding"))
            .unwrap();
        let output_blob = journal.data.snapshot.output.sha256.clone();
        let blob_path = options.directory.join("blobs").join(output_blob);
        drop(journal);

        fs::write(blob_path, b"broken").unwrap();
        options.resume = true;
        assert!(Journal::open(&options, &cwd, "finite", 1024).is_err());
    }

    #[test]
    fn missing_resume_and_oversized_snapshot_are_rejected() {
        let (_temp, mut options, cwd) = setup();
        options.resume = true;
        assert!(Journal::open(&options, &cwd, "finite", 1024).is_err());
        options.resume = false;
        let mut journal = Journal::open(&options, &cwd, "finite", 2).unwrap();
        journal.begin_node("node", 0, 1, 1, &cwd, true).unwrap();
        assert!(journal
            .complete_node(&state(&cwd, b"too long", "x"))
            .is_err());
    }
    #[test]
    fn removing_an_uncertain_tail_requires_explicit_resume_and_retry() {
        let (_temp, mut options, cwd) = setup();
        let mut journal = Journal::open(&options, &cwd, "finite", 1024).unwrap();
        journal.begin_node("effect", 0, 1, 1, &cwd, false).unwrap();
        assert!(journal.discard_removed_tail().is_err());
        journal.fail("cancelled", true).unwrap();
        drop(journal);
        options.resume = true;
        let mut journal = Journal::open(&options, &cwd, "finite", 1024).unwrap();
        assert!(journal.discard_removed_tail().is_err());
        assert!(journal.discard_removed_tail().is_err());
        drop(journal);
        options.retry_uncertain = true;
        let mut journal = Journal::open(&options, &cwd, "finite", 1024).unwrap();
        journal.discard_removed_tail().unwrap();
        journal.finish().unwrap();
        assert!(journal.is_finished());
    }
}

#[cfg_attr(unix, allow(dead_code))]
fn restrict_directory(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .context("restricting checkpoint directory permissions")
    }
    #[cfg(windows)]
    {
        crate::platform::windows::restrict_directory(path)
    }
}
pub(crate) fn restrict_file(file: &File) -> Result<()> {
    #[cfg(unix)]
    {
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .context("restricting checkpoint file permissions")
    }
    #[cfg(windows)]
    {
        crate::platform::windows::restrict_file(file)
    }
}

#[cfg(windows)]
fn sync_directory(directory: &Path) -> Result<()> {
    #[cfg(feature = "failpoints")]
    crate::failpoint::hit("checkpoint.atomic.directory_sync")?;
    // The POSIX fast path in `platform::replace_file` already flushed this
    // directory after the rename; this second flush keeps the Unix ordering
    // (rename, then directory sync) so the OS is asked to persist the publish.
    // The flush is filesystem dependent and a failure is an error: use a local
    // NTFS directory for checkpoints.
    crate::platform::windows::sync_directory(directory).with_context(|| {
        format!(
            "syncing directory {} (directory flushes are filesystem dependent; \
             use a local NTFS directory)",
            directory.display()
        )
    })
}

#[cfg(test)]
mod record_size_and_log_bound_tests {
    use super::*;

    #[test]
    fn process_record_serializes_only_present_fields_and_reads_absent_ones_as_none() {
        let full = ProcessRecord {
            pid: 7,
            process_group: Some(7),
            boot_id: Some("boot-a".to_owned()),
            start_time: Some(99),
            step_id: None,
        };
        let json = serde_json::to_value(&full).unwrap();
        assert_eq!(serde_json::from_value::<ProcessRecord>(json).unwrap(), full);

        let bare = ProcessRecord {
            pid: 8,
            process_group: None,
            boot_id: None,
            start_time: None,
            step_id: None,
        };
        let json = serde_json::to_value(&bare).unwrap();
        assert_eq!(json, serde_json::json!({ "pid": 8 }));
        assert_eq!(serde_json::from_value::<ProcessRecord>(json).unwrap(), bare);
    }

    #[test]
    fn execution_record_u8_arrays_are_sized_in_bytes() {
        let record = Value::Record(BTreeMap::from([
            (
                "output".to_owned(),
                Value::List(vec![Value::Integer(0); 2_200_000]),
            ),
            (
                "output_encoding".to_owned(),
                Value::String("u8_array".to_owned()),
            ),
        ]));
        assert!(value_size(&record) <= 16 * 1024 * 1024);
    }

    #[test]
    fn a_claimed_u8_array_encoding_does_not_hide_larger_items() {
        let record = Value::Record(BTreeMap::from([
            (
                "output".to_owned(),
                Value::List(vec![Value::String("x".repeat(1024)), Value::Integer(7)]),
            ),
            (
                "output_encoding".to_owned(),
                Value::String("u8_array".to_owned()),
            ),
            (
                "stderr".to_owned(),
                Value::List(vec![Value::Integer(1), Value::Integer(2)]),
            ),
        ]));
        let expected = std::mem::size_of::<BTreeMap<String, Value>>()
            + 3 * (std::mem::size_of::<String>() + std::mem::size_of::<Value>())
            + "output".len()
            + 1024
            + 1
            + "output_encoding".len()
            + "u8_array".len()
            + "stderr".len()
            + std::mem::size_of::<Vec<Value>>()
            + 2 * std::mem::size_of::<Value>()
            + 2 * std::mem::size_of::<i64>();
        assert_eq!(value_size(&record), expected);
    }

    #[test]
    fn schema_v3_capture_strings_are_sized_as_raw_bytes() {
        let record = Value::Record(BTreeMap::from([
            ("output".to_owned(), Value::String("hello".to_owned())),
            (
                "output_encoding".to_owned(),
                Value::String("utf8".to_owned()),
            ),
            ("stderr".to_owned(), Value::String("YWJj".to_owned())),
            (
                "stderr_encoding".to_owned(),
                Value::String("base64".to_owned()),
            ),
        ]));
        assert_eq!(
            value_size(&record),
            std::mem::size_of::<BTreeMap<String, Value>>()
                + 4 * (std::mem::size_of::<String>() + std::mem::size_of::<Value>())
                + "output".len()
                + 5
                + "output_encoding".len()
                + "utf8".len()
                + "stderr".len()
                + 3
                + "stderr_encoding".len()
                + "base64".len()
        );
    }

    #[test]
    fn invalid_claimed_base64_is_sized_as_a_regular_string() {
        let record = Value::Record(BTreeMap::from([
            ("output".to_owned(), Value::String("not base64".to_owned())),
            (
                "output_encoding".to_owned(),
                Value::String("base64".to_owned()),
            ),
        ]));
        assert_eq!(
            value_size(&record),
            std::mem::size_of::<BTreeMap<String, Value>>()
                + 2 * (std::mem::size_of::<String>() + std::mem::size_of::<Value>())
                + "output".len()
                + "not base64".len()
                + "output_encoding".len()
                + "base64".len()
        );
    }

    #[test]
    fn container_heavy_binding_exceeds_the_size_limit() {
        let limit = 1024usize;
        let nulls = Value::List(vec![Value::Null; 1024]);
        assert!(value_size(&nulls) > limit);

        let nested = Value::List((0..512).map(|_| Value::Record(BTreeMap::new())).collect());
        assert!(value_size(&nested) > limit);
    }

    #[test]
    fn scalar_only_binding_size_is_unchanged() {
        assert_eq!(value_size(&Value::String("hello".to_owned())), 5);
        assert_eq!(value_size(&Value::Integer(7)), std::mem::size_of::<i64>());
        assert_eq!(value_size(&Value::Bool(true)), 1);
        assert_eq!(value_size(&Value::Null), 0);
    }

    #[test]
    fn bounded_log_reader_rejects_an_unterminated_oversized_line() {
        let mut reader = io::BufReader::new(&b"abcdef"[..]);
        let mut line = Vec::new();
        let error = read_bounded_line(&mut reader, &mut line, 4).unwrap_err();
        assert!(format!("{error:#}").contains("checkpoint log line is too long"));
        assert!(line.len() <= 5);
    }
}

#[cfg(test)]
mod atomic_write_tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn checkpoint_atomic_write_removes_temporary_after_write_error() {
        let temp = tempdir().unwrap();
        let directory = temp.path();
        let target = directory.join("journal.json");
        fs::write(&target, b"previous journal").unwrap();

        let error = atomic_write_with(directory, "journal", "json", b"replacement", |file, _| {
            file.write_all(b"partial journal")?;
            Err(io::Error::other("synthetic checkpoint write failure"))
        })
        .unwrap_err();

        assert!(format!("{error:#}").contains("writing checkpoint temporary"));
        assert_eq!(fs::read(&target).unwrap(), b"previous journal");
        assert_eq!(fs::read_dir(directory).unwrap().count(), 1);
    }

    #[test]
    fn checkpoint_atomic_write_removes_temporary_after_sync_error() {
        let temp = tempdir().unwrap();
        let directory = temp.path();
        let target = directory.join("journal.json");
        fs::write(&target, b"previous journal").unwrap();

        let error = atomic_write_with(
            directory,
            "journal",
            "json",
            b"replacement",
            |file, bytes| {
                file.write_all(bytes)?;
                Err(io::Error::other("synthetic checkpoint sync failure"))
            },
        )
        .unwrap_err();

        assert!(format!("{error:#}").contains("writing checkpoint temporary"));
        assert_eq!(fs::read(&target).unwrap(), b"previous journal");
        assert_eq!(fs::read_dir(directory).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn checkpoint_atomic_target_stays_in_pinned_directory_after_parent_swap() {
        let temp = tempdir().unwrap();
        let parent = temp.path().join("parent");
        let directory = parent.join("checkpoint");
        fs::create_dir_all(&directory).unwrap();
        let displaced = temp.path().join("displaced-parent");

        atomic_write_with(
            &directory,
            "journal",
            "json",
            b"pinned journal",
            |file, bytes| {
                file.write_all(bytes)?;
                fs::rename(&parent, &displaced)?;
                fs::create_dir_all(&directory)?;
                sync_file(file)
            },
        )
        .unwrap();

        assert_eq!(
            fs::read(displaced.join("checkpoint/journal.json")).unwrap(),
            b"pinned journal"
        );
        assert!(!directory.join("journal.json").exists());
    }

    #[cfg(unix)]
    #[test]
    fn checkpoint_durable_sync_helpers_succeed_for_files_and_directories() {
        let temp = tempdir().unwrap();
        let file_path = temp.path().join("state.bin");
        fs::write(&file_path, b"data").unwrap();
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&file_path)
            .unwrap();
        let dir_handle = File::open(temp.path()).unwrap();

        sync_file_data(&file).unwrap();
        sync_file(&file).unwrap();
        sync_directory_handle(&dir_handle).unwrap();
        sync_directory(temp.path()).unwrap();
    }
}

#[cfg(test)]
mod output_marker_tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn service_output_marker_survives_reopen_and_clears_on_finish() {
        let temp = tempdir().unwrap();
        let program_path = temp.path().join("flow.txt");
        fs::write(&program_path, "workflow").unwrap();
        let cwd = temp.path().join("work");
        fs::create_dir(&cwd).unwrap();
        let mut options = CheckpointOptions {
            directory: temp.path().join("checkpoint"),
            program_path,
            resume: false,
            retry_uncertain: false,
        };
        let mut journal =
            Journal::open_with_inputs(&options, &cwd, "service:trigger-hash", 1024, None).unwrap();
        journal
            .begin_execution_parts(
                &cwd,
                b"event\n",
                [("result", &Value::String("event\n".to_owned()))],
            )
            .unwrap();
        assert!(!journal.emitted_matches(b"handled\n"));
        journal.record_emitted(b"handled\n").unwrap();
        assert!(journal.emitted_matches(b"handled\n"));
        assert!(!journal.emitted_matches(b"other\n"));
        drop(journal);

        options.resume = true;
        let mut journal =
            Journal::open_with_inputs(&options, &cwd, "service:trigger-hash", 1024, None).unwrap();
        assert!(journal.has_pending());
        assert!(journal.emitted_matches(b"handled\n"));
        journal.finish().unwrap();
        assert!(!journal.emitted_matches(b"handled\n"));
        drop(journal);

        let journal =
            Journal::open_with_inputs(&options, &cwd, "service:trigger-hash", 1024, None).unwrap();
        assert!(journal.is_finished());
        assert!(!journal.emitted_matches(b"handled\n"));
    }

    fn service_options(temp: &tempfile::TempDir) -> (CheckpointOptions, std::path::PathBuf) {
        let program_path = temp.path().join("flow.txt");
        fs::write(&program_path, "workflow").unwrap();
        let cwd = temp.path().join("work");
        fs::create_dir(&cwd).unwrap();
        (
            CheckpointOptions {
                directory: temp.path().join("checkpoint"),
                program_path,
                resume: false,
                retry_uncertain: false,
            },
            cwd,
        )
    }

    #[test]
    fn legacy_journal_without_pending_emission_deserializes_cleanly() {
        let temp = tempdir().unwrap();
        let (mut options, cwd) = service_options(&temp);
        let mut journal =
            Journal::open_with_inputs(&options, &cwd, "service:trigger-hash", 1024, None).unwrap();
        journal
            .begin_execution_parts(
                &cwd,
                b"event\n",
                [("result", &Value::String("event\n".to_owned()))],
            )
            .unwrap();
        drop(journal);

        let raw = fs::read_to_string(options.directory.join("journal.json")).unwrap();
        assert!(!raw.contains("pending_emission"));
        let envelope: JournalEnvelope = serde_json::from_str(&raw).unwrap();
        let wire: JournalDiskWire = serde_json::from_str(envelope.data.get()).unwrap();
        assert!(wire.pending_emission.is_none());

        options.resume = true;
        let journal =
            Journal::open_with_inputs(&options, &cwd, "service:trigger-hash", 1024, None).unwrap();
        assert!(journal.pending_emission().is_none());
        assert!(!journal.has_pending_emission());
    }

    #[test]
    fn pending_emission_survives_crash_before_delivery_and_recovers_bytes() {
        let temp = tempdir().unwrap();
        let (mut options, cwd) = service_options(&temp);
        let payload = b"delivered-record\n";
        let mut journal =
            Journal::open_with_inputs(&options, &cwd, "service:trigger-hash", 1024, None).unwrap();
        journal.set_listener_stream_offset(12);
        journal
            .begin_listener_event_parts(
                &cwd,
                b"event\n",
                [("line", &Value::String("event\n".to_owned()))],
            )
            .unwrap();
        journal.record_pending_emission(payload).unwrap();
        // Idempotent re-recording of identical payload succeeds.
        journal.record_pending_emission(payload).unwrap();
        // Cannot start another handler or finish while output is pending delivery.
        assert!(journal.finish().is_err());
        assert!(journal
            .begin_execution_parts(&cwd, b"next\n", std::iter::empty())
            .is_err());
        drop(journal);

        // Inspect on-disk journal JSON directly.
        let raw = fs::read_to_string(options.directory.join("journal.json")).unwrap();
        let json: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            json["data"]["pending_emission"]["state"],
            "pending_delivery"
        );
        assert_eq!(
            json["data"]["pending_emission"]["sha256"],
            hex_digest(payload)
        );
        assert_eq!(json["data"]["pending_emission"]["length"], payload.len());
        assert_eq!(json["data"]["pending_emission"]["sequence"], 1);
        assert!(json["data"]["emitted_sha256"].is_null());

        // Simulate reopen/resume after crash between commit and emit.
        options.resume = true;
        let journal =
            Journal::open_with_inputs(&options, &cwd, "service:trigger-hash", 1024, None).unwrap();
        assert!(journal.has_pending());
        assert!(journal.has_pending_emission());
        assert!(journal.pending_emission_matches(payload));
        let pending = journal.pending_emission().unwrap();
        assert_eq!(pending.state, EmissionDeliveryState::PendingDelivery);
        assert_eq!(pending.sequence, Some(1));
        assert_eq!(journal.pending_emission_bytes().unwrap().unwrap(), payload);
    }

    #[test]
    fn mark_emission_delivered_clears_pending_and_records_sha256_atomically() {
        let temp = tempdir().unwrap();
        let (mut options, cwd) = service_options(&temp);
        let payload = b"atomic-out\n";
        let mut journal =
            Journal::open_with_inputs(&options, &cwd, "service:trigger-hash", 1024, None).unwrap();
        journal
            .begin_execution_parts(&cwd, b"event\n", std::iter::empty())
            .unwrap();
        journal.record_pending_emission(payload).unwrap();

        // Mismatched delivery is rejected without clearing pending_emission.
        assert!(journal.mark_emission_delivered(b"wrong\n").is_err());
        assert!(journal.pending_emission_matches(payload));
        assert!(!journal.emitted_matches(payload));

        // Matching delivery atomically clears pending_emission and records emitted_sha256.
        journal.mark_emission_delivered(payload).unwrap();
        assert!(journal.pending_emission().is_none());
        assert!(!journal.has_pending_emission());
        assert!(journal.emitted_matches(payload));
        // Duplicate emission after delivery is prevented.
        assert!(journal.record_pending_emission(payload).is_err());
        drop(journal);

        let raw = fs::read_to_string(options.directory.join("journal.json")).unwrap();
        let json: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert!(json["data"]["pending_emission"].is_null());
        assert_eq!(json["data"]["emitted_sha256"], hex_digest(payload));

        options.resume = true;
        let mut journal =
            Journal::open_with_inputs(&options, &cwd, "service:trigger-hash", 1024, None).unwrap();
        assert!(journal.pending_emission().is_none());
        assert!(journal.emitted_matches(payload));
        assert!(journal.record_pending_emission(payload).is_err());
        journal.finish().unwrap();
        assert!(journal.is_finished());
        assert!(!journal.emitted_matches(payload));
    }

    #[test]
    fn failed_mark_emission_delivered_rolls_back_both_fields() {
        let temp = tempdir().unwrap();
        let (options, cwd) = service_options(&temp);
        let payload = b"rollback-out\n";
        let mut journal =
            Journal::open_with_inputs(&options, &cwd, "service:trigger-hash", 1024, None).unwrap();
        journal
            .begin_execution_parts(&cwd, b"event\n", std::iter::empty())
            .unwrap();
        journal.record_pending_emission(payload).unwrap();

        let journal_path = options.directory.join("journal.json");
        let backup_path = temp.path().join("journal.bak");
        fs::rename(&journal_path, &backup_path).unwrap();
        fs::create_dir(&journal_path).unwrap();

        let error = journal.mark_emission_delivered(payload).unwrap_err();
        assert!(error.to_string().contains("checkpoint") || !error.to_string().is_empty());
        assert!(journal.pending_emission_matches(payload));
        assert!(!journal.emitted_matches(payload));

        fs::remove_dir(&journal_path).unwrap();
        fs::rename(&backup_path, &journal_path).unwrap();
    }

    #[test]
    fn pending_emission_rejects_finite_mode_and_in_flight_node() {
        let temp = tempdir().unwrap();
        let (options, cwd) = service_options(&temp);
        let mut finite = Journal::open_with_inputs(&options, &cwd, "finite", 1024, None).unwrap();
        assert!(finite.record_pending_emission(b"x\n").is_err());
        drop(finite);

        let temp2 = tempdir().unwrap();
        let (options2, cwd2) = service_options(&temp2);
        let mut service =
            Journal::open_with_inputs(&options2, &cwd2, "service:trigger-hash", 1024, None)
                .unwrap();
        service
            .begin_execution_parts(&cwd2, b"e\n", std::iter::empty())
            .unwrap();
        service.begin_node("fp", 0, 1, 1, &cwd2, true).unwrap();
        assert!(service.record_pending_emission(b"x\n").is_err());
    }
}

#[cfg(test)]
mod temporary_name_tests {
    use super::checkpoint_temporary_name;
    use std::ffi::OsStr;

    #[test]
    fn resolutions_rewrite_temporaries_are_recognised() {
        // `consume_retry_resolution` rewrites resolutions.jsonl through the atomic writer;
        // a crash must leave a file the sweep recognises, not one that blocks recovery.
        for name in [
            ".journal-41-7.tmp",
            ".completed.jsonl-41-7.tmp",
            ".resolutions.jsonl-41-7.tmp",
        ] {
            assert!(checkpoint_temporary_name(OsStr::new(name), false), "{name}");
        }
        for name in [
            ".resolutions.jsonl-41.tmp",
            ".resolutions.jsonl-x-7.tmp",
            ".other.jsonl-41-7.tmp",
            "resolutions.jsonl",
        ] {
            assert!(
                !checkpoint_temporary_name(OsStr::new(name), false),
                "{name}"
            );
        }
    }
}

#[cfg(all(test, feature = "records"))]
mod lineage_digest_tests {
    use super::{lineage_digest_of, CheckpointOptions, EncodedPath, Identity, Journal};
    use std::fs;
    use std::path::PathBuf;
    use tempfile::tempdir;

    fn setup() -> (tempfile::TempDir, CheckpointOptions, PathBuf) {
        let temp = tempdir().unwrap();
        let program_path = temp.path().join("flow.txt");
        fs::write(&program_path, "workflow").unwrap();
        let initial_cwd = temp.path().join("work");
        fs::create_dir(&initial_cwd).unwrap();
        let options = CheckpointOptions {
            directory: temp.path().join("checkpoint"),
            program_path,
            resume: false,
            retry_uncertain: false,
        };
        (temp, options, initial_cwd)
    }

    fn signatures(keyed: &str, legacy: &str) -> Option<super::super::InputSignatures> {
        Some(super::super::InputSignatures {
            keyed: keyed.to_owned(),
            legacy: legacy.to_owned(),
        })
    }

    #[test]
    fn lineage_digest_survives_resume_and_separates_inputs_and_programs() {
        let (temp, mut options, cwd) = setup();
        let journal = Journal::open_with_inputs(
            &options,
            &cwd,
            "finite",
            1024,
            signatures("inputs-v2:keyed-now", "inputs-v1:unkeyed-then"),
        )
        .unwrap();
        let digest = journal.lineage_digest().unwrap();
        assert_eq!(digest.len(), 64);
        drop(journal);

        // A resume of the same checkpoint reads the same identity, so the digest is equal.
        options.resume = true;
        let resumed = Journal::open_with_inputs(
            &options,
            &cwd,
            "finite",
            1024,
            signatures("inputs-v2:keyed-now", "inputs-v1:unkeyed-then"),
        )
        .unwrap();
        assert_eq!(resumed.lineage_digest().unwrap(), digest);
        drop(resumed);

        // The same program with other keyed inputs is another lineage.
        let other_inputs = CheckpointOptions {
            directory: temp.path().join("other-inputs"),
            resume: false,
            ..options.clone()
        };
        let journal = Journal::open_with_inputs(
            &other_inputs,
            &cwd,
            "finite",
            1024,
            signatures("inputs-v2:changed", "inputs-v1:changed"),
        )
        .unwrap();
        assert_ne!(journal.lineage_digest().unwrap(), digest);
        drop(journal);

        // Another program path is another lineage, with the same inputs.
        let other_program_path = temp.path().join("other.program");
        fs::write(&other_program_path, "workflow").unwrap();
        let other_program = CheckpointOptions {
            directory: temp.path().join("other-program"),
            program_path: other_program_path,
            resume: false,
            ..options.clone()
        };
        let journal = Journal::open_with_inputs(
            &other_program,
            &cwd,
            "finite",
            1024,
            signatures("inputs-v2:keyed-now", "inputs-v1:unkeyed-then"),
        )
        .unwrap();
        assert_ne!(journal.lineage_digest().unwrap(), digest);
        drop(journal);

        // An identity that holds only the unkeyed digest never yields a lineage digest.
        let legacy = Identity {
            input_signature: Some("inputs-v1:unkeyed-then".to_owned()),
            keyed_inputs: false,
            program_path: EncodedPath::from_path(&options.program_path),
            initial_cwd: EncodedPath::from_path(&cwd),
            mode: "finite".to_owned(),
        };
        assert!(lineage_digest_of(&legacy).is_err());
    }
}

#[cfg(all(test, windows))]
mod windows_fresh_initialization_tests {
    use super::*;
    use tempfile::tempdir;

    fn setup() -> (tempfile::TempDir, CheckpointOptions, PathBuf) {
        let temp = tempdir().unwrap();
        let program_path = temp.path().join("flow.txt");
        fs::write(&program_path, "workflow").unwrap();
        let initial_cwd = temp.path().join("work");
        fs::create_dir(&initial_cwd).unwrap();
        let options = CheckpointOptions {
            directory: temp.path().join("checkpoint"),
            program_path,
            resume: false,
            retry_uncertain: false,
        };
        (temp, options, initial_cwd)
    }

    #[test]
    fn fresh_open_retries_after_interruption_before_journal_publish() {
        let (_temp, options, cwd) = setup();
        // Interrupted right after the private blobs directory was created.
        fs::create_dir_all(options.directory.join("blobs")).unwrap();
        let journal = Journal::open_with_inputs(&options, &cwd, "finite", 1024, None).unwrap();
        drop(journal);
        assert!(options.directory.join("journal.json").is_file());
        assert!(options
            .directory
            .join("blobs")
            .join(hex_digest(b""))
            .is_file());
    }

    #[test]
    fn fresh_open_recovers_interrupted_initialization_with_temporaries_under_lock() {
        let (_temp, options, cwd) = setup();
        fs::create_dir_all(options.directory.join("blobs")).unwrap();
        let initial_blob = options.directory.join("blobs").join(hex_digest(b""));
        fs::write(&initial_blob, b"").unwrap();
        let stale_journal = options.directory.join(".journal-123-7.tmp");
        let stale_blob = options
            .directory
            .join("blobs")
            .join(format!(".{}-123-8.tmp", "a".repeat(64)));
        fs::write(&stale_journal, b"incomplete").unwrap();
        fs::write(&stale_blob, b"incomplete").unwrap();
        let held = lock_directory(&options.directory).unwrap();
        assert!(Journal::open_with_inputs(&options, &cwd, "finite", 1024, None).is_err());
        assert!(stale_journal.exists());
        assert!(stale_blob.exists());
        drop(held);
        let journal = Journal::open_with_inputs(&options, &cwd, "finite", 1024, None).unwrap();
        assert!(!stale_journal.exists());
        assert!(!stale_blob.exists());
        assert!(initial_blob.is_file());
        assert!(options.directory.join("journal.json").is_file());
        drop(journal);
    }

    #[test]
    fn fresh_open_does_not_clean_in_unrelated_nonempty_directory_on_windows() {
        let (_temp, options, cwd) = setup();
        fs::create_dir(&options.directory).unwrap();
        let stale = options.directory.join(".journal-123-7.tmp");
        let unrelated = options.directory.join("keep.txt");
        fs::write(&stale, b"keep too").unwrap();
        fs::write(&unrelated, b"keep").unwrap();
        assert!(Journal::open_with_inputs(&options, &cwd, "finite", 1024, None).is_err());
        assert_eq!(fs::read(stale).unwrap(), b"keep too");
        assert_eq!(fs::read(unrelated).unwrap(), b"keep");
        assert!(!options.directory.join("lock").exists());
    }

    #[test]
    fn fresh_open_refuses_unrelated_file_inside_blobs_on_windows() {
        let (_temp, options, cwd) = setup();
        fs::create_dir_all(options.directory.join("blobs")).unwrap();
        let unrelated = options.directory.join("blobs").join("notes.txt");
        fs::write(&unrelated, b"keep").unwrap();
        assert!(Journal::open_with_inputs(&options, &cwd, "finite", 1024, None).is_err());
        assert_eq!(fs::read(unrelated).unwrap(), b"keep");
        assert!(!options.directory.join("journal.json").exists());
    }
}
