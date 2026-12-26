use crate::ast::{Program, StepKind, Trigger, Value};
use crate::manifest::Registry;
use crate::runtime::{self, live::NodeState};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value as Json};
use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Condvar, Mutex,
};

pub(crate) const MAX_MESSAGE: usize = 1024 * 1024;
pub(crate) const MAX_STATE: usize = 8 * 1024 * 1024;
pub(crate) const MAX_QUEUE: usize = 128;
pub(crate) const EVENT_HISTORY_LIMIT: usize = 64;
#[allow(dead_code)]
pub(crate) const GRAPH_EVENT_RING_LIMIT: usize = 64;
const SNAPSHOT_CACHE_LIMIT: usize = 32;
const MAX_ERROR_CHARS: usize = 4096;

// Count the exact serialized representation without allocating another state-sized
// buffer. Stop as soon as the budget is exceeded, including JSON escaping.
fn serialized_within(value: &impl Serialize, limit: usize) -> Result<bool> {
    struct Counter {
        remaining: usize,
        exceeded: bool,
    }
    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.len() > self.remaining {
                self.exceeded = true;
                return Err(std::io::Error::other("serialized state exceeds budget"));
            }
            self.remaining -= bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter {
        remaining: limit,
        exceeded: false,
    };
    let result = serde_json::to_writer(&mut counter, value);
    if counter.exceeded {
        return Ok(false);
    }
    result?;
    Ok(true)
}

pub(super) fn within_state_limit(doc: &Document) -> Result<bool> {
    serialized_within(doc, MAX_STATE)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub(crate) enum Data {
    Text { text: String },
    Bytes { bytes: Vec<u8> },
}
impl Default for Data {
    fn default() -> Self {
        Self::Text {
            text: String::new(),
        }
    }
}
impl Data {
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        match String::from_utf8(bytes) {
            Ok(text) => Self::Text { text },
            Err(error) => Self::Bytes {
                bytes: error.into_bytes(),
            },
        }
    }
    pub fn bytes(&self) -> Vec<u8> {
        match self {
            Self::Text { text } => text.as_bytes().to_vec(),
            Self::Bytes { bytes } => bytes.clone(),
        }
    }
    pub fn len(&self) -> usize {
        match self {
            Self::Text { text } => text.len(),
            Self::Bytes { bytes } => bytes.len(),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Document {
    pub source: String,
    pub cwd: PathBuf,
    pub bindings: BTreeMap<String, Json>,
    pub input: Data,
    pub cursor: usize,
    pub inbox: VecDeque<Data>,
    pub user: Map<String, Json>,
    #[serde(default)]
    pub ui: Json,
}

/// Bounded FIFO event ring that tracks how many entries have been evicted.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct EventRing<T> {
    capacity: usize,
    evicted_count: u64,
    items: VecDeque<T>,
}

#[allow(dead_code)]
impl<T> EventRing<T> {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            evicted_count: 0,
            items: VecDeque::new(),
        }
    }

    pub fn push(&mut self, item: T) -> Option<T> {
        let evicted = if self.items.len() == self.capacity {
            self.evicted_count = self.evicted_count.saturating_add(1);
            self.items.pop_front()
        } else {
            None
        };
        self.items.push_back(item);
        evicted
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn evicted_count(&self) -> u64 {
        self.evicted_count
    }

    pub fn front(&self) -> Option<&T> {
        self.items.front()
    }

    pub fn back(&self) -> Option<&T> {
        self.items.back()
    }

    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.items.iter()
    }
}

/// Copy-on-write, `Arc`-segmented immutable document snapshot.
///
/// Editing one field (or one binding) clones only that segment's handle instead
/// of copying the entire document (up to [`MAX_STATE`]). Serialization matches
/// [`Document`] byte-for-byte via serde's `rc` feature.
#[allow(dead_code)]
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StateDocument {
    pub source: Arc<String>,
    pub cwd: Arc<PathBuf>,
    pub bindings: Arc<BTreeMap<String, Arc<Json>>>,
    pub input: Arc<Data>,
    pub cursor: usize,
    pub inbox: Arc<VecDeque<Arc<Data>>>,
    pub user: Arc<Map<String, Json>>,
    #[serde(default)]
    pub ui: Arc<Json>,
}

#[allow(dead_code)]
impl StateDocument {
    pub fn from_document(doc: &Document) -> Self {
        Self {
            source: Arc::new(doc.source.clone()),
            cwd: Arc::new(doc.cwd.clone()),
            bindings: Arc::new(
                doc.bindings
                    .iter()
                    .map(|(k, v)| (k.clone(), Arc::new(v.clone())))
                    .collect(),
            ),
            input: Arc::new(doc.input.clone()),
            cursor: doc.cursor,
            inbox: Arc::new(doc.inbox.iter().cloned().map(Arc::new).collect()),
            user: Arc::new(doc.user.clone()),
            ui: Arc::new(doc.ui.clone()),
        }
    }

    pub fn to_document(&self) -> Document {
        Document {
            source: (*self.source).clone(),
            cwd: (*self.cwd).clone(),
            bindings: self
                .bindings
                .iter()
                .map(|(k, v)| (k.clone(), (**v).clone()))
                .collect(),
            input: (*self.input).clone(),
            cursor: self.cursor,
            inbox: self.inbox.iter().map(|entry| (**entry).clone()).collect(),
            user: (*self.user).clone(),
            ui: (*self.ui).clone(),
        }
    }

    pub fn with_cursor(&self, cursor: usize) -> (Self, Vec<StatePatchOp>) {
        let mut next = self.clone();
        next.cursor = cursor;
        (
            next,
            vec![StatePatchOp::Replace {
                path: "/cursor".into(),
                value: json!(cursor),
            }],
        )
    }

    pub fn with_source(&self, source: String) -> (Self, Vec<StatePatchOp>) {
        let mut next = self.clone();
        let value = Json::String(source.clone());
        next.source = Arc::new(source);
        (
            next,
            vec![StatePatchOp::Replace {
                path: "/source".into(),
                value,
            }],
        )
    }

    pub fn with_cwd(&self, cwd: PathBuf) -> (Self, Vec<StatePatchOp>) {
        let mut next = self.clone();
        let value = json!(cwd);
        next.cwd = Arc::new(cwd);
        (
            next,
            vec![StatePatchOp::Replace {
                path: "/cwd".into(),
                value,
            }],
        )
    }

    pub fn with_input(&self, input: Data) -> (Self, Vec<StatePatchOp>) {
        let mut next = self.clone();
        let value = json!(input);
        next.input = Arc::new(input);
        (
            next,
            vec![StatePatchOp::Replace {
                path: "/input".into(),
                value,
            }],
        )
    }

    pub fn with_binding(&self, name: impl Into<String>, value: Json) -> (Self, Vec<StatePatchOp>) {
        let name = name.into();
        let mut next = self.clone();
        let existed = next.bindings.contains_key(&name);
        let mut map = Arc::unwrap_or_clone(next.bindings);
        map.insert(name.clone(), Arc::new(value.clone()));
        next.bindings = Arc::new(map);
        let path = format!("/bindings/{}", escape_pointer_token(&name));
        let op = if existed {
            StatePatchOp::Replace { path, value }
        } else {
            StatePatchOp::Add { path, value }
        };
        (next, vec![op])
    }

    pub fn without_binding(&self, name: &str) -> (Self, Vec<StatePatchOp>) {
        if !self.bindings.contains_key(name) {
            return (self.clone(), Vec::new());
        }
        let mut next = self.clone();
        let mut map = Arc::unwrap_or_clone(next.bindings);
        map.remove(name);
        next.bindings = Arc::new(map);
        (
            next,
            vec![StatePatchOp::Remove {
                path: format!("/bindings/{}", escape_pointer_token(name)),
            }],
        )
    }

    pub fn with_user_entry(
        &self,
        key: impl Into<String>,
        value: Json,
    ) -> (Self, Vec<StatePatchOp>) {
        let key = key.into();
        let mut next = self.clone();
        let existed = next.user.contains_key(&key);
        let mut map = (*next.user).clone();
        map.insert(key.clone(), value.clone());
        next.user = Arc::new(map);
        let path = format!("/user/{}", escape_pointer_token(&key));
        let op = if existed {
            StatePatchOp::Replace { path, value }
        } else {
            StatePatchOp::Add { path, value }
        };
        (next, vec![op])
    }

    pub fn with_ui(&self, ui: Json) -> (Self, Vec<StatePatchOp>) {
        let mut next = self.clone();
        next.ui = Arc::new(ui.clone());
        (
            next,
            vec![StatePatchOp::Replace {
                path: "/ui".into(),
                value: ui,
            }],
        )
    }

    pub fn with_ui_event(&self, event: Json) -> Result<(Self, Vec<StatePatchOp>)> {
        let mut ui = (*self.ui).clone();
        let events = ui
            .get_mut("events")
            .and_then(Json::as_array_mut)
            .context("missing UI events queue")?;
        if events.len() >= MAX_QUEUE {
            bail!("UI event queue is full");
        }
        events.push(event.clone());
        let mut next = self.clone();
        next.ui = Arc::new(ui);
        Ok((
            next,
            vec![StatePatchOp::Add {
                path: "/ui/events/-".into(),
                value: event,
            }],
        ))
    }

    pub fn push_inbox(&self, record: Data) -> Result<(Self, Vec<StatePatchOp>)> {
        if self.inbox.len() >= MAX_QUEUE {
            bail!("inbox capacity exceeded");
        }
        let value = json!(record);
        let mut next = self.clone();
        let mut inbox = (*next.inbox).clone();
        inbox.push_back(Arc::new(record));
        next.inbox = Arc::new(inbox);
        Ok((
            next,
            vec![StatePatchOp::Add {
                path: "/inbox/-".into(),
                value,
            }],
        ))
    }

    pub fn pop_inbox(&self) -> Option<(Arc<Data>, Self, Vec<StatePatchOp>)> {
        let mut inbox = (*self.inbox).clone();
        let popped = inbox.pop_front()?;
        let mut next = self.clone();
        next.inbox = Arc::new(inbox);
        Some((
            popped,
            next,
            vec![StatePatchOp::Remove {
                path: "/inbox/0".into(),
            }],
        ))
    }

    /// Apply a [`StatePatch`] copy-on-write, sharing every untouched segment.
    pub fn apply_patch(&self, patch: &StatePatch) -> Result<Self> {
        let mut current = self.clone();
        for op in &patch.ops {
            let (kind, path, value) = match op {
                StatePatchOp::Replace { path, value } => ("replace", path.as_str(), Some(value)),
                StatePatchOp::Add { path, value } => ("add", path.as_str(), Some(value)),
                StatePatchOp::Remove { path } => ("remove", path.as_str(), None),
            };
            let parts = tokens(path)?;
            let Some(root) = parts.first().map(String::as_str) else {
                bail!("replace individual state fields; the document root is fixed");
            };
            match root {
                "cursor" if parts.len() == 1 && kind != "remove" => {
                    let cursor: usize =
                        serde_json::from_value(value.context("operation requires value")?.clone())
                            .context("invalid cursor")?;
                    current.cursor = cursor;
                }
                "source" if parts.len() == 1 && kind != "remove" => {
                    let source: String =
                        serde_json::from_value(value.context("operation requires value")?.clone())
                            .context("invalid source")?;
                    current.source = Arc::new(source);
                }
                "cwd" if parts.len() == 1 && kind != "remove" => {
                    let cwd: PathBuf =
                        serde_json::from_value(value.context("operation requires value")?.clone())
                            .context("invalid cwd")?;
                    current.cwd = Arc::new(cwd);
                }
                "input" if parts.len() == 1 && kind != "remove" => {
                    let input: Data =
                        serde_json::from_value(value.context("operation requires value")?.clone())
                            .context("invalid input")?;
                    current.input = Arc::new(input);
                }
                "bindings" if parts.len() == 2 => {
                    let key = &parts[1];
                    let mut map = Arc::unwrap_or_clone(current.bindings);
                    match kind {
                        "add" | "replace" => {
                            if kind == "replace" && !map.contains_key(key) {
                                return Err(fail("not_found", "path does not exist"));
                            }
                            map.insert(
                                key.clone(),
                                Arc::new(value.context("operation requires value")?.clone()),
                            );
                        }
                        "remove" => {
                            if map.remove(key).is_none() {
                                return Err(fail("not_found", "path does not exist"));
                            }
                        }
                        _ => bail!("unsupported patch operation"),
                    }
                    current.bindings = Arc::new(map);
                }
                "user" if parts.len() == 2 => {
                    let key = &parts[1];
                    let mut map = (*current.user).clone();
                    match kind {
                        "add" | "replace" => {
                            if kind == "replace" && !map.contains_key(key) {
                                return Err(fail("not_found", "path does not exist"));
                            }
                            map.insert(
                                key.clone(),
                                value.context("operation requires value")?.clone(),
                            );
                        }
                        "remove" => {
                            if map.remove(key).is_none() {
                                return Err(fail("not_found", "path does not exist"));
                            }
                        }
                        _ => bail!("unsupported patch operation"),
                    }
                    current.user = Arc::new(map);
                }
                "ui" if parts.len() == 1 => {
                    current.ui = Arc::new(if kind == "remove" {
                        Json::Null
                    } else {
                        value.context("operation requires value")?.clone()
                    });
                }
                "ui" if parts.len() == 3
                    && parts[1] == "events"
                    && parts[2] == "-"
                    && kind == "add" =>
                {
                    let (next, _) = current
                        .with_ui_event(value.context("operation requires value")?.clone())?;
                    current = next;
                }
                "ui" => {
                    let mut ui = (*current.ui).clone();
                    mutate_parts(&mut ui, kind, &parts[1..], value.cloned())?;
                    current.ui = Arc::new(ui);
                }
                "inbox" if parts.len() == 2 && parts[1] == "-" && kind == "add" => {
                    let record: Data =
                        serde_json::from_value(value.context("operation requires value")?.clone())
                            .context("invalid inbox record")?;
                    let (next, _) = current.push_inbox(record)?;
                    current = next;
                }
                "inbox" => {
                    let mut inbox_json = serde_json::to_value(current.inbox.as_ref())?;
                    mutate_parts(&mut inbox_json, kind, &parts[1..], value.cloned())?;
                    let inbox: VecDeque<Data> =
                        serde_json::from_value(inbox_json).context("invalid inbox")?;
                    current.inbox = Arc::new(inbox.into_iter().map(Arc::new).collect());
                }
                _ => {
                    let mut full = serde_json::to_value(&current)?;
                    mutate_parts(&mut full, kind, &parts, value.cloned())?;
                    current = serde_json::from_value(full).context("invalid state document")?;
                }
            }
        }
        Ok(current)
    }
}

/// One structural operation inside an incremental [`StatePatch`].
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(crate) enum StatePatchOp {
    Replace { path: String, value: Json },
    Add { path: String, value: Json },
    Remove { path: String },
}

/// Revision-keyed incremental state notification emitted on each state change.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct StatePatch {
    pub revision: u64,
    pub event: String,
    pub cursor: usize,
    pub status: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ops: Vec<StatePatchOp>,
}

/// Incremental delta returned to observers subscribing from `since_revision`.
///
/// When `truncated` is true, events between `from_revision` and
/// `earliest_retained_revision` were evicted from the bounded ring and the
/// observer should resync from an `Arc`-shared snapshot.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct StateDelta {
    pub from_revision: u64,
    pub current_revision: u64,
    pub earliest_retained_revision: Option<u64>,
    pub truncated: bool,
    pub evicted_count: u64,
    pub events: Vec<Json>,
    pub patches: Vec<StatePatch>,
}

/// Immutable, `Arc`-shared state snapshot pairing the segmented document with its
/// serialized JSON representation for cheap read polling.
#[allow(dead_code)]
#[derive(Clone, Debug)]
pub(crate) struct StateSnapshot {
    pub revision: u64,
    pub document: Arc<StateDocument>,
    pub json: Arc<Json>,
}

/// Copy-on-write state store that caches immutable `Arc<StateSnapshot>` instances
/// and serves revision-keyed incremental [`StateDelta`] notifications.
#[allow(dead_code)]
pub(crate) struct SnapshotStore {
    document: Arc<StateDocument>,
    revision: u64,
    status: String,
    cached: Option<Arc<StateSnapshot>>,
    patches: EventRing<StatePatch>,
}

#[allow(dead_code)]
impl SnapshotStore {
    pub fn new(document: StateDocument) -> Self {
        Self::with_history_limit(document, EVENT_HISTORY_LIMIT)
    }

    pub fn with_history_limit(document: StateDocument, history_limit: usize) -> Self {
        Self {
            document: Arc::new(document),
            revision: 0,
            status: "paused".into(),
            cached: None,
            patches: EventRing::new(history_limit),
        }
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn document(&self) -> Arc<StateDocument> {
        Arc::clone(&self.document)
    }

    pub fn history_len(&self) -> usize {
        self.patches.len()
    }

    pub fn evicted_count(&self) -> u64 {
        self.patches.evicted_count()
    }

    /// Return the current immutable snapshot, reusing the cached `Arc` across
    /// repeated read polls until the revision advances.
    pub fn snapshot(&mut self) -> Arc<StateSnapshot> {
        if let Some(snapshot) = &self.cached {
            if snapshot.revision == self.revision {
                return Arc::clone(snapshot);
            }
        }
        let json = Arc::new(serde_json::to_value(self.document.as_ref()).unwrap_or(Json::Null));
        let snapshot = Arc::new(StateSnapshot {
            revision: self.revision,
            document: Arc::clone(&self.document),
            json,
        });
        self.cached = Some(Arc::clone(&snapshot));
        snapshot
    }

    /// Apply a copy-on-write update, bump the revision, invalidate the cached
    /// snapshot, and append the resulting [`StatePatch`] to the bounded ring.
    pub fn apply(
        &mut self,
        event: &str,
        status: Option<&str>,
        update: impl FnOnce(&StateDocument) -> Result<(StateDocument, Vec<StatePatchOp>)>,
    ) -> Result<StatePatch> {
        let (next_doc, ops) = update(&self.document)?;
        self.revision += 1;
        if let Some(status) = status {
            self.status = status.to_owned();
        }
        let patch = StatePatch {
            revision: self.revision,
            event: event.to_owned(),
            cursor: next_doc.cursor,
            status: self.status.clone(),
            ops,
        };
        self.document = Arc::new(next_doc);
        self.cached = None;
        self.patches.push(patch.clone());
        Ok(patch)
    }

    /// Return incremental patches emitted strictly after `since_revision`.
    pub fn delta_since(&self, since_revision: u64) -> StateDelta {
        let earliest = self.patches.front().map(|patch| patch.revision);
        let truncated = is_delta_truncated(
            since_revision,
            self.revision,
            earliest,
            self.patches.evicted_count(),
        );
        let patches: Vec<StatePatch> = self
            .patches
            .iter()
            .filter(|patch| patch.revision > since_revision)
            .cloned()
            .collect();
        let events: Vec<Json> = patches
            .iter()
            .map(|patch| {
                json!({
                    "revision": patch.revision,
                    "event": patch.event,
                    "cursor": patch.cursor,
                    "status": patch.status,
                })
            })
            .collect();
        StateDelta {
            from_revision: since_revision,
            current_revision: self.revision,
            earliest_retained_revision: earliest,
            truncated,
            evicted_count: self.patches.evicted_count(),
            events,
            patches,
        }
    }
}

fn is_delta_truncated(
    since_revision: u64,
    current_revision: u64,
    earliest_retained: Option<u64>,
    evicted_count: u64,
) -> bool {
    if since_revision > current_revision {
        return true;
    }
    match earliest_retained {
        Some(earliest) if evicted_count > 0 => since_revision.saturating_add(1) < earliest,
        _ => false,
    }
}

/// Execution status for a single graph node in live control.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum GraphNodeStatus {
    #[default]
    Idle,
    Running,
    Paused,
    Waiting,
    Completed,
    Failed,
    Stopped,
}

#[allow(dead_code)]
impl GraphNodeStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Waiting => "waiting",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
        }
    }
}

/// Compact event entry stored inside a graph node's bounded event ring.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct GraphNodeEvent {
    pub revision: u64,
    pub event: String,
    pub status: GraphNodeStatus,
    pub queue_depth: usize,
}

/// Bounded live status for one node in a multi-node graph.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct GraphNodeLiveState {
    pub node_id: String,
    pub status: GraphNodeStatus,
    pub revision: u64,
    pub event_count: u64,
    pub queue_depth: usize,
    pub drop_count: u64,
    pub stall_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    pub events: EventRing<GraphNodeEvent>,
}

#[allow(dead_code)]
impl GraphNodeLiveState {
    pub fn new(node_id: impl Into<String>) -> Self {
        Self::with_event_capacity(node_id, GRAPH_EVENT_RING_LIMIT)
    }

    pub fn with_event_capacity(node_id: impl Into<String>, capacity: usize) -> Self {
        Self {
            node_id: node_id.into(),
            status: GraphNodeStatus::Idle,
            revision: 0,
            event_count: 0,
            queue_depth: 0,
            drop_count: 0,
            stall_count: 0,
            last_error: None,
            events: EventRing::new(capacity),
        }
    }

    pub fn record_event(
        &mut self,
        event: impl Into<String>,
        status: GraphNodeStatus,
        queue_depth: usize,
    ) -> GraphNodeEvent {
        self.revision += 1;
        self.event_count += 1;
        self.status = status;
        self.queue_depth = queue_depth;
        let entry = GraphNodeEvent {
            revision: self.revision,
            event: event.into(),
            status,
            queue_depth,
        };
        self.events.push(entry.clone());
        entry
    }

    pub fn record_drop(&mut self, queue_depth: usize) -> GraphNodeEvent {
        self.drop_count += 1;
        self.record_event("dropped", self.status, queue_depth)
    }

    pub fn record_stall(&mut self, queue_depth: usize) -> GraphNodeEvent {
        self.stall_count += 1;
        self.record_event("stalled", self.status, queue_depth)
    }

    pub fn set_status(&mut self, status: GraphNodeStatus) -> GraphNodeEvent {
        self.record_event(status.as_str(), status, self.queue_depth)
    }

    pub fn set_queue_depth(&mut self, queue_depth: usize) {
        self.queue_depth = queue_depth;
    }

    pub fn set_error(&mut self, error: Option<String>) {
        self.last_error = error.map(|text| text.chars().take(MAX_ERROR_CHARS).collect());
    }

    /// Compact summary JSON for this node without cloning its event ring.
    pub fn summary_json(&self) -> Json {
        json!({
            "node_id": self.node_id,
            "status": self.status,
            "revision": self.revision,
            "event_count": self.event_count,
            "queue_depth": self.queue_depth,
            "drop_count": self.drop_count,
            "stall_count": self.stall_count,
            "evicted_events": self.events.evicted_count(),
            "retained_events": self.events.len(),
            "last_error": self.last_error,
        })
    }
}

/// Graph-level event referencing the node that transitioned.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct GraphLiveEvent {
    pub revision: u64,
    pub node_id: String,
    pub event: String,
    pub status: GraphNodeStatus,
    pub queue_depth: usize,
}

/// Incremental delta for graph-level live events since a caller-supplied revision.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct GraphLiveDelta {
    pub from_revision: u64,
    pub current_revision: u64,
    pub earliest_retained_revision: Option<u64>,
    pub truncated: bool,
    pub evicted_count: u64,
    pub events: Vec<GraphLiveEvent>,
}

/// Immutable, `Arc`-shared snapshot of a [`GraphLiveSummary`].
#[allow(dead_code)]
#[derive(Clone, Debug)]
pub(crate) struct GraphLiveSummarySnapshot {
    pub revision: u64,
    pub json: Arc<Json>,
}

/// Copy-on-write multi-node graph live state summary.
///
/// Each node lives behind its own `Arc<GraphNodeLiveState>`, so updating one node
/// shares every other node's allocation unchanged. Both per-node and graph-level
/// event rings are bounded.
#[allow(dead_code)]
pub(crate) struct GraphLiveSummary {
    revision: u64,
    node_event_capacity: usize,
    nodes: BTreeMap<String, Arc<GraphNodeLiveState>>,
    events: EventRing<GraphLiveEvent>,
    cached_snapshot: Option<Arc<GraphLiveSummarySnapshot>>,
}

#[allow(dead_code)]
impl GraphLiveSummary {
    pub fn new() -> Self {
        Self::with_event_capacity(GRAPH_EVENT_RING_LIMIT, GRAPH_EVENT_RING_LIMIT)
    }

    pub fn with_event_capacity(node_event_capacity: usize, graph_event_capacity: usize) -> Self {
        Self {
            revision: 0,
            node_event_capacity: node_event_capacity.max(1),
            nodes: BTreeMap::new(),
            events: EventRing::new(graph_event_capacity),
            cached_snapshot: None,
        }
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    pub fn node(&self, node_id: &str) -> Option<Arc<GraphNodeLiveState>> {
        self.nodes.get(node_id).map(Arc::clone)
    }

    pub fn remove_node(&mut self, node_id: &str) -> bool {
        let removed = self.nodes.remove(node_id).is_some();
        if removed {
            self.revision += 1;
            self.cached_snapshot = None;
        }
        removed
    }

    fn node_mut(&mut self, node_id: &str) -> &mut GraphNodeLiveState {
        let capacity = self.node_event_capacity;
        let entry = self.nodes.entry(node_id.to_owned()).or_insert_with(|| {
            Arc::new(GraphNodeLiveState::with_event_capacity(node_id, capacity))
        });
        Arc::make_mut(entry)
    }

    fn push_graph_event(
        &mut self,
        node_id: &str,
        event: String,
        status: GraphNodeStatus,
        queue_depth: usize,
    ) -> u64 {
        self.revision += 1;
        self.cached_snapshot = None;
        self.events.push(GraphLiveEvent {
            revision: self.revision,
            node_id: node_id.to_owned(),
            event,
            status,
            queue_depth,
        });
        self.revision
    }

    pub fn record_node_event(
        &mut self,
        node_id: &str,
        event: impl Into<String>,
        status: GraphNodeStatus,
        queue_depth: usize,
    ) -> u64 {
        let event_name = event.into();
        let node = self.node_mut(node_id);
        let entry = node.record_event(event_name, status, queue_depth);
        self.push_graph_event(node_id, entry.event, entry.status, entry.queue_depth)
    }

    pub fn record_node_drop(&mut self, node_id: &str, queue_depth: usize) -> u64 {
        let node = self.node_mut(node_id);
        let entry = node.record_drop(queue_depth);
        self.push_graph_event(node_id, entry.event, entry.status, entry.queue_depth)
    }

    pub fn record_node_stall(&mut self, node_id: &str, queue_depth: usize) -> u64 {
        let node = self.node_mut(node_id);
        let entry = node.record_stall(queue_depth);
        self.push_graph_event(node_id, entry.event, entry.status, entry.queue_depth)
    }

    pub fn set_node_status(&mut self, node_id: &str, status: GraphNodeStatus) -> u64 {
        let node = self.node_mut(node_id);
        let entry = node.set_status(status);
        self.push_graph_event(node_id, entry.event, entry.status, entry.queue_depth)
    }

    pub fn set_node_error(&mut self, node_id: &str, error: Option<String>) -> u64 {
        let node = self.node_mut(node_id);
        let status = node.status;
        let queue_depth = node.queue_depth;
        node.set_error(error);
        self.push_graph_event(node_id, "error_updated".into(), status, queue_depth)
    }

    pub fn total_events(&self) -> u64 {
        self.nodes.values().map(|node| node.event_count).sum()
    }

    pub fn total_queue_depth(&self) -> usize {
        self.nodes.values().map(|node| node.queue_depth).sum()
    }

    pub fn total_drops(&self) -> u64 {
        self.nodes.values().map(|node| node.drop_count).sum()
    }

    pub fn total_stalls(&self) -> u64 {
        self.nodes.values().map(|node| node.stall_count).sum()
    }

    pub fn status_counts(&self) -> BTreeMap<String, usize> {
        let mut counts = BTreeMap::new();
        for node in self.nodes.values() {
            *counts.entry(node.status.as_str().to_owned()).or_insert(0) += 1;
        }
        counts
    }

    pub fn summary_json(&self) -> Json {
        let nodes: Map<String, Json> = self
            .nodes
            .iter()
            .map(|(id, node)| (id.clone(), node.summary_json()))
            .collect();
        json!({
            "revision": self.revision,
            "node_count": self.nodes.len(),
            "total_events": self.total_events(),
            "total_queue_depth": self.total_queue_depth(),
            "total_drops": self.total_drops(),
            "total_stalls": self.total_stalls(),
            "status_counts": self.status_counts(),
            "evicted_events": self.events.evicted_count(),
            "retained_events": self.events.len(),
            "nodes": nodes,
        })
    }

    /// Return the cached `Arc` summary snapshot, reusing it across read polls
    /// until the graph revision advances.
    pub fn snapshot(&mut self) -> Arc<GraphLiveSummarySnapshot> {
        if let Some(snapshot) = &self.cached_snapshot {
            if snapshot.revision == self.revision {
                return Arc::clone(snapshot);
            }
        }
        let snapshot = Arc::new(GraphLiveSummarySnapshot {
            revision: self.revision,
            json: Arc::new(self.summary_json()),
        });
        self.cached_snapshot = Some(Arc::clone(&snapshot));
        snapshot
    }

    pub fn delta_since(&self, since_revision: u64) -> GraphLiveDelta {
        let earliest = self.events.front().map(|event| event.revision);
        let truncated = is_delta_truncated(
            since_revision,
            self.revision,
            earliest,
            self.events.evicted_count(),
        );
        let events = self
            .events
            .iter()
            .filter(|event| event.revision > since_revision)
            .cloned()
            .collect();
        GraphLiveDelta {
            from_revision: since_revision,
            current_revision: self.revision,
            earliest_retained_revision: earliest,
            truncated,
            evicted_count: self.events.evicted_count(),
            events,
        }
    }
}

impl Default for GraphLiveSummary {
    fn default() -> Self {
        Self::new()
    }
}

fn escape_pointer_token(token: &str) -> String {
    token.replace('~', "~0").replace('/', "~1")
}

struct CachedSnapshot {
    session_ptr: usize,
    revision: u64,
    cursor: usize,
    source_len: usize,
    bindings_len: usize,
    inbox_len: usize,
    user_len: usize,
    ui_events_len: usize,
    ui_dirty: bool,
    status: String,
    value: Arc<Json>,
}

fn snapshot_cache() -> &'static Mutex<VecDeque<CachedSnapshot>> {
    static CACHE: std::sync::OnceLock<Mutex<VecDeque<CachedSnapshot>>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(VecDeque::new()))
}

fn invalidate_cached_snapshot(session_ptr: usize) {
    if let Ok(mut cache) = snapshot_cache().lock() {
        cache.retain(|entry| entry.session_ptr != session_ptr);
    }
}

#[derive(Clone)]
pub(crate) struct Plan {
    pub program: Program,
    pub stream: Option<crate::stream::StreamProgram>,
    pub body_start: usize,
    pub screen: Option<crate::ui::syntax::Screen>,
}
#[cfg(test)]
thread_local! {
    /// Test-only count of `Plan::parse` calls on this thread, so tests can prove how
    /// often a source is parsed.
    static PARSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn count_parse() {
    PARSES.with(|count| count.set(count.get() + 1));
}

impl Plan {
    pub fn parse(source: &str) -> Result<Self> {
        #[cfg(test)]
        count_parse();
        if source.len() > 65536 {
            bail!("source exceeds 64 KiB");
        }
        if crate::ui::syntax::is_screen(source) {
            return Ok(Self {
                program: Program {
                    definitions: Default::default(),
                    inputs: Vec::new(),
                    steps: Vec::new(),
                    output: None,
                    trigger: None,
                },
                stream: None,
                body_start: 0,
                screen: Some(crate::ui::syntax::parse(source)?),
            });
        }
        if crate::stream::is_stream(source) {
            let stream = crate::stream::parse(source)?;
            return Ok(Self {
                program: stream.pipeline.clone(),
                stream: Some(stream),
                body_start: 0,
                screen: None,
            });
        }
        let program = crate::parser::parse(source)?;
        let line = program.trigger.as_ref().map(|trigger| match trigger {
            Trigger::Every { line, .. }
            | Trigger::Cron { line, .. }
            | Trigger::Listen { line, .. } => *line,
        });
        let body_start = line.map_or(0, |line| {
            program
                .steps
                .iter()
                .take_while(|step| step.line < line)
                .count()
        });
        Ok(Self {
            program,
            stream: None,
            body_start,
            screen: None,
        })
    }
    pub fn locals(&self) -> Vec<String> {
        let mut names = Vec::new();
        let mut index = 0;
        while let Some(step) = self.program.steps.get(index) {
            match &step.kind {
                // A reusable call's body is callee-local; only the names the
                // call returns to this scope are inventoried.
                StepKind::CallProgram { call, end, .. } => {
                    push_call_names(call, &mut names);
                    index += end;
                    continue;
                }
                // A loop body runs in this scope. Its writes are either outer
                // names, which reset must restore, or iteration-local names,
                // which reset removes when unseeded. Walk the body like other steps.
                StepKind::Loop {
                    kind: crate::ast::LoopKind::ForEach { binding, .. },
                    ..
                } => names.push(binding.clone()),
                StepKind::Read { binding, .. } | StepKind::ReadStdin { binding } => {
                    names.extend(binding.iter().cloned())
                }
                StepKind::ParseJson { binding }
                | StepKind::TakeJson { binding, .. }
                | StepKind::TakeJsonDynamic { binding, .. }
                | StepKind::BindValue { binding, .. }
                | StepKind::CaptureBytes { binding }
                | StepKind::InspectJob { binding, .. }
                | StepKind::Catch { binding, .. }
                | StepKind::TempScope { binding, .. } => names.push(binding.clone()),
                StepKind::AwaitJob {
                    status_binding,
                    result_binding,
                    ..
                } => {
                    names.extend(status_binding.iter().cloned());
                    names.extend(result_binding.iter().cloned());
                }
                StepKind::TaskGroup {
                    binding,
                    tasks,
                    each,
                    ..
                } => {
                    names.push(binding.clone());
                    names.extend(each.iter().map(|each| each.binding.clone()));
                    for call in tasks {
                        push_call_names(call, &mut names);
                    }
                }
                StepKind::SpawnJob { stages, .. } => {
                    for stage in stages {
                        push_call_names(&stage.call, &mut names);
                    }
                }
                StepKind::Invoke { call, .. } => push_call_names(call, &mut names),
                _ => {}
            }
            index += 1;
        }
        if let Some(Trigger::Listen { binding, .. }) = &self.program.trigger {
            names.push(binding.clone());
        }
        names
    }
    pub fn end(&self, cursor: usize) -> usize {
        runtime::live::node_end(&self.program, cursor)
    }
}

/// The names a native or program call writes into the scope that invokes it.
fn push_call_names(call: &crate::ast::Invocation, names: &mut Vec<String>) {
    names.extend(call.binding.iter().cloned());
    names.extend(call.status_binding.iter().cloned());
    names.extend(call.result_binding.iter().cloned());
}

/// Reset or restart: each script-written name returns to its startup value, or is
/// removed when the startup seed does not provide one. Other bindings stay put.
#[cfg(test)]
fn restore_locals(
    bindings: &mut BTreeMap<String, Json>,
    locals: &[String],
    initial: &BTreeMap<String, Json>,
) {
    for name in locals {
        match initial.get(name) {
            Some(value) => {
                bindings.insert(name.clone(), value.clone());
            }
            None => {
                bindings.remove(name);
            }
        }
    }
}

pub(crate) fn argument(value: &Json) -> Value {
    match value {
        Json::String(text) => Value::String(text.clone()),
        Json::Bool(boolean) => Value::Bool(*boolean),
        Json::Number(number) if number.as_i64().is_some() => {
            Value::Integer(number.as_i64().unwrap())
        }
        Json::Array(values) => Value::List(values.iter().map(argument).collect()),
        Json::Object(values) => Value::Record(
            values
                .iter()
                .map(|(key, value)| (key.clone(), argument(value)))
                .collect(),
        ),
        Json::Null => Value::Null,
        Json::Number(number) => Value::Number(number.clone()),
    }
}
pub(crate) fn plain(value: Value) -> Json {
    match value {
        Value::String(text) => json!(text),
        Value::Integer(n) => json!(n),
        Value::Bool(b) => json!(b),
        Value::List(values) => Json::Array(values.into_iter().map(plain).collect()),
        Value::Reference(name) => json!(name),
        Value::Record(values) => Json::Object(
            values
                .into_iter()
                .map(|(key, value)| (key, plain(value)))
                .collect(),
        ),
        Value::Null => Json::Null,
        Value::Number(number) => Json::Number(number),
    }
}
impl Document {
    // The caller holds the state mutex. Roll back before returning any error;
    // no observer can see the temporary candidate, and unrelated fields stay put.
    pub fn enqueue(&mut self, record: Data) -> Result<bool> {
        self.inbox.push_back(record);
        let result = within_state_limit(self);
        if !matches!(result, Ok(true)) {
            self.inbox.pop_back();
        }
        result
    }
    // The caller holds the state mutex. The event is pushed onto the queue in place and
    // popped again if `check` rejects the edited document, so an event never copies the
    // rest of the document (sources, bindings, input, inbox, user data).
    pub fn queue_ui_event(
        &mut self,
        event: Option<Json>,
        check: impl FnOnce(&Document) -> Result<()>,
    ) -> Result<()> {
        let events = self
            .ui
            .get_mut("events")
            .and_then(Json::as_array_mut)
            .context("missing UI events queue")?;
        if events.len() >= MAX_QUEUE {
            bail!("UI event queue is full");
        }
        events.push(event.context("event requires value")?);
        if let Err(error) = check(self) {
            if let Some(events) = self.ui.get_mut("events").and_then(Json::as_array_mut) {
                events.pop();
            }
            return Err(error);
        }
        Ok(())
    }
    pub fn replace_ui(&mut self, ui: Json) -> Result<bool> {
        let previous = std::mem::replace(&mut self.ui, ui);
        let result = within_state_limit(self);
        if !matches!(result, Ok(true)) {
            self.ui = previous;
        }
        result
    }
    pub fn replace_input(&mut self, data: Data) -> Result<()> {
        let previous = std::mem::replace(&mut self.input, data);
        let result = within_state_limit(self);
        if !matches!(result, Ok(true)) {
            self.input = previous;
        }
        if !result? {
            bail!("state exceeds 8 MiB");
        }
        Ok(())
    }
    pub fn begin_record(&mut self, binding: &str) -> Result<()> {
        let record = self.inbox.pop_front().context("listener inbox is empty")?;
        let text = match &record {
            Data::Text { text } => text.clone(),
            // Preserve the existing rejection policy: consume invalid UTF-8 so
            // a later valid record can recover after an explicit resume.
            Data::Bytes { bytes } => std::str::from_utf8(bytes)
                .context("listener records must be UTF-8 text")?
                .to_owned(),
        };
        let previous_input = std::mem::replace(&mut self.input, record);
        let previous_binding = self.bindings.insert(binding.to_owned(), Json::String(text));
        let result = within_state_limit(self);
        if !matches!(result, Ok(true)) {
            let record = std::mem::replace(&mut self.input, previous_input);
            self.inbox.push_front(record);
            if let Some(previous) = previous_binding {
                self.bindings.insert(binding.to_owned(), previous);
            } else {
                self.bindings.remove(binding);
            }
        }
        if !result? {
            bail!("state exceeds 8 MiB");
        }
        Ok(())
    }
    pub fn node_state(&self) -> NodeState {
        NodeState {
            cwd: self.cwd.clone(),
            bindings: self
                .bindings
                .iter()
                .map(|(key, value)| (key.clone(), argument(value)))
                .collect(),
            data: self.input.bytes(),
        }
    }
    pub fn apply_node(&mut self, state: NodeState) {
        self.cwd = state.cwd;
        self.bindings = state
            .bindings
            .into_iter()
            .map(|(key, value)| {
                let json = self
                    .bindings
                    .get(&key)
                    .filter(|original| argument(original) == value)
                    .cloned()
                    .unwrap_or_else(|| plain(value));
                (key, json)
            })
            .collect();
        self.input = Data::from_bytes(state.data);
    }
}

/// `run_mode` is true for `execute run --control`, a finite run that ends; only it
/// may exit or fail. A served live program keeps its state and never ends.
pub(crate) fn validate(
    doc: &Document,
    registry: &Registry,
    max_bytes: usize,
    run_mode: bool,
) -> Result<Plan> {
    let plan = Plan::parse(&doc.source)?;
    validate_parsed(doc, &plan, registry, max_bytes, run_mode)?;
    Ok(plan)
}

/// `validate` for a plan that was already parsed from `doc.source`. The caller owns
/// that pairing: `State.plan` is parsed from `State.doc.source` and is replaced in the
/// same step as every write of the source (see the list at `State::plan`), so an event
/// that only queues UI input reuses it instead of parsing the source again.
fn validate_parsed(
    doc: &Document,
    plan: &Plan,
    registry: &Registry,
    max_bytes: usize,
    run_mode: bool,
) -> Result<()> {
    if !doc.cwd.is_absolute() || !doc.cwd.is_dir() || doc.cwd.to_str().is_none() {
        bail!("cwd must be an existing absolute directory");
    }
    if doc.input.len() > max_bytes
        || doc.inbox.len() > MAX_QUEUE
        || doc.inbox.iter().any(|v| v.len() > max_bytes)
    {
        bail!("input/record size or inbox capacity exceeded");
    }
    for name in doc.bindings.keys() {
        if name.is_empty()
            || matches!(name.as_str(), "true" | "false")
            || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
            || name.as_bytes()[0].is_ascii_digit()
        {
            bail!(
                "invalid binding name {name:?}; use letters, digits and underscores, starting with a letter or underscore"
            );
        }
    }
    if registry
        .host_state::<Option<crate::capabilities::CapabilityPolicy>>()
        .is_some()
    {
        if let Some(screen) = &plan.screen {
            let policy_program = Program {
                definitions: Default::default(),
                inputs: Vec::new(),
                steps: screen
                    .components
                    .values()
                    .flat_map(|component| &component.handlers)
                    .flat_map(|handler| &handler.actions)
                    .filter_map(|action| match action {
                        crate::ui::syntax::Action::Native(step) => Some(step.clone()),
                        _ => None,
                    })
                    .collect(),
                output: None,
                trigger: None,
            };
            crate::capabilities::preflight(&policy_program, registry, &doc.cwd)?;
        } else {
            // `Plan::program` is the full prospective program, including
            // definitions and service triggers, even when the cursor is later.
            crate::capabilities::preflight(&plan.program, registry, &doc.cwd)?;
        }
    }
    crate::inputs::validate(&plan.program.inputs)?;
    let mut declared = BTreeMap::new();
    for input in &plan.program.inputs {
        let value = doc.bindings.get(&input.name).with_context(|| {
            format!(
                "missing declared input {:?}; supply /bindings/{} with the source",
                input.name, input.name
            )
        })?;
        declared.insert(input.name.clone(), input.parse_json(value)?);
    }
    if let Some(screen) = &plan.screen {
        crate::ui::syntax::validate(screen, registry)?;
        crate::ui::validate_live_state(screen, &doc.ui)?;
        if doc.cursor != 0 || !doc.bindings.is_empty() {
            bail!(
                "UI state uses component inputs/widgets; cursor must be 0 and root bindings must be empty"
            );
        }
        if !within_state_limit(doc)? {
            bail!("state exceeds 8 MiB");
        }
        return Ok(());
    }
    if !doc.ui.is_null() {
        bail!("ui state requires a screen program");
    }
    if doc.cursor > plan.program.steps.len() {
        bail!("cursor is past the end of the program");
    }
    let mut index = 0;
    while index < doc.cursor {
        index = plan.end(index);
    }
    if index != doc.cursor {
        bail!("cursor must be at a native pipeline or control-block boundary");
    }
    if let Some(stream) = &plan.stream {
        runtime::preflight_inputs(&stream.pipeline, registry, &declared)?;
        crate::stream::validate_with_inputs(
            stream,
            registry,
            doc.bindings.keys().cloned().collect(),
        )?;
        if doc.cursor != 0 && doc.cursor != plan.program.steps.len() {
            bail!("a stream is one indivisible native pipeline");
        }
    } else {
        let mut names: std::collections::BTreeSet<String> = doc.bindings.keys().cloned().collect();
        if let Some(trigger) = &plan.program.trigger {
            match trigger {
                Trigger::Every { interval_ms, .. }
                    if *interval_ms == 0
                        || std::time::Instant::now()
                            .checked_add(std::time::Duration::from_millis(*interval_ms))
                            .is_none() =>
                {
                    bail!("interval must be positive")
                }
                Trigger::Cron { expression, .. } => {
                    crate::schedule::CronSchedule::parse(expression)?;
                }
                Trigger::Listen {
                    binding, source, ..
                } => {
                    if let crate::ast::ListenSource::Applet(call) = source {
                        let producer = crate::stream::StreamProgram {
                            pipeline: Program {
                                definitions: Default::default(),
                                inputs: plan.program.inputs.clone(),
                                steps: vec![crate::ast::Step {
                                    line: 0,
                                    label: None,
                                    kind: StepKind::Invoke {
                                        call: call.clone(),
                                        connection: crate::ast::Connection::Start,
                                    },
                                }],
                                output: None,
                                trigger: None,
                            },
                            line_limit: None,
                        };
                        crate::stream::validate_with_inputs(
                            &producer,
                            registry,
                            doc.bindings.keys().cloned().collect(),
                        )?;
                        runtime::preflight_inputs(&producer.pipeline, registry, &declared)?;
                    }
                    names.insert(binding.clone());
                }
                _ => {}
            }
        }
        let tail = Program {
            definitions: plan.program.definitions.clone(),
            inputs: plan.program.inputs.clone(),
            steps: plan.program.steps[doc.cursor..].to_vec(),
            output: None,
            trigger: None,
        };
        // Live documents refuse hand-over and detached launch anywhere in the program.
        crate::runtime::handoff::reject_in_live(&plan.program)?;
        runtime::preflight_inputs(&tail, registry, &declared)?;
        runtime::validate_live(
            &tail,
            registry,
            names,
            doc.cursor > 0
                || !doc.bindings.is_empty()
                || doc.input.len() > 0
                || matches!(plan.program.trigger, Some(Trigger::Listen { .. })),
            run_mode,
        )?;
        for step in &plan.program.steps[..plan.body_start] {
            match &step.kind {
                StepKind::UseFolder { .. } => {}
                StepKind::Invoke { call, .. }
                    if registry.resolve_call(call)?.builtin
                        == Some(crate::manifest::Builtin::Cd) => {}
                _ => bail!("service setup requires a folder directive or cd builtin"),
            }
        }
    }
    if !within_state_limit(doc)? {
        bail!("state exceeds 8 MiB");
    }
    Ok(())
}

/// How a run-mode program ended: the status it reports to the process, and the
/// `fail with message` text, if any.
#[derive(Clone, Debug)]
pub(crate) struct ExitRecord {
    pub status: i32,
    pub message: Option<String>,
}

pub(crate) struct State {
    pub doc: Document,
    pub job_session: Arc<runtime::live::JobSession>,
    pub redactor: Arc<crate::security::SecretRedactor>,
    pub registry: Registry,
    /// Set by a run-mode program's `exit with`/`fail with`, or by a failed command.
    pub exit: Option<ExitRecord>,
    /// Breakpoints and the statement a run is paused before.
    pub debug: super::debug::Control,
    /// `Plan::parse(&doc.source)`, kept as a cache of the source. Every write of
    /// `doc.source` replaces this in the same step, or writes the same text back:
    /// the start in `mod.rs` (`serve`, from `validate`), the edit in `request`
    /// (`create`/`update`/`delete`/`patch`, which parses the candidate source and
    /// sets this plan only after validation), and the reset in `request`, which
    /// clones the document and keeps its source. The worker in `worker.rs` clones
    /// the document and applies a node's bindings and input, never the source.
    pub plan: Plan,
    pub revision: u64,
    pub running: bool,
    pub in_flight: bool,
    pub status: String,
    pub uncertain: bool,
    pub error: Option<String>,
    pub active: Option<(usize, usize)>,
    pub step_budget: Option<usize>,
    pub cycle: bool,
    pub runs: usize,
    pub nodes: usize,
    pub launches: usize,
    pub cache_hits: usize,
    pub last_output: Data,
    pub active_cancel: Arc<AtomicBool>,
    pub producer_cancel: Arc<AtomicBool>,
    pub producer_done: bool,
    pub producer_error: Option<String>,
    pub producer_epoch: u64,
    pub events: VecDeque<Json>,
    pub ui_epoch: u64,
    pub ui_dirty: bool,
    pub ui_frame: String,
    pub ui_applied_revision: u64,
    pub ui_errors: Json,
}
impl Drop for State {
    fn drop(&mut self) {
        invalidate_cached_snapshot(Arc::as_ptr(&self.job_session) as usize);
    }
}
impl State {
    pub fn changed(&mut self, event: &str) {
        self.revision += 1;
        invalidate_cached_snapshot(Arc::as_ptr(&self.job_session) as usize);
        while self.events.len() >= EVENT_HISTORY_LIMIT {
            self.events.pop_front();
        }
        self.events.push_back(json!({"revision":self.revision,"event":event,"cursor":self.doc.cursor,"status":self.status}));
    }
    /// Incremental event delta strictly after `since_revision`.
    #[allow(dead_code)]
    pub fn events_since(&self, since_revision: u64) -> StateDelta {
        let earliest = self
            .events
            .front()
            .and_then(|event| event.get("revision").and_then(Json::as_u64));
        let evicted_count = self.revision.saturating_sub(self.events.len() as u64);
        let truncated = is_delta_truncated(since_revision, self.revision, earliest, evicted_count);
        let events: Vec<Json> = self
            .events
            .iter()
            .filter(|event| {
                event
                    .get("revision")
                    .and_then(Json::as_u64)
                    .is_some_and(|rev| rev > since_revision)
            })
            .cloned()
            .collect();
        StateDelta {
            from_revision: since_revision,
            current_revision: self.revision,
            earliest_retained_revision: earliest,
            truncated,
            evicted_count,
            events,
            patches: Vec::new(),
        }
    }
    /// Return an `Arc`-shared snapshot of the full wire view, reusing the cached
    /// allocation across read polls until the state revision or shape changes.
    pub(crate) fn snapshot_arc(&self) -> Arc<Json> {
        let session_ptr = Arc::as_ptr(&self.job_session) as usize;
        let ui_events_len = self
            .doc
            .ui
            .get("events")
            .and_then(Json::as_array)
            .map_or(0, Vec::len);
        if let Ok(cache) = snapshot_cache().lock() {
            if let Some(entry) = cache.iter().rev().find(|entry| {
                entry.session_ptr == session_ptr
                    && entry.revision == self.revision
                    && entry.cursor == self.doc.cursor
                    && entry.source_len == self.doc.source.len()
                    && entry.bindings_len == self.doc.bindings.len()
                    && entry.inbox_len == self.doc.inbox.len()
                    && entry.user_len == self.doc.user.len()
                    && entry.ui_events_len == ui_events_len
                    && entry.ui_dirty == self.ui_dirty
                    && entry.status == self.status
            }) {
                return Arc::clone(&entry.value);
            }
        }
        let value = Arc::new(
            json!({"state":self.masked_document(),"runtime":self.runtime(true),"events":self.events}),
        );
        if let Ok(mut cache) = snapshot_cache().lock() {
            cache.retain(|entry| entry.session_ptr != session_ptr);
            if cache.len() == SNAPSHOT_CACHE_LIMIT {
                cache.pop_front();
            }
            cache.push_back(CachedSnapshot {
                session_ptr,
                revision: self.revision,
                cursor: self.doc.cursor,
                source_len: self.doc.source.len(),
                bindings_len: self.doc.bindings.len(),
                inbox_len: self.doc.inbox.len(),
                user_len: self.doc.user.len(),
                ui_events_len,
                ui_dirty: self.ui_dirty,
                status: self.status.clone(),
                value: Arc::clone(&value),
            });
        }
        value
    }
    fn runtime(&self, output: bool) -> Json {
        let error = self
            .error
            .as_deref()
            .map(|text| self.redactor.redact_text(text));
        let producer_error = self
            .producer_error
            .as_deref()
            .map(|text| self.redactor.redact_text(text));
        let mut value = json!({"pid":std::process::id(),"execute_version":env!("CARGO_PKG_VERSION"),"status":self.status,"running":self.running,"in_flight":self.in_flight,"active_node":self.active,"effects_may_be_incomplete":self.uncertain,"error":error,"runs_completed":self.runs,"nodes_completed":self.nodes,"completed_native_launches":self.launches,"cache_hits":self.cache_hits,"producer_done":self.producer_done,"producer_error":producer_error,"frame":self.ui_frame,"ui_applied_revision":self.ui_applied_revision,"ui_errors":self.ui_errors});
        value["debug"] = self.debug.json();
        if output {
            value["last_output"] = self.last_output_json();
        }
        value
    }
    pub fn snapshot(&self) -> Json {
        (*self.snapshot_arc()).clone()
    }
    /// The names of the program's secret prompt inputs. Their answers are withheld from
    /// every read, as records withhold them.
    pub(crate) fn secret_names(&self) -> Vec<String> {
        crate::runtime::sensitive_binding_names(&self.plan.program, &self.registry)
            .into_iter()
            .collect()
    }
    fn last_output_json(&self) -> Json {
        if self.secret_names().is_empty() {
            json!(self.last_output)
        } else {
            withheld_marker()
        }
    }
    /// The state document with every secret answer replaced by the withheld marker.
    fn masked_document(&self) -> Json {
        let secret_names = self.secret_names();
        let mut value = serde_json::to_value(&self.doc).unwrap_or(Json::Null);
        value["source"] = json!(self.redactor.redact_text(&self.doc.source));
        if !secret_names.is_empty() {
            let masked = withhold_secret_bindings(&self.doc.bindings, &secret_names);
            value["bindings"] = json!(masked);
            value["input"] = withheld_marker();
        }
        value
    }
    fn ack(&self) -> Json {
        json!({"ok":true,"revision":self.revision,"result":{"status":self.status,"running":self.running,"in_flight":self.in_flight,"cursor":self.doc.cursor,"effects_may_be_incomplete":self.uncertain}})
    }
    fn read(&self, path: Option<&str>) -> Result<Json> {
        let parts = tokens(path.unwrap_or(""))?;
        if parts.is_empty() {
            return Ok(self.snapshot());
        }
        let (value, offset) = match parts[0].as_str() {
            "runtime" => {
                if parts.get(1).is_some_and(|part| part == "last_output") {
                    (self.last_output_json(), 2)
                } else {
                    (self.runtime(parts.len() == 1), 1)
                }
            }
            "events" => (json!(self.events), 1),
            "bindings" if parts.len() > 1 => {
                let value = self
                    .doc
                    .bindings
                    .get(&parts[1])
                    .cloned()
                    .ok_or_else(|| fail("not_found", "path does not exist"))?;
                let withheld = self.secret_names().contains(&parts[1]);
                (if withheld { withheld_marker() } else { value }, 2)
            }
            "user" if parts.len() > 1 => (
                self.doc
                    .user
                    .get(&parts[1])
                    .cloned()
                    .ok_or_else(|| fail("not_found", "path does not exist"))?,
                2,
            ),
            "inbox" if parts.len() > 1 => {
                let index = array_index(&parts[1], self.doc.inbox.len(), false)?;
                (json!(self.doc.inbox[index]), 2)
            }
            "bindings" => (
                json!(withhold_secret_bindings(
                    &self.doc.bindings,
                    &self.secret_names()
                )),
                1,
            ),
            "user" => (json!(self.doc.user), 1),
            "inbox" => (json!(self.doc.inbox), 1),
            "input" => (
                if self.secret_names().is_empty() {
                    json!(self.doc.input)
                } else {
                    withheld_marker()
                },
                1,
            ),
            "ui" => {
                return self
                    .doc
                    .ui
                    .pointer(&path.unwrap()[3..])
                    .cloned()
                    .ok_or_else(|| fail("not_found", "path does not exist"));
            }
            "source" => (json!(self.redactor.redact_text(&self.doc.source)), 1),
            "cwd" => (json!(self.doc.cwd), 1),
            "cursor" => (json!(self.doc.cursor), 1),
            _ => return Err(fail("not_found", "path does not exist")),
        };
        let mut selected = &value;
        for part in &parts[offset..] {
            selected = match selected {
                Json::Object(map) => map.get(part),
                Json::Array(array) => array_index(part, array.len(), false)
                    .ok()
                    .and_then(|index| array.get(index)),
                _ => None,
            }
            .ok_or_else(|| fail("not_found", "path does not exist"))?;
        }
        Ok(selected.clone())
    }
}
/// The value a read shows in place of a withheld secret answer.
pub(crate) fn withheld_marker() -> Json {
    json!({ "withheld": "secret" })
}

/// Whether a value is exactly the withheld marker. Any other value, including a JSON
/// object that merely has a `withheld` field, is an ordinary answer.
pub(crate) fn is_withheld_marker(value: &Json) -> bool {
    *value == withheld_marker()
}

/// A copy of `bindings` with each present secret answer replaced by the marker.
pub(crate) fn withhold_secret_bindings(
    bindings: &BTreeMap<String, Json>,
    secret: &[String],
) -> BTreeMap<String, Json> {
    let mut masked = bindings.clone();
    for name in secret {
        if masked.contains_key(name) {
            masked.insert(name.clone(), withheld_marker());
        }
    }
    masked
}

/// Put back the stored answer wherever a write carried the marker for a secret. A
/// marker with nothing stored is removed, so the marker is never kept as an answer.
pub(crate) fn restore_secret_bindings(
    candidate: &mut BTreeMap<String, Json>,
    stored: &BTreeMap<String, Json>,
    secret: &[String],
) {
    for name in secret {
        if candidate.get(name).is_some_and(is_withheld_marker) {
            match stored.get(name) {
                Some(answer) => {
                    candidate.insert(name.clone(), answer.clone());
                }
                None => {
                    candidate.remove(name);
                }
            }
        }
    }
}

#[cfg(test)]
mod locals_inventory_tests {
    use super::*;

    fn locals(source: &str) -> Vec<String> {
        Plan::parse(source).unwrap().locals()
    }

    fn has(names: &[String], name: &str) -> bool {
        names.iter().any(|candidate| candidate == name)
    }

    #[test]
    fn reusable_native_job_and_group_outputs_are_inventoried() {
        let names = locals(concat!(
            "define a program named tool\n",
            "  accept x as text\n",
            "  run \"printf\" with arguments [\"%s\", x] and keep status as callee_status\n",
            "run program tool with x \"v\" and keep status as reusable_status\n",
            "run \"printf\" with arguments [\"a\"] and keep status as native_status and keep result as native_result\n",
            "spawn as build\n",
            "  run \"printf\" with arguments [\"a\"]\n",
            "inspect build as build_state\n",
            "await build and keep status as build_status and keep result as build_result\n",
            "parallel for each item in [\"a\", \"b\"] at most 2 as results\n",
            "  run \"printf\" with arguments [\"%s\", item]\n",
        ));
        for name in [
            "reusable_status",
            "native_status",
            "native_result",
            "build_state",
            "build_status",
            "build_result",
            "results",
        ] {
            assert!(has(&names, name), "{name} missing from {names:?}");
        }
        assert!(
            !has(&names, "callee_status"),
            "callee-local names stay private: {names:?}"
        );
    }

    #[test]
    fn loop_body_writes_are_inventoried() {
        let names = locals(concat!(
            "repeat 2 times\n",
            "  run \"printf\" with arguments [\"a\"] and keep status as loop_status\n",
            "  run \"printf\" with arguments [\"b\"] and keep result as loop_result\n",
        ));
        assert!(has(&names, "loop_status"), "{names:?}");
        assert!(has(&names, "loop_result"), "{names:?}");
    }

    #[test]
    fn reset_restores_seeded_names_and_clears_unseeded_ones() {
        // `s` is seeded with 7 and a run left 0 in it; `extra` has no seed.
        // A user binding that no program writes must survive the reset.
        let mut bindings = BTreeMap::from([
            ("s".to_owned(), json!(0)),
            ("extra".to_owned(), json!(1)),
            ("note".to_owned(), json!("user")),
        ]);
        let initial = BTreeMap::from([("s".to_owned(), json!(7))]);
        let names = locals("run \"printf\" with arguments [\"a\"] and keep status as s\nrun \"printf\" with arguments [\"b\"] and keep status as extra\n");
        restore_locals(&mut bindings, &names, &initial);
        assert_eq!(bindings["s"], json!(7));
        assert!(!bindings.contains_key("extra"));
        assert_eq!(bindings["note"], json!("user"));
    }
}

#[cfg(test)]
mod secret_binding_tests {
    use super::*;

    fn bindings() -> BTreeMap<String, Json> {
        BTreeMap::from([
            ("token".to_owned(), json!("hunter2")),
            ("name".to_owned(), json!("ada")),
        ])
    }

    #[test]
    fn reads_withhold_only_present_secret_answers() {
        let masked =
            withhold_secret_bindings(&bindings(), &["token".to_owned(), "absent".to_owned()]);
        assert_eq!(masked["token"], withheld_marker());
        assert_eq!(masked["name"], json!("ada"));
        assert!(!masked.contains_key("absent"));
        assert!(!serde_json::to_string(&masked).unwrap().contains("hunter2"));
    }

    #[test]
    fn a_write_that_carries_the_marker_keeps_the_stored_answer() {
        let mut candidate = BTreeMap::from([
            ("token".to_owned(), withheld_marker()),
            ("name".to_owned(), json!("grace")),
        ]);
        restore_secret_bindings(&mut candidate, &bindings(), &["token".to_owned()]);
        assert_eq!(candidate["token"], json!("hunter2"));
        assert_eq!(
            candidate["name"],
            json!("grace"),
            "ordinary bindings are not touched"
        );
    }

    #[test]
    fn a_marker_with_nothing_stored_is_removed_not_kept() {
        let mut candidate = BTreeMap::from([("token".to_owned(), withheld_marker())]);
        restore_secret_bindings(&mut candidate, &BTreeMap::new(), &["token".to_owned()]);
        assert!(!candidate.contains_key("token"));
    }

    #[test]
    fn a_real_answer_written_by_a_client_is_accepted() {
        let mut candidate = BTreeMap::from([("token".to_owned(), json!("new-answer"))]);
        restore_secret_bindings(&mut candidate, &bindings(), &["token".to_owned()]);
        assert_eq!(candidate["token"], json!("new-answer"));
    }

    #[test]
    fn only_the_exact_sentinel_is_the_marker() {
        assert!(is_withheld_marker(&withheld_marker()));
        assert!(!is_withheld_marker(&json!({"withheld": "old"})));
        assert!(!is_withheld_marker(
            &json!({"withheld": "secret", "enabled": true})
        ));
        assert!(!is_withheld_marker(&json!("secret")));
    }

    #[test]
    fn secret_json_with_a_withheld_field_replaces_an_existing_answer() {
        let stored = BTreeMap::from([("config".to_owned(), json!({"withheld": "old"}))]);
        let new_value = json!({"withheld": "new", "enabled": true});
        let mut candidate = BTreeMap::from([("config".to_owned(), new_value.clone())]);
        restore_secret_bindings(&mut candidate, &stored, &["config".to_owned()]);
        assert_eq!(
            candidate["config"], new_value,
            "the requested change is kept"
        );
    }

    #[test]
    fn secret_json_with_a_withheld_field_is_accepted_when_nothing_is_stored() {
        let new_value = json!({"withheld": "new", "enabled": true});
        let mut candidate = BTreeMap::from([("config".to_owned(), new_value.clone())]);
        restore_secret_bindings(&mut candidate, &BTreeMap::new(), &["config".to_owned()]);
        assert_eq!(candidate["config"], new_value);
    }

    #[test]
    fn the_genuine_marker_keeps_a_stored_json_answer() {
        let stored = BTreeMap::from([("config".to_owned(), json!({"withheld": "old", "n": 1}))]);
        let mut candidate = BTreeMap::from([("config".to_owned(), withheld_marker())]);
        restore_secret_bindings(&mut candidate, &stored, &["config".to_owned()]);
        assert_eq!(candidate["config"], json!({"withheld": "old", "n": 1}));
    }

    #[test]
    fn masking_a_stored_json_answer_exposes_no_value() {
        let stored = BTreeMap::from([(
            "config".to_owned(),
            json!({"withheld": "old", "key": "hunter3"}),
        )]);
        let masked = withhold_secret_bindings(&stored, &["config".to_owned()]);
        assert_eq!(masked["config"], withheld_marker());
        let text = serde_json::to_string(&masked).unwrap();
        assert!(!text.contains("hunter3") && !text.contains("old"));
    }
}

#[cfg(test)]
mod flood_budget_tests {
    use super::*;

    fn at(start: std::time::Instant, millis: u64) -> std::time::Instant {
        start + std::time::Duration::from_millis(millis)
    }

    #[test]
    fn burst_admits_then_sheds_until_refill() {
        let mut budget = FloodBudget::new();
        let start = std::time::Instant::now();
        for _ in 0..FLOOD_BURST {
            assert!(budget.try_admit(start));
        }
        assert!(
            !budget.try_admit(start),
            "past the burst, non-priority sheds"
        );
        // A full second refills exactly SUSTAINED_ACCEPTS_PER_SECOND tokens.
        let later = at(start, 1000);
        for _ in 0..SUSTAINED_ACCEPTS_PER_SECOND {
            assert!(budget.try_admit(later));
        }
        assert!(!budget.try_admit(later));
    }

    #[test]
    fn refill_never_exceeds_the_burst() {
        let mut budget = FloodBudget::new();
        let start = std::time::Instant::now();
        assert!(budget.try_admit(start));
        // Even an hour of idleness refills only up to the burst cap.
        let much_later = at(start, 3_600_000);
        for _ in 0..FLOOD_BURST {
            assert!(budget.try_admit(much_later));
        }
        assert!(!budget.try_admit(much_later));
    }
}

#[cfg(test)]
mod patch_test_permission {
    use super::*;

    #[test]
    fn every_patch_test_requires_read_scope_regardless_of_json_pointer_path() {
        for path in [
            "", // document root
            "/inbox",
            "/inbox/0",
            "/inbox/0/text",
            "/ui",
            "/ui/events",
            "/ui/events/0/type",
            "/ui/events/~10", // escaped slash within a descendant token
            "/user/note",
            "/cwd",
            "/bindings/public",
            "/source",
        ] {
            let request = json!({"operations":[{"op":"test","path":path,"value":"guess"}]});
            assert!(patch_contains_test("patch", &request), "{path}");
        }

        for (operation, request) in [
            (
                "patch",
                json!({"operations":[{"op":"replace","path":"/inbox/0/text","value":"guess"}]}),
            ),
            ("update", json!({"path":"/inbox/0/text","value":"guess"})),
        ] {
            assert!(
                !patch_contains_test(operation, &request),
                "{operation}: {request}"
            );
        }
    }
}

/// Burst-tolerant flood budget for non-priority admissions on the live control
/// endpoint. A fresh server starts with [`FLOOD_BURST`] immediate non-priority
/// admissions — enough for a legitimate burst such as eight workers driving a
/// thousand back-to-back CRUD operations — and the budget refills at
/// [`SUSTAINED_ACCEPTS_PER_SECOND`] per second. Past the burst, a sustained
/// same-user flood of non-priority traffic sheds with `busy` instead of costing
/// a handler thread (Unix) or reaching policy/state work. Reserve-eligible
/// priority (`read`, `control stop` that may claim the reserve lane) never
/// spends the budget; fake-priority frames demoted to the general lane do,
/// like any other general-lane traffic. Partial connections that never
/// deliver a full request never spend it either.
pub(crate) const FLOOD_BURST: usize = 2048;
pub(crate) const SUSTAINED_ACCEPTS_PER_SECOND: u64 = 64;

/// Token bucket behind [`FLOOD_BURST`]/[`SUSTAINED_ACCEPTS_PER_SECOND`].
/// Checked under its lock in the accept loop on Unix (before any thread or
/// slot is claimed) and in the handler on Windows (after parsing, before
/// policy/state work). Refills lazily by the clock, so shedding lifts promptly
/// once a burst ends, and the balance is capped so the tracker itself stays
/// bounded however long a flood lasts.
#[derive(Debug)]
pub(crate) struct FloodBudget {
    tokens: f64,
    updated: std::time::Instant,
}

impl FloodBudget {
    pub(crate) fn new() -> Self {
        Self {
            tokens: FLOOD_BURST as f64,
            updated: std::time::Instant::now(),
        }
    }

    fn refill(&mut self, now: std::time::Instant) {
        let elapsed = now.saturating_duration_since(self.updated).as_secs_f64();
        if elapsed > 0.0 {
            self.tokens = (self.tokens + elapsed * SUSTAINED_ACCEPTS_PER_SECOND as f64)
                .min(FLOOD_BURST as f64);
            self.updated = now;
        }
    }

    /// Spend one token for a non-priority admission, refilling first by the
    /// clock. Returns false past the burst: the caller sheds with `busy`
    /// without spawning a handler or touching policy/state.
    pub(crate) fn try_admit(&mut self, now: std::time::Instant) -> bool {
        self.refill(now);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

pub(crate) struct Shared {
    pub state: Mutex<State>,
    pub wake: Condvar,
    pub stop: Arc<AtomicBool>,
    pub registry: Registry,
    /// Burst-tolerant flood budget (see [`FloodBudget`]). Unix checks it in the
    /// accept loop before spawning; Windows checks it in the handler after
    /// parsing but before policy/state work. Reserve-eligible priority never
    /// spends it; demoted fake-priority frames do.
    pub flood: Mutex<FloodBudget>,
    pub max_bytes: usize,
    pub initial_cwd: PathBuf,
    pub initial_bindings: BTreeMap<String, Json>,
    pub initial_input: Data,
    pub headless: bool,
    /// `execute run --control`: stream uncaptured stdout to this terminal and allow
    /// the program to exit.
    pub run_mode: bool,
    /// The `--agent-policy` file the server started with, if any. `control
    /// reload-agents` re-reads this path so revocations and new grants take
    /// effect without restarting the server.
    pub agent_policy_path: Option<PathBuf>,
    /// Explicit `serve --allow-unauthenticated` opt-in. When false and no
    /// agent policy is installed, mutating live operations are refused.
    pub allow_unauthenticated: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    pub op: String,
    pub path: Option<String>,
    #[serde(default)]
    pub value: RequestValue,
    pub operations: Option<Vec<Json>>,
    pub action: Option<String>,
    pub if_revision: Option<u64>,
    pub after: Option<u64>,
    pub timeout_ms: Option<u64>,
}

/// A request value that keeps a missing field distinct from explicit JSON
/// null. `Option<Json>` cannot represent both because serde maps a JSON null
/// directly to `None`.
#[derive(Debug, Default)]
pub(crate) enum RequestValue {
    #[default]
    Missing,
    Present(Json),
}

impl RequestValue {
    fn as_ref(&self) -> Option<&Json> {
        match self {
            Self::Missing => None,
            Self::Present(value) => Some(value),
        }
    }

    fn into_option(self) -> Option<Json> {
        match self {
            Self::Missing => None,
            Self::Present(value) => Some(value),
        }
    }
}

impl<'de> Deserialize<'de> for RequestValue {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        Json::deserialize(deserializer).map(Self::Present)
    }
}

#[derive(Debug)]
pub(crate) struct ApiError {
    pub code: &'static str,
    pub message: String,
}
impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for ApiError {}
fn fail(code: &'static str, message: &str) -> anyhow::Error {
    ApiError {
        code,
        message: message.into(),
    }
    .into()
}

fn tokens(path: &str) -> Result<Vec<String>> {
    if path.is_empty() {
        return Ok(Vec::new());
    }
    if !path.starts_with('/') {
        bail!("path must be an RFC 6901 JSON pointer");
    }
    path[1..]
        .split('/')
        .map(|part| {
            let mut text = String::new();
            let mut chars = part.chars();
            while let Some(c) = chars.next() {
                if c != '~' {
                    text.push(c);
                    continue;
                }
                text.push(match chars.next() {
                    Some('0') => '~',
                    Some('1') => '/',
                    _ => bail!("invalid JSON pointer escape"),
                });
            }
            Ok(text)
        })
        .collect()
}
fn array_index(text: &str, len: usize, append: bool) -> Result<usize> {
    if append && text == "-" {
        return Ok(len);
    }
    if text.is_empty() || !text.bytes().all(|c| c.is_ascii_digit()) {
        bail!("array index must contain decimal digits");
    }
    if text.len() > 1 && text.starts_with('0') {
        bail!("array indices cannot have leading zeroes");
    }
    let index = text.parse::<usize>().context("invalid array index")?;
    if index > len || (!append && index == len) {
        bail!("array index is out of bounds");
    }
    Ok(index)
}
fn mutate_parts(root: &mut Json, op: &str, parts: &[String], value: Option<Json>) -> Result<()> {
    if parts.is_empty() {
        bail!("replace individual state fields; the document root is fixed");
    }
    let mut parent = root;
    for part in &parts[..parts.len() - 1] {
        parent = match parent {
            Json::Object(map) => map.get_mut(part).context("path parent does not exist")?,
            Json::Array(array) => {
                let i = array_index(part, array.len(), false)?;
                &mut array[i]
            }
            _ => bail!("path parent is not a container"),
        };
    }
    let key = parts.last().unwrap();
    let value = || value.clone().context("operation requires value");
    match parent {
        Json::Object(map) => {
            let exists = map.contains_key(key);
            match op {
                "create" if exists => {
                    return Err(fail("already_exists", "create requires an absent path"));
                }
                "update" | "replace" | "remove" | "delete" | "test" if !exists => {
                    return Err(fail("not_found", "path does not exist"));
                }
                _ => {}
            }
            match op {
                "create" | "add" | "update" | "replace" => {
                    map.insert(key.clone(), value()?);
                }
                "remove" | "delete" => {
                    map.remove(key);
                }
                "test" => {
                    if map.get(key) != Some(&value()?) {
                        return Err(fail("test_failed", "patch test failed"));
                    }
                }
                _ => bail!("unsupported patch operation"),
            }
        }
        Json::Array(array) => {
            let insert = matches!(op, "create" | "add");
            let index = array_index(key, array.len(), insert)?;
            match op {
                "create" | "add" => array.insert(index, value()?),
                "update" | "replace" => array[index] = value()?,
                "remove" | "delete" => {
                    array.remove(index);
                }
                "test" => {
                    if array[index] != value()? {
                        return Err(fail("test_failed", "patch test failed"));
                    }
                }
                _ => bail!("unsupported patch operation"),
            }
        }
        _ => bail!("path parent is not a container"),
    }
    Ok(())
}

/// Segment-level copy-on-write edit buffer for [`Document`] mutations.
///
/// Touches only the fields (and individual `bindings`/`user` entries) referenced
/// by a mutation batch, avoiding full-document `serde_json::to_value` /
/// `from_value` round-trips when editing small fields on a large document.
#[derive(Default)]
struct DocumentCow {
    source: Option<Json>,
    cwd: Option<Json>,
    input: Option<Json>,
    cursor: Option<Json>,
    inbox: Option<Json>,
    bindings_full: Option<Json>,
    bindings_overlay: BTreeMap<String, Option<Json>>,
    user_full: Option<Json>,
    user_overlay: BTreeMap<String, Option<Json>>,
    ui_full: Option<Json>,
    ui_events_appended: Vec<Json>,
    deleted_fields: std::collections::BTreeSet<String>,
    extra: BTreeMap<String, Json>,
}

const DOCUMENT_FIELDS: &[&str] = &[
    "source", "cwd", "bindings", "input", "cursor", "inbox", "user", "ui",
];

fn apply_map_overlay<'a>(
    base_contains: impl Fn(&str) -> bool,
    base_get: impl Fn(&str) -> Option<&'a Json>,
    overlay: &mut BTreeMap<String, Option<Json>>,
    op: &str,
    parts: &[String],
    value: Option<Json>,
) -> Result<()> {
    let key = &parts[0];
    let exists = match overlay.get(key) {
        Some(entry) => entry.is_some(),
        None => base_contains(key),
    };
    if parts.len() == 1 {
        match op {
            "create" if exists => {
                return Err(fail("already_exists", "create requires an absent path"));
            }
            "update" | "replace" | "remove" | "delete" | "test" if !exists => {
                return Err(fail("not_found", "path does not exist"));
            }
            _ => {}
        }
        match op {
            "create" | "add" | "update" | "replace" => {
                overlay.insert(
                    key.clone(),
                    Some(value.context("operation requires value")?),
                );
            }
            "remove" | "delete" => {
                overlay.insert(key.clone(), None);
            }
            "test" => {
                let expected = value.context("operation requires value")?;
                let actual = match overlay.get(key) {
                    Some(entry) => entry.as_ref(),
                    None => base_get(key),
                };
                if actual != Some(&expected) {
                    return Err(fail("test_failed", "patch test failed"));
                }
            }
            _ => bail!("unsupported patch operation"),
        }
        return Ok(());
    }
    if !exists {
        bail!("path parent does not exist");
    }
    if !overlay.contains_key(key) {
        let cloned = base_get(key).cloned();
        overlay.insert(key.clone(), cloned);
    }
    let entry = overlay
        .get_mut(key)
        .and_then(Option::as_mut)
        .context("path parent does not exist")?;
    mutate_parts(entry, op, &parts[1..], value)
}

impl DocumentCow {
    fn field_exists(&self, field: &str) -> bool {
        if DOCUMENT_FIELDS.contains(&field) {
            !self.deleted_fields.contains(field)
        } else {
            self.extra.contains_key(field)
        }
    }

    fn current_source<'a>(&'a self, doc: &'a Document) -> Result<&'a str> {
        match &self.source {
            Some(value) => value.as_str().context("state source must be text"),
            None if self.deleted_fields.contains("source") => bail!("state source must be text"),
            None => Ok(doc.source.as_str()),
        }
    }

    fn materialize_ui(&mut self, doc: &Document) -> &mut Json {
        if self.ui_full.is_none() {
            let mut ui = if self.deleted_fields.contains("ui") {
                Json::Null
            } else {
                doc.ui.clone()
            };
            if !self.ui_events_appended.is_empty() {
                if let Some(events) = ui.get_mut("events").and_then(Json::as_array_mut) {
                    events.append(&mut self.ui_events_appended);
                }
            }
            self.ui_full = Some(ui);
            self.deleted_fields.remove("ui");
        }
        self.ui_full.as_mut().unwrap()
    }

    fn materialize_bindings(&mut self, doc: &Document) -> &mut Json {
        if self.bindings_full.is_none() {
            let mut map = Map::new();
            for (k, v) in &doc.bindings {
                if let Some(override_value) = self.bindings_overlay.get(k) {
                    if let Some(value) = override_value {
                        map.insert(k.clone(), value.clone());
                    }
                } else {
                    map.insert(k.clone(), v.clone());
                }
            }
            for (k, v) in std::mem::take(&mut self.bindings_overlay) {
                if let Some(value) = v {
                    map.insert(k, value);
                }
            }
            self.bindings_full = Some(Json::Object(map));
            self.deleted_fields.remove("bindings");
        }
        self.bindings_full.as_mut().unwrap()
    }

    fn materialize_user(&mut self, doc: &Document) -> &mut Json {
        if self.user_full.is_none() {
            let mut map = Map::new();
            for (k, v) in &doc.user {
                if let Some(override_value) = self.user_overlay.get(k) {
                    if let Some(value) = override_value {
                        map.insert(k.clone(), value.clone());
                    }
                } else {
                    map.insert(k.clone(), v.clone());
                }
            }
            for (k, v) in std::mem::take(&mut self.user_overlay) {
                if let Some(value) = v {
                    map.insert(k, value);
                }
            }
            self.user_full = Some(Json::Object(map));
            self.deleted_fields.remove("user");
        }
        self.user_full.as_mut().unwrap()
    }

    fn apply(
        &mut self,
        doc: &Document,
        op: &str,
        parts: &[String],
        value: Option<Json>,
    ) -> Result<()> {
        if parts.is_empty() {
            bail!("replace individual state fields; the document root is fixed");
        }
        let field = parts[0].as_str();
        if !DOCUMENT_FIELDS.contains(&field) {
            let exists = self.extra.contains_key(field);
            if parts.len() == 1 {
                match op {
                    "create" if exists => {
                        return Err(fail("already_exists", "create requires an absent path"));
                    }
                    "update" | "replace" | "remove" | "delete" | "test" if !exists => {
                        return Err(fail("not_found", "path does not exist"));
                    }
                    _ => {}
                }
                match op {
                    "create" | "add" | "update" | "replace" => {
                        self.extra
                            .insert(field.to_owned(), value.context("operation requires value")?);
                    }
                    "remove" | "delete" => {
                        self.extra.remove(field);
                    }
                    "test" => {
                        if self.extra.get(field)
                            != Some(&value.context("operation requires value")?)
                        {
                            return Err(fail("test_failed", "patch test failed"));
                        }
                    }
                    _ => bail!("unsupported patch operation"),
                }
                return Ok(());
            }
            let entry = self
                .extra
                .get_mut(field)
                .context("path parent does not exist")?;
            return mutate_parts(entry, op, &parts[1..], value);
        }

        if parts.len() == 1 {
            let exists = self.field_exists(field);
            match op {
                "create" if exists => {
                    return Err(fail("already_exists", "create requires an absent path"));
                }
                "update" | "replace" | "remove" | "delete" | "test" if !exists => {
                    return Err(fail("not_found", "path does not exist"));
                }
                _ => {}
            }
            match op {
                "remove" | "delete" => {
                    self.deleted_fields.insert(field.to_owned());
                    match field {
                        "source" => self.source = None,
                        "cwd" => self.cwd = None,
                        "input" => self.input = None,
                        "cursor" => self.cursor = None,
                        "inbox" => self.inbox = None,
                        "bindings" => {
                            self.bindings_full = None;
                            self.bindings_overlay.clear();
                        }
                        "user" => {
                            self.user_full = None;
                            self.user_overlay.clear();
                        }
                        "ui" => {
                            self.ui_full = None;
                            self.ui_events_appended.clear();
                        }
                        _ => {}
                    }
                }
                "create" | "add" | "update" | "replace" => {
                    let val = value.context("operation requires value")?;
                    self.deleted_fields.remove(field);
                    match field {
                        "source" => self.source = Some(val),
                        "cwd" => self.cwd = Some(val),
                        "input" => self.input = Some(val),
                        "cursor" => self.cursor = Some(val),
                        "inbox" => self.inbox = Some(val),
                        "bindings" => {
                            self.bindings_overlay.clear();
                            self.bindings_full = Some(val);
                        }
                        "user" => {
                            self.user_overlay.clear();
                            self.user_full = Some(val);
                        }
                        "ui" => {
                            self.ui_events_appended.clear();
                            self.ui_full = Some(val);
                        }
                        _ => {}
                    }
                }
                "test" => {
                    let expected = value.context("operation requires value")?;
                    let matches = match field {
                        "source" => match &self.source {
                            Some(v) => v == &expected,
                            None => expected.as_str() == Some(doc.source.as_str()),
                        },
                        "cursor" => match &self.cursor {
                            Some(v) => v == &expected,
                            None => expected.as_u64() == Some(doc.cursor as u64),
                        },
                        "cwd" => match &self.cwd {
                            Some(v) => v == &expected,
                            None => json!(doc.cwd) == expected,
                        },
                        "input" => match &self.input {
                            Some(v) => v == &expected,
                            None => json!(doc.input) == expected,
                        },
                        "inbox" => match &self.inbox {
                            Some(v) => v == &expected,
                            None => json!(doc.inbox) == expected,
                        },
                        "bindings" => {
                            let current = self.materialize_bindings(doc);
                            *current == expected
                        }
                        "user" => {
                            let current = self.materialize_user(doc);
                            *current == expected
                        }
                        "ui" => {
                            let current = self.materialize_ui(doc);
                            *current == expected
                        }
                        _ => false,
                    };
                    if !matches {
                        return Err(fail("test_failed", "patch test failed"));
                    }
                }
                _ => bail!("unsupported patch operation"),
            }
            return Ok(());
        }

        if self.deleted_fields.contains(field) {
            bail!("path parent does not exist");
        }
        match field {
            "bindings" => {
                if self.bindings_full.is_some() {
                    let target = self.bindings_full.as_mut().unwrap();
                    mutate_parts(target, op, &parts[1..], value)
                } else {
                    apply_map_overlay(
                        |k| doc.bindings.contains_key(k),
                        |k| doc.bindings.get(k),
                        &mut self.bindings_overlay,
                        op,
                        &parts[1..],
                        value,
                    )
                }
            }
            "user" => {
                if self.user_full.is_some() {
                    let target = self.user_full.as_mut().unwrap();
                    mutate_parts(target, op, &parts[1..], value)
                } else {
                    apply_map_overlay(
                        |k| doc.user.contains_key(k),
                        |k| doc.user.get(k),
                        &mut self.user_overlay,
                        op,
                        &parts[1..],
                        value,
                    )
                }
            }
            "ui" if self.ui_full.is_none()
                && parts.len() == 3
                && parts[1] == "events"
                && parts[2] == "-"
                && matches!(op, "create" | "add")
                && doc.ui.get("events").and_then(Json::as_array).is_some() =>
            {
                self.ui_events_appended
                    .push(value.context("operation requires value")?);
                Ok(())
            }
            "ui" => {
                let target = self.materialize_ui(doc);
                mutate_parts(target, op, &parts[1..], value)
            }
            "inbox" => {
                if self.inbox.is_none() {
                    self.inbox = Some(json!(doc.inbox));
                }
                mutate_parts(self.inbox.as_mut().unwrap(), op, &parts[1..], value)
            }
            "input" => {
                if self.input.is_none() {
                    self.input = Some(json!(doc.input));
                }
                mutate_parts(self.input.as_mut().unwrap(), op, &parts[1..], value)
            }
            "source" => {
                if self.source.is_none() {
                    self.source = Some(Json::String(doc.source.clone()));
                }
                mutate_parts(self.source.as_mut().unwrap(), op, &parts[1..], value)
            }
            "cwd" => {
                if self.cwd.is_none() {
                    self.cwd = Some(json!(doc.cwd));
                }
                mutate_parts(self.cwd.as_mut().unwrap(), op, &parts[1..], value)
            }
            "cursor" => {
                if self.cursor.is_none() {
                    self.cursor = Some(json!(doc.cursor));
                }
                mutate_parts(self.cursor.as_mut().unwrap(), op, &parts[1..], value)
            }
            _ => bail!("path parent is not a container"),
        }
    }
}

/// Rollback guard that restores only the segments swapped into a live [`Document`]
/// if validation fails or panics before commit.
struct DocUndo<'a> {
    doc: &'a mut Document,
    source: Option<String>,
    cwd: Option<PathBuf>,
    input: Option<Data>,
    cursor: Option<usize>,
    inbox: Option<VecDeque<Data>>,
    bindings_full: Option<BTreeMap<String, Json>>,
    bindings_entries: Vec<(String, Option<Json>)>,
    user_full: Option<Map<String, Json>>,
    user_entries: Vec<(String, Option<Json>)>,
    ui_full: Option<Json>,
    ui_events_appended: usize,
    committed: bool,
}

impl<'a> DocUndo<'a> {
    fn new(doc: &'a mut Document) -> Self {
        Self {
            doc,
            source: None,
            cwd: None,
            input: None,
            cursor: None,
            inbox: None,
            bindings_full: None,
            bindings_entries: Vec::new(),
            user_full: None,
            user_entries: Vec::new(),
            ui_full: None,
            ui_events_appended: 0,
            committed: false,
        }
    }

    fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for DocUndo<'_> {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        if let Some(source) = self.source.take() {
            self.doc.source = source;
        }
        if let Some(cwd) = self.cwd.take() {
            self.doc.cwd = cwd;
        }
        if let Some(input) = self.input.take() {
            self.doc.input = input;
        }
        if let Some(cursor) = self.cursor.take() {
            self.doc.cursor = cursor;
        }
        if let Some(inbox) = self.inbox.take() {
            self.doc.inbox = inbox;
        }
        if let Some(bindings) = self.bindings_full.take() {
            self.doc.bindings = bindings;
        } else {
            for (name, previous) in self.bindings_entries.drain(..).rev() {
                match previous {
                    Some(value) => {
                        self.doc.bindings.insert(name, value);
                    }
                    None => {
                        self.doc.bindings.remove(&name);
                    }
                }
            }
        }
        if let Some(user) = self.user_full.take() {
            self.doc.user = user;
        } else {
            for (key, previous) in self.user_entries.drain(..).rev() {
                match previous {
                    Some(value) => {
                        self.doc.user.insert(key, value);
                    }
                    None => {
                        self.doc.user.remove(&key);
                    }
                }
            }
        }
        if let Some(ui) = self.ui_full.take() {
            self.doc.ui = ui;
        } else if self.ui_events_appended > 0 {
            if let Some(events) = self.doc.ui.get_mut("events").and_then(Json::as_array_mut) {
                let keep = events.len().saturating_sub(self.ui_events_appended);
                events.truncate(keep);
            }
        }
    }
}

/// Whether a patch includes a `test` operation. Every test is an equality
/// oracle over state and therefore requires the same read permission as a
/// direct `read`, regardless of its path.
pub(crate) fn patch_contains_test(operation: &str, request: &Json) -> bool {
    if operation != "patch" {
        return false;
    }
    request
        .get("operations")
        .and_then(Json::as_array)
        .into_iter()
        .flatten()
        .any(|entry| entry.get("op").and_then(Json::as_str) == Some("test"))
}

/// A JSON Patch test must not compare against the stored value of a secret
/// binding. Reject the binding map itself (an ancestor of every secret), and
/// every path at or below a secret binding. `parts` has already been decoded
/// as an RFC 6901 pointer, so escaped binding names are handled consistently
/// with `mutate`.
fn test_targets_redacted_state(
    parts: &[String],
    secret_names: &[String],
    source_is_redacted: bool,
) -> bool {
    match parts.first().map(String::as_str) {
        // `/bindings` is an ancestor of every secret binding. A secret name
        // also protects the binding itself and every nested path below it.
        Some("bindings") => match parts.get(1) {
            None => true,
            Some(name) => secret_names.iter().any(|secret| secret == name),
        },
        // Reads replace the whole input record whenever the program contains
        // a secret binding, and source reads redact any registered secret text.
        Some("input") => !secret_names.is_empty(),
        Some("source") => source_is_redacted,
        _ => false,
    }
}

pub(crate) fn request(shared: &Shared, request: Request) -> Result<Json> {
    let mut state = shared.state.lock().unwrap();
    if request.op == "wait" {
        let after = request.after.context("wait requires after revision")?;
        let timeout = request.timeout_ms.unwrap_or(1000);
        if timeout > 10000 {
            bail!("wait timeout may not exceed 10000 ms");
        }
        if after > state.revision {
            bail!("after revision is ahead of the server");
        }
        let (guard, _) = shared
            .wake
            .wait_timeout_while(state, std::time::Duration::from_millis(timeout), |s| {
                s.revision <= after && !shared.stop.load(Ordering::Relaxed)
            })
            .unwrap();
        state = guard;
        return Ok(
            json!({"ok":true,"revision":state.revision,"result":{"changed":state.revision>after,"snapshot":state.read(request.path.as_deref())?}}),
        );
    }
    if request.op == "read" {
        let result = state.read(request.path.as_deref())?;
        return Ok(json!({"ok":true,"revision":state.revision,"result":result}));
    }
    if request
        .if_revision
        .is_some_and(|revision| revision != state.revision)
    {
        return Err(fail(
            "conflict",
            "revision changed; read current state before retrying",
        ));
    }
    if shared.stop.load(Ordering::Relaxed) {
        return Err(fail("stopping", "session is stopping"));
    }
    match request.op.as_str() {
        "control" => {
            match request
                .action
                .as_deref()
                .context("control requires action")?
            {
                "breakpoint" => {
                    state.debug.breakpoints = super::debug::lines(request.value.as_ref())?;
                }
                "continue" if state.debug.paused.is_none() => {
                    return Err(fail(
                        "not_paused",
                        "continue applies only to a run paused at a breakpoint",
                    ));
                }
                // Paused at a breakpoint: release the statement. `step` pauses again
                // before the next one; `continue` runs to the next breakpoint.
                "resume" | "step" | "continue" if state.debug.paused.is_some() => {
                    state.debug.stepping = request.action.as_deref() == Some("step");
                    state.debug.release = true;
                    shared.wake.notify_all();
                }
                "pause" => {
                    state.running = false;
                    if !state.in_flight {
                        state.status = "paused".into();
                    }
                }
                "cancel" => {
                    state.running = false;
                    state.active_cancel.store(true, Ordering::Relaxed);
                    if !state.in_flight {
                        state.status = "paused".into();
                    }
                }
                "stop" => {
                    shared.stop.store(true, Ordering::Relaxed);
                    state.running = false;
                    state.status = "stopping".into();
                    state.active_cancel.store(true, Ordering::Relaxed);
                    state.producer_cancel.store(true, Ordering::Relaxed);
                }
                "resume" | "step" | "retry" => {
                    if state.in_flight {
                        if state.plan.stream.is_some() && request.action.as_deref() != Some("retry")
                        {
                            state.running = true;
                            state.step_budget = if request.action.as_deref() == Some("step") {
                                Some(1)
                            } else {
                                None
                            };
                            state.changed("stream_resumed");
                            shared.wake.notify_all();
                            return Ok(state.ack());
                        }
                        return Err(fail(
                            "busy",
                            "wait for the active group to reach its boundary",
                        ));
                    }
                    if state.doc.cursor == state.plan.program.steps.len()
                        && state.plan.program.trigger.is_none()
                        && state.plan.screen.is_none()
                    {
                        return Err(fail(
                            "completed",
                            "edit cursor or use restart to run this completed program again",
                        ));
                    }
                    if state.uncertain && request.action.as_deref() != Some("retry") {
                        return Err(fail(
                            "uncertain_effects",
                            "use retry to explicitly authorize re-execution, or edit cursor to skip the failed group",
                        ));
                    }
                    validate(
                        &state.doc,
                        &shared.registry,
                        shared.max_bytes,
                        shared.run_mode,
                    )?;
                    state.uncertain = false;
                    state.error = None;
                    state.running = true;
                    state.status = "ready".into();
                    state.step_budget = if request.action.as_deref() == Some("step") {
                        Some(1)
                    } else {
                        None
                    };
                }
                "reset" | "restart" => {
                    if state.in_flight {
                        return Err(fail("busy", "pause/cancel and wait before resetting"));
                    }
                    let locals = state.plan.locals();
                    let next_ui = state
                        .plan
                        .screen
                        .as_ref()
                        .map(crate::ui::initial_live_state)
                        .transpose()?;
                    let state_ref = &mut *state;
                    let plan = &state_ref.plan;
                    let mut undo = DocUndo::new(&mut state_ref.doc);
                    let mut seen = std::collections::BTreeSet::new();
                    for name in locals {
                        if !seen.insert(name.clone()) {
                            continue;
                        }
                        let previous = match shared.initial_bindings.get(&name) {
                            Some(value) => undo.doc.bindings.insert(name.clone(), value.clone()),
                            None => undo.doc.bindings.remove(&name),
                        };
                        undo.bindings_entries.push((name, previous));
                    }
                    undo.cursor = Some(std::mem::replace(&mut undo.doc.cursor, 0));
                    undo.cwd = Some(std::mem::replace(
                        &mut undo.doc.cwd,
                        shared.initial_cwd.clone(),
                    ));
                    undo.input = Some(std::mem::replace(
                        &mut undo.doc.input,
                        shared.initial_input.clone(),
                    ));
                    if let Some(ui) = next_ui {
                        undo.ui_full = Some(std::mem::replace(&mut undo.doc.ui, ui));
                    }
                    validate_parsed(
                        undo.doc,
                        plan,
                        &shared.registry,
                        shared.max_bytes,
                        shared.run_mode,
                    )?;
                    undo.commit();
                    state.ui_epoch += 1;
                    state.ui_dirty = true;
                    state.cycle = false;
                    state.uncertain = false;
                    state.error = None;
                    state.running = request.action.as_deref() == Some("restart");
                    state.step_budget = None;
                    state.status = if state.running { "ready" } else { "paused" }.into();
                    state.producer_epoch += 1;
                    state.producer_cancel.store(true, Ordering::Relaxed);
                }
                "restart-source" => {
                    state.producer_epoch += 1;
                    state.producer_cancel.store(true, Ordering::Relaxed);
                }
                "reload-agents" => {
                    // Re-read the startup agent policy so revocations and new
                    // grants apply to this running server. The swap is one
                    // atomic handle replacement: in-flight handlers keep the
                    // old policy, new requests see the new one. Fail closed:
                    // an unreadable or invalid file keeps the old policy and
                    // reports the error instead.
                    let path = shared
                        .agent_policy_path
                        .as_ref()
                        .context("reload-agents requires the server to run with --agent-policy")?;
                    let policy = super::auth::AgentAuthPolicy::load(path)
                        .with_context(|| format!("reloading agent policy {}", path.display()))?;
                    shared.registry.set_host_state(Some(policy));
                    // A policy reload is not a document change, so it answers
                    // without bumping the revision or waking `wait` pollers.
                    return Ok(state.ack());
                }
                _ => bail!("unknown control action"),
            }
            state.changed(request.action.as_deref().unwrap());
        }
        "event" => {
            if state.plan.screen.is_none() {
                bail!("event requires a live UI program");
            }
            // The event does not change the source, so the plan the state already holds
            // (parsed from `doc.source`, see `State::plan`) is validated against, not re-parsed.
            let State { doc, plan, .. } = &mut *state;
            doc.queue_ui_event(request.value.into_option(), |candidate| {
                validate_parsed(
                    candidate,
                    plan,
                    &shared.registry,
                    shared.max_bytes,
                    shared.run_mode,
                )
            })?;
            state.ui_dirty = true;
            state.changed("ui_event_queued");
        }
        "send" => {
            if !matches!(state.plan.program.trigger, Some(Trigger::Listen { .. })) {
                bail!("send requires a listener program");
            }
            let record: Data = serde_json::from_value(
                request
                    .value
                    .into_option()
                    .context("send requires a text/bytes value")?,
            )?;
            if record.len() > shared.max_bytes || state.doc.inbox.len() >= MAX_QUEUE {
                return Err(fail("capacity", "inbox or record capacity exceeded"));
            }
            if !state.doc.enqueue(record)? {
                return Err(fail("capacity", "state exceeds 8 MiB"));
            }
            state.changed("input_queued");
        }
        "create" | "update" | "delete" | "patch" => {
            let mut edit = DocumentCow::default();
            let operations = if request.op == "patch" {
                request.operations.context("patch requires operations")?
            } else {
                let mut operation = json!({
                    "op": request.op,
                    "path": request.path.context("mutation requires path")?,
                });
                if let Some(value) = request.value.into_option() {
                    operation
                        .as_object_mut()
                        .expect("constructed operation is an object")
                        .insert("value".into(), value);
                }
                vec![operation]
            };
            if operations.is_empty() || operations.len() > 128 {
                bail!("patch needs 1..128 operations");
            }
            let old_secret_names = state.secret_names();
            let mut secret_names = old_secret_names.clone();
            let mut checked_source = state.doc.source.clone();
            let mut source_is_redacted =
                state.redactor.redact_text(&state.doc.source) != state.doc.source;
            for operation in operations {
                let op = operation
                    .get("op")
                    .and_then(Json::as_str)
                    .context("patch operation needs op")?;
                let path = operation
                    .get("path")
                    .and_then(Json::as_str)
                    .context("patch operation needs path")?;
                let parts = tokens(path)?;
                let current_source = edit.current_source(&state.doc)?;
                if current_source != checked_source {
                    // A batch may introduce a secret input before testing its
                    // binding. Keep existing secret names too, so changing or
                    // removing the declaration cannot declassify a value in
                    // the middle of the same batch.
                    let candidate_plan = Plan::parse(current_source)?;
                    secret_names.extend(crate::runtime::sensitive_binding_names(
                        &candidate_plan.program,
                        &state.registry,
                    ));
                    source_is_redacted |=
                        candidate_plan.program.inputs.iter().any(|input| {
                            crate::ast::is_sensitive(input) && input.default.is_some()
                        });
                    checked_source = current_source.to_owned();
                }
                if op == "test"
                    && test_targets_redacted_state(&parts, &secret_names, source_is_redacted)
                {
                    return Err(fail(
                        "secret_test_denied",
                        "patch test cannot target redacted state",
                    ));
                }
                if state.in_flight
                    && !parts.first().is_some_and(|v| {
                        v == "user"
                            || v == "inbox"
                            || (v == "ui" && parts.get(1).is_some_and(|field| field == "events"))
                    })
                {
                    return Err(fail(
                        "busy",
                        "state edits require a safe boundary; pause or cancel, then wait",
                    ));
                }
                edit.apply(&state.doc, op, &parts, operation.get("value").cloned())?;
            }
            if !edit.extra.is_empty() {
                bail!("invalid state document");
            }
            for required in [
                "source", "cwd", "bindings", "input", "cursor", "inbox", "user",
            ] {
                if edit.deleted_fields.contains(required) {
                    bail!("invalid state document");
                }
            }
            let mut next_source = edit
                .source
                .map(serde_json::from_value::<String>)
                .transpose()
                .context("invalid state document")?;
            let next_cwd = edit
                .cwd
                .map(serde_json::from_value::<PathBuf>)
                .transpose()
                .context("invalid state document")?;
            let next_input = edit
                .input
                .map(serde_json::from_value::<Data>)
                .transpose()
                .context("invalid state document")?;
            let next_cursor = edit
                .cursor
                .map(serde_json::from_value::<usize>)
                .transpose()
                .context("invalid state document")?;
            let next_inbox = edit
                .inbox
                .map(serde_json::from_value::<VecDeque<Data>>)
                .transpose()
                .context("invalid state document")?;
            let mut next_bindings_full = edit
                .bindings_full
                .map(serde_json::from_value::<BTreeMap<String, Json>>)
                .transpose()
                .context("invalid state document")?;
            let mut next_bindings_overlay = edit.bindings_overlay;
            let next_user_full = edit
                .user_full
                .map(serde_json::from_value::<Map<String, Json>>)
                .transpose()
                .context("invalid state document")?;
            let next_user_overlay = edit.user_overlay;
            let mut next_ui_full = if edit.deleted_fields.contains("ui") && edit.ui_full.is_none() {
                Some(Json::Null)
            } else {
                edit.ui_full
            };
            let mut next_ui_events = edit.ui_events_appended;

            // A client that sends back a read of a secret binding sends the marker. The
            // stored answer stays; the marker is never stored in its place.
            if let Some(bindings) = &mut next_bindings_full {
                restore_secret_bindings(bindings, &state.doc.bindings, &old_secret_names);
            } else {
                for name in &old_secret_names {
                    if next_bindings_overlay
                        .get(name)
                        .and_then(Option::as_ref)
                        .is_some_and(is_withheld_marker)
                    {
                        next_bindings_overlay.remove(name);
                    }
                }
            }
            if let Some(source) = &next_source {
                let redacted_source = state.redactor.redact_text(&state.doc.source);
                if *source == redacted_source {
                    // A read-modify-write of the visible redacted source must not
                    // replace the stored program with its redacted presentation.
                    next_source = None;
                }
            }

            let source_changed = next_source
                .as_ref()
                .is_some_and(|source| source != &state.doc.source);
            let cwd_changed = next_cwd.as_ref().is_some_and(|cwd| cwd != &state.doc.cwd);
            let cursor_changed = next_cursor.is_some_and(|cursor| cursor != state.doc.cursor);

            // The plan for the candidate's source: parsed once when the source changes,
            // otherwise the plan the state already holds for the same text.
            let new_plan = if source_changed {
                let plan = Plan::parse(next_source.as_deref().unwrap())?;
                if !next_ui_events.is_empty() && next_ui_full.is_none() {
                    let mut ui = state.doc.ui.clone();
                    if let Some(events) = ui.get_mut("events").and_then(Json::as_array_mut) {
                        events.append(&mut next_ui_events);
                    }
                    next_ui_full = Some(ui);
                }
                let base_ui = next_ui_full.as_ref().unwrap_or(&state.doc.ui);
                next_ui_full = Some(if let Some(screen) = &plan.screen {
                    crate::ui::normalize_live_state(screen, base_ui, state.plan.screen.as_ref())?
                } else {
                    Json::Null
                });
                Some(plan)
            } else {
                None
            };
            let ui_changed = source_changed
                || !next_ui_events.is_empty()
                || next_ui_full.as_ref().is_some_and(|ui| ui != &state.doc.ui);

            let producer = |plan: &Plan| match &plan.program.trigger {
                Some(Trigger::Listen {
                    source: crate::ast::ListenSource::Applet(call),
                    ..
                }) => Some(call.clone()),
                _ => None,
            };
            let producer_changed = new_plan
                .as_ref()
                .is_some_and(|plan| producer(plan) != producer(&state.plan))
                || cwd_changed;

            let State { doc, plan, .. } = &mut *state;
            let active_plan = new_plan.as_ref().unwrap_or(plan);
            let mut undo = DocUndo::new(doc);
            if let Some(source) = next_source {
                undo.source = Some(std::mem::replace(&mut undo.doc.source, source));
            }
            if let Some(cwd) = next_cwd {
                undo.cwd = Some(std::mem::replace(&mut undo.doc.cwd, cwd));
            }
            if let Some(input) = next_input {
                undo.input = Some(std::mem::replace(&mut undo.doc.input, input));
            }
            if let Some(cursor) = next_cursor {
                undo.cursor = Some(std::mem::replace(&mut undo.doc.cursor, cursor));
            }
            if let Some(inbox) = next_inbox {
                undo.inbox = Some(std::mem::replace(&mut undo.doc.inbox, inbox));
            }
            if let Some(bindings) = next_bindings_full {
                undo.bindings_full = Some(std::mem::replace(&mut undo.doc.bindings, bindings));
            } else {
                for (name, value) in next_bindings_overlay {
                    let previous = match value {
                        Some(v) => undo.doc.bindings.insert(name.clone(), v),
                        None => undo.doc.bindings.remove(&name),
                    };
                    undo.bindings_entries.push((name, previous));
                }
            }
            if let Some(user) = next_user_full {
                undo.user_full = Some(std::mem::replace(&mut undo.doc.user, user));
            } else {
                for (key, value) in next_user_overlay {
                    let previous = match value {
                        Some(v) => undo.doc.user.insert(key.clone(), v),
                        None => undo.doc.user.remove(&key),
                    };
                    undo.user_entries.push((key, previous));
                }
            }
            if let Some(ui) = next_ui_full {
                undo.ui_full = Some(std::mem::replace(&mut undo.doc.ui, ui));
            } else if !next_ui_events.is_empty() {
                let events = undo
                    .doc
                    .ui
                    .get_mut("events")
                    .and_then(Json::as_array_mut)
                    .context("missing UI events queue")?;
                let count = next_ui_events.len();
                events.extend(next_ui_events);
                undo.ui_events_appended = count;
            }

            validate_parsed(
                undo.doc,
                active_plan,
                &shared.registry,
                shared.max_bytes,
                shared.run_mode,
            )?;
            for input in active_plan
                .program
                .inputs
                .iter()
                .filter(|input| crate::ast::is_sensitive(input))
            {
                if let Some(value) = undo.doc.bindings.get(&input.name) {
                    crate::security::register_sensitive_value(
                        &shared.registry,
                        &argument(value),
                        &shared.stop,
                        None,
                    )?;
                }
            }
            // Same control-stop bound as the serve path in `super`: a stop
            // during a wedged-terminal registration reports instead of
            // hanging the session.
            crate::security::register_sensitive_program(
                &shared.registry,
                &active_plan.program,
                &shared.stop,
                None,
            )?;
            if active_plan.screen.is_some() && !shared.headless {
                use std::io::IsTerminal;
                if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
                    bail!("live TUI needs a terminal or a session started with --headless");
                }
            }
            undo.commit();
            if source_changed || cwd_changed {
                state.ui_epoch += 1;
            }
            if ui_changed {
                state.ui_dirty = true;
            }
            if producer_changed {
                state.producer_epoch += 1;
                state.producer_cancel.store(true, Ordering::Relaxed);
            }
            if cursor_changed {
                state.uncertain = false;
                state.error = None;
            }
            if let Some(new_plan) = new_plan {
                state.plan = new_plan;
            }
            state.changed("state_edited");
        }
        _ => bail!("unknown operation"),
    }
    shared.wake.notify_all();
    Ok(state.ack())
}

#[cfg(test)]
mod capacity_tests {
    use super::*;

    fn document() -> Document {
        Document {
            source: String::new(),
            cwd: PathBuf::from("/tmp"),
            bindings: BTreeMap::new(),
            input: Data::default(),
            cursor: 0,
            inbox: VecDeque::new(),
            user: Map::new(),
            ui: Json::Null,
        }
    }

    #[test]
    fn serialized_budget_counts_escaping_bytes_and_exact_boundaries() {
        let cases = [
            json!("é🦀\n\t\0\"\\"),
            json!({"bytes": [0, 255, 10]}),
            json!({"nested": [{"a": true}, null, -128, ["é", "\n"]]}),
        ];
        for value in cases {
            let size = serde_json::to_vec(&value).unwrap().len();
            for limit in [0, size - 1, size, size + 1] {
                assert_eq!(serialized_within(&value, limit).unwrap(), size <= limit);
            }
        }
    }

    #[test]
    fn rejected_record_transitions_preserve_exact_document() {
        let mut doc = document();
        doc.bindings.insert("event".into(), json!("previous"));
        doc.user
            .insert("padding".into(), json!("x".repeat(MAX_STATE - 2048)));
        doc.inbox.push_back(Data::Text {
            text: "r".repeat(1024),
        });
        assert!(within_state_limit(&doc).unwrap());
        let before = serde_json::to_vec(&doc).unwrap();
        assert!(doc.begin_record("event").is_err());
        assert_eq!(serde_json::to_vec(&doc).unwrap(), before);
        assert!(!doc
            .enqueue(Data::Bytes {
                bytes: vec![255; 1024]
            })
            .unwrap());
        assert_eq!(serde_json::to_vec(&doc).unwrap(), before);
        assert!(doc
            .replace_input(Data::Text {
                text: "r".repeat(2048)
            })
            .is_err());
        assert_eq!(serde_json::to_vec(&doc).unwrap(), before);
        assert!(!doc.replace_ui(json!("r".repeat(2048))).unwrap());
        assert_eq!(serde_json::to_vec(&doc).unwrap(), before);
    }

    #[cfg(unix)]
    #[test]
    fn serialization_errors_are_propagated_and_enqueue_rolls_back() {
        use std::os::unix::ffi::OsStringExt;
        let mut doc = document();
        doc.cwd = PathBuf::from(std::ffi::OsString::from_vec(vec![255]));
        assert!(within_state_limit(&doc).is_err());
        assert!(doc.enqueue(Data::default()).is_err());
        assert!(doc.inbox.is_empty());
        let previous = doc.ui.clone();
        assert!(doc.replace_ui(json!({"new": "view"})).is_err());
        assert_eq!(doc.ui, previous);
    }

    #[test]
    fn ui_events_queue_in_place_and_never_copy_the_document() {
        let mut doc = document();
        doc.ui = json!({"events": []});
        doc.user
            .insert("padding".into(), json!("x".repeat(4 * 1024 * 1024)));
        let padding = doc.user["padding"].as_str().unwrap().as_ptr();
        for _ in 0..1000 {
            doc.queue_ui_event(Some(json!({"type": "press"})), |_| Ok(()))
                .unwrap();
            // The UI worker drains the queue; draining here keeps the capacity limit out of the way.
            doc.ui["events"] = json!([]);
        }
        // A copied document would own a fresh buffer for its padding.
        assert_eq!(doc.user["padding"].as_str().unwrap().as_ptr(), padding);
    }

    #[test]
    fn rejected_ui_event_leaves_queue_and_document_unchanged() {
        let mut doc = document();
        doc.ui = json!({"events": [{"type": "press"}]});
        let before = serde_json::to_vec(&doc).unwrap();
        let error = doc
            .queue_ui_event(Some(json!({"type": "submit"})), |_| bail!("rejected"))
            .unwrap_err();
        assert_eq!(error.to_string(), "rejected");
        assert_eq!(serde_json::to_vec(&doc).unwrap(), before);
        assert!(doc.queue_ui_event(None, |_| Ok(())).is_err());
        assert_eq!(serde_json::to_vec(&doc).unwrap(), before);
    }

    #[test]
    fn byte_array_listener_records_keep_utf8_semantics() {
        let mut doc = document();
        doc.inbox.push_back(Data::Bytes {
            bytes: "é\n".as_bytes().to_vec(),
        });
        doc.begin_record("event").unwrap();
        assert_eq!(doc.bindings["event"], json!("é\n"));
        assert!(doc.inbox.is_empty());
        assert_eq!(doc.input.bytes(), "é\n".as_bytes());
    }

    const CLOCK: &str = "open a screen titled \"clock\"\nplace clock on the left\ndefine a program named clock\n  show a badge named status with text \"waiting\"\n  show a button named refresh labelled \"Tick\"\n  whenever refresh is pressed\n    show \"ticked\" in status\n";

    fn parses() -> usize {
        PARSES.with(|count| count.get())
    }

    fn reset_parses() {
        PARSES.with(|count| count.set(0));
    }

    /// A served screen program, built as `serve` builds it, with no registry policy.
    fn live_screen(source: &str) -> Arc<Shared> {
        let plan = Plan::parse(source).unwrap();
        let ui = crate::ui::initial_live_state(plan.screen.as_ref().unwrap()).unwrap();
        let cwd = std::env::current_dir().unwrap();
        let state = State {
            doc: Document {
                source: source.to_owned(),
                cwd: cwd.clone(),
                bindings: BTreeMap::new(),
                input: Data::default(),
                cursor: 0,
                inbox: VecDeque::new(),
                user: Map::new(),
                ui,
            },
            job_session: Arc::new(crate::runtime::live::JobSession::new()),
            redactor: Arc::default(),
            registry: Registry::default(),
            exit: None,
            debug: Default::default(),
            plan,
            revision: 0,
            running: false,
            in_flight: false,
            status: "paused".into(),
            uncertain: false,
            error: None,
            active: None,
            step_budget: None,
            cycle: false,
            runs: 0,
            nodes: 0,
            launches: 0,
            cache_hits: 0,
            last_output: Data::default(),
            active_cancel: Arc::new(AtomicBool::new(false)),
            producer_cancel: Arc::new(AtomicBool::new(false)),
            producer_done: false,
            producer_error: None,
            producer_epoch: 0,
            events: VecDeque::new(),
            ui_epoch: 0,
            ui_dirty: true,
            ui_frame: String::new(),
            ui_applied_revision: 0,
            ui_errors: Json::Null,
        };
        Arc::new(Shared {
            state: Mutex::new(state),
            wake: Condvar::new(),
            stop: Arc::new(AtomicBool::new(false)),
            registry: Registry::default(),
            flood: Mutex::new(FloodBudget::new()),
            max_bytes: 262144,
            initial_cwd: cwd,
            initial_bindings: BTreeMap::new(),
            initial_input: Data::default(),
            headless: true,
            run_mode: false,
            agent_policy_path: None,
            allow_unauthenticated: true,
        })
    }

    fn send(shared: &Shared, op: &str, path: Option<&str>, value: Option<Json>) -> Result<Json> {
        request(
            shared,
            Request {
                op: op.to_owned(),
                path: path.map(str::to_owned),
                value: value.map_or(RequestValue::Missing, RequestValue::Present),
                operations: None,
                action: None,
                if_revision: None,
                after: None,
                timeout_ms: None,
            },
        )
    }

    /// One press, then drain the queue the UI worker would drain, so the queue
    /// capacity does not end the run.
    fn press(shared: &Shared) -> Result<Json> {
        let result = send(
            shared,
            "event",
            None,
            Some(json!({"type": "press", "program": "clock", "widget": "refresh"})),
        );
        shared.state.lock().unwrap().doc.ui["events"] = json!([]);
        result
    }

    #[test]
    fn a_thousand_ui_events_parse_the_source_once() {
        reset_parses();
        let shared = live_screen(CLOCK);
        assert_eq!(parses(), 1);
        for _ in 0..1000 {
            press(&shared).unwrap();
        }
        assert_eq!(parses(), 1);
    }

    #[test]
    fn a_source_edit_parses_once_and_later_events_use_the_new_plan() {
        reset_parses();
        let shared = live_screen(CLOCK);
        let renamed = CLOCK.replace("titled \"clock\"", "titled \"renamed\"");
        send(&shared, "update", Some("/source"), Some(json!(renamed))).unwrap();
        assert_eq!(parses(), 2);
        assert_eq!(
            shared
                .state
                .lock()
                .unwrap()
                .plan
                .screen
                .as_ref()
                .unwrap()
                .title,
            "renamed"
        );
        press(&shared).unwrap();
        assert_eq!(parses(), 2);
    }

    #[test]
    fn an_edit_that_keeps_the_source_reuses_the_plan() {
        reset_parses();
        let shared = live_screen(CLOCK);
        send(&shared, "create", Some("/user/note"), Some(json!("hello"))).unwrap();
        assert_eq!(parses(), 1);
        press(&shared).unwrap();
        assert_eq!(parses(), 1);
    }

    #[test]
    fn a_rejected_source_edit_keeps_the_plan_the_events_validate_against() {
        reset_parses();
        let shared = live_screen(CLOCK);
        let oversized = "x".repeat(65537);
        assert!(send(&shared, "update", Some("/source"), Some(json!(oversized))).is_err());
        assert_eq!(parses(), 2);
        {
            let state = shared.state.lock().unwrap();
            assert_eq!(state.doc.source, CLOCK);
            assert_eq!(state.plan.screen.as_ref().unwrap().title, "clock");
        }
        press(&shared).unwrap();
        assert_eq!(parses(), 2);
    }
}

#[cfg(test)]
mod live_scale_tests {
    use super::*;

    fn sample_doc(padding_bytes: usize) -> Document {
        let mut user = Map::new();
        if padding_bytes > 0 {
            user.insert("padding".into(), json!("p".repeat(padding_bytes)));
        }
        let mut bindings = BTreeMap::new();
        if padding_bytes > 0 {
            bindings.insert("blob".into(), json!("b".repeat(padding_bytes)));
        }
        bindings.insert("count".into(), json!(0));
        Document {
            source: "run \"printf\" with arguments [\"ok\"]\n".into(),
            cwd: std::env::current_dir().unwrap(),
            bindings,
            input: Data::default(),
            cursor: 0,
            inbox: VecDeque::new(),
            user,
            ui: Json::Null,
        }
    }

    fn live_shared(doc: Document) -> Arc<Shared> {
        let plan = Plan::parse(&doc.source).unwrap();
        let initial_cwd = doc.cwd.clone();
        let initial_bindings = doc.bindings.clone();
        let initial_input = doc.input.clone();
        let state = State {
            doc,
            job_session: Arc::new(crate::runtime::live::JobSession::new()),
            redactor: Arc::default(),
            registry: Registry::default(),
            exit: None,
            debug: Default::default(),
            plan,
            revision: 0,
            running: false,
            in_flight: false,
            status: "paused".into(),
            uncertain: false,
            error: None,
            active: None,
            step_budget: None,
            cycle: false,
            runs: 0,
            nodes: 0,
            launches: 0,
            cache_hits: 0,
            last_output: Data::default(),
            active_cancel: Arc::new(AtomicBool::new(false)),
            producer_cancel: Arc::new(AtomicBool::new(false)),
            producer_done: false,
            producer_error: None,
            producer_epoch: 0,
            events: VecDeque::new(),
            ui_epoch: 0,
            ui_dirty: true,
            ui_frame: String::new(),
            ui_applied_revision: 0,
            ui_errors: Json::Null,
        };
        Arc::new(Shared {
            state: Mutex::new(state),
            wake: Condvar::new(),
            stop: Arc::new(AtomicBool::new(false)),
            registry: Registry::default(),
            flood: Mutex::new(FloodBudget::new()),
            max_bytes: 262_144,
            initial_cwd,
            initial_bindings,
            initial_input,
            headless: true,
            run_mode: false,
            agent_policy_path: None,
            allow_unauthenticated: true,
        })
    }

    fn send_req(shared: &Shared, req: Request) -> Result<Json> {
        request(shared, req)
    }

    #[test]
    fn state_snapshot_arc_reuses_allocation_across_read_polls_and_invalidates_on_change() {
        let shared = live_shared(sample_doc(64 * 1024));
        let (first, second) = {
            let state = shared.state.lock().unwrap();
            let first = state.snapshot_arc();
            let second = state.snapshot_arc();
            (first, second)
        };
        assert!(
            Arc::ptr_eq(&first, &second),
            "repeated read polls at the same revision must reuse the Arc snapshot"
        );
        // Existing wire JSON shape is preserved verbatim.
        assert!(first.get("state").is_some());
        assert!(first.get("runtime").is_some());
        assert!(first.get("events").is_some());
        assert_eq!(
            *first,
            json!({
                "state": shared.state.lock().unwrap().masked_document(),
                "runtime": shared.state.lock().unwrap().runtime(true),
                "events": shared.state.lock().unwrap().events,
            })
        );

        let third = {
            let mut state = shared.state.lock().unwrap();
            state.changed("tick");
            state.snapshot_arc()
        };
        assert!(
            !Arc::ptr_eq(&first, &third),
            "revision bump must invalidate the cached snapshot"
        );
        let fourth = shared.state.lock().unwrap().snapshot_arc();
        assert!(Arc::ptr_eq(&third, &fourth));
    }

    #[test]
    fn state_document_cow_shares_untouched_segments_and_matches_wire_json() {
        let raw = sample_doc(1024);
        let base = StateDocument::from_document(&raw);
        assert_eq!(
            serde_json::to_value(&base).unwrap(),
            serde_json::to_value(&raw).unwrap(),
            "StateDocument wire JSON must match Document byte-for-byte"
        );

        let (updated, ops) = base.with_binding("count", json!(42));
        assert!(Arc::ptr_eq(&base.source, &updated.source));
        assert!(Arc::ptr_eq(&base.cwd, &updated.cwd));
        assert!(Arc::ptr_eq(&base.input, &updated.input));
        assert!(Arc::ptr_eq(&base.inbox, &updated.inbox));
        assert!(Arc::ptr_eq(&base.user, &updated.user));
        assert!(Arc::ptr_eq(&base.ui, &updated.ui));
        assert!(
            Arc::ptr_eq(&base.bindings["blob"], &updated.bindings["blob"]),
            "untouched binding values stay pointer-equal across CoW updates"
        );
        assert!(!Arc::ptr_eq(
            &base.bindings["count"],
            &updated.bindings["count"]
        ));
        assert_eq!(*updated.bindings["count"], json!(42));

        let patch = StatePatch {
            revision: 1,
            event: "binding_updated".into(),
            cursor: updated.cursor,
            status: "paused".into(),
            ops,
        };
        let replayed = base.apply_patch(&patch).unwrap();
        assert_eq!(
            serde_json::to_value(&replayed).unwrap(),
            serde_json::to_value(&updated).unwrap()
        );

        // Escaped RFC 6901 binding names round-trip through patches cleanly.
        let (with_escaped, esc_ops) = updated.with_binding("a/b~c", json!("ok"));
        let esc_patch = StatePatch {
            revision: 2,
            event: "binding_added".into(),
            cursor: with_escaped.cursor,
            status: "paused".into(),
            ops: esc_ops,
        };
        let replayed_esc = updated.apply_patch(&esc_patch).unwrap();
        assert_eq!(*replayed_esc.bindings["a/b~c"], json!("ok"));
    }

    #[test]
    fn snapshot_store_reuses_arc_and_serves_incremental_deltas_under_10000_events() {
        let mut store = SnapshotStore::new(StateDocument::from_document(&sample_doc(0)));
        let s0 = store.snapshot();
        let s1 = store.snapshot();
        assert!(Arc::ptr_eq(&s0, &s1));

        for step in 1..=10_000u64 {
            store
                .apply("step", Some("running"), |doc| {
                    Ok(doc.with_binding("count", json!(step)))
                })
                .unwrap();
        }
        assert_eq!(store.revision(), 10_000);
        assert_eq!(store.history_len(), EVENT_HISTORY_LIMIT);
        assert_eq!(store.evicted_count(), 10_000 - EVENT_HISTORY_LIMIT as u64);

        let s_latest_a = store.snapshot();
        let s_latest_b = store.snapshot();
        assert!(Arc::ptr_eq(&s_latest_a, &s_latest_b));
        assert!(!Arc::ptr_eq(&s0, &s_latest_a));

        let earliest = 10_000 - EVENT_HISTORY_LIMIT as u64 + 1;

        let caught_up = store.delta_since(10_000);
        assert!(!caught_up.truncated);
        assert!(caught_up.events.is_empty());
        assert!(caught_up.patches.is_empty());

        let exact_tail = store.delta_since(9_997);
        assert!(!exact_tail.truncated);
        assert_eq!(exact_tail.patches.len(), 3);
        assert_eq!(exact_tail.patches[0].revision, 9_998);
        assert_eq!(exact_tail.patches[2].revision, 10_000);

        let boundary_ok = store.delta_since(earliest - 1);
        assert!(!boundary_ok.truncated);
        assert_eq!(boundary_ok.patches.len(), EVENT_HISTORY_LIMIT);
        assert_eq!(boundary_ok.earliest_retained_revision, Some(earliest));

        let gap = store.delta_since(earliest - 2);
        assert!(gap.truncated);
        assert_eq!(gap.evicted_count, 10_000 - EVENT_HISTORY_LIMIT as u64);
        assert_eq!(gap.patches.len(), EVENT_HISTORY_LIMIT);

        let ahead = store.delta_since(10_001);
        assert!(ahead.truncated);
    }

    #[test]
    fn state_events_since_handles_10000_events_and_eviction_boundaries() {
        let shared = live_shared(sample_doc(0));
        let mut state = shared.state.lock().unwrap();
        for _ in 0..10_000 {
            state.changed("tick");
        }
        assert_eq!(state.revision, 10_000);
        assert_eq!(state.events.len(), EVENT_HISTORY_LIMIT);

        let earliest = 10_000 - EVENT_HISTORY_LIMIT as u64 + 1;
        let none = state.events_since(10_000);
        assert!(!none.truncated);
        assert!(none.events.is_empty());

        let recent = state.events_since(9_995);
        assert!(!recent.truncated);
        assert_eq!(recent.events.len(), 5);
        assert_eq!(recent.events[0]["revision"], json!(9_996));
        assert_eq!(recent.events[4]["revision"], json!(10_000));

        let exact = state.events_since(earliest - 1);
        assert!(!exact.truncated);
        assert_eq!(exact.events.len(), EVENT_HISTORY_LIMIT);

        let evicted = state.events_since(0);
        assert!(evicted.truncated);
        assert_eq!(evicted.evicted_count, 10_000 - EVENT_HISTORY_LIMIT as u64);
        assert_eq!(evicted.events.len(), EVENT_HISTORY_LIMIT);
    }

    #[test]
    fn cow_edits_and_reset_never_copy_untouched_2mib_segments_and_roll_back_on_error() {
        let shared = live_shared(sample_doc(2 * 1024 * 1024));
        let (padding_ptr, blob_ptr) = {
            let state = shared.state.lock().unwrap();
            (
                state.doc.user["padding"].as_str().unwrap().as_ptr(),
                state.doc.bindings["blob"].as_str().unwrap().as_ptr(),
            )
        };

        for i in 0..1_000 {
            send_req(
                &shared,
                Request {
                    op: "patch".into(),
                    path: None,
                    value: RequestValue::Missing,
                    operations: Some(vec![
                        json!({"op": "replace", "path": "/bindings/count", "value": i}),
                        json!({"op": "add", "path": "/user/last_step", "value": i}),
                    ]),
                    action: None,
                    if_revision: None,
                    after: None,
                    timeout_ms: None,
                },
            )
            .unwrap();
        }

        // Rejected patch rolls back cleanly and preserves untouched segment pointers.
        let before_rev = shared.state.lock().unwrap().revision;
        assert!(send_req(
            &shared,
            Request {
                op: "patch".into(),
                path: None,
                value: RequestValue::Missing,
                operations: Some(vec![
                    json!({"op": "replace", "path": "/bindings/count", "value": 999_999}),
                    json!({"op": "replace", "path": "/cursor", "value": "not-an-integer"}),
                ]),
                action: None,
                if_revision: None,
                after: None,
                timeout_ms: None,
            },
        )
        .is_err());
        {
            let state = shared.state.lock().unwrap();
            assert_eq!(state.revision, before_rev);
            assert_eq!(state.doc.bindings["count"], json!(999));
            assert_eq!(
                state.doc.user["padding"].as_str().unwrap().as_ptr(),
                padding_ptr
            );
            assert_eq!(
                state.doc.bindings["blob"].as_str().unwrap().as_ptr(),
                blob_ptr
            );
        }

        // Control reset preserves untouched user/blob buffers without cloning them.
        send_req(
            &shared,
            Request {
                op: "control".into(),
                path: None,
                value: RequestValue::Missing,
                operations: None,
                action: Some("reset".into()),
                if_revision: None,
                after: None,
                timeout_ms: None,
            },
        )
        .unwrap();
        {
            let state = shared.state.lock().unwrap();
            assert_eq!(
                state.doc.user["padding"].as_str().unwrap().as_ptr(),
                padding_ptr
            );
            assert_eq!(
                state.doc.bindings["blob"].as_str().unwrap().as_ptr(),
                blob_ptr
            );
        }
    }

    #[test]
    fn graph_live_summary_updates_single_nodes_with_arc_sharing_and_bounded_rings() {
        let mut graph = GraphLiveSummary::with_event_capacity(8, 16);
        graph.record_node_event("ingest", "started", GraphNodeStatus::Running, 4);
        graph.record_node_event("transform", "started", GraphNodeStatus::Waiting, 0);
        graph.record_node_event("sink", "started", GraphNodeStatus::Idle, 2);

        let transform_before = graph.node("transform").unwrap();
        let sink_before = graph.node("sink").unwrap();
        let snap_a = graph.snapshot();
        let snap_b = graph.snapshot();
        assert!(Arc::ptr_eq(&snap_a, &snap_b));

        // 10,000 events on `ingest` must keep `transform` and `sink` pointer-equal
        // and bound both per-node and graph-level rings.
        for i in 0..10_000usize {
            let depth = i % 32;
            match i % 50 {
                0 => graph.record_node_drop("ingest", depth),
                1 => graph.record_node_stall("ingest", depth),
                _ => graph.record_node_event("ingest", "record", GraphNodeStatus::Running, depth),
            };
        }

        let transform_after = graph.node("transform").unwrap();
        let sink_after = graph.node("sink").unwrap();
        assert!(
            Arc::ptr_eq(&transform_before, &transform_after),
            "updating one node must not clone untouched sibling nodes"
        );
        assert!(Arc::ptr_eq(&sink_before, &sink_after));

        let ingest = graph.node("ingest").unwrap();
        assert_eq!(ingest.event_count, 10_001);
        assert_eq!(ingest.drop_count, 200);
        assert_eq!(ingest.stall_count, 200);
        assert_eq!(ingest.events.len(), 8);
        assert_eq!(ingest.events.evicted_count(), 10_001 - 8);

        let delta = graph.delta_since(0);
        assert!(delta.truncated);
        assert_eq!(delta.events.len(), 16);
        assert_eq!(delta.evicted_count, 10_003 - 16);

        let tail = graph.delta_since(10_003 - 4);
        assert!(!tail.truncated);
        assert_eq!(tail.events.len(), 4);

        // Long errors are bounded to MAX_ERROR_CHARS.
        graph.set_node_error("ingest", Some("e".repeat(MAX_ERROR_CHARS + 500)));
        assert_eq!(
            graph
                .node("ingest")
                .unwrap()
                .last_error
                .as_ref()
                .unwrap()
                .len(),
            MAX_ERROR_CHARS
        );

        let summary = graph.summary_json();
        assert_eq!(summary["node_count"], json!(3));
        assert_eq!(summary["total_events"], json!(10_003));
        assert_eq!(summary["total_drops"], json!(200));
        assert_eq!(summary["total_stalls"], json!(200));
        assert_eq!(summary["retained_events"], json!(16));
        assert_eq!(summary["nodes"]["ingest"]["retained_events"], json!(8));

        let roundtrip: GraphNodeLiveState =
            serde_json::from_value(serde_json::to_value(ingest.as_ref()).unwrap()).unwrap();
        assert_eq!(roundtrip, *ingest);

        assert!(graph.remove_node("sink"));
        assert!(!graph.remove_node("sink"));
        assert_eq!(graph.node_count(), 2);
    }

    #[test]
    fn event_ring_bounds_capacity_and_counts_evictions() {
        let mut ring = EventRing::new(4);
        assert!(ring.is_empty());
        assert_eq!(ring.evicted_count(), 0);
        for i in 0..10_000u64 {
            let evicted = ring.push(i);
            if i < 4 {
                assert_eq!(evicted, None);
            } else {
                assert_eq!(evicted, Some(i - 4));
            }
        }
        assert_eq!(ring.len(), 4);
        assert_eq!(ring.evicted_count(), 9_996);
        assert_eq!(ring.front(), Some(&9_996));
        assert_eq!(ring.back(), Some(&9_999));

        // Zero capacity clamps safely to 1.
        let mut clamped = EventRing::new(0);
        assert_eq!(clamped.capacity(), 1);
        assert_eq!(clamped.push("a"), None);
        assert_eq!(clamped.push("b"), Some("a"));
        assert_eq!(clamped.len(), 1);
        assert_eq!(clamped.evicted_count(), 1);
    }
}
