//! Checkpoints for finite graphs (#71, phase 1).
//!
//! A checkpointed node holds its outputs back until it completes and its record is
//! stored. Downstream nodes therefore see an output only after the output's record
//! exists. A later run replays a recorded node's outputs instead of running it.
//! Storage sits behind [`GraphCheckpointStore`]. The on-disk journal implements it
//! once the v5 `graph` mode lands; [`MemoryGraphStore`] implements it for tests.

use super::plan::{GraphNode, GraphPlan, PortValue};
use super::transport::{
    EventEnvelope, GraphContext, GraphExecutor, NodeIo, RecordedEmit, RemoteEventMetadata,
};
use crate::contracts::{AppletBackend, PortDelivery};
use crate::manifest::Registry;
use crate::security::SensitivitySet;
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// Maximum number of recent committed sequence numbers retained per persistent
/// node checkpoint so memory and serialized size remain O(1) regardless of total
/// event count (#546).
pub const MAX_PERSISTENT_WINDOW: usize = 64;

/// Maximum serialized byte length allowed for a persistent node's durable cursor
/// in the on-disk graph journal (#546).
pub const MAX_PERSISTENT_CURSOR_BYTES: usize = 4096;

/// Runtime kind recorded for a persistent graph node checkpoint (#546).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PersistentNodeKind {
    Timer,
    Listener,
    NativeStream,
    ProgramService,
    Renderer,
    RemoteEvent,
}

/// Bounded-memory durable checkpoint state for one persistent graph node (#546).
///
/// Stores only scalar progress fields plus a capped rolling window of recent
/// committed sequence numbers so memory and serialized size stay O(1).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistentNodeCheckpoint {
    pub node_id: String,
    pub kind: PersistentNodeKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    pub last_sequence: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_tick_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_due_ms: Option<u64>,
    pub events_processed: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_cursor: Option<String>,
    #[serde(default, skip_serializing_if = "VecDeque::is_empty")]
    pub recent_sequences: VecDeque<u64>,
}

impl std::fmt::Debug for PersistentNodeCheckpoint {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PersistentNodeCheckpoint")
            .field("node_id", &self.node_id)
            .field("kind", &self.kind)
            .field("fingerprint", &self.fingerprint)
            .field("last_sequence", &self.last_sequence)
            .field("last_tick_ms", &self.last_tick_ms)
            .field("next_due_ms", &self.next_due_ms)
            .field("events_processed", &self.events_processed)
            .field(
                "last_cursor",
                &self.last_cursor.as_ref().map(|_| "<redacted>"),
            )
            .field("recent_sequences", &self.recent_sequences)
            .finish()
    }
}

impl PersistentNodeCheckpoint {
    pub fn new(node_id: impl Into<String>, kind: PersistentNodeKind) -> Self {
        Self {
            node_id: node_id.into(),
            kind,
            fingerprint: None,
            last_sequence: 0,
            last_tick_ms: None,
            next_due_ms: None,
            events_processed: 0,
            last_cursor: None,
            recent_sequences: VecDeque::new(),
        }
    }

    pub fn with_fingerprint(mut self, fingerprint: impl Into<String>) -> Self {
        self.fingerprint = Some(fingerprint.into());
        self
    }

    /// Record a committed event sequence and optional cursor while keeping the
    /// rolling sequence window capped at [`MAX_PERSISTENT_WINDOW`].
    pub fn record_event(&mut self, sequence: u64, cursor: Option<String>) {
        if sequence > self.last_sequence {
            self.last_sequence = sequence;
        }
        self.events_processed = self.events_processed.saturating_add(1);
        if cursor.is_some() {
            self.last_cursor = cursor;
        }
        if !self.recent_sequences.contains(&sequence) {
            self.recent_sequences.push_back(sequence);
            while self.recent_sequences.len() > MAX_PERSISTENT_WINDOW {
                self.recent_sequences.pop_front();
            }
        }
    }

    /// Record a committed timer tick and its next durable wall-clock deadline.
    pub fn record_tick(&mut self, sequence: u64, tick_ms: u64, next_due_ms: u64) {
        self.record_event(sequence, None);
        self.last_tick_ms = Some(tick_ms);
        self.next_due_ms = Some(next_due_ms);
    }

    /// Whether `sequence` has already been durably committed by this node.
    pub fn has_committed_sequence(&self, sequence: u64) -> bool {
        if sequence == 0 {
            return false;
        }
        (self.events_processed > 0 && sequence <= self.last_sequence)
            || self.recent_sequences.contains(&sequence)
    }

    /// Whether `cursor` matches the most recently committed durable cursor.
    pub fn has_committed_cursor(&self, cursor: &str) -> bool {
        self.last_cursor.as_deref() == Some(cursor)
    }
}

/// What a store holds: completed nodes in completion order, nodes that started
/// and did not complete, and bounded persistent-node checkpoints (#546).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GraphCheckpointState {
    pub completed: Vec<CompletedNode>,
    pub interrupted: Vec<InterruptedNode>,
    pub persistent: BTreeMap<String, PersistentNodeCheckpoint>,
}

/// The largest encoded completion record a graph journal accepts for one node. The
/// same limit is enforced by the journal on write; a checkpointed node's held outputs
/// are charged against it as they are emitted (see `transport.rs`).
pub(crate) use crate::runtime::checkpoint::graph::MAX_RECORD_BYTES as MAX_NODE_RECORD_BYTES;

/// One node's completion record. Its position in [`GraphCheckpointState::completed`]
/// is its completion order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompletedNode {
    pub node: String,
    pub fingerprint: String,
    pub outputs: Vec<RecordedOutput>,
}

/// A node that started and did not complete. Its effects may have happened, so a
/// resume needs `--retry-uncertain` unless the node is retry-safe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterruptedNode {
    pub node: String,
    pub fingerprint: String,
    pub retry_safe: bool,
}

/// One delivered output of a completed node, with the sensitivity it carried.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecordedOutput {
    pub port: String,
    pub payload: PortValue,
    pub sensitivity: SensitivitySet,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<RemoteEventMetadata>,
}

/// Durable storage for finite and persistent graph nodes.
pub trait GraphCheckpointStore: Send + Sync {
    /// Everything recorded so far, including nodes left in flight by an earlier run.
    fn load(&self) -> Result<GraphCheckpointState>;
    /// Record that a node is starting. It stays interrupted until `complete` is called.
    fn begin(&self, node: &str, fingerprint: &str, retry_safe: bool) -> Result<()>;
    /// Record a node's completion before any of its outputs are delivered.
    fn complete(&self, record: CompletedNode) -> Result<()>;
    /// Overwrite the bounded checkpoint state for a persistent node (#546).
    /// Default implementation is a no-op so finite-only custom stores remain compatible.
    fn record_persistent(&self, _checkpoint: PersistentNodeCheckpoint) -> Result<()> {
        Ok(())
    }
}

/// An in-memory store, for tests. It keeps the same contract as the journal: a node
/// is interrupted from `begin` until `complete`, while persistent-node checkpoints
/// overwrite in place in O(1) space per node (#546).
#[derive(Default)]
pub struct MemoryGraphStore {
    completed: Mutex<Vec<CompletedNode>>,
    in_flight: Mutex<BTreeMap<String, InterruptedNode>>,
    persistent: Mutex<BTreeMap<String, PersistentNodeCheckpoint>>,
}

impl GraphCheckpointStore for MemoryGraphStore {
    fn load(&self) -> Result<GraphCheckpointState> {
        Ok(GraphCheckpointState {
            completed: lock(&self.completed).clone(),
            interrupted: lock(&self.in_flight).values().cloned().collect(),
            persistent: lock(&self.persistent).clone(),
        })
    }

    fn begin(&self, node: &str, fingerprint: &str, retry_safe: bool) -> Result<()> {
        lock(&self.in_flight).insert(
            node.to_owned(),
            InterruptedNode {
                node: node.to_owned(),
                fingerprint: fingerprint.to_owned(),
                retry_safe,
            },
        );
        Ok(())
    }

    fn complete(&self, record: CompletedNode) -> Result<()> {
        lock(&self.in_flight).remove(&record.node);
        lock(&self.completed).push(record);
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
        lock(&self.persistent).insert(checkpoint.node_id.clone(), checkpoint);
        Ok(())
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A validated checkpoint for one run: the store, the current fingerprints, the
/// completed finite records the run may replay, and persistent-node checkpoints (#546).
pub(crate) struct Checkpointing {
    store: Arc<dyn GraphCheckpointStore>,
    fingerprints: BTreeMap<String, String>,
    retry_safe: BTreeMap<String, bool>,
    completed: BTreeMap<String, CompletedNode>,
    persistent: BTreeMap<String, PersistentNodeCheckpoint>,
    persistent_kinds: BTreeMap<String, PersistentNodeKind>,
}

impl Checkpointing {
    pub(crate) fn store(&self) -> Arc<dyn GraphCheckpointStore> {
        Arc::clone(&self.store)
    }
}

fn persistent_kinds_for_plan(
    plan: &GraphPlan,
    registry: &Registry,
) -> Result<BTreeMap<String, PersistentNodeKind>> {
    let mut kinds = BTreeMap::new();
    let mut queue = VecDeque::new();
    for node in plan.nodes() {
        let Some(mut kind) = node.kind.persistent_checkpoint_kind() else {
            continue;
        };
        if kind == PersistentNodeKind::Listener {
            if let Some(call) = node.invocation() {
                if registry.resolve_call(call)?.execution_backend() == AppletBackend::Remote {
                    kind = PersistentNodeKind::RemoteEvent;
                }
            }
        }
        kinds.insert(node.id.clone(), kind);
        queue.push_back(node.id.clone());
    }
    // Downstream streaming applet stages driven by persistent sources also commit
    // per-event in O(1) memory instead of buffering into `HeldOutputs` forever (#546).
    while let Some(source_id) = queue.pop_front() {
        for edge in plan.edges() {
            if edge.from.node != source_id || kinds.contains_key(&edge.to.node) {
                continue;
            }
            let Some(target) = plan.nodes().iter().find(|n| n.id == edge.to.node) else {
                continue;
            };
            let has_stream_input = target
                .inputs
                .get(&edge.to.port)
                .is_some_and(|port| port.delivery != PortDelivery::Single);
            if has_stream_input {
                kinds.insert(target.id.clone(), PersistentNodeKind::NativeStream);
                queue.push_back(target.id.clone());
            }
        }
    }
    Ok(kinds)
}

/// Check that this graph can be checkpointed, and that the store's records still
/// match it. Runs before any node starts, so a refusal has no effects.
pub(crate) fn prepare(
    plan: &GraphPlan,
    registry: &Registry,
    cwd: &Path,
    modules: &crate::modules::ProgramModuleSession,
    store: Arc<dyn GraphCheckpointStore>,
    retry_uncertain: bool,
) -> Result<Checkpointing> {
    plan.checkpoint_refusal(registry, modules)?;
    let sensitivity_floor = super::transport::graph_module_sensitivity_floor(plan, registry, cwd)?;
    crate::runtime::authorize_checkpoint_persistence(registry, &sensitivity_floor)?;
    let fingerprints = plan.checkpoint_fingerprints(registry, cwd, modules.fingerprints())?;
    let persistent_kinds = persistent_kinds_for_plan(plan, registry)?;
    let state = store.load()?;
    let mut completed = BTreeMap::new();
    for record in state.completed {
        let Some(fingerprint) = fingerprints.get(&record.node) else {
            bail!(
                "the checkpoint records node {:?}, which this graph does not have",
                record.node
            );
        };
        if *fingerprint != record.fingerprint {
            bail!(
                "node {:?} changed since the checkpoint was written; start a fresh run",
                record.node
            );
        }
        completed.insert(record.node.clone(), record);
    }
    let mut persistent = BTreeMap::new();
    for (node_id, record) in state.persistent {
        let Some(fingerprint) = fingerprints.get(&node_id) else {
            bail!(
                "the checkpoint records persistent node {:?}, which this graph does not have",
                node_id
            );
        };
        if let Some(saved_fp) = record.fingerprint.as_deref() {
            if saved_fp != fingerprint.as_str() {
                bail!(
                    "node {:?} changed since the checkpoint was written; start a fresh run",
                    node_id
                );
            }
        }
        persistent.insert(node_id, record);
    }
    if !retry_uncertain {
        if let Some(node) = state.interrupted.iter().find(|node| !node.retry_safe) {
            bail!(
                "checkpoint may contain an interrupted side effect at node {:?}; pass --retry-uncertain to retry",
                node.node
            );
        }
    }
    let mut retry_safe = BTreeMap::new();
    for node in plan.nodes() {
        retry_safe.insert(node.id.clone(), plan.checkpoint_retry_safe(node, registry)?);
    }
    Ok(Checkpointing {
        store,
        fingerprints,
        retry_safe,
        completed,
        persistent,
        persistent_kinds,
    })
}

/// Wraps the graph's executor. A completed finite node replays its outputs; a
/// persistent node (or persistent-driven streaming stage) commits per event/tick
/// in O(1) memory and emits immediately; any other finite node holds its outputs
/// until completion.
pub(crate) struct CheckpointedExecutor {
    inner: Arc<dyn GraphExecutor>,
    checkpointing: Checkpointing,
}

impl CheckpointedExecutor {
    pub(crate) fn new(inner: Arc<dyn GraphExecutor>, checkpointing: Checkpointing) -> Self {
        Self {
            inner,
            checkpointing,
        }
    }
}

impl GraphExecutor for CheckpointedExecutor {
    fn execute(&self, node: &GraphNode, io: &mut NodeIo, context: &GraphContext) -> Result<()> {
        let state = &self.checkpointing;
        if let Some(&kind) = state.persistent_kinds.get(&node.id) {
            let fingerprint = state
                .fingerprints
                .get(&node.id)
                .ok_or_else(|| anyhow!("node {:?} has no checkpoint fingerprint", node.id))?;
            let mut initial = state
                .persistent
                .get(&node.id)
                .cloned()
                .unwrap_or_else(|| PersistentNodeCheckpoint::new(node.id.clone(), kind));
            if initial.fingerprint.is_none() {
                initial.fingerprint = Some(fingerprint.clone());
            }
            io.begin_persistent_checkpoint(initial, Arc::clone(&state.store));
            let result = self.inner.execute(node, io, context);
            io.finish_persistent_checkpoint();
            return result;
        }
        if let Some(record) = state.completed.get(&node.id) {
            // This node replays instead of consuming its inputs, so detach
            // them first: an upstream replay must not block on a full
            // lossless edge that nobody will drain (#818).
            io.detach_inputs();
            for output in &record.outputs {
                io.emit_recorded_with_remote(
                    &output.port,
                    output.payload.clone(),
                    output.sensitivity.clone(),
                    output.remote.clone(),
                )?;
            }
            return Ok(());
        }
        let fingerprint = state
            .fingerprints
            .get(&node.id)
            .ok_or_else(|| anyhow!("node {:?} has no checkpoint fingerprint", node.id))?;
        let retry_safe = state.retry_safe.get(&node.id).copied().unwrap_or(false);
        // The node is in flight only from its first applet invocation. A node still
        // waiting for its inputs has no effects to make uncertain.
        let begun = AtomicBool::new(false);
        let store = Arc::clone(&state.store);
        let (node_id, fingerprint_text) = (node.id.clone(), fingerprint.clone());
        io.begin_recording(Arc::new(move || {
            if begun.swap(true, Ordering::SeqCst) {
                return Ok(());
            }
            store.begin(&node_id, &fingerprint_text, retry_safe)
        }));
        let result = self.inner.execute(node, io, context);
        // Outputs held back by a failed node are dropped with its interrupted record.
        let held: Vec<RecordedEmit> = io.finish_recording();
        result?;
        let outputs = held
            .iter()
            .map(|emit| RecordedOutput {
                port: emit.port.clone(),
                payload: emit.payload.clone(),
                sensitivity: emit.sensitivity.clone(),
                remote: emit.remote.clone(),
            })
            .collect();
        state.store.complete(CompletedNode {
            node: node.id.clone(),
            fingerprint: fingerprint.clone(),
            outputs,
        })?;
        for emit in held {
            io.emit_recorded_with_remote(&emit.port, emit.payload, emit.sensitivity, emit.remote)?;
        }
        Ok(())
    }
}

/// Under checkpoints, terminal outputs are ordered by the completion order of the
/// node that produced them. Order within one node is its emission order.
pub(crate) fn order_by_completion(
    outputs: &mut [EventEnvelope],
    store: &dyn GraphCheckpointStore,
) -> Result<()> {
    let order: BTreeMap<String, usize> = store
        .load()?
        .completed
        .iter()
        .enumerate()
        .map(|(index, record)| (record.node.clone(), index))
        .collect();
    outputs.sort_by_key(|event| order.get(&event.port.node).copied().unwrap_or(usize::MAX));
    Ok(())
}

/// Open the graph checkpoint in `directory` as the store for `run_checkpointed`.
/// `resume` says whether the checkpoint must already exist; a fresh run refuses an
/// existing one. Completed payloads are written only after the program journal's
/// persistence policy accepts their sensitivity labels.
pub fn open_checkpoint_directory(
    directory: &Path,
    resume: bool,
    identity: &str,
    registry: &Registry,
) -> Result<Arc<dyn GraphCheckpointStore>> {
    let registry = registry.clone();
    let authorize: crate::runtime::PersistenceAuthorizer =
        Arc::new(move |floor: &SensitivitySet| {
            crate::runtime::authorize_checkpoint_persistence(&registry, floor)
        });
    crate::runtime::open_graph_checkpoint(directory, resume, identity, authorize)
}

/// The identity a graph checkpoint is written with: the canonical plan (inputs
/// included) and the working directory. A resume must present the same identity.
pub fn checkpoint_identity(plan: &GraphPlan, cwd: &Path) -> Result<String> {
    checkpoint_identity_for(plan, cwd, false)
}

/// Like [`checkpoint_identity`], but for a resume (`resume` is true) the
/// per-user key must already exist: a fresh key cannot reproduce the identity
/// a journal was written with, so a missing key is refused with its path and
/// recovery guidance instead of being silently recreated.
pub fn checkpoint_identity_for(plan: &GraphPlan, cwd: &Path, resume: bool) -> Result<String> {
    let key_path = crate::agent::what_if_key::key_path()?;
    checkpoint_identity_at(plan, cwd, &key_path, resume)
}

/// The cwd bytes mixed into the checkpoint identity. A UTF-8 cwd keeps its
/// plain bytes, so identities written before #795 are unchanged. A non-UTF-8
/// cwd is encoded losslessly from its exact platform form (Unix `OsStr`
/// bytes, Windows wide characters) behind a 0xff marker, which never occurs
/// in valid UTF-8, so it cannot collide with any UTF-8 cwd or with a
/// different non-UTF-8 cwd.
fn cwd_identity_bytes(cwd: &Path) -> Result<Vec<u8>> {
    if let Some(text) = cwd.to_str() {
        return Ok(text.as_bytes().to_vec());
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let mut bytes = vec![0xff];
        bytes.extend_from_slice(cwd.as_os_str().as_bytes());
        Ok(bytes)
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let mut bytes = vec![0xff];
        for unit in cwd.as_os_str().encode_wide() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        Ok(bytes)
    }
    #[cfg(not(any(unix, windows)))]
    {
        bail!(
            "graph checkpoint identity cannot represent a non-UTF-8 working directory on this platform: {}",
            cwd.display()
        )
    }
}

fn checkpoint_identity_at(
    plan: &GraphPlan,
    cwd: &Path,
    key_path: &Path,
    resume: bool,
) -> Result<String> {
    let key = if resume {
        crate::agent::what_if_key::load_existing_at(key_path)
    } else {
        crate::agent::what_if_key::load_or_create_at(key_path)
    }
    .context("a graph checkpoint needs the per-user input key")?;
    let mut canonical = serde_json::to_value(plan)?;
    remove_source_lines(&mut canonical);
    let mut message = b"execute-graph-checkpoint-identity/v6\n".to_vec();
    message.extend_from_slice(&serde_json::to_vec(&canonical)?);
    message.push(b'\n');
    message.extend_from_slice(&cwd_identity_bytes(cwd)?);
    Ok(crate::agent::what_if_key::hmac_sha256(&key, &message)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn remove_source_lines(value: &mut serde_json::Value) {
    let Some(fields) = value.as_object_mut() else {
        return;
    };
    for name in ["nodes", "edges"] {
        if let Some(items) = fields
            .get_mut(name)
            .and_then(serde_json::Value::as_array_mut)
        {
            for item in items {
                if let Some(fields) = item.as_object_mut() {
                    fields.remove("line");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_identity_never_creates_a_missing_key_but_a_fresh_run_does() {
        let directory = tempfile::tempdir().unwrap();
        let key_path = directory.path().join("execute").join("what-if.key");
        let plan = GraphPlan::new("resume-key");

        let error = checkpoint_identity_at(&plan, directory.path(), &key_path, true)
            .expect_err("a resume with a missing key must be refused");
        let message = format!("{error:#}");
        assert!(
            message.contains(&key_path.display().to_string()),
            "{message}"
        );
        assert!(
            message.contains("restore that key from backup"),
            "{message}"
        );
        assert!(!key_path.exists(), "a resume must not create a new key");

        // A fresh run creates the key, and a later resume with that restored
        // key reproduces the same identity.
        let fresh = checkpoint_identity_at(&plan, directory.path(), &key_path, false).unwrap();
        assert!(key_path.exists(), "a fresh run must create the key");
        let resumed = checkpoint_identity_at(&plan, directory.path(), &key_path, true).unwrap();
        assert_eq!(fresh, resumed);
    }

    #[test]
    fn utf8_cwd_identity_is_unchanged() {
        let directory = tempfile::tempdir().unwrap();
        let key_path = directory.path().join("execute").join("what-if.key");
        let plan = GraphPlan::new("utf8-cwd");

        let identity = checkpoint_identity_at(&plan, directory.path(), &key_path, false).unwrap();

        // The identity must still equal the pre-#795 computation, which mixed
        // in the cwd's lossy (here exact) UTF-8 bytes.
        let key = crate::agent::what_if_key::load_existing_at(&key_path).unwrap();
        let mut canonical = serde_json::to_value(&plan).unwrap();
        remove_source_lines(&mut canonical);
        let mut message = b"execute-graph-checkpoint-identity/v6\n".to_vec();
        message.extend_from_slice(&serde_json::to_vec(&canonical).unwrap());
        message.push(b'\n');
        message.extend_from_slice(directory.path().to_string_lossy().as_bytes());
        let expected: String = crate::agent::what_if_key::hmac_sha256(&key, &message)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(identity, expected);
        assert_eq!(
            cwd_identity_bytes(directory.path()).unwrap(),
            directory.path().to_str().unwrap().as_bytes()
        );
    }

    // Windows paths are always UTF-16 and this host cannot create a
    // non-UTF-8 path, so the non-UTF-8 regression is Unix-only.
    #[cfg(unix)]
    #[test]
    fn non_utf8_cwds_with_same_lossy_rendering_have_different_identities() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        use std::path::PathBuf;

        let directory = tempfile::tempdir().unwrap();
        let key_path = directory.path().join("execute").join("what-if.key");
        let plan = GraphPlan::new("non-utf8-cwd");

        let first = PathBuf::from(OsString::from_vec(b"/tmp/graph-cwd-\xff".to_vec()));
        let second = PathBuf::from(OsString::from_vec(b"/tmp/graph-cwd-\xfe".to_vec()));
        assert_ne!(first, second);
        assert!(first.to_str().is_none() && second.to_str().is_none());
        assert_eq!(
            first.to_string_lossy(),
            second.to_string_lossy(),
            "precondition: both names render identically when lossy"
        );

        let first_identity = checkpoint_identity_at(&plan, &first, &key_path, false).unwrap();
        let second_identity = checkpoint_identity_at(&plan, &second, &key_path, true).unwrap();
        assert_ne!(first_identity, second_identity);

        // Neither may collide with the UTF-8 path that literally contains
        // the replacement character their lossy rendering produces.
        let lossy_utf8 = PathBuf::from(first.to_string_lossy().into_owned());
        let lossy_identity = checkpoint_identity_at(&plan, &lossy_utf8, &key_path, true).unwrap();
        assert_ne!(first_identity, lossy_identity);
        assert_ne!(second_identity, lossy_identity);

        // The same non-UTF-8 directory still resumes with the same identity.
        assert_eq!(
            first_identity,
            checkpoint_identity_at(&plan, &first, &key_path, true).unwrap()
        );
    }
}
