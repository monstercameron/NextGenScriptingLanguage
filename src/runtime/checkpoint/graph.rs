//! The graph journal (mode `graph`, journal versions 5 and 6). It keeps the
//! completed nodes of a finite applet graph and the set of nodes in flight.
//!
//! `journal.json` names the committed prefix of `graph.jsonl` by its line count and
//! chain digest, and lists the in-flight nodes. A node enters that list before its
//! first applet invocation, and leaves it only when its record is committed. A record
//! line past the committed prefix is ignored on open, and the next append truncates it.

use super::{
    hex_digest, lock_directory, open_regular, restrict_file, serialized_digest, write_envelope,
    JournalEnvelope, JOURNAL_VERSION, STEP_ID_JOURNAL_VERSION,
};
#[cfg(not(unix))]
use super::{real_directory, sync_directory};
use crate::graph::{
    CompletedNode, GraphCheckpointState, GraphCheckpointStore, InterruptedNode,
    PersistentNodeCheckpoint, MAX_PERSISTENT_CURSOR_BYTES,
};
use crate::security::SensitivitySet;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

/// The `kind` every graph journal body carries. Program readers refuse it.
#[cfg(not(unix))]
use super::restrict_directory;
use super::{is_graph_body, GRAPH_KIND};
const GRAPH_LOG: &str = "graph.jsonl";
const GRAPH_CHAIN_START: &str = "execute-graph-completed-log/v5";
const MAX_JOURNAL_BYTES: usize = 16 * 1024 * 1024;
/// The largest encoded completion record a graph journal accepts for one node.
/// Shared with `crate::graph::checkpoint` and `crate::graph::transport` so held
/// outputs are charged against the exact limit enforced here and on read back.
pub(crate) const MAX_RECORD_BYTES: usize = super::MAX_CHECKPOINT_LOG_LINE;

/// Checks that a completed node's payloads may be written. It receives the union of
/// their sensitivity labels and applies the same persistence policy as a program
/// checkpoint. Payloads are written only after it accepts.
pub(crate) type PersistenceAuthorizer = Arc<dyn Fn(&SensitivitySet) -> Result<()> + Send + Sync>;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct GraphJournalDisk {
    version: u32,
    kind: String,
    identity: String,
    completed_count: usize,
    completed_chain: String,
    in_flight: Vec<InterruptedNode>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    persistent: BTreeMap<String, PersistentNodeCheckpoint>,
}

struct GraphState {
    identity: String,
    completed: Vec<CompletedNode>,
    /// Chain digest over the committed lines of `graph.jsonl`.
    chain: String,
    /// Bytes of `graph.jsonl` covered by the chain.
    bytes: u64,
    in_flight: Vec<InterruptedNode>,
    /// Bounded O(1)-per-node checkpoint state for persistent nodes (#546).
    persistent: BTreeMap<String, PersistentNodeCheckpoint>,
}

/// Collects serialized JSON up to `limit` bytes, aborting at the first write
/// that would exceed it so an oversized record is never buffered in full.
struct BoundedBuffer {
    bytes: Vec<u8>,
    limit: usize,
    exceeded: bool,
}

impl Write for BoundedBuffer {
    fn write(&mut self, chunk: &[u8]) -> io::Result<usize> {
        let Some(new_len) = self.bytes.len().checked_add(chunk.len()) else {
            self.exceeded = true;
            return Err(io::Error::other("checkpoint record limit exceeded"));
        };
        if new_len > self.limit {
            self.exceeded = true;
            return Err(io::Error::other("checkpoint record limit exceeded"));
        }
        self.bytes.extend_from_slice(chunk);
        Ok(chunk.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// An open graph journal. It holds the directory lock for its whole life.
pub(crate) struct GraphJournal {
    directory: PathBuf,
    #[cfg(unix)]
    directory_handle: File,
    authorize: PersistenceAuthorizer,
    state: Mutex<GraphState>,
    _lock: super::DirectoryLock,
}

/// Open the graph journal in `directory`. `identity` names the graph, its inputs and
/// its working directory, and a resume must match it. With `resume` false the
/// journal must not exist yet, and a fresh one is created.
pub(crate) fn open_graph_journal(
    directory: &Path,
    resume: bool,
    identity: &str,
    authorize: PersistenceAuthorizer,
) -> Result<GraphJournal> {
    let requested: PathBuf = directory.components().collect();
    #[cfg(unix)]
    let (directory_handle, existed) = {
        let Some((handle, created)) =
            super::open_or_create_directory_tree(&requested, "checkpoint", !resume, 0o700)?
        else {
            bail!("checkpoint directory does not exist for resume");
        };
        (handle, !created)
    };
    #[cfg(windows)]
    let existed = fs::symlink_metadata(&requested).is_ok();
    #[cfg(windows)]
    let original = real_directory(&requested, "checkpoint", !resume)?;
    if !resume && existed {
        super::refuse_nonempty_fresh_directory(&requested)?;
    }
    let directory = fs::canonicalize(&requested)
        .with_context(|| format!("resolving checkpoint directory {}", requested.display()))?;
    #[cfg(unix)]
    {
        let resolved = fs::metadata(&directory)?;
        let pinned = directory_handle.metadata()?;
        if !resolved.is_dir() || resolved.dev() != pinned.dev() || resolved.ino() != pinned.ino() {
            bail!("checkpoint directory changed while resolving its path");
        }
    }
    #[cfg(windows)]
    let resolved = real_directory(&directory, "checkpoint", false)?;
    #[cfg(windows)]
    let _ = (original, resolved);
    if resume {
        #[cfg(unix)]
        let root_metadata = directory_handle.metadata()?;
        #[cfg(windows)]
        let root_metadata =
            fs::symlink_metadata(&directory).context("inspecting checkpoint root permissions")?;
        crate::security::verify_private_checkpoint_directory(
            &directory,
            &root_metadata,
            #[cfg(unix)]
            &directory_handle,
        )?;
    }
    // Same rule as program checkpoints: a created or empty fresh directory is made
    // private; a resumed one keeps its permissions; a non-empty one was refused.
    if !resume || !existed {
        #[cfg(unix)]
        directory_handle.set_permissions(fs::Permissions::from_mode(0o700))?;
        #[cfg(not(unix))]
        restrict_directory(&directory)?;
    }
    #[cfg(not(unix))]
    if !resume && !existed {
        if let Some(parent) = directory.parent() {
            sync_directory(parent)?;
        }
    }
    let lock = lock_directory(
        &directory,
        #[cfg(unix)]
        &directory_handle,
    )?;
    let journal_path = directory.join("journal.json");
    if resume {
        #[cfg(unix)]
        let disk = read_disk_at(&directory_handle, &journal_path)?;
        #[cfg(not(unix))]
        let disk = read_disk(&journal_path)?;
        if disk.identity != identity {
            bail!("graph checkpoint belongs to a different graph, directory, or inputs");
        }
        #[cfg(unix)]
        let (completed, log) = read_log_at(
            &directory_handle,
            disk.completed_count,
            &disk.completed_chain,
        )?;
        #[cfg(not(unix))]
        let (completed, log) = read_log(&directory, disk.completed_count, &disk.completed_chain)?;
        return Ok(GraphJournal {
            directory,
            #[cfg(unix)]
            directory_handle,
            authorize,
            state: Mutex::new(GraphState {
                identity: identity.to_owned(),
                completed,
                chain: log.chain,
                bytes: log.bytes,
                in_flight: disk.in_flight,
                persistent: disk.persistent,
            }),
            _lock: lock,
        });
    }
    #[cfg(unix)]
    if super::checkpoint_child_exists(&directory_handle, "journal.json")? {
        bail!("checkpoint already exists; use resume explicitly");
    }
    #[cfg(not(unix))]
    if fs::symlink_metadata(&journal_path).is_ok() {
        bail!("checkpoint already exists; use resume explicitly");
    }
    let journal = GraphJournal {
        directory,
        #[cfg(unix)]
        directory_handle,
        authorize,
        state: Mutex::new(GraphState {
            identity: identity.to_owned(),
            completed: Vec::new(),
            chain: chain_start(),
            bytes: 0,
            in_flight: Vec::new(),
            persistent: BTreeMap::new(),
        }),
        _lock: lock,
    };
    {
        let state = journal.locked();
        write_disk(
            &journal.directory,
            #[cfg(unix)]
            &journal.directory_handle,
            &journal.disk(&state, state.in_flight.clone(), state.persistent.clone()),
        )?;
    }
    Ok(journal)
}

/// Open a graph checkpoint as the store that `run_checkpointed` records into.
pub(crate) fn open_graph_checkpoint(
    directory: &Path,
    resume: bool,
    identity: &str,
    authorize: PersistenceAuthorizer,
) -> Result<Arc<dyn GraphCheckpointStore>> {
    Ok(Arc::new(open_graph_journal(
        directory, resume, identity, authorize,
    )?))
}

impl GraphJournal {
    fn locked(&self) -> MutexGuard<'_, GraphState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn disk(
        &self,
        state: &GraphState,
        in_flight: Vec<InterruptedNode>,
        persistent: BTreeMap<String, PersistentNodeCheckpoint>,
    ) -> GraphJournalDisk {
        GraphJournalDisk {
            version: JOURNAL_VERSION,
            kind: GRAPH_KIND.to_owned(),
            identity: state.identity.clone(),
            completed_count: state.completed.len(),
            completed_chain: state.chain.clone(),
            in_flight,
            persistent,
        }
    }
}

impl GraphCheckpointStore for GraphJournal {
    fn load(&self) -> Result<GraphCheckpointState> {
        let state = self.locked();
        Ok(GraphCheckpointState {
            completed: state.completed.clone(),
            interrupted: state.in_flight.clone(),
            persistent: state.persistent.clone(),
        })
    }

    fn begin(&self, node: &str, fingerprint: &str, retry_safe: bool) -> Result<()> {
        let mut state = self.locked();
        let mut in_flight: Vec<InterruptedNode> = state
            .in_flight
            .iter()
            .filter(|entry| entry.node != node)
            .cloned()
            .collect();
        in_flight.push(InterruptedNode {
            node: node.to_owned(),
            fingerprint: fingerprint.to_owned(),
            retry_safe,
        });
        // Durable before the node's first effect, so an interruption after this point
        // leaves the node in flight.
        write_disk(
            &self.directory,
            #[cfg(unix)]
            &self.directory_handle,
            &self.disk(&state, in_flight.clone(), state.persistent.clone()),
        )?;
        state.in_flight = in_flight;
        Ok(())
    }

    fn complete(&self, record: CompletedNode) -> Result<()> {
        let floor = SensitivitySet::from_labels(
            record
                .outputs
                .iter()
                .flat_map(|output| output.sensitivity.iter()),
        );
        (self.authorize)(&floor)?;
        let mut writer = BoundedBuffer {
            bytes: Vec::new(),
            limit: MAX_RECORD_BYTES,
            exceeded: false,
        };
        if let Err(error) = serde_json::to_writer(&mut writer, &record) {
            if writer.exceeded {
                bail!(
                    "completed graph node {:?} exceeds the 16 MiB record limit",
                    record.node
                );
            }
            return Err(error).context("encoding graph completed node");
        }
        let line = writer.bytes;
        let mut state = self.locked();
        let chain = chain_step(&state.chain, &line);
        let bytes = state.bytes + line.len() as u64 + 1;
        // The line is durable before the journal names it, and a crash in between leaves
        // the node in flight, so it is rerun.
        append_line(
            &self.directory,
            #[cfg(unix)]
            &self.directory_handle,
            state.bytes,
            &line,
        )?;
        let in_flight: Vec<InterruptedNode> = state
            .in_flight
            .iter()
            .filter(|entry| entry.node != record.node)
            .cloned()
            .collect();
        let disk = GraphJournalDisk {
            version: JOURNAL_VERSION,
            kind: GRAPH_KIND.to_owned(),
            identity: state.identity.clone(),
            completed_count: state.completed.len() + 1,
            completed_chain: chain.clone(),
            in_flight: in_flight.clone(),
            persistent: state.persistent.clone(),
        };
        write_disk(
            &self.directory,
            #[cfg(unix)]
            &self.directory_handle,
            &disk,
        )?;
        state.completed.push(record);
        state.chain = chain;
        state.bytes = bytes;
        state.in_flight = in_flight;
        Ok(())
    }

    fn record_persistent(&self, checkpoint: PersistentNodeCheckpoint) -> Result<()> {
        if let Some(cursor) = checkpoint.last_cursor.as_deref() {
            if cursor.len() > MAX_PERSISTENT_CURSOR_BYTES {
                bail!(
                    "persistent checkpoint cursor for node {:?} exceeds {MAX_PERSISTENT_CURSOR_BYTES} bytes",
                    checkpoint.node_id
                );
            }
        }
        let mut state = self.locked();
        let mut persistent = state.persistent.clone();
        persistent.insert(checkpoint.node_id.clone(), checkpoint);
        write_disk(
            &self.directory,
            #[cfg(unix)]
            &self.directory_handle,
            &self.disk(&state, state.in_flight.clone(), persistent.clone()),
        )?;
        state.persistent = persistent;
        Ok(())
    }
}

/// Read and verify the journal file: its checksum, its kind, and its version.
/// Fuzz entry: decode a graph checkpoint journal file and discard the parsed data.
#[cfg(feature = "fuzzing")]
pub(crate) fn fuzz_read_disk(path: &Path) -> Result<()> {
    read_disk(path).map(|_| ())
}

#[cfg_attr(unix, allow(dead_code))]
fn read_disk(path: &Path) -> Result<GraphJournalDisk> {
    let file = super::open_journal_for_read(path).context("graph checkpoint journal is missing")?;
    restrict_file(&file)?;
    let mut bytes = Vec::new();
    file.take(MAX_JOURNAL_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_JOURNAL_BYTES {
        bail!("checkpoint journal is too large");
    }
    let envelope: JournalEnvelope =
        serde_json::from_slice(&bytes).context("checkpoint journal is malformed or corrupt")?;
    let body = envelope.data.get();
    if !is_graph_body(body) {
        bail!("this checkpoint holds a program run, not a graph run");
    }
    let disk: GraphJournalDisk =
        serde_json::from_str(body).context("checkpoint journal is malformed or corrupt")?;
    // Version 6 changed only the program journal's in-flight marker; graph
    // bodies are identical, so both read.
    if disk.version != JOURNAL_VERSION && disk.version != STEP_ID_JOURNAL_VERSION {
        bail!("unsupported graph checkpoint version {}", disk.version);
    }
    if serialized_digest(&disk)? != envelope.checksum {
        bail!("checkpoint journal checksum mismatch");
    }
    Ok(disk)
}

#[cfg(unix)]
fn read_disk_at(directory: &File, path: &Path) -> Result<GraphJournalDisk> {
    let name = path
        .file_name()
        .context("graph checkpoint journal has no file name")?;
    let file = super::open_journal_for_read_at(directory, name)
        .context("graph checkpoint journal is missing")?;
    read_disk_file(file)
}

#[cfg(unix)]
fn read_disk_file(file: File) -> Result<GraphJournalDisk> {
    restrict_file(&file)?;
    let mut bytes = Vec::new();
    file.take(MAX_JOURNAL_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_JOURNAL_BYTES {
        bail!("checkpoint journal is too large");
    }
    let envelope: JournalEnvelope =
        serde_json::from_slice(&bytes).context("checkpoint journal is malformed or corrupt")?;
    let body = envelope.data.get();
    if !is_graph_body(body) {
        bail!("this checkpoint holds a program run, not a graph run");
    }
    let disk: GraphJournalDisk =
        serde_json::from_str(body).context("checkpoint journal is malformed or corrupt")?;
    // Version 6 changed only the program journal's in-flight marker; graph
    // bodies are identical, so both read.
    if disk.version != JOURNAL_VERSION && disk.version != STEP_ID_JOURNAL_VERSION {
        bail!("unsupported graph checkpoint version {}", disk.version);
    }
    if serialized_digest(&disk)? != envelope.checksum {
        bail!("checkpoint journal checksum mismatch");
    }
    Ok(disk)
}

/// Write the journal atomically, with a checksum over its body.
fn write_disk(directory: &Path, #[cfg(unix)] pinned: &File, disk: &GraphJournalDisk) -> Result<()> {
    #[cfg(unix)]
    return write_envelope(
        directory,
        pinned,
        disk,
        "graph checkpoint journal",
        "checkpoint.graph.journal.write",
        None,
    );
    #[cfg(not(unix))]
    write_envelope(
        directory,
        disk,
        "graph checkpoint journal",
        "checkpoint.graph.journal.write",
        None,
    )
}

struct GraphLog {
    chain: String,
    bytes: u64,
}

fn chain_start() -> String {
    hex_digest(GRAPH_CHAIN_START.as_bytes())
}

/// Each line extends the chain with its own bytes.
fn chain_step(previous: &str, line: &[u8]) -> String {
    hex_digest(format!("{previous}\n{}", hex_digest(line)).as_bytes())
}

/// Read the committed prefix of `graph.jsonl`. Lines past `count` are uncommitted and
/// ignored. The prefix must match the journal's chain exactly.
#[cfg_attr(unix, allow(dead_code))]
fn read_log(
    directory: &Path,
    count: usize,
    expected_chain: &str,
) -> Result<(Vec<CompletedNode>, GraphLog)> {
    if count == 0 {
        if expected_chain != chain_start() {
            bail!("graph completed log checksum mismatch");
        }
        return Ok((
            Vec::new(),
            GraphLog {
                chain: chain_start(),
                bytes: 0,
            },
        ));
    }
    let file = open_regular(&directory.join(GRAPH_LOG), "graph completed log", false)
        .context("graph completed log is missing")?;
    read_log_file(file, count, expected_chain)
}

fn read_log_file(
    file: File,
    count: usize,
    expected_chain: &str,
) -> Result<(Vec<CompletedNode>, GraphLog)> {
    let mut reader = io::BufReader::new(file);
    let mut nodes = Vec::with_capacity(count.min(4096));
    let mut chain = chain_start();
    let mut bytes = 0u64;
    let mut line = Vec::new();
    for _ in 0..count {
        line.clear();
        if super::read_bounded_line(&mut reader, &mut line, MAX_RECORD_BYTES).map_err(|error| {
            anyhow::anyhow!("graph completed log line is too long or unreadable: {error}")
        })? == 0
            || line.last() != Some(&b'\n')
        {
            bail!("graph completed log is shorter than its journal records");
        }
        line.pop();
        chain = chain_step(&chain, &line);
        let node: CompletedNode =
            serde_json::from_slice(&line).context("graph completed log is malformed or corrupt")?;
        nodes.push(node);
        bytes += line.len() as u64 + 1;
    }
    if chain != expected_chain {
        bail!("graph completed log checksum mismatch");
    }
    Ok((nodes, GraphLog { chain, bytes }))
}

#[cfg(unix)]
fn read_log_at(
    directory: &File,
    count: usize,
    expected_chain: &str,
) -> Result<(Vec<CompletedNode>, GraphLog)> {
    if count == 0 {
        if expected_chain != chain_start() {
            bail!("graph completed log checksum mismatch");
        }
        return Ok((
            Vec::new(),
            GraphLog {
                chain: chain_start(),
                bytes: 0,
            },
        ));
    }
    let file = super::open_regular_at(directory, GRAPH_LOG, "graph completed log", false)
        .context("graph completed log is missing")?;
    read_log_file(file, count, expected_chain)
}

/// Append one committed line, first dropping any uncommitted tail beyond the chain.
fn append_line(
    directory: &Path,
    #[cfg(unix)] pinned: &File,
    committed_bytes: u64,
    line: &[u8],
) -> Result<()> {
    #[cfg(feature = "failpoints")]
    crate::failpoint::hit("checkpoint.append")?;
    #[cfg(unix)]
    let _ = directory;
    #[cfg(unix)]
    let mut file = super::open_regular_at(pinned, GRAPH_LOG, "graph completed log", true)?;
    #[cfg(not(unix))]
    let mut file = open_regular(&directory.join(GRAPH_LOG), "graph completed log", true)?;
    restrict_file(&file)?;
    #[cfg(feature = "failpoints")]
    crate::failpoint::hit("checkpoint.graph.truncate")?;
    file.set_len(committed_bytes)
        .context("truncating graph completed log")?;
    file.seek(SeekFrom::Start(committed_bytes))
        .context("seeking graph completed log")?;
    #[cfg(feature = "failpoints")]
    crate::failpoint::write_all("checkpoint.graph.write", &mut file, line)?;
    #[cfg(not(feature = "failpoints"))]
    file.write_all(line)?;
    file.write_all(b"\n")
        .and_then(|()| {
            #[cfg(feature = "failpoints")]
            crate::failpoint::hit("checkpoint.graph.sync")?;
            file.sync_data()
        })
        .context("appending graph completed node")
}

#[cfg(test)]
mod lane_v3_tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn graph_resume_rejects_a_permissive_root() {
        let directory = tempfile::tempdir().unwrap();
        let authorize: PersistenceAuthorizer = Arc::new(|_| Ok(()));
        drop(open_graph_journal(directory.path(), false, "identity", authorize.clone()).unwrap());
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o755)).unwrap();

        let error = open_graph_journal(directory.path(), true, "identity", authorize)
            .err()
            .expect("graph resume must reject a root accessible to other users");
        assert!(format!("{error:#}").contains("must be owned by the current user and private"));
        assert_eq!(
            fs::metadata(directory.path()).unwrap().permissions().mode() & 0o777,
            0o755
        );
    }

    #[test]
    fn graph_envelope_streams_without_a_second_buffer() {
        let directory = tempfile::tempdir().unwrap();
        let disk = GraphJournalDisk {
            version: JOURNAL_VERSION,
            kind: GRAPH_KIND.to_owned(),
            identity: "x".repeat(1024 * 1024),
            completed_count: 0,
            completed_chain: chain_start(),
            in_flight: Vec::new(),
            persistent: BTreeMap::new(),
        };
        #[cfg(unix)]
        let pinned = super::super::open_pinned_directory(directory.path()).unwrap();
        let (result, _, bytes) = super::super::lane_v3_tests::measured(|| {
            write_disk(
                directory.path(),
                #[cfg(unix)]
                &pinned,
                &disk,
            )
        });
        result.unwrap();
        assert!(bytes < 64 * 1024, "allocated {bytes} bytes");
        let data = serde_json::to_vec(&disk).unwrap();
        assert_eq!(
            fs::read(directory.path().join("journal.json")).unwrap(),
            super::super::encode_envelope(&hex_digest(&data), &data)
        );
    }

    #[test]
    fn graph_complete_rejects_oversized_record_before_buffering_or_writing() {
        let directory = tempfile::tempdir().unwrap();
        let authorize: PersistenceAuthorizer = Arc::new(|_| Ok(()));
        let journal = open_graph_journal(directory.path(), false, "identity", authorize).unwrap();
        let oversized = CompletedNode {
            node: "big".to_owned(),
            fingerprint: "fp".to_owned(),
            outputs: vec![crate::graph::RecordedOutput {
                port: "out".to_owned(),
                payload: crate::graph::PortValue::Value(crate::ast::Value::String(
                    "x".repeat(MAX_RECORD_BYTES + 1),
                )),
                sensitivity: SensitivitySet::empty(),
                remote: None,
            }],
        };
        let error = journal
            .complete(oversized)
            .expect_err("oversized completion record must be rejected");
        assert!(
            format!("{error:#}").contains("16 MiB record limit"),
            "{error:#}"
        );
        let state = journal.load().unwrap();
        assert!(state.completed.is_empty());
        assert!(!directory.path().join(GRAPH_LOG).exists());
    }
}
