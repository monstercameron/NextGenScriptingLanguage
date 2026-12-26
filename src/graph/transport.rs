//! Bounded event transport and structured graph execution.

use super::checkpoint::{Checkpointing, GraphCheckpointStore, PersistentNodeCheckpoint};
use super::plan::{
    validate_payload, BufferPolicy, GraphNode, GraphNodeKind, GraphPlan, PortRef, PortSchema,
    PortValue,
};
use crate::ast::{Invocation, ListenSource, StepKind, Value};
use crate::contracts::{OutcomeKind, OutputEncoding, OutputType, PortDelivery, Sensitivity};
use crate::manifest::{Manifest, Registry};
use crate::runtime::{self, AppletInvocationResult, RunOptions};
use crate::security::SensitivitySet;
use crate::tasks::{CancellationToken, ScopeSignal, TaskHandle, TaskScope};
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

/// Poll interval for [`ChannelStdinSource::next_record`]. Because
/// `std::sync::mpsc::SyncSender` cannot notify a `Condvar` and the public
/// [`GraphStdinSource`] trait receives an unnotified `&AtomicBool`, this wait
/// uses a bounded timeout so cancellation is still observed promptly without
/// spawning a background pump thread that could outlive the source.
const STDIN_SOURCE_POLL: Duration = Duration::from_millis(50);
/// Upper bound on any single blocking wait in this module. Wake-ups normally
/// come from notifications (push, close, worker exit, cancellation), and
/// `ExternalCancelWatch` relays stores to the session's external cancel flag
/// into `token.request_cancel()`. This bound is only a belt-and-suspenders cap
/// against a hypothetical direct store into an internal flag that bypasses
/// notification; keeping it long avoids waking idle persistent nodes (#556).
const WAIT_SAFETY: Duration = Duration::from_secs(60);

/// The instant a blocking wait must return by: the caller's own limit, capped
/// by [`WAIT_SAFETY`].
fn wake_deadline(limit: Option<Instant>) -> Instant {
    let safety = Instant::now() + WAIT_SAFETY;
    limit.map_or(safety, |limit| limit.min(safety))
}

/// The earlier of two optional deadlines.
fn earliest(a: Option<Instant>, b: Option<Instant>) -> Option<Instant> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, None) => a,
        (None, b) => b,
    }
}

/// Block a timer node until its next tick is due, or until its wake signal
/// fires (cancellation, external cancel or an input change). The wait is not a
/// timed poll, so an idle timer does not wake every few milliseconds (#556).
fn wait_for_timer_tick(io: &NodeIo, observed: u64, due: Instant) {
    io.input_signal
        .wait_past(observed, io.input_wait_until(Some(due)));
}

/// Absolute ceiling for per-graph declared listener-port reader admission.
pub const MAX_GRAPH_LISTENER_READERS: usize = 128;
/// Maximum declared event ports on one applet listener. Remote listeners
/// create one pump worker for each port and share a 64-worker scope.
pub const MAX_LISTENER_PORTS_PER_SOURCE: usize = 64;

/// A payload crossing one graph edge. `sequence` is allocated once before
/// fanout so every subscriber observes the same event identity.
#[derive(Debug, Clone)]
pub struct EventEnvelope {
    pub port: PortRef,
    pub input: Option<PortRef>,
    pub generation: u64,
    pub revision: u64,
    pub sequence: u64,
    pub sensitivity: SensitivitySet,
    /// Remote event source metadata. Cursors are available to an embedding
    /// for deduplication/checkpointing but are redacted from Debug output.
    pub remote: Option<RemoteEventMetadata>,
    pub payload: PortValue,
    /// Serialized size of `payload`, recorded once when the event is emitted so
    /// that terminal collection does not serialize the payload a second time.
    /// `None` for events that did not pass through `emit`; their size is then
    /// computed on demand.
    pub encoded_bytes: Option<usize>,
}

/// Two envelopes are the same event when their identity, metadata and payload agree. The
/// cached `encoded_bytes` is derived from the payload, so it takes no part in equality: an
/// event compares equal whether or not its size has been recorded yet.
impl PartialEq for EventEnvelope {
    fn eq(&self, other: &Self) -> bool {
        self.port == other.port
            && self.input == other.input
            && self.generation == other.generation
            && self.revision == other.revision
            && self.sequence == other.sequence
            && self.sensitivity == other.sensitivity
            && self.remote == other.remote
            && self.payload == other.payload
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteEventMetadata {
    pub event: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    #[serde(default)]
    pub duplicate_cursor: bool,
}

impl std::fmt::Debug for RemoteEventMetadata {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RemoteEventMetadata")
            .field("event", &self.event)
            .field("cursor", &self.cursor.as_ref().map(|_| "<redacted>"))
            .field("duplicate_cursor", &self.duplicate_cursor)
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct GraphContext {
    pub graph_name: String,
    pub generation: u64,
    pub revision: u64,
    pub deadline: Option<Instant>,
    pub metrics: Arc<GraphMetrics>,
}

#[derive(Debug, Default)]
pub struct GraphMetrics {
    launched_processes: AtomicUsize,
    dropped_messages: AtomicUsize,
    stale_messages: AtomicUsize,
    stalled_sends: AtomicUsize,
}

impl GraphMetrics {
    /// Successful child/helper process spawns observed in this graph session,
    /// including supervised resolver helpers. Reused workers and descendants
    /// started internally by an applet process are not counted.
    pub fn launched_processes(&self) -> usize {
        self.launched_processes.load(Ordering::Relaxed)
    }

    /// Total messages dropped or evicted across graph queues (including
    /// `drop_newest`, `drop_oldest`, and `latest` policies).
    pub fn dropped_messages(&self) -> usize {
        self.dropped_messages.load(Ordering::Relaxed)
    }

    /// Terminal events discarded because their generation or revision was stale (#561).
    pub fn stale_messages(&self) -> usize {
        self.stale_messages.load(Ordering::Relaxed)
    }

    /// Total times a producer waited on a full lossless queue (#561).
    pub fn stalled_sends(&self) -> usize {
        self.stalled_sends.load(Ordering::Relaxed)
    }

    pub(crate) fn add_processes(&self, count: usize) {
        self.launched_processes.fetch_add(count, Ordering::Relaxed);
    }

    pub(crate) fn add_dropped(&self, count: usize) {
        self.dropped_messages.fetch_add(count, Ordering::Relaxed);
    }

    pub(crate) fn add_stale(&self, count: usize) {
        self.stale_messages.fetch_add(count, Ordering::Relaxed);
    }

    pub(crate) fn add_stalls(&self, count: usize) {
        self.stalled_sends.fetch_add(count, Ordering::Relaxed);
    }
}

/// Backend adapter for a graph node. Implementations receive only typed ports;
/// every emitted message is checked against the plan before it is queued.
pub trait GraphExecutor: Send + Sync + 'static {
    fn execute(&self, node: &GraphNode, io: &mut NodeIo, context: &GraphContext) -> Result<()>;
}

/// Injectable source for `listen to stdin`. Each call returns one typed graph
/// record (normally a line without its delimiter), EOF, or an error. Sources
/// must observe cancellation/deadlines while waiting so graph reconfiguration
/// can reap the listener promptly.
pub trait GraphStdinSource: Send + Sync + 'static {
    fn next_record(
        &self,
        cancelled: &AtomicBool,
        deadline: Option<Instant>,
    ) -> Result<Option<Vec<u8>>>;
}

/// A bounded stdin adapter for embedding applications and tests. The sender
/// side can push records into the graph without giving the executor ambient
/// access to process stdin.
pub struct ChannelStdinSource {
    receiver: Mutex<std::sync::mpsc::Receiver<Vec<u8>>>,
}

impl ChannelStdinSource {
    pub fn channel(capacity: usize) -> Result<(Arc<Self>, std::sync::mpsc::SyncSender<Vec<u8>>)> {
        if capacity == 0 {
            bail!("stdin channel capacity must be positive");
        }
        let (sender, receiver) = std::sync::mpsc::sync_channel(capacity);
        Ok((
            Arc::new(Self {
                receiver: Mutex::new(receiver),
            }),
            sender,
        ))
    }
}

impl GraphStdinSource for ChannelStdinSource {
    fn next_record(
        &self,
        cancelled: &AtomicBool,
        deadline: Option<Instant>,
    ) -> Result<Option<Vec<u8>>> {
        loop {
            if cancelled.load(Ordering::Acquire) {
                bail!("stdin source cancelled");
            }
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                bail!("stdin source deadline exceeded");
            }
            let timeout = deadline.map_or(STDIN_SOURCE_POLL, |deadline| {
                deadline
                    .saturating_duration_since(Instant::now())
                    .min(STDIN_SOURCE_POLL)
            });
            let receiver = self
                .receiver
                .lock()
                .map_err(|_| anyhow!("stdin source lock poisoned"))?;
            match receiver.recv_timeout(timeout) {
                Ok(record) => return Ok(Some(record)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Ok(None),
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PortEmitReport {
    pub delivered: usize,
    pub dropped: usize,
}

/// Internal queue entry. Single-sink emits stay inline (`Owned`) with no `Arc`
/// allocation; multi-sink fan-out shares the envelope across subscribers via
/// `Arc` so extra edges never deep-clone the payload or metadata (#563).
enum QueuedEnvelope {
    Owned(EventEnvelope),
    Shared {
        event: Arc<EventEnvelope>,
        input: Option<PortRef>,
    },
}

impl QueuedEnvelope {
    fn sequence(&self) -> u64 {
        match self {
            Self::Owned(event) => event.sequence,
            Self::Shared { event, .. } => event.sequence,
        }
    }

    fn into_envelope(self) -> EventEnvelope {
        match self {
            Self::Owned(event) => event,
            Self::Shared { event, input } => {
                let mut envelope = Arc::try_unwrap(event).unwrap_or_else(|arc| (*arc).clone());
                envelope.input = input;
                envelope
            }
        }
    }
}

struct QueueState {
    items: VecDeque<QueuedEnvelope>,
    closed: bool,
    /// The consumer will never read again (a checkpointed node replaying its
    /// recorded outputs instead of consuming its inputs, #818). Sends drop
    /// instead of waiting for space that no reader will free.
    consumer_detached: bool,
}

enum TrySendOutcome<T> {
    Delivered,
    Dropped,
    Full(T),
}

struct BoundedQueue {
    capacity: usize,
    policy: BufferPolicy,
    state: Mutex<QueueState>,
    /// Signalled on push, pop, close, detach and cancellation. A blocked
    /// consumer waits here for a push or close, a blocked producer for a pop,
    /// close or detach. Every wait re-checks its condition under `state`.
    changed: Condvar,
    /// Notified on push, close and cancellation. Set once by the single node (or
    /// the graph's terminal reader) that consumes this queue, so a waiter over
    /// several queues can block on one signal.
    observer: OnceLock<Arc<ScopeSignal>>,
    /// Optional session metrics aggregator updated alongside per-queue counters.
    metrics: OnceLock<Arc<GraphMetrics>>,
    dropped: AtomicUsize,
    /// Events discarded at this terminal because their generation or revision
    /// is no longer current (#561).
    stale: AtomicUsize,
    /// Times a producer waited on a full lossless queue (#561).
    stalls: AtomicUsize,
    /// Condition-variable returns from waits on `changed`, for structural tests.
    #[cfg(test)]
    wakeups: AtomicUsize,
}

impl BoundedQueue {
    fn new(capacity: usize, policy: BufferPolicy) -> Arc<Self> {
        Arc::new(Self {
            capacity,
            policy,
            state: Mutex::new(QueueState {
                items: VecDeque::new(),
                closed: false,
                consumer_detached: false,
            }),
            changed: Condvar::new(),
            observer: OnceLock::new(),
            metrics: OnceLock::new(),
            dropped: AtomicUsize::new(0),
            stale: AtomicUsize::new(0),
            stalls: AtomicUsize::new(0),
            #[cfg(test)]
            wakeups: AtomicUsize::new(0),
        })
    }

    /// Attach the session-wide metrics aggregator so drop, stale, and stall
    /// counts are visible in real time on `GraphContext::metrics`.
    fn attach_metrics(&self, metrics: Arc<GraphMetrics>) {
        let _ = self.metrics.set(metrics);
    }

    fn record_dropped(&self, count: usize) {
        if count == 0 {
            return;
        }
        self.dropped.fetch_add(count, Ordering::Relaxed);
        if let Some(metrics) = self.metrics.get() {
            metrics.add_dropped(count);
        }
    }

    fn record_stale(&self, count: usize) {
        if count == 0 {
            return;
        }
        self.stale.fetch_add(count, Ordering::Relaxed);
        if let Some(metrics) = self.metrics.get() {
            metrics.add_stale(count);
        }
    }

    fn record_stall(&self) {
        self.stalls.fetch_add(1, Ordering::Relaxed);
        if let Some(metrics) = self.metrics.get() {
            metrics.add_stalls(1);
        }
    }

    /// Attach the signal a multi-queue waiter blocks on. Each queue has one
    /// consumer, so the first attachment is the only one.
    fn attach_observer(&self, signal: Arc<ScopeSignal>) {
        let _ = self.observer.set(signal);
    }

    fn notify_observer(&self) {
        if let Some(signal) = self.observer.get() {
            signal.notify();
        }
    }

    /// Wake this queue's waiters when its scope is cancelled. Registering holds
    /// only a weak reference, so the queue is not kept alive by the scope.
    fn wake_on_cancel(queue: &Arc<Self>, token: &CancellationToken) {
        let queue = Arc::downgrade(queue);
        token.on_cancel(Arc::new(move || {
            if let Some(queue) = queue.upgrade() {
                queue.wake_waiters();
            }
        }));
    }

    /// Notify both condition variables under the queue lock. The cancellation
    /// flag is stored before this runs, so a waiter that checked it under the
    /// lock is either already blocked, or sees it on its next check.
    fn wake_waiters(&self) {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.changed.notify_all();
        self.notify_observer();
        drop(state);
    }

    /// Block on `changed` until a push, pop, close or cancellation. The caller
    /// must re-check its condition under the returned guard. The wait is capped
    /// by the token's deadline and by [`WAIT_SAFETY`].
    fn wait_changed<'a>(
        &self,
        state: MutexGuard<'a, QueueState>,
        token: &CancellationToken,
    ) -> Result<MutexGuard<'a, QueueState>> {
        let until = wake_deadline(token.deadline());
        let (state, _) = self
            .changed
            .wait_timeout(state, until.saturating_duration_since(Instant::now()))
            .map_err(|_| anyhow!("graph queue lock poisoned"))?;
        #[cfg(test)]
        self.wakeups.fetch_add(1, Ordering::Relaxed);
        Ok(state)
    }

    /// Attempt to deliver under a single lock acquisition without blocking on a
    /// full lossless queue. Returns `TrySendOutcome::Full(envelope)` when the
    /// queue is lossless and currently full with an active consumer, so fan-out
    /// delivers to every ready or lossy sibling before waiting (#561).
    fn try_send_owned_if_ready(
        &self,
        mut envelope: EventEnvelope,
        input: Option<PortRef>,
        token: &CancellationToken,
    ) -> Result<TrySendOutcome<EventEnvelope>> {
        envelope.input = input;
        let mut state = self
            .state
            .lock()
            .map_err(|_| anyhow!("graph queue lock poisoned"))?;
        // Checked under the queue lock: `check` only reads atomics and never
        // takes a queue lock, so it cannot deadlock with a cancel hook.
        token.check()?;
        if state.consumer_detached {
            return Ok(TrySendOutcome::Dropped);
        }
        if state.closed {
            bail!("graph edge was closed while its producer was active");
        }
        if state.items.len() < self.capacity {
            state.items.push_back(QueuedEnvelope::Owned(envelope));
            self.changed.notify_all();
            self.notify_observer();
            return Ok(TrySendOutcome::Delivered);
        }
        match self.policy {
            BufferPolicy::Lossless => Ok(TrySendOutcome::Full(envelope)),
            BufferPolicy::DropNewest => {
                self.record_dropped(1);
                Ok(TrySendOutcome::Dropped)
            }
            BufferPolicy::DropOldest => {
                state.items.pop_front();
                self.record_dropped(1);
                state.items.push_back(QueuedEnvelope::Owned(envelope));
                self.changed.notify_all();
                self.notify_observer();
                Ok(TrySendOutcome::Delivered)
            }
            BufferPolicy::Latest => {
                let removed = state.items.len();
                state.items.clear();
                self.record_dropped(removed);
                state.items.push_back(QueuedEnvelope::Owned(envelope));
                self.changed.notify_all();
                self.notify_observer();
                Ok(TrySendOutcome::Delivered)
            }
        }
    }

    /// Share-friendly counterpart to [`Self::try_send_owned_if_ready`]. Clones
    /// the `Arc` pointer and edge `input` only when the item is actually
    /// enqueued; full lossless and `drop_newest` checks do not clone (#563).
    fn try_send_shared_if_ready(
        &self,
        event: &Arc<EventEnvelope>,
        input: &Option<PortRef>,
        token: &CancellationToken,
    ) -> Result<TrySendOutcome<()>> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| anyhow!("graph queue lock poisoned"))?;
        token.check()?;
        if state.consumer_detached {
            return Ok(TrySendOutcome::Dropped);
        }
        if state.closed {
            bail!("graph edge was closed while its producer was active");
        }
        if state.items.len() < self.capacity {
            state.items.push_back(QueuedEnvelope::Shared {
                event: Arc::clone(event),
                input: input.clone(),
            });
            self.changed.notify_all();
            self.notify_observer();
            return Ok(TrySendOutcome::Delivered);
        }
        match self.policy {
            BufferPolicy::Lossless => Ok(TrySendOutcome::Full(())),
            BufferPolicy::DropNewest => {
                self.record_dropped(1);
                Ok(TrySendOutcome::Dropped)
            }
            BufferPolicy::DropOldest => {
                state.items.pop_front();
                self.record_dropped(1);
                state.items.push_back(QueuedEnvelope::Shared {
                    event: Arc::clone(event),
                    input: input.clone(),
                });
                self.changed.notify_all();
                self.notify_observer();
                Ok(TrySendOutcome::Delivered)
            }
            BufferPolicy::Latest => {
                let removed = state.items.len();
                state.items.clear();
                self.record_dropped(removed);
                state.items.push_back(QueuedEnvelope::Shared {
                    event: Arc::clone(event),
                    input: input.clone(),
                });
                self.changed.notify_all();
                self.notify_observer();
                Ok(TrySendOutcome::Delivered)
            }
        }
    }

    /// Move-only variant of [`Self::try_send_shared_if_ready`] for the final
    /// fan-out sink, avoiding a redundant `Arc::clone` and drop (#563).
    fn try_send_shared_owned_if_ready(
        &self,
        event: Arc<EventEnvelope>,
        input: Option<PortRef>,
        token: &CancellationToken,
    ) -> Result<TrySendOutcome<Arc<EventEnvelope>>> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| anyhow!("graph queue lock poisoned"))?;
        token.check()?;
        if state.consumer_detached {
            return Ok(TrySendOutcome::Dropped);
        }
        if state.closed {
            bail!("graph edge was closed while its producer was active");
        }
        if state.items.len() < self.capacity {
            state
                .items
                .push_back(QueuedEnvelope::Shared { event, input });
            self.changed.notify_all();
            self.notify_observer();
            return Ok(TrySendOutcome::Delivered);
        }
        match self.policy {
            BufferPolicy::Lossless => Ok(TrySendOutcome::Full(event)),
            BufferPolicy::DropNewest => {
                self.record_dropped(1);
                Ok(TrySendOutcome::Dropped)
            }
            BufferPolicy::DropOldest => {
                state.items.pop_front();
                self.record_dropped(1);
                state
                    .items
                    .push_back(QueuedEnvelope::Shared { event, input });
                self.changed.notify_all();
                self.notify_observer();
                Ok(TrySendOutcome::Delivered)
            }
            BufferPolicy::Latest => {
                let removed = state.items.len();
                state.items.clear();
                self.record_dropped(removed);
                state
                    .items
                    .push_back(QueuedEnvelope::Shared { event, input });
                self.changed.notify_all();
                self.notify_observer();
                Ok(TrySendOutcome::Delivered)
            }
        }
    }

    #[allow(dead_code)]
    fn send(
        &self,
        mut envelope: EventEnvelope,
        input: Option<PortRef>,
        token: &CancellationToken,
    ) -> Result<bool> {
        envelope.input = input;
        self.send_queued(QueuedEnvelope::Owned(envelope), token)
    }

    fn send_queued(&self, queued: QueuedEnvelope, token: &CancellationToken) -> Result<bool> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| anyhow!("graph queue lock poisoned"))?;
        let mut stalled = false;
        loop {
            // Checked under the queue lock: `check` only reads atomics and never
            // takes a queue lock, so it cannot deadlock with a cancel hook.
            token.check()?;
            if state.consumer_detached {
                return Ok(false);
            }
            if state.closed {
                bail!("graph edge was closed while its producer was active");
            }
            if state.items.len() < self.capacity {
                state.items.push_back(queued);
                self.changed.notify_all();
                self.notify_observer();
                return Ok(true);
            }
            match self.policy {
                BufferPolicy::Lossless => {
                    if !stalled {
                        self.record_stall();
                        stalled = true;
                    }
                    state = self.wait_changed(state, token)?;
                }
                BufferPolicy::DropNewest => {
                    self.record_dropped(1);
                    return Ok(false);
                }
                BufferPolicy::DropOldest => {
                    state.items.pop_front();
                    self.record_dropped(1);
                    state.items.push_back(queued);
                    self.changed.notify_all();
                    self.notify_observer();
                    return Ok(true);
                }
                BufferPolicy::Latest => {
                    let removed = state.items.len();
                    state.items.clear();
                    self.record_dropped(removed);
                    state.items.push_back(queued);
                    self.changed.notify_all();
                    self.notify_observer();
                    return Ok(true);
                }
            }
        }
    }

    fn try_recv(&self) -> Result<Option<EventEnvelope>> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| anyhow!("graph queue lock poisoned"))?;
        let item = state.items.pop_front();
        if item.is_some() {
            self.changed.notify_all();
        }
        Ok(item.map(QueuedEnvelope::into_envelope))
    }

    /// Sequence number of the oldest queued event, without removing it.
    fn front_sequence(&self) -> Result<Option<u64>> {
        let state = self
            .state
            .lock()
            .map_err(|_| anyhow!("graph queue lock poisoned"))?;
        Ok(state.items.front().map(QueuedEnvelope::sequence))
    }

    fn recv(&self, token: &CancellationToken) -> Result<Option<EventEnvelope>> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| anyhow!("graph queue lock poisoned"))?;
        loop {
            token.check()?;
            if let Some(item) = state.items.pop_front() {
                self.changed.notify_all();
                return Ok(Some(item.into_envelope()));
            }
            if state.closed {
                return Ok(None);
            }
            state = self.wait_changed(state, token)?;
        }
    }

    fn is_closed_and_empty(&self) -> Result<bool> {
        let state = self
            .state
            .lock()
            .map_err(|_| anyhow!("graph queue lock poisoned"))?;
        Ok(state.closed && state.items.is_empty())
    }

    fn close(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.closed = true;
            self.changed.notify_all();
            self.notify_observer();
        }
    }

    /// Mark that no consumer will read from this queue again. Buffered items
    /// are discarded and producers, including one already waiting for space
    /// on a full lossless queue, drop instead of blocking (#818).
    fn detach_consumer(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.consumer_detached = true;
            state.items.clear();
            self.changed.notify_all();
        }
    }
}

#[derive(Clone)]
struct QueueSink {
    queue: Arc<BoundedQueue>,
    input: Option<PortRef>,
}

impl QueueSink {
    fn try_send_owned_and_update_report(
        &self,
        envelope: EventEnvelope,
        token: &CancellationToken,
        report: &mut PortEmitReport,
    ) -> Result<Option<EventEnvelope>> {
        let before = self.queue.dropped.load(Ordering::Relaxed);
        match self
            .queue
            .try_send_owned_if_ready(envelope, self.input.clone(), token)?
        {
            TrySendOutcome::Delivered => {
                report.delivered += 1;
                report.dropped += self
                    .queue
                    .dropped
                    .load(Ordering::Relaxed)
                    .saturating_sub(before);
                Ok(None)
            }
            TrySendOutcome::Dropped => {
                report.dropped += 1;
                report.dropped += self
                    .queue
                    .dropped
                    .load(Ordering::Relaxed)
                    .saturating_sub(before);
                Ok(None)
            }
            TrySendOutcome::Full(returned) => Ok(Some(returned)),
        }
    }

    fn try_send_shared_and_update_report(
        &self,
        event: &Arc<EventEnvelope>,
        token: &CancellationToken,
        report: &mut PortEmitReport,
    ) -> Result<bool> {
        let before = self.queue.dropped.load(Ordering::Relaxed);
        match self
            .queue
            .try_send_shared_if_ready(event, &self.input, token)?
        {
            TrySendOutcome::Delivered => {
                report.delivered += 1;
                report.dropped += self
                    .queue
                    .dropped
                    .load(Ordering::Relaxed)
                    .saturating_sub(before);
                Ok(false)
            }
            TrySendOutcome::Dropped => {
                report.dropped += 1;
                report.dropped += self
                    .queue
                    .dropped
                    .load(Ordering::Relaxed)
                    .saturating_sub(before);
                Ok(false)
            }
            TrySendOutcome::Full(()) => Ok(true),
        }
    }

    fn try_send_shared_owned_and_update_report(
        &self,
        event: Arc<EventEnvelope>,
        token: &CancellationToken,
        report: &mut PortEmitReport,
    ) -> Result<Option<Arc<EventEnvelope>>> {
        let before = self.queue.dropped.load(Ordering::Relaxed);
        match self
            .queue
            .try_send_shared_owned_if_ready(event, self.input.clone(), token)?
        {
            TrySendOutcome::Delivered => {
                report.delivered += 1;
                report.dropped += self
                    .queue
                    .dropped
                    .load(Ordering::Relaxed)
                    .saturating_sub(before);
                Ok(None)
            }
            TrySendOutcome::Dropped => {
                report.dropped += 1;
                report.dropped += self
                    .queue
                    .dropped
                    .load(Ordering::Relaxed)
                    .saturating_sub(before);
                Ok(None)
            }
            TrySendOutcome::Full(returned) => Ok(Some(returned)),
        }
    }

    fn send_queued_and_update_report(
        &self,
        queued: QueuedEnvelope,
        token: &CancellationToken,
        report: &mut PortEmitReport,
    ) -> Result<()> {
        let before = self.queue.dropped.load(Ordering::Relaxed);
        if self.queue.send_queued(queued, token)? {
            report.delivered += 1;
        } else {
            report.dropped += 1;
        }
        report.dropped += self
            .queue
            .dropped
            .load(Ordering::Relaxed)
            .saturating_sub(before);
        Ok(())
    }
}

struct CloseQueues(Vec<Arc<BoundedQueue>>);

impl Drop for CloseQueues {
    fn drop(&mut self) {
        for queue in &self.0 {
            queue.close();
        }
    }
}

/// Per-node port access. Receives are cancellation-aware; emits validate types
/// and fan out to every bound edge and to a bounded terminal queue.
pub struct NodeIo {
    node: String,
    inputs: BTreeMap<String, Vec<Arc<BoundedQueue>>>,
    input_schemas: BTreeMap<String, PortSchema>,
    initial_inputs: BTreeMap<String, Value>,
    /// Sorted, stable name indices shared with the per-port queue cursors.
    input_names: Vec<String>,
    /// Compact active positions preserve the old rotation while seed-only
    /// names disappear after their initial value is consumed.
    active_input_names: Vec<usize>,
    input_name_cursor: usize,
    input_queue_cursors: Vec<usize>,
    output_sinks: BTreeMap<String, Vec<QueueSink>>,
    schemas: BTreeMap<String, PortSchema>,
    generation: u64,
    revision: u64,
    next_sequence: Arc<AtomicU64>,
    token: CancellationToken,
    external_cancelled: Arc<AtomicBool>,
    deadline: Option<Instant>,
    input_sensitivity: Option<SensitivitySet>,
    max_message_bytes: usize,
    /// Outputs held back while a checkpointed node runs; see `begin_recording`.
    recording: Option<HeldOutputs>,
    /// Bounded per-event/per-tick checkpoint state for persistent nodes (#546).
    persistent_checkpoint: Option<PersistentCheckpointHandle>,
    /// Called once, just before the node first invokes an applet.
    effects_started: Option<EffectsHook>,
    /// Notified by every input queue of this node on push and close, and on
    /// cancellation. A receive over several inputs blocks here.
    input_signal: Arc<ScopeSignal>,
}

/// Active bounded checkpoint state attached to a persistent graph node (#546).
struct PersistentCheckpointHandle {
    state: PersistentNodeCheckpoint,
    store: Arc<dyn GraphCheckpointStore>,
    local_sequence: u64,
    resume_sequence: u64,
    resume_cursor: Option<String>,
    explicit_commits: bool,
}

fn unix_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

/// Runs just before a node's first applet invocation, so a checkpoint can mark the
/// node in flight only once its effects may have begun.
pub(crate) type EffectsHook = Arc<dyn Fn() -> Result<()> + Send + Sync>;

/// One output a node emitted while its outputs were held back for checkpointing.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RecordedEmit {
    pub port: String,
    pub payload: PortValue,
    pub sensitivity: SensitivitySet,
    pub remote: Option<RemoteEventMetadata>,
}

/// Bytes reserved in a node's completed record for its node id, fingerprint and
/// JSON framing. The node id is charged at its worst-case escaped length on top.
const HELD_RECORD_FRAME_BYTES: usize = 4096;

/// The outputs a checkpointed node has emitted so far, with the encoded bytes they
/// will add to its completed record. The budget is charged as each output arrives,
/// so the held buffer cannot pass the record limit.
#[derive(Debug, Default)]
struct HeldOutputs {
    emits: Vec<RecordedEmit>,
    /// Record bytes still free for outputs.
    remaining: usize,
}

/// Writes JSON into a fixed byte budget without keeping the bytes. Serialization stops
/// at the first write that does not fit, so measuring an output stays bounded.
struct RecordBudget {
    remaining: usize,
}

impl std::io::Write for RecordBudget {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.remaining = self
            .remaining
            .checked_sub(buffer.len())
            .ok_or_else(|| std::io::Error::other("checkpoint record budget exhausted"))?;
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Borrowed form of [`super::checkpoint::RecordedOutput`]. It has the same fields in
/// the same order, so it encodes to the bytes that record will hold.
#[derive(Serialize)]
struct HeldOutputShape<'a> {
    port: &'a str,
    payload: &'a PortValue,
    sensitivity: &'a SensitivitySet,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    remote: Option<&'a RemoteEventMetadata>,
}

/// The executor for a plan with renderer nodes. Only the desktop feature has the
/// Quickshell renderer; a lean build refuses such a plan before any node runs.
#[cfg(feature = "desktop")]
fn renderer_executor(
    plan: &GraphPlan,
    registry: crate::manifest::Registry,
    options: crate::runtime::RunOptions,
    module_session: Arc<crate::modules::ProgramModuleSession>,
) -> anyhow::Result<Arc<dyn GraphExecutor>> {
    crate::desktop::graph_executor_with_module_session(plan, registry, options, module_session)
}

#[cfg(not(feature = "desktop"))]
fn renderer_executor(
    plan: &GraphPlan,
    registry: crate::manifest::Registry,
    options: crate::runtime::RunOptions,
    module_session: Arc<crate::modules::ProgramModuleSession>,
) -> anyhow::Result<Arc<dyn GraphExecutor>> {
    drop((plan, registry, options, module_session));
    anyhow::bail!("graph renderer nodes need the desktop feature; build with --features full")
}

fn cached_input_names(
    inputs: &BTreeMap<String, Vec<Arc<BoundedQueue>>>,
    initial_inputs: &BTreeMap<String, Value>,
) -> Vec<String> {
    inputs
        .keys()
        .chain(initial_inputs.keys())
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn all_input_queues_closed(queues: &[Arc<BoundedQueue>]) -> Result<bool> {
    let mut all_closed = true;
    for queue in queues {
        // Evaluate every queue in order, even after finding an open queue, so
        // a later lock error is reported just as it was by the old collect.
        all_closed &= queue.is_closed_and_empty()?;
    }
    Ok(all_closed)
}

impl NodeIo {
    fn input_name_index(&self, port: &str) -> Option<usize> {
        self.input_names
            .binary_search_by(|candidate| candidate.as_str().cmp(port))
            .ok()
    }

    /// The latest instant an input wait may sleep until: the receive's own
    /// limit, the graph deadline, and [`WAIT_SAFETY`].
    fn input_wait_until(&self, receive_deadline: Option<Instant>) -> Instant {
        wake_deadline(earliest(receive_deadline, self.deadline))
    }

    fn discard_seed_only_name(&mut self, name_index: usize) {
        if self.inputs.contains_key(&self.input_names[name_index]) {
            return;
        }
        if let Some(active_index) = self
            .active_input_names
            .iter()
            .position(|index| *index == name_index)
        {
            self.active_input_names.remove(active_index);
        }
    }

    pub fn has_input(&self, port: &str) -> bool {
        self.initial_inputs.contains_key(port)
            || self
                .inputs
                .get(port)
                .is_some_and(|queues| !queues.is_empty())
    }

    pub fn input_names(&self) -> impl Iterator<Item = &str> {
        self.inputs.keys().map(String::as_str)
    }

    /// Effective sensitivity of values consumed by this node so far. The
    /// declared output label is joined with this provenance on every emit.
    pub fn input_sensitivity(&self) -> Option<&SensitivitySet> {
        self.input_sensitivity.as_ref()
    }

    /// Add trusted source or backend provenance to later events. This is a
    /// monotonic union: adapters can retain additional labels, never remove
    /// labels already declared by the graph or observed on inputs.
    pub fn include_sensitivity_provenance(&mut self, sensitivities: &SensitivitySet) {
        match &mut self.input_sensitivity {
            Some(labels) => labels.extend(sensitivities),
            None => self.input_sensitivity = Some(sensitivities.clone()),
        }
    }

    fn observe_input(&mut self, mut event: EventEnvelope) -> EventEnvelope {
        if let Some(input) = event.input.as_ref() {
            if input.node == self.node {
                if let Some(schema) = self.input_schemas.get(&input.port) {
                    event.sensitivity.insert(schema.sensitivity);
                }
            }
        }
        match &mut self.input_sensitivity {
            Some(labels) => labels.extend(&event.sensitivity),
            None => self.input_sensitivity = Some(event.sensitivity.clone()),
        }
        event
    }

    fn take_initial_input(&mut self, name_index: usize) -> Result<Option<EventEnvelope>> {
        let Some(value) = self.initial_inputs.remove(&self.input_names[name_index]) else {
            return Ok(None);
        };
        self.discard_seed_only_name(name_index);
        let port = self.input_names[name_index].as_str();
        let schema = self.input_schemas.get(port).ok_or_else(|| {
            anyhow!(
                "initial input {}.{} has no declared schema",
                self.node,
                port
            )
        })?;
        let payload = PortValue::Value(value);
        validate_payload(&schema.schema, &payload)
            .with_context(|| format!("initial input {}.{}", self.node, port))?;
        let sensitivity = SensitivitySet::from_label(schema.sensitivity);
        let sequence = next_sequence(&self.next_sequence)?;
        Ok(Some(self.observe_input(EventEnvelope {
            port: PortRef::new(self.node.clone(), port),
            input: Some(PortRef::new(self.node.clone(), port)),
            generation: self.generation,
            revision: self.revision,
            sequence,
            sensitivity,
            remote: None,
            payload,
            encoded_bytes: None,
        })))
    }

    fn try_recv_from_any_input(&self, name_index: usize) -> Result<Option<(EventEnvelope, usize)>> {
        let name = &self.input_names[name_index];
        let queues = self.inputs.get(name).map(Vec::as_slice).unwrap_or_default();
        let queue_start = self.input_queue_cursors[name_index] % queues.len().max(1);
        for queue_offset in 0..queues.len() {
            let queue_index = (queue_start + queue_offset) % queues.len();
            if let Some(event) = queues[queue_index].try_recv()? {
                return Ok(Some((event, queue_index)));
            }
        }
        Ok(None)
    }

    fn try_recv_from_named_input(
        &mut self,
        port: &str,
        cursor_index: usize,
        queue_count: usize,
    ) -> Result<Option<EventEnvelope>> {
        let Self {
            inputs,
            input_queue_cursors,
            ..
        } = self;
        let start = input_queue_cursors[cursor_index] % queue_count;
        let queues = inputs.get(port).expect("named receive has a bound input");
        for offset in 0..queue_count {
            let index = (start + offset) % queue_count;
            if let Some(event) = queues[index].try_recv()? {
                input_queue_cursors[cursor_index] = index + 1;
                return Ok(Some(event));
            }
        }
        Ok(None)
    }

    /// Receive the next message from one named input. Multi-edge inputs merge
    /// in the order messages become available, with a stable queue cursor.
    pub fn recv(&mut self, port: &str) -> Result<Option<EventEnvelope>> {
        self.check_cancelled()?;
        if let Some(name_index) = self.input_name_index(port) {
            if let Some(event) = self.take_initial_input(name_index)? {
                return Ok(Some(event));
            }
        }
        let queue_count = self.inputs.get(port).map_or(0, |queues| queues.len());
        if queue_count == 0 {
            return Ok(None);
        }
        let cursor_index = self
            .input_name_index(port)
            .expect("bound input has a cached queue cursor");
        if queue_count == 1 {
            let event = self
                .inputs
                .get(port)
                .expect("named receive has a bound input")[0]
                .recv(&self.token)?;
            return Ok(event.map(|event| self.observe_input(event)));
        }
        loop {
            // The epoch is read before the checks, so a push, close or
            // cancellation after this point makes the wait below return at once.
            let observed = self.input_signal.epoch();
            self.check_cancelled()?;
            if let Some(event) = self.try_recv_from_named_input(port, cursor_index, queue_count)? {
                return Ok(Some(self.observe_input(event)));
            }
            let all_closed = {
                let queues = self
                    .inputs
                    .get(port)
                    .expect("named receive has a bound input");
                all_input_queues_closed(queues)?
            };
            if all_closed {
                return Ok(None);
            }
            self.input_signal
                .wait_past(observed, self.input_wait_until(None));
        }
    }

    /// Receive from one named input until a message arrives, every producer
    /// closes, or `timeout` elapses. Cancellation remains an error.
    pub fn recv_timeout(&mut self, port: &str, timeout: Duration) -> Result<Option<EventEnvelope>> {
        self.check_cancelled()?;
        let deadline = Instant::now().checked_add(timeout);
        if let Some(name_index) = self.input_name_index(port) {
            if let Some(event) = self.take_initial_input(name_index)? {
                return Ok(Some(event));
            }
        }
        let queue_count = self.inputs.get(port).map_or(0, |queues| queues.len());
        if queue_count == 0 {
            return Ok(None);
        }
        let cursor_index = self
            .input_name_index(port)
            .expect("bound input has a cached queue cursor");
        loop {
            let observed = self.input_signal.epoch();
            self.check_cancelled()?;
            if let Some(event) = self.try_recv_from_named_input(port, cursor_index, queue_count)? {
                return Ok(Some(self.observe_input(event)));
            }
            let all_closed = {
                let queues = self
                    .inputs
                    .get(port)
                    .expect("named receive has a bound input");
                all_input_queues_closed(queues)?
            };
            if all_closed {
                return Ok(None);
            }
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Ok(None);
            }
            self.input_signal
                .wait_past(observed, self.input_wait_until(deadline));
        }
    }

    /// Receive the next message from any bound input. `event.input` identifies
    /// the destination port so adapters can update the matching parameter.
    pub fn recv_any(&mut self) -> Result<Option<EventEnvelope>> {
        self.recv_any_until(None)
    }

    pub fn recv_any_timeout(&mut self, timeout: Duration) -> Result<Option<EventEnvelope>> {
        self.recv_any_until(Instant::now().checked_add(timeout))
    }

    /// Shared receive over every active input. `deadline` is the caller's own
    /// limit (`None` for an unbounded receive). The node blocks on its input
    /// signal, which its queues notify on push and close.
    fn recv_any_until(&mut self, deadline: Option<Instant>) -> Result<Option<EventEnvelope>> {
        if self.active_input_names.is_empty() {
            return Ok(None);
        }
        loop {
            // The epoch is read before the checks, so a push, close or
            // cancellation after this point makes the wait below return at once.
            let observed = self.input_signal.epoch();
            self.check_cancelled()?;
            let active_count = self.active_input_names.len();
            let start = self.input_name_cursor % active_count;
            for offset in 0..active_count {
                let active_index = (start + offset) % active_count;
                let name_index = self.active_input_names[active_index];
                if let Some(event) = self.take_initial_input(name_index)? {
                    self.input_name_cursor = active_index + 1;
                    return Ok(Some(event));
                }
                if let Some((event, queue_index)) = self.try_recv_from_any_input(name_index)? {
                    self.input_name_cursor = active_index + 1;
                    self.input_queue_cursors[name_index] = queue_index + 1;
                    return Ok(Some(self.observe_input(event)));
                }
            }
            let all_closed = self.active_input_names.iter().all(|name_index| {
                let name = &self.input_names[*name_index];
                if self.initial_inputs.contains_key(name) {
                    return false;
                }
                self.inputs
                    .get(name)
                    .into_iter()
                    .flatten()
                    .all(|queue| queue.is_closed_and_empty().unwrap_or(false))
            });
            if all_closed || deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Ok(None);
            }
            self.input_signal
                .wait_past(observed, self.input_wait_until(deadline));
        }
    }

    pub fn emit(&mut self, port: &str, payload: PortValue) -> Result<PortEmitReport> {
        self.emit_with_remote_metadata(port, payload, None, None)
    }

    /// Deliver an output exactly as a checkpointed node recorded it. Its sensitivity
    /// is restored from the record instead of recomputed from this replay's inputs.
    #[allow(dead_code)]
    pub(crate) fn emit_recorded(
        &mut self,
        port: &str,
        payload: PortValue,
        sensitivity: SensitivitySet,
    ) -> Result<PortEmitReport> {
        self.emit_with_remote_metadata(port, payload, None, Some(sensitivity))
    }

    /// Deliver a recorded output including any optional remote event metadata (#546).
    pub(crate) fn emit_recorded_with_remote(
        &mut self,
        port: &str,
        payload: PortValue,
        sensitivity: SensitivitySet,
        remote: Option<RemoteEventMetadata>,
    ) -> Result<PortEmitReport> {
        self.emit_with_remote_metadata(port, payload, remote, Some(sensitivity))
    }

    /// Attach bounded per-event/per-tick durable checkpoint state to a persistent
    /// node so outputs emit immediately in O(1) memory instead of buffering (#546).
    pub(crate) fn begin_persistent_checkpoint(
        &mut self,
        state: PersistentNodeCheckpoint,
        store: Arc<dyn GraphCheckpointStore>,
    ) {
        let resume_sequence = state.last_sequence;
        let resume_cursor = state.last_cursor.clone();
        self.persistent_checkpoint = Some(PersistentCheckpointHandle {
            state,
            store,
            local_sequence: resume_sequence,
            resume_sequence,
            resume_cursor,
            explicit_commits: false,
        });
    }

    /// Detach persistent checkpoint state when a node finishes or stops.
    pub(crate) fn finish_persistent_checkpoint(&mut self) {
        self.persistent_checkpoint = None;
    }

    /// Mark that the node executor drives persistent commit calls explicitly
    /// (preventing duplicate automatic commits inside `emit_with_remote_metadata`).
    pub(crate) fn use_explicit_persistent_commits(&mut self) {
        if let Some(handle) = self.persistent_checkpoint.as_mut() {
            handle.explicit_commits = true;
        }
    }

    pub(crate) fn has_persistent_checkpoint(&self) -> bool {
        self.persistent_checkpoint.is_some()
    }

    pub(crate) fn persistent_resume_state(&self) -> Option<&PersistentNodeCheckpoint> {
        self.persistent_checkpoint
            .as_ref()
            .map(|handle| &handle.state)
    }

    pub(crate) fn should_skip_persistent_sequence(&self, sequence: u64) -> bool {
        self.persistent_checkpoint.as_ref().is_some_and(|handle| {
            handle.resume_sequence > 0 && sequence > 0 && sequence <= handle.resume_sequence
        })
    }

    pub(crate) fn should_skip_persistent_cursor(&self, cursor: &str) -> bool {
        self.persistent_checkpoint
            .as_ref()
            .is_some_and(|handle| handle.resume_cursor.as_deref() == Some(cursor))
    }

    pub(crate) fn next_local_persistent_sequence(&mut self) -> u64 {
        let Some(handle) = self.persistent_checkpoint.as_mut() else {
            return 0;
        };
        handle.local_sequence = handle.local_sequence.saturating_add(1);
        handle.local_sequence
    }

    pub(crate) fn commit_persistent_event(
        &mut self,
        sequence: u64,
        cursor: Option<String>,
    ) -> Result<()> {
        let Some(handle) = self.persistent_checkpoint.as_mut() else {
            return Ok(());
        };
        handle.state.record_event(sequence, cursor);
        if sequence > handle.local_sequence {
            handle.local_sequence = sequence;
        }
        handle.store.record_persistent(handle.state.clone())
    }

    pub(crate) fn commit_persistent_tick(
        &mut self,
        sequence: u64,
        tick_ms: u64,
        next_due_ms: u64,
    ) -> Result<()> {
        let Some(handle) = self.persistent_checkpoint.as_mut() else {
            return Ok(());
        };
        handle.state.record_tick(sequence, tick_ms, next_due_ms);
        if sequence > handle.local_sequence {
            handle.local_sequence = sequence;
        }
        handle.store.record_persistent(handle.state.clone())
    }

    /// Discard this node's input edges: it will never consume them, so their
    /// producers must not wait for space on them. A checkpointed node that
    /// replays recorded outputs does this (#818). Each edge queue has this
    /// node as its only consumer, so no other reader loses deliveries.
    pub(crate) fn detach_inputs(&self) {
        for queues in self.inputs.values() {
            for queue in queues {
                queue.detach_consumer();
            }
        }
    }

    /// Hold back this node's outputs instead of delivering them, until the
    /// matching `finish_recording`. Checkpointed nodes do this so that a node's
    /// outputs reach downstream nodes only after its completion is recorded.
    pub(crate) fn begin_recording(&mut self, effects_started: EffectsHook) {
        let frame = self
            .node
            .len()
            .saturating_mul(6)
            .saturating_add(HELD_RECORD_FRAME_BYTES);
        self.recording = Some(HeldOutputs {
            emits: Vec::new(),
            remaining: super::checkpoint::MAX_NODE_RECORD_BYTES.saturating_sub(frame),
        });
        self.effects_started = Some(effects_started);
    }

    /// Stop holding outputs and return them in emission order.
    pub(crate) fn finish_recording(&mut self) -> Vec<RecordedEmit> {
        self.effects_started = None;
        self.recording
            .take()
            .map(|held| held.emits)
            .unwrap_or_default()
    }

    /// Note that the node is about to invoke an applet. The first call runs the
    /// checkpoint hook, if one is installed.
    pub(crate) fn mark_effects_started(&self) -> Result<()> {
        match &self.effects_started {
            Some(hook) => hook(),
            None => Ok(()),
        }
    }

    /// Emit a validated remote event while preserving its source event name,
    /// cursor and duplicate-cursor signal on the graph envelope.
    pub fn emit_remote_event(
        &mut self,
        port: &str,
        payload: PortValue,
        metadata: RemoteEventMetadata,
    ) -> Result<PortEmitReport> {
        self.emit_with_remote_metadata(port, payload, Some(metadata), None)
    }

    fn emit_with_remote_metadata(
        &mut self,
        port: &str,
        payload: PortValue,
        remote: Option<RemoteEventMetadata>,
        sensitivity: Option<SensitivitySet>,
    ) -> Result<PortEmitReport> {
        self.check_cancelled()?;
        let schema = self.schemas.get(port).ok_or_else(|| {
            anyhow!(
                "node {:?} has no output or event port {:?}",
                self.node,
                port
            )
        })?;
        validate_payload(&schema.schema, &payload)
            .with_context(|| format!("payload for {}.{}", self.node, port))?;
        let encoded_bytes = payload_size(&payload)?;
        if encoded_bytes > self.max_message_bytes {
            bail!(
                "payload for {}.{} exceeds graph message limit of {} bytes",
                self.node,
                port,
                self.max_message_bytes
            );
        }
        let sinks = self
            .output_sinks
            .get(port)
            .map(Vec::as_slice)
            .unwrap_or_default();
        if sinks.is_empty() {
            return Ok(PortEmitReport::default());
        }
        let sensitivity = sensitivity.unwrap_or_else(|| {
            let mut labels = SensitivitySet::from_label(schema.sensitivity);
            if let Some(input) = &self.input_sensitivity {
                labels.extend(input);
            }
            labels
        });
        // A held-back output takes no sequence number until it is delivered.
        if let Some(held) = self.recording.as_mut() {
            // Charge this output's encoded size, plus the array separator, before it is
            // held. The check fails at the output that would overflow the record limit.
            let mut budget = RecordBudget {
                remaining: held.remaining,
            };
            let shape = HeldOutputShape {
                port,
                payload: &payload,
                sensitivity: &sensitivity,
                remote: remote.as_ref(),
            };
            let charged = std::io::Write::write(&mut budget, b",")
                .ok()
                .and_then(|_| serde_json::to_writer(&mut budget, &shape).ok());
            if charged.is_none() {
                bail!(
                    "node {:?} holds more output than the 16 MiB checkpoint record limit allows; its completed record would exceed it",
                    self.node
                );
            }
            held.remaining = budget.remaining;
            held.emits.push(RecordedEmit {
                port: port.to_owned(),
                payload,
                sensitivity,
                remote,
            });
            return Ok(PortEmitReport::default());
        }
        // Persistent nodes commit bounded per-event checkpoint state durably
        // before releasing the event downstream, keeping memory O(1) (#546).
        if let Some(handle) = self.persistent_checkpoint.as_mut() {
            if !handle.explicit_commits {
                if remote
                    .as_ref()
                    .and_then(|metadata| metadata.cursor.as_deref())
                    .is_some_and(|cursor| handle.resume_cursor.as_deref() == Some(cursor))
                {
                    return Ok(PortEmitReport::default());
                }
                handle.local_sequence = handle.local_sequence.saturating_add(1);
                let seq = handle.local_sequence;
                let cursor = remote.as_ref().and_then(|metadata| metadata.cursor.clone());
                handle.state.record_event(seq, cursor);
                handle.store.record_persistent(handle.state.clone())?;
            }
        }
        let sequence = next_sequence(&self.next_sequence)?;
        let envelope = EventEnvelope {
            port: PortRef::new(self.node.clone(), port),
            input: None,
            generation: self.generation,
            revision: self.revision,
            sequence,
            sensitivity,
            remote,
            payload,
            encoded_bytes: Some(encoded_bytes),
        };
        let mut report = PortEmitReport::default();
        // Deliver to every edge that can accept immediately (ready, drop-oldest,
        // drop-newest, latest) under a single queue lock before waiting on any
        // full lossless edge, so a slow subscriber does not hold back or race
        // with its siblings (#561). Single-sink emits move the envelope inline
        // with no `Arc`; multi-sink fan-out shares it via `Arc` so extra edges
        // never deep-clone the payload or metadata (#563).
        if sinks.len() == 1 {
            if let Some(returned) =
                sinks[0].try_send_owned_and_update_report(envelope, &self.token, &mut report)?
            {
                sinks[0].send_queued_and_update_report(
                    QueuedEnvelope::Owned(returned),
                    &self.token,
                    &mut report,
                )?;
            }
            return Ok(report);
        }
        let last_index = sinks.len() - 1;
        let mut shared = Some(Arc::new(envelope));
        let mut waiting = Vec::new();
        for (index, sink) in sinks.iter().enumerate() {
            let take_owned = index == last_index && waiting.is_empty();
            let full = if take_owned {
                let arc = shared
                    .take()
                    .expect("shared envelope retained for final sink");
                match sink.try_send_shared_owned_and_update_report(arc, &self.token, &mut report)? {
                    Some(returned) => {
                        shared = Some(returned);
                        true
                    }
                    None => false,
                }
            } else {
                let arc = shared
                    .as_ref()
                    .expect("shared envelope retained until final sink");
                sink.try_send_shared_and_update_report(arc, &self.token, &mut report)?
            };
            if full {
                waiting.push(sink);
            }
        }
        let Some((last_waiting, earlier_waiting)) = waiting.split_last() else {
            return Ok(report);
        };
        let Some(shared) = shared else {
            return Ok(report);
        };
        for sink in earlier_waiting {
            sink.send_queued_and_update_report(
                QueuedEnvelope::Shared {
                    event: Arc::clone(&shared),
                    input: sink.input.clone(),
                },
                &self.token,
                &mut report,
            )?;
        }
        last_waiting.send_queued_and_update_report(
            QueuedEnvelope::Shared {
                event: shared,
                input: last_waiting.input.clone(),
            },
            &self.token,
            &mut report,
        )?;
        Ok(report)
    }

    pub fn is_cancelled(&self) -> bool {
        let deadline_expired = self
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline);
        if deadline_expired || self.external_cancelled.load(Ordering::Acquire) {
            self.token.request_cancel();
        }
        self.token.is_cancelled()
    }

    pub fn cancellation_flag(&self) -> Arc<AtomicBool> {
        self.token.cancellation_flag()
    }

    fn check_cancelled(&self) -> Result<()> {
        if self
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            self.token.request_cancel();
            bail!("graph execution deadline exceeded");
        }
        if self.external_cancelled.load(Ordering::Acquire) {
            self.token.request_cancel();
        }
        self.token.check()
    }
}

/// Restart policy for a single supervised graph node.
/// Mirrors `runtime::service::RestartPolicy` until `src/runtime.rs` exposes it
/// crate-wide (#555).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodeRestartPolicy {
    /// Restarts allowed for consecutive failing runs before the node gives up.
    pub max_restarts: u32,
    /// A run lasting at least this long counts as healthy and resets the budget and backoff.
    pub window: Duration,
    /// Delay before the first restart. It doubles for each consecutive restart.
    pub initial_backoff: Duration,
    /// Upper bound on the backoff delay.
    pub max_backoff: Duration,
    /// Whether a clean exit is restarted as well as a failure.
    pub restart_clean_exit: bool,
    /// Whether exhausting the restart budget cancels the whole graph (`true`) or
    /// only stops this node in [`NodeHealthState::Escalated`] while siblings keep
    /// delivering events (`false`, the default).
    pub escalate_on_exhaustion: bool,
}

impl Default for NodeRestartPolicy {
    fn default() -> Self {
        Self {
            max_restarts: 20,
            window: Duration::from_secs(600),
            initial_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(60),
            restart_clean_exit: false,
            escalate_on_exhaustion: false,
        }
    }
}

impl NodeRestartPolicy {
    pub fn validate(&self) -> Result<()> {
        if self.window.is_zero() {
            bail!("node restart window must be greater than zero");
        }
        if self.initial_backoff > self.max_backoff {
            bail!("node restart initial backoff must not exceed the maximum backoff");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NodeSupervisedExit {
    Failure,
    CleanExit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NodeRestartDecision {
    RestartAfter(Duration),
    GiveUp,
}

fn node_restart_decision(
    policy: &NodeRestartPolicy,
    exit: NodeSupervisedExit,
    attempts: u32,
    since_last_start: Duration,
) -> NodeRestartDecision {
    if exit == NodeSupervisedExit::CleanExit && !policy.restart_clean_exit {
        return NodeRestartDecision::GiveUp;
    }
    let attempts = if since_last_start >= policy.window {
        0
    } else {
        attempts
    };
    if attempts >= policy.max_restarts {
        return NodeRestartDecision::GiveUp;
    }
    let multiplier = 1u32.checked_shl(attempts).unwrap_or(u32::MAX);
    let backoff = policy
        .initial_backoff
        .checked_mul(multiplier)
        .unwrap_or(policy.max_backoff);
    NodeRestartDecision::RestartAfter(backoff.min(policy.max_backoff))
}

/// Health state of one graph node.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum NodeHealthState {
    #[default]
    Running,
    Degraded,
    Restarting,
    Escalated,
    Stopped,
}

impl NodeHealthState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Degraded => "degraded",
            Self::Restarting => "restarting",
            Self::Escalated => "escalated",
            Self::Stopped => "stopped",
        }
    }
}

/// Snapshot of supervision health for one graph node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeHealthSnapshot {
    pub node_id: String,
    pub state: NodeHealthState,
    pub restarts: u32,
    pub last_error: Option<String>,
    pub last_backoff: Option<Duration>,
}

/// Observer callback invoked on every graph node health state transition.
#[derive(Clone)]
pub struct NodeHealthHook(Arc<dyn Fn(&NodeHealthSnapshot) + Send + Sync>);

impl NodeHealthHook {
    pub fn new(observer: impl Fn(&NodeHealthSnapshot) + Send + Sync + 'static) -> Self {
        Self(Arc::new(observer))
    }

    fn notify(&self, snapshot: &NodeHealthSnapshot) {
        (self.0)(snapshot);
    }
}

impl std::fmt::Debug for NodeHealthHook {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("NodeHealthHook")
            .finish_non_exhaustive()
    }
}

fn update_node_health(
    health: &Arc<Mutex<BTreeMap<String, NodeHealthSnapshot>>>,
    observer: Option<&NodeHealthHook>,
    node_id: &str,
    state: NodeHealthState,
    restarts: u32,
    last_error: Option<String>,
    last_backoff: Option<Duration>,
) {
    let snapshot = {
        let mut map = health.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map
            .entry(node_id.to_owned())
            .or_insert_with(|| NodeHealthSnapshot {
                node_id: node_id.to_owned(),
                state,
                restarts,
                last_error: last_error.clone(),
                last_backoff,
            });
        entry.state = state;
        entry.restarts = restarts;
        entry.last_error = last_error;
        entry.last_backoff = last_backoff;
        entry.clone()
    };
    if let Some(observer) = observer {
        observer.notify(&snapshot);
    }
}

fn wait_backoff_signal(
    signal: &ScopeSignal,
    token: &CancellationToken,
    external_cancelled: &AtomicBool,
    deadline: Option<Instant>,
    delay: Duration,
) -> Result<()> {
    if delay.is_zero() {
        if deadline.is_some_and(|d| Instant::now() >= d) {
            bail!("graph execution deadline exceeded");
        }
        if external_cancelled.load(Ordering::Acquire) {
            token.request_cancel();
        }
        return token.check();
    }
    let target = Instant::now()
        .checked_add(delay)
        .ok_or_else(|| anyhow!("node restart backoff deadline is out of range"))?;
    loop {
        let observed = signal.epoch();
        if deadline.is_some_and(|d| Instant::now() >= d) {
            bail!("graph execution deadline exceeded");
        }
        if external_cancelled.load(Ordering::Acquire) {
            token.request_cancel();
        }
        token.check()?;
        let now = Instant::now();
        if now >= target {
            return Ok(());
        }
        let until = wake_deadline(earliest(Some(target), deadline));
        signal.wait_past(observed, until);
    }
}

#[derive(Debug, Clone)]
pub struct GraphRunOptions {
    pub max_parallel: usize,
    pub max_nodes: usize,
    /// Aggregate declared event-port slots for applet listener sources.
    /// Remote listeners use one additional pump worker per slot; local applet
    /// listeners are conservatively charged for their synthetic `line` port.
    pub max_listener_readers: usize,
    pub max_edges: usize,
    pub max_queue_slots: usize,
    pub max_message_bytes: usize,
    pub terminal_capacity: usize,
    pub max_collected_events: usize,
    pub max_collected_bytes: usize,
    pub generation: u64,
    pub revision: u64,
    pub deadline: Option<Instant>,
    pub cancelled: Arc<AtomicBool>,
    /// Optional per-node restart policies keyed by node id.
    pub node_restart_policies: BTreeMap<String, NodeRestartPolicy>,
    /// Optional observer invoked on every node health state transition.
    pub node_health_hook: Option<NodeHealthHook>,
}

impl GraphRunOptions {
    /// Configure bounded restart supervision for a single graph node.
    pub fn with_node_restart_policy(
        mut self,
        node_id: impl Into<String>,
        max_restarts: u32,
        window: Duration,
        initial_backoff: Duration,
        max_backoff: Duration,
        restart_clean_exit: bool,
        escalate_on_exhaustion: bool,
    ) -> Self {
        self.node_restart_policies.insert(
            node_id.into(),
            NodeRestartPolicy {
                max_restarts,
                window,
                initial_backoff,
                max_backoff,
                restart_clean_exit,
                escalate_on_exhaustion,
            },
        );
        self
    }

    /// Observe node health transitions `(node_id, state, restarts, last_error)`.
    pub fn with_node_health_callback(
        mut self,
        callback: impl Fn(&str, &str, u32, Option<&str>) + Send + Sync + 'static,
    ) -> Self {
        self.node_health_hook = Some(NodeHealthHook::new(move |snapshot| {
            callback(
                &snapshot.node_id,
                snapshot.state.as_str(),
                snapshot.restarts,
                snapshot.last_error.as_deref(),
            );
        }));
        self
    }
}

impl Default for GraphRunOptions {
    fn default() -> Self {
        Self {
            max_parallel: 64,
            max_nodes: 64,
            max_listener_readers: 64,
            max_edges: 4096,
            max_queue_slots: 65_536,
            max_message_bytes: 8 * 1024 * 1024,
            terminal_capacity: 64,
            max_collected_events: 100_000,
            max_collected_bytes: 64 * 1024 * 1024,
            generation: 1,
            revision: 1,
            deadline: None,
            cancelled: Arc::new(AtomicBool::new(false)),
            node_restart_policies: BTreeMap::new(),
            node_health_hook: None,
        }
    }
}

#[derive(Debug, Default)]
pub struct GraphRunResult {
    pub generation: u64,
    pub revision: u64,
    pub outputs: Vec<EventEnvelope>,
    pub dropped_messages: usize,
    /// Terminal events discarded because their generation or revision was stale (#561).
    pub stale_messages: usize,
    /// Times a producer waited on a full lossless queue (#561).
    pub stalled_sends: usize,
    pub launched_processes: usize,
}

/// How often a session's watcher checks the externally owned cancel flag.
/// Kept at 50 ms so one idle graph session wakes at most 20 times/s total
/// (independent of node count) while still relaying external cancels well
/// inside the 150 ms cancellation bound (#556).
const EXTERNAL_CANCEL_PERIOD: Duration = Duration::from_millis(50);

/// One thread per graph session. The signal handler in `src/main.rs` and the
/// TUI in `src/desktop.rs` store into the session's external cancel flag and
/// can do nothing else, so this watcher carries that store into the session's
/// own cancellation (`CancellationToken::request_cancel`), which wakes every
/// blocked waiter. It exits after cancelling. Dropping it stops the thread and
/// joins it, so no watcher outlives its session.
struct ExternalCancelWatch {
    stop: Arc<(Mutex<bool>, Condvar)>,
    thread: Option<thread::JoinHandle<()>>,
}

impl ExternalCancelWatch {
    fn start(token: CancellationToken, external: Arc<AtomicBool>) -> Result<Self> {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let watcher_stop = Arc::clone(&stop);
        let thread = thread::Builder::new()
            .name("graph-cancel-watch".to_owned())
            .spawn(move || {
                let (lock, changed) = &*watcher_stop;
                loop {
                    if external.load(Ordering::Acquire) {
                        token.request_cancel();
                        return;
                    }
                    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    if *guard {
                        return;
                    }
                    let (guard, _) = changed
                        .wait_timeout(guard, EXTERNAL_CANCEL_PERIOD)
                        .unwrap_or_else(|e| e.into_inner());
                    if *guard {
                        return;
                    }
                }
            })?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl ExternalCancelWatch {
    fn stop(&mut self) {
        {
            let (lock, changed) = &*self.stop;
            *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
            changed.notify_all();
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for ExternalCancelWatch {
    fn drop(&mut self) {
        self.stop();
    }
}

pub struct GraphSession {
    context: GraphContext,
    scope: TaskScope,
    tasks: Vec<Option<TaskHandle<()>>>,
    terminals: Vec<(PortRef, Arc<BoundedQueue>)>,
    edge_queues: BTreeMap<((String, String), (String, String)), Arc<BoundedQueue>>,
    all_queues: Vec<Arc<BoundedQueue>>,
    cancelled: Arc<AtomicBool>,
    external_cancelled: Arc<AtomicBool>,
    /// Notified on terminal push/close, worker exit and cancellation.
    exits: Arc<ScopeSignal>,
    /// Carries the external cancel flag into this session's cancellation. Declared
    /// after `scope`, so it is joined after the session has been cancelled.
    external_watch: ExternalCancelWatch,
    worker_error: Arc<Mutex<Option<String>>>,
    node_health: Arc<Mutex<BTreeMap<String, NodeHealthSnapshot>>>,
    options: GraphRunOptions,
}

fn preflight_graph_admission(plan: &GraphPlan, options: &GraphRunOptions) -> Result<()> {
    plan.validate()?;
    if plan.nodes().is_empty() {
        bail!("graph {:?} has no nodes", plan.name);
    }
    if options.max_nodes == 0 || plan.nodes().len() > options.max_nodes {
        bail!(
            "graph node count {} exceeds max_nodes {}",
            plan.nodes().len(),
            options.max_nodes
        );
    }
    if options.max_edges == 0 || plan.edges().len() > options.max_edges {
        bail!(
            "graph edge count {} exceeds max_edges {}",
            plan.edges().len(),
            options.max_edges
        );
    }
    if options.max_parallel == 0 || plan.nodes().len() > options.max_parallel {
        bail!(
            "graph node count {} exceeds max_parallel {}",
            plan.nodes().len(),
            options.max_parallel
        );
    }
    if options.max_listener_readers == 0 {
        bail!("graph max_listener_readers must be positive");
    }
    if options.max_listener_readers > MAX_GRAPH_LISTENER_READERS {
        bail!(
            "graph max_listener_readers {} exceeds absolute maximum {}",
            options.max_listener_readers,
            MAX_GRAPH_LISTENER_READERS
        );
    }
    let listener_readers = plan.nodes().iter().try_fold(0usize, |total, node| {
        let declared = match &node.kind {
            GraphNodeKind::Listener {
                source: ListenSource::Applet(_),
                ..
            } => {
                if node.events.len() > MAX_LISTENER_PORTS_PER_SOURCE {
                    bail!(
                        "graph listener {:?} declares {} event ports; per-source limit is {}",
                        node.id,
                        node.events.len(),
                        MAX_LISTENER_PORTS_PER_SOURCE
                    );
                }
                node.events.len()
            }
            _ => 0,
        };
        total
            .checked_add(declared)
            .ok_or_else(|| anyhow!("graph listener reader count overflowed"))
    })?;
    if listener_readers > options.max_listener_readers {
        bail!(
            "graph listener reader slots {listener_readers} exceed max_listener_readers {}",
            options.max_listener_readers
        );
    }
    if options.terminal_capacity == 0 {
        bail!("graph terminal capacity must be positive");
    }
    if options.max_message_bytes == 0 {
        bail!("graph message byte limit must be positive");
    }
    if options.max_collected_events == 0 || options.max_collected_bytes == 0 {
        bail!("graph collected-output limits must be positive");
    }

    let terminal_ports = plan.output_terminals();
    let queue_slots = plan
        .edges()
        .iter()
        .try_fold(0usize, |total, edge| total.checked_add(edge.capacity))
        .and_then(|total| {
            terminal_ports
                .len()
                .checked_mul(options.terminal_capacity)
                .and_then(|terminal_slots| total.checked_add(terminal_slots))
        })
        .ok_or_else(|| anyhow!("graph queue capacity sum overflowed"))?;
    if queue_slots > options.max_queue_slots {
        bail!(
            "graph queue slots {queue_slots} exceed max_queue_slots {}",
            options.max_queue_slots
        );
    }
    for (node_id, policy) in &options.node_restart_policies {
        policy
            .validate()
            .with_context(|| format!("invalid restart policy for graph node {node_id:?}"))?;
        if !plan.nodes().iter().any(|node| node.id == *node_id) {
            bail!("restart policy references unknown graph node {node_id:?}");
        }
    }
    Ok(())
}

impl GraphSession {
    pub fn start(
        plan: GraphPlan,
        executor: Arc<dyn GraphExecutor>,
        options: GraphRunOptions,
    ) -> Result<Self> {
        preflight_graph_admission(&plan, &options)?;

        let terminal_ports = plan.output_terminals();

        let mut incoming: BTreeMap<(String, String), Vec<Arc<BoundedQueue>>> = BTreeMap::new();
        let mut outgoing: BTreeMap<(String, String), Vec<QueueSink>> = BTreeMap::new();
        let mut edge_queues: BTreeMap<((String, String), (String, String)), Arc<BoundedQueue>> =
            BTreeMap::new();
        let mut all_queues = Vec::new();
        for edge in plan.edges() {
            let queue = BoundedQueue::new(edge.capacity, edge.policy);
            edge_queues.insert(
                (
                    (edge.from.node.clone(), edge.from.port.clone()),
                    (edge.to.node.clone(), edge.to.port.clone()),
                ),
                Arc::clone(&queue),
            );
            incoming
                .entry((edge.to.node.clone(), edge.to.port.clone()))
                .or_default()
                .push(Arc::clone(&queue));
            outgoing
                .entry((edge.from.node.clone(), edge.from.port.clone()))
                .or_default()
                .push(QueueSink {
                    queue: Arc::clone(&queue),
                    input: Some(PortRef::new(edge.to.node.clone(), edge.to.port.clone())),
                });
            all_queues.push(queue);
        }

        let mut terminals = Vec::new();
        for port in terminal_ports {
            let queue = BoundedQueue::new(options.terminal_capacity, BufferPolicy::Lossless);
            outgoing
                .entry((port.node.clone(), port.port.clone()))
                .or_default()
                .push(QueueSink {
                    queue: Arc::clone(&queue),
                    input: None,
                });
            terminals.push((port, Arc::clone(&queue)));
            all_queues.push(queue);
        }

        let external_cancelled = Arc::clone(&options.cancelled);
        let cancelled = Arc::new(AtomicBool::new(false));
        let mut scope =
            TaskScope::new_with_cancellation(options.max_parallel, None, Arc::clone(&cancelled))?;
        // Terminal pushes, closes and worker exits all notify this signal, so
        // `recv_output` blocks on one wait. Every queue wakes its waiters on
        // cancellation.
        let exits = scope.exit_signal();
        for (_, queue) in &terminals {
            queue.attach_observer(Arc::clone(&exits));
        }
        let cancel_token = scope.cancellation_token();
        for queue in &all_queues {
            BoundedQueue::wake_on_cancel(queue, &cancel_token);
        }
        let worker_error = Arc::new(Mutex::new(None));
        let node_health = Arc::new(Mutex::new(
            plan.nodes()
                .iter()
                .map(|node| {
                    (
                        node.id.clone(),
                        NodeHealthSnapshot {
                            node_id: node.id.clone(),
                            state: NodeHealthState::Running,
                            restarts: 0,
                            last_error: None,
                            last_backoff: None,
                        },
                    )
                })
                .collect::<BTreeMap<_, _>>(),
        ));
        let context = GraphContext {
            graph_name: plan.name.clone(),
            generation: options.generation,
            revision: options.revision,
            deadline: options.deadline,
            metrics: Arc::new(GraphMetrics::default()),
        };
        for queue in &all_queues {
            queue.attach_metrics(Arc::clone(&context.metrics));
        }
        let sequence = Arc::new(AtomicU64::new(1));
        let mut tasks = Vec::with_capacity(plan.nodes().len());
        for node in plan.nodes() {
            let mut node_inputs = BTreeMap::new();
            for name in node.inputs.keys() {
                if let Some(queues) = incoming.get(&(node.id.clone(), name.clone())) {
                    node_inputs.insert(name.clone(), queues.clone());
                }
            }
            let initial_inputs = plan
                .initial_inputs()
                .get(&node.id)
                .cloned()
                .unwrap_or_default();
            let input_names = cached_input_names(&node_inputs, &initial_inputs);
            let active_input_names = (0..input_names.len()).collect();
            let input_queue_cursors = vec![0; input_names.len()];
            let mut node_outputs = BTreeMap::new();
            let mut schemas = BTreeMap::new();
            for (name, schema) in node.outputs.iter().chain(node.events.iter()) {
                node_outputs.insert(
                    name.clone(),
                    outgoing
                        .get(&(node.id.clone(), name.clone()))
                        .cloned()
                        .unwrap_or_default(),
                );
                schemas.insert(name.clone(), schema.clone());
            }
            let input_signal = Arc::new(ScopeSignal::default());
            for queue in node_inputs.values().flatten() {
                queue.attach_observer(Arc::clone(&input_signal));
            }
            let node_wake = Arc::clone(&input_signal);
            cancel_token.on_cancel(Arc::new(move || node_wake.notify()));
            let mut io = NodeIo {
                node: node.id.clone(),
                inputs: node_inputs,
                input_schemas: node.inputs.clone(),
                initial_inputs,
                input_names,
                active_input_names,
                input_name_cursor: 0,
                input_queue_cursors,
                output_sinks: node_outputs,
                schemas,
                generation: context.generation,
                revision: context.revision,
                next_sequence: Arc::clone(&sequence),
                token: scope.cancellation_token(),
                external_cancelled: Arc::clone(&external_cancelled),
                deadline: context.deadline,
                input_sensitivity: initial_input_sensitivity(node),
                max_message_bytes: options.max_message_bytes,
                recording: None,
                persistent_checkpoint: None,
                effects_started: None,
                input_signal,
            };
            let node_owned = node.clone();
            let executor = Arc::clone(&executor);
            let context = context.clone();
            let queues = outgoing
                .iter()
                .filter(|((node_id, _), _)| node_id == &node.id)
                .flat_map(|(_, sinks)| sinks.iter().map(|sink| Arc::clone(&sink.queue)))
                .collect::<Vec<_>>();
            let worker_error_on_error = Arc::clone(&worker_error);
            let node_health_map = Arc::clone(&node_health);
            let health_hook = options.node_health_hook.clone();
            let restart_policy = options.node_restart_policies.get(&node_owned.id).copied();
            let backoff_signal = Arc::clone(&io.input_signal);
            let backoff_external_cancelled = Arc::clone(&io.external_cancelled);
            let backoff_deadline = io.deadline;
            let handle = scope.spawn(move |token| {
                #[cfg(target_os = "linux")]
                let _sandbox_probe_run = crate::platform::sandbox::begin_probe_run();
                io.token = token;
                let _close = CloseQueues(queues);
                let Some(policy) = restart_policy else {
                    let result = executor.execute(&node_owned, &mut io, &context);
                    if let Err(error) = &result {
                        let message = format!("{error:#}");
                        update_node_health(
                            &node_health_map,
                            health_hook.as_ref(),
                            &node_owned.id,
                            NodeHealthState::Escalated,
                            0,
                            Some(message.clone()),
                            None,
                        );
                        if let Ok(mut first) = worker_error_on_error.lock() {
                            first.get_or_insert(message);
                        }
                        io.token.request_cancel();
                    } else {
                        update_node_health(
                            &node_health_map,
                            health_hook.as_ref(),
                            &node_owned.id,
                            NodeHealthState::Stopped,
                            0,
                            None,
                            None,
                        );
                    }
                    return result;
                };
                let mut attempts: u32 = 0;
                let mut total_restarts: u32 = 0;
                let mut last_error: Option<String> = None;
                loop {
                    let attempt_started = Instant::now();
                    let result = executor.execute(&node_owned, &mut io, &context);
                    if io.token.is_cancelled()
                        || backoff_external_cancelled.load(Ordering::Acquire)
                        || backoff_deadline.is_some_and(|deadline| Instant::now() >= deadline)
                    {
                        update_node_health(
                            &node_health_map,
                            health_hook.as_ref(),
                            &node_owned.id,
                            NodeHealthState::Stopped,
                            total_restarts,
                            last_error,
                            None,
                        );
                        return result;
                    }
                    let (exit, err_opt) = match result {
                        Ok(()) => (NodeSupervisedExit::CleanExit, None),
                        Err(error) => (NodeSupervisedExit::Failure, Some(error)),
                    };
                    let since_last_start = attempt_started.elapsed();
                    let decision = node_restart_decision(&policy, exit, attempts, since_last_start);
                    match decision {
                        NodeRestartDecision::RestartAfter(delay) => {
                            if since_last_start >= policy.window {
                                attempts = 0;
                            }
                            attempts = attempts.saturating_add(1);
                            total_restarts = total_restarts.saturating_add(1);
                            last_error = err_opt.map(|error| format!("{error:#}"));
                            update_node_health(
                                &node_health_map,
                                health_hook.as_ref(),
                                &node_owned.id,
                                NodeHealthState::Restarting,
                                total_restarts,
                                last_error.clone(),
                                Some(delay),
                            );
                            if let Err(cancel_err) = wait_backoff_signal(
                                &backoff_signal,
                                &io.token,
                                &backoff_external_cancelled,
                                backoff_deadline,
                                delay,
                            ) {
                                update_node_health(
                                    &node_health_map,
                                    health_hook.as_ref(),
                                    &node_owned.id,
                                    NodeHealthState::Stopped,
                                    total_restarts,
                                    last_error,
                                    Some(delay),
                                );
                                return Err(cancel_err);
                            }
                            let resume_state = if last_error.is_some() {
                                NodeHealthState::Degraded
                            } else {
                                NodeHealthState::Running
                            };
                            update_node_health(
                                &node_health_map,
                                health_hook.as_ref(),
                                &node_owned.id,
                                resume_state,
                                total_restarts,
                                last_error.clone(),
                                Some(delay),
                            );
                        }
                        NodeRestartDecision::GiveUp => {
                            if exit == NodeSupervisedExit::CleanExit && !policy.restart_clean_exit {
                                update_node_health(
                                    &node_health_map,
                                    health_hook.as_ref(),
                                    &node_owned.id,
                                    NodeHealthState::Stopped,
                                    total_restarts,
                                    last_error,
                                    None,
                                );
                                return Ok(());
                            }
                            let message = err_opt
                                .as_ref()
                                .map(|error| format!("{error:#}"))
                                .unwrap_or_else(|| "node exited cleanly".to_owned());
                            let escalated = format!("{message} after {total_restarts} restart(s)");
                            update_node_health(
                                &node_health_map,
                                health_hook.as_ref(),
                                &node_owned.id,
                                NodeHealthState::Escalated,
                                total_restarts,
                                Some(escalated.clone()),
                                None,
                            );
                            if policy.escalate_on_exhaustion {
                                if let Ok(mut first) = worker_error_on_error.lock() {
                                    first.get_or_insert(escalated.clone());
                                }
                                io.token.request_cancel();
                                return Err(anyhow!(
                                    "graph node {:?} failed: {escalated}",
                                    node_owned.id
                                ));
                            }
                            // Stop only this node (closing its outgoing queues via `_close`)
                            // so sibling nodes keep delivering events.
                            return Ok(());
                        }
                    }
                }
            })?;
            tasks.push(Some(handle));
        }

        let external_watch =
            ExternalCancelWatch::start(cancel_token.clone(), Arc::clone(&external_cancelled))?;
        Ok(Self {
            context,
            scope,
            tasks,
            terminals,
            edge_queues,
            all_queues,
            cancelled,
            external_cancelled,
            exits,
            external_watch,
            worker_error,
            node_health,
            options,
        })
    }

    pub fn context(&self) -> &GraphContext {
        &self.context
    }

    /// Total messages dropped or evicted across all queues in this session.
    pub fn dropped_messages(&self) -> usize {
        self.all_queues
            .iter()
            .map(|queue| queue.dropped.load(Ordering::Relaxed))
            .sum()
    }

    /// Total terminal events discarded because their generation or revision was stale (#561).
    pub fn stale_messages(&self) -> usize {
        self.terminals
            .iter()
            .map(|(_, queue)| queue.stale.load(Ordering::Relaxed))
            .sum()
    }

    /// Total times a producer waited on a full lossless queue in this session (#561).
    pub fn stalled_sends(&self) -> usize {
        self.all_queues
            .iter()
            .map(|queue| queue.stalls.load(Ordering::Relaxed))
            .sum()
    }

    /// Messages dropped or evicted on a single edge, if the edge exists.
    pub fn edge_dropped_messages(&self, from: &PortRef, to: &PortRef) -> Option<usize> {
        self.edge_queues
            .get(&(
                (from.node.clone(), from.port.clone()),
                (to.node.clone(), to.port.clone()),
            ))
            .map(|queue| queue.dropped.load(Ordering::Relaxed))
    }

    /// Times a producer waited on a single lossless edge, if the edge exists (#561).
    pub fn edge_stalled_sends(&self, from: &PortRef, to: &PortRef) -> Option<usize> {
        self.edge_queues
            .get(&(
                (from.node.clone(), from.port.clone()),
                (to.node.clone(), to.port.clone()),
            ))
            .map(|queue| queue.stalls.load(Ordering::Relaxed))
    }

    /// Snapshot of one node's supervision health state.
    pub fn node_health(&self, node_id: &str) -> Option<NodeHealthSnapshot> {
        self.node_health
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(node_id)
            .cloned()
    }

    /// String label for one node's current health state (`"running"`, `"degraded"`,
    /// `"restarting"`, `"escalated"`, or `"stopped"`).
    pub fn node_health_state_name(&self, node_id: &str) -> Option<&'static str> {
        self.node_health(node_id)
            .map(|snapshot| snapshot.state.as_str())
    }

    /// Total restart count observed for one graph node.
    pub fn node_restart_count(&self, node_id: &str) -> Option<u32> {
        self.node_health(node_id).map(|snapshot| snapshot.restarts)
    }

    /// Most recent error recorded for one graph node, if any.
    pub fn node_last_error(&self, node_id: &str) -> Option<String> {
        self.node_health(node_id)
            .and_then(|snapshot| snapshot.last_error)
    }

    /// Per-event serialized byte bound for this session's stream, derived
    /// from its configured per-message payload bound (see
    /// [`stream_event_byte_limit`]). The streaming path holds no collected
    /// outputs, so each line is bounded individually instead.
    pub fn max_stream_event_bytes(&self) -> usize {
        stream_event_byte_limit(self.options.max_message_bytes)
    }

    /// Read one terminal output without allowing stale revisions into the
    /// current session. Returns `None` once every terminal has closed, every
    /// terminal queue is drained, and no worker is still active (#684): a
    /// terminal producer finishing does not end the graph while an internal
    /// sink still has queued work, and a graph without terminal ports stays
    /// open until its workers finish or the session is cancelled.
    ///
    /// Queued events are delivered before a recorded worker failure or
    /// cancellation surfaces: a worker that emits and then fails must have
    /// its events observed first, and a failure that lands while events are
    /// still queued must not discard them. Once the queues are drained, the
    /// failure or cancellation is reported; a clean EOF needs drained queues,
    /// no active worker, and a clean bill of health.
    ///
    /// When several terminals hold events, the one with the lowest sequence
    /// number (the earliest emitted) is returned first, regardless of which
    /// terminal comes first in the plan.
    pub fn recv_output(&mut self) -> Result<Option<EventEnvelope>> {
        loop {
            // Read the epoch before any check: a terminal push or close, a
            // worker exit or a cancellation after this point makes the wait at
            // the bottom return at once instead of missing it.
            let observed = self.exits.epoch();
            self.poll_finished_workers()?;
            if let Some(event) = next_terminal_event(
                &self.terminals,
                self.context.generation,
                self.context.revision,
            )? {
                return Ok(Some(event));
            }
            self.cancellation_check()?;
            // A terminal queue closes when its producer finishes, so closed
            // terminals alone do not mean the graph is done: an internal sink
            // may still be draining its queue. Wait for every worker too.
            let mut terminals_closed = true;
            for (_, queue) in &self.terminals {
                terminals_closed &= queue.is_closed_and_empty()?;
            }
            if terminals_closed && !self.workers_active() {
                // A worker may have failed after the poll above but before
                // its queues closed (failure-at-EOF). Re-poll and drain once
                // more so a late failure surfaces as an error instead of a
                // clean EOF while an event that landed with it is still
                // delivered; any failure after this point is reported by
                // `cancel_and_join`.
                self.poll_finished_workers()?;
                if let Some(event) = next_terminal_event(
                    &self.terminals,
                    self.context.generation,
                    self.context.revision,
                )? {
                    return Ok(Some(event));
                }
                self.cancellation_check()?;
                return Ok(None);
            }
            // Workers report exit through their task handles, which the top of
            // this loop polls; the exit signal wakes this wait when one finishes.
            self.exits
                .wait_past(observed, wake_deadline(self.context.deadline));
        }
    }

    /// Request cancellation and close every queue. This does not wait for
    /// workers: a worker that is still running may keep running after this
    /// returns. Use [`GraphSession::cancel_and_join`] to wait for termination
    /// and to receive worker join errors.
    pub fn cancel(&mut self) {
        self.scope.cancel();
        for queue in &self.all_queues {
            queue.close();
        }
    }

    /// Cancel every worker, wait until all of them have stopped, and return
    /// the first worker failure recorded before or during the stop, if any.
    /// Dropping the session does not wait for workers and cannot report their
    /// join errors, so call this method when either matters.
    pub fn cancel_and_join(&mut self) -> Result<()> {
        // `TaskScope::cancel_and_join` only waits for workers; their typed
        // results stay in these handles, so a worker that failed after the
        // last `recv_output` poll (failure-at-EOF) would be lost. Drain
        // already-finished workers and the recorded first failure *before*
        // signalling cancellation: anything recorded after this point is
        // cancellation fallout from our own cancel and must not mask the
        // caller's reason for stopping (for example a closed pipe reader).
        // `Drop` cannot propagate errors; callers that need a late failure
        // must call this method instead of dropping the session.
        let mut first_error = None;
        for slot in &mut self.tasks {
            let Some(handle) = slot.as_mut() else {
                continue;
            };
            if !handle.is_finished() {
                continue;
            }
            match self.scope.try_join(handle) {
                Ok(Some(())) => *slot = None,
                Ok(None) => {}
                Err(error) => {
                    first_error.get_or_insert(error);
                    *slot = None;
                }
            }
        }
        if let Ok(recorded) = self.worker_error.lock() {
            if let Some(message) = recorded.as_ref() {
                first_error.get_or_insert_with(|| anyhow!("graph worker failed: {message}"));
            }
        }
        self.cancel();
        let _ = self.scope.cancel_and_join();
        self.external_watch.stop();
        for slot in &mut self.tasks {
            // Remaining workers were cancelled above; their results are
            // cancellation fallout and are discarded here on purpose.
            slot.take();
        }
        if let Some(error) = first_error {
            return Err(error);
        }
        Ok(())
    }

    /// Consume, stop, and reap this session before starting a new generation.
    /// Static admission errors are checked first; because this method consumes
    /// the session, an error drops the old generation. Use `try_reconfigure`
    /// when the caller needs it to remain live after a preflight rejection.
    /// This low-level path checks only topology and runtime limits: the host
    /// must run whole-plan registry, capability, data-flow, and module
    /// preflight itself, or use [`reconfigure_session`] instead.
    pub fn reconfigure(
        mut self,
        plan: GraphPlan,
        executor: Arc<dyn GraphExecutor>,
        mut options: GraphRunOptions,
    ) -> Result<Self> {
        let generation = self
            .context
            .generation
            .checked_add(1)
            .ok_or_else(|| anyhow!("graph generation exhausted"))?;
        let revision = self
            .context
            .revision
            .checked_add(1)
            .ok_or_else(|| anyhow!("graph revision exhausted"))?;
        options.generation = generation;
        options.revision = revision;
        preflight_graph_admission(&plan, &options)?;
        self.cancel_and_join()?;
        Self::start(plan, executor, options)
    }

    /// Reconfigure this session in place. A static preflight error leaves the
    /// current generation live. After admission succeeds, the current
    /// generation is cancelled and reaped before replacement activation; an
    /// activation failure after that point is not transactional. This
    /// low-level path checks only topology and runtime limits: the host must
    /// run whole-plan registry, capability, data-flow, and module preflight
    /// itself, or use [`reconfigure_session`] instead.
    pub fn try_reconfigure(
        &mut self,
        plan: GraphPlan,
        executor: Arc<dyn GraphExecutor>,
        mut options: GraphRunOptions,
    ) -> Result<()> {
        options.generation = self
            .context
            .generation
            .checked_add(1)
            .ok_or_else(|| anyhow!("graph generation exhausted"))?;
        options.revision = self
            .context
            .revision
            .checked_add(1)
            .ok_or_else(|| anyhow!("graph revision exhausted"))?;
        preflight_graph_admission(&plan, &options)?;
        self.cancel_and_join()?;
        *self = Self::start(plan, executor, options)?;
        Ok(())
    }

    /// Drain terminal outputs while polling all workers, then join every task.
    /// Use this for finite graphs; persistent producers should be kept as a
    /// `GraphSession` and consumed through `recv_output` until cancelled.
    pub fn run_to_completion(mut self) -> Result<GraphRunResult> {
        let mut outputs = Vec::new();
        let mut collected_bytes = 0usize;
        let mut first_error = None;
        let mut remaining = self.tasks.iter().filter(|task| task.is_some()).count();
        while remaining > 0 {
            // Read the epoch before checking cancellation, deadlines, terminals,
            // and worker handles so any state change after this point makes the
            // wait at the bottom return immediately instead of missing it (#556).
            let observed = self.exits.epoch();
            let mut made_progress = false;
            if self.external_cancelled.load(Ordering::Acquire) {
                self.scope.cancel();
                for queue in &self.all_queues {
                    queue.close();
                }
            }
            if self
                .context
                .deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
            {
                self.scope.cancel();
                for queue in &self.all_queues {
                    queue.close();
                }
                first_error.get_or_insert_with(|| anyhow!("graph execution deadline exceeded"));
            }
            for (_, queue) in &self.terminals {
                if let Some(event) = queue.try_recv()? {
                    // Count queue progress before rejecting stale revisions so
                    // one event per terminal drains on each pass without idle sleeps.
                    made_progress = true;
                    if event.generation == self.context.generation
                        && event.revision == self.context.revision
                    {
                        let event_bytes = event_size(&event)?;
                        if outputs.len() >= self.options.max_collected_events
                            || collected_bytes.saturating_add(event_bytes)
                                > self.options.max_collected_bytes
                        {
                            self.scope.cancel();
                            for queue in &self.all_queues {
                                queue.close();
                            }
                            let _ = self.scope.cancel_and_join();
                            bail!("graph collected output exceeded configured event or byte limit");
                        }
                        collected_bytes = collected_bytes.saturating_add(event_bytes);
                        outputs.push(event);
                    } else {
                        queue.record_stale(1);
                    }
                }
            }
            for task in &mut self.tasks {
                let Some(handle) = task.as_mut() else {
                    continue;
                };
                if !handle.is_finished() {
                    continue;
                }
                match self.scope.try_join(handle) {
                    Ok(Some(())) => {
                        made_progress = true;
                        *task = None;
                        remaining -= 1;
                    }
                    Ok(None) => {}
                    Err(error) => {
                        made_progress = true;
                        first_error.get_or_insert(error);
                        self.scope.cancel();
                        *task = None;
                        remaining -= 1;
                    }
                }
            }
            if remaining > 0 && !made_progress {
                self.exits
                    .wait_past(observed, wake_deadline(self.context.deadline));
            }
        }
        for (_, queue) in &self.terminals {
            while let Some(event) = queue.try_recv()? {
                if event.generation == self.context.generation
                    && event.revision == self.context.revision
                {
                    let event_bytes = event_size(&event)?;
                    if outputs.len() >= self.options.max_collected_events
                        || collected_bytes.saturating_add(event_bytes)
                            > self.options.max_collected_bytes
                    {
                        self.scope.cancel();
                        for queue in &self.all_queues {
                            queue.close();
                        }
                        let _ = self.scope.cancel_and_join();
                        bail!("graph collected output exceeded configured event or byte limit");
                    }
                    collected_bytes = collected_bytes.saturating_add(event_bytes);
                    outputs.push(event);
                } else {
                    queue.record_stale(1);
                }
            }
        }
        let dropped_messages = self.dropped_messages();
        let stale_messages = self.stale_messages();
        let stalled_sends = self.stalled_sends();
        if let Some(error) = first_error {
            let _ = self.scope.cancel_and_join();
            return Err(error);
        }
        if self.external_cancelled.load(Ordering::Acquire) {
            let _ = self.scope.cancel_and_join();
            bail!("graph session cancelled");
        }
        if self
            .context
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            let _ = self.scope.cancel_and_join();
            bail!("graph execution deadline exceeded");
        }
        self.scope.join_all()?;
        outputs.sort_by_key(|event| event.sequence);
        Ok(GraphRunResult {
            generation: self.context.generation,
            revision: self.context.revision,
            outputs,
            dropped_messages,
            stale_messages,
            stalled_sends,
            launched_processes: self.context.metrics.launched_processes(),
        })
    }

    fn cancellation_check(&self) -> Result<()> {
        if let Ok(error) = self.worker_error.lock() {
            if let Some(error) = error.as_ref() {
                bail!("graph worker failed: {error}");
            }
        }
        if self.external_cancelled.load(Ordering::Acquire) {
            self.scope.cancel();
            for queue in &self.all_queues {
                queue.close();
            }
        }
        if self
            .context
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            self.scope.cancel();
            for queue in &self.all_queues {
                queue.close();
            }
            bail!("graph execution deadline exceeded");
        }
        if self.cancelled.load(Ordering::Acquire) {
            bail!("graph session cancelled")
        }
        Ok(())
    }

    /// Whether any spawned worker has not yet been joined. A worker is cleared
    /// from its slot only after it has finished and its result was taken, so
    /// `false` here means every worker has exited.
    fn workers_active(&self) -> bool {
        self.tasks.iter().any(Option::is_some)
    }

    fn poll_finished_workers(&mut self) -> Result<()> {
        let mut failed = None;
        for index in 0..self.tasks.len() {
            let Some(handle) = self.tasks[index].as_mut() else {
                continue;
            };
            if !handle.is_finished() {
                continue;
            }
            match self.scope.try_join(handle) {
                Ok(Some(())) => self.tasks[index] = None,
                Ok(None) => {}
                Err(error) => {
                    failed.get_or_insert_with(|| format!("{error:#}"));
                    self.tasks[index] = None;
                }
            }
        }
        if let Some(error) = failed {
            if let Ok(mut first) = self.worker_error.lock() {
                first.get_or_insert(error);
            }
            self.scope.cancel();
            for queue in &self.all_queues {
                queue.close();
            }
        }
        Ok(())
    }
}

impl Drop for GraphSession {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn event_size(event: &EventEnvelope) -> Result<usize> {
    match event.encoded_bytes {
        Some(bytes) => Ok(bytes),
        None => payload_size(&event.payload),
    }
}

/// Next terminal event for the current generation and revision: the queued
/// head with the lowest sequence number across all terminal queues. Stale
/// events are discarded as they are reached. Returns `None` when no terminal
/// queue holds an event.
fn next_terminal_event(
    terminals: &[(PortRef, Arc<BoundedQueue>)],
    generation: u64,
    revision: u64,
) -> Result<Option<EventEnvelope>> {
    loop {
        let mut next: Option<(u64, usize)> = None;
        for (index, (_, queue)) in terminals.iter().enumerate() {
            if let Some(sequence) = queue.front_sequence()? {
                let is_earlier = match next {
                    Some((best, _)) => sequence < best,
                    None => true,
                };
                if is_earlier {
                    next = Some((sequence, index));
                }
            }
        }
        let Some((_, index)) = next else {
            return Ok(None);
        };
        // Only the consumer removes terminal events, so the head found above
        // is still there unless the queue was detached; re-scan if it is gone.
        let Some(event) = terminals[index].1.try_recv()? else {
            continue;
        };
        if event.generation == generation && event.revision == revision {
            return Ok(Some(event));
        }
        terminals[index].1.record_stale(1);
    }
}

fn initial_input_sensitivity(node: &GraphNode) -> Option<SensitivitySet> {
    let call = match &node.kind {
        GraphNodeKind::Applet { call }
        | GraphNodeKind::AppletResultEvent { call, .. }
        | GraphNodeKind::ProgramService { call } => call,
        _ => return None,
    };
    let labels = call
        .parameters
        .keys()
        .filter_map(|name| node.inputs.get(name).map(|port| port.sensitivity))
        .collect::<Vec<_>>();
    (!labels.is_empty()).then(|| SensitivitySet::from_labels(labels))
}

fn service_cancellation_failure(message: &str) -> anyhow::Error {
    crate::runtime::execution_result::ExecutionFailure::new(
        crate::runtime::execution_result::ExecutionResult::runtime_failure(
            crate::runtime::execution_result::ExecutionKind::Cancelled,
            message,
            crate::contracts::EffectCertainty::Uncertain,
        ),
    )
    .into()
}

struct JsonSizeCounter {
    bytes: usize,
}

impl std::io::Write for JsonSizeCounter {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.bytes = self
            .bytes
            .checked_add(buffer.len())
            .ok_or_else(|| std::io::Error::other("serialized JSON size overflow"))?;
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn serialized_json_size(value: &impl Serialize) -> Result<usize> {
    let mut counter = JsonSizeCounter { bytes: 0 };
    serde_json::to_writer(&mut counter, value)?;
    Ok(counter.bytes)
}

fn payload_size(payload: &PortValue) -> Result<usize> {
    match payload {
        PortValue::Bytes(bytes) => Ok(bytes.len()),
        PortValue::Value(value) => serialized_json_size(value),
    }
}

#[cfg(test)]
mod payload_size_tests {
    use super::*;
    use crate::contracts::ValueSchema;

    fn scalar_schema(kind: OutputType) -> ValueSchema {
        ValueSchema {
            min_items: None,
            scalar_only: false,
            additional_properties: None,
            min_properties: None,
            max_properties: None,
            nonempty: false,
            kind,
            nullable: false,
            items: None,
            fields: BTreeMap::new(),
            required: Vec::new(),
            enum_values: None,
            single_line: false,
            minimum: None,
            pattern: None,
        }
    }

    fn value_cases() -> Vec<Value> {
        vec![
            Value::String("é🦀\n\t\0\"\\".into()),
            Value::Integer(i64::MIN),
            Value::Bool(true),
            Value::Null,
            Value::Number(serde_json::Number::from_f64(1.25).unwrap()),
            Value::Reference("node.port".into()),
            Value::List(vec![Value::Integer(1), Value::String("line\nfeed".into())]),
            Value::Record(BTreeMap::from([
                ("escaped\"key".into(), Value::String("\\\t".into())),
                (
                    "nested".into(),
                    Value::List(vec![Value::Bool(false), Value::Null]),
                ),
            ])),
        ]
    }

    fn node_io(max_message_bytes: usize) -> (TaskScope, NodeIo, Arc<BoundedQueue>) {
        let scope = TaskScope::new(1, None).unwrap();
        let token = scope.cancellation_token();
        let queue = BoundedQueue::new(1, BufferPolicy::Lossless);
        let sink = QueueSink {
            queue: Arc::clone(&queue),
            input: Some(PortRef::new("sink", "in")),
        };
        let cancelled = token.cancellation_flag();
        let io = NodeIo {
            node: "emitter".into(),
            inputs: BTreeMap::new(),
            input_schemas: BTreeMap::new(),
            initial_inputs: BTreeMap::new(),
            input_names: Vec::new(),
            active_input_names: Vec::new(),
            input_name_cursor: 0,
            input_queue_cursors: Vec::new(),
            output_sinks: BTreeMap::from([("out".into(), vec![sink])]),
            schemas: BTreeMap::from([(
                "out".into(),
                PortSchema::events(scalar_schema(OutputType::Text)),
            )]),
            generation: 1,
            revision: 1,
            next_sequence: Arc::new(AtomicU64::new(1)),
            token,
            external_cancelled: cancelled,
            deadline: None,
            input_sensitivity: None,
            max_message_bytes,
            recording: None,
            persistent_checkpoint: None,
            effects_started: None,
            input_signal: Arc::new(ScopeSignal::default()),
        };
        (scope, io, queue)
    }

    #[test]
    fn counted_json_sizes_match_full_serde_json_bytes() {
        for value in value_cases() {
            let expected_bytes = serde_json::to_vec(&value).unwrap();
            assert_eq!(serialized_json_size(&value).unwrap(), expected_bytes.len());
            assert_eq!(
                payload_size(&PortValue::Value(value)).unwrap(),
                expected_bytes.len()
            );
        }
    }

    #[test]
    fn emitted_size_is_recorded_once_and_reused_at_collection() {
        let value = Value::String("é🦀\n\t\0\"\\".into());
        let exact_size = serde_json::to_vec(&value).unwrap().len();
        let (_scope, mut io, queue) = node_io(exact_size);
        io.emit("out", PortValue::Value(value)).unwrap();
        let event = queue.try_recv().unwrap().unwrap();
        assert_eq!(event.encoded_bytes, Some(exact_size));
        assert_eq!(event_size(&event).unwrap(), exact_size);
        // A recorded size is used as-is, so collection does not serialize again.
        let recorded = EventEnvelope {
            encoded_bytes: Some(7),
            ..event
        };
        assert_eq!(event_size(&recorded).unwrap(), 7);
    }

    #[test]
    fn byte_payload_size_remains_raw_byte_length() {
        let bytes = vec![0, 255, 10, b'"', b'\\'];
        assert_eq!(
            payload_size(&PortValue::Bytes(bytes.clone())).unwrap(),
            bytes.len()
        );
    }

    #[test]
    fn emit_preserves_exact_size_boundaries_and_validation_order() {
        let value = Value::String("é🦀\n\t\0\"\\".into());
        let exact_size = serde_json::to_vec(&value).unwrap().len();

        let (_scope, mut at_limit, queue) = node_io(exact_size);
        let sequence = Arc::clone(&at_limit.next_sequence);
        let report = at_limit
            .emit("out", PortValue::Value(value.clone()))
            .unwrap();
        assert_eq!(report.delivered, 1);
        assert_eq!(sequence.load(Ordering::Relaxed), 2);
        assert_eq!(
            queue.try_recv().unwrap().unwrap().payload,
            PortValue::Value(value.clone())
        );

        let (_scope, mut below_limit, queue) = node_io(exact_size - 1);
        let sequence = Arc::clone(&below_limit.next_sequence);
        let error = below_limit
            .emit("out", PortValue::Value(value))
            .unwrap_err()
            .to_string();
        assert!(error.contains(&format!("graph message limit of {} bytes", exact_size - 1)));
        assert_eq!(sequence.load(Ordering::Relaxed), 1);
        assert!(queue.try_recv().unwrap().is_none());

        let (_scope, mut invalid_type, queue) = node_io(0);
        let sequence = Arc::clone(&invalid_type.next_sequence);
        let error = invalid_type
            .emit("out", PortValue::Value(Value::Integer(1)))
            .unwrap_err()
            .to_string();
        assert!(error.contains("payload for emitter.out"));
        assert_eq!(sequence.load(Ordering::Relaxed), 1);
        assert!(queue.try_recv().unwrap().is_none());
    }

    #[test]
    fn json_size_counter_rejects_usize_overflow() {
        let mut counter = JsonSizeCounter { bytes: usize::MAX };
        assert!(std::io::Write::write(&mut counter, &[0]).is_err());
        assert_eq!(counter.bytes, usize::MAX);
    }

    #[test]
    fn streamed_graph_event_line_json_matches_dom_encoding_and_enforces_limit() {
        let mut payloads: Vec<PortValue> =
            value_cases().into_iter().map(PortValue::Value).collect();
        payloads.push(PortValue::Bytes(vec![0, 1, 127, 255, b'"', b'\\']));
        for (index, payload) in payloads.into_iter().enumerate() {
            let event = EventEnvelope {
                port: PortRef::new("source", "out"),
                input: None,
                generation: 2,
                revision: 5,
                sequence: index as u64 + 1,
                sensitivity: SensitivitySet::from_labels([
                    Sensitivity::Internal,
                    Sensitivity::Confidential,
                ]),
                remote: None,
                payload,
                encoded_bytes: None,
            };
            let expected = serde_json::to_string(&graph_event_line("demo", 2, 5, &event)).unwrap();
            let actual = graph_event_line_json("demo", 2, 5, &event, expected.len()).unwrap();
            assert_eq!(actual, expected, "event {index}");
            let error = graph_event_line_json("demo", 2, 5, &event, expected.len() - 1)
                .unwrap_err()
                .to_string();
            assert!(error.contains("source.out"), "{error}");
            assert!(error.contains("exceeds stream limit"), "{error}");
        }
    }
}

fn next_sequence(sequence: &AtomicU64) -> Result<u64> {
    loop {
        let current = sequence.load(Ordering::Relaxed);
        let next = current
            .checked_add(1)
            .ok_or_else(|| anyhow!("graph event sequence exhausted"))?;
        if sequence
            .compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            return Ok(current);
        }
    }
}

/// Values one node activation needs for every event it handles: the call's
/// manifest, its static input/output sensitivity labels, and the canonical
/// working directory (filled lazily only for pooled worker backends). Each
/// field is filled on first use, so a resolution error still surfaces at the
/// same event as before (#563).
#[derive(Default)]
struct ActivationCache<'a> {
    manifest: Option<&'a Manifest>,
    working_directory: Option<PathBuf>,
    static_sensitivities: Option<(SensitivitySet, SensitivitySet)>,
}

/// Default backend-neutral executor for applet, timer, listener, and native
/// stream nodes. Renderer nodes are supplied by desktop/remote adapters.
pub struct RuntimeGraphExecutor {
    registry: Registry,
    options: RunOptions,
    module_session: Option<Arc<crate::modules::ProgramModuleSession>>,
    stdin_source: Option<Arc<dyn GraphStdinSource>>,
    resolver_helper: Option<PathBuf>,
}

impl RuntimeGraphExecutor {
    pub fn new(registry: Registry, options: RunOptions) -> Self {
        Self {
            registry,
            options,
            module_session: None,
            stdin_source: None,
            resolver_helper: None,
        }
    }

    pub fn with_module_session(
        registry: Registry,
        options: RunOptions,
        module_session: Arc<crate::modules::ProgramModuleSession>,
    ) -> Self {
        Self {
            registry,
            options,
            module_session: Some(module_session),
            stdin_source: None,
            resolver_helper: None,
        }
    }

    pub fn with_stdin_source(mut self, source: Arc<dyn GraphStdinSource>) -> Self {
        self.stdin_source = Some(source);
        self
    }

    /// Select the executable used for cancellation-supervised DNS helper
    /// processes. Embedders normally rely on the current executable; this is
    /// useful when a graph executor is hosted by a test runner or wrapper.
    pub fn with_resolver_helper(mut self, executable: impl Into<PathBuf>) -> Self {
        self.resolver_helper = Some(executable.into());
        self
    }

    fn run_applet(
        &self,
        node: &GraphNode,
        call: &Invocation,
        io: &mut NodeIo,
        context: &GraphContext,
    ) -> Result<()> {
        let mut parameters = call.parameters.clone();
        let mut stdin = Vec::new();
        let mut streams = Vec::new();
        for (name, schema) in &node.inputs {
            if !io.has_input(name) || parameters.contains_key(name) {
                continue;
            }
            match schema.delivery {
                PortDelivery::Single => {
                    if let Some(event) = io.recv(name)? {
                        apply_input(&mut parameters, &mut stdin, name, schema, event.payload)?;
                    } else if schema.required {
                        bail!(
                            "required graph input {}.{} closed without a value",
                            node.id,
                            name
                        );
                    }
                }
                PortDelivery::Records | PortDelivery::Events => streams.push(name.clone()),
            }
        }
        if streams.is_empty() {
            let mut activation = ActivationCache::default();
            let (input_sensitivities, invocation_sensitivities) =
                self.invocation_sensitivity_sets(node, call, io, &mut activation)?;
            self.authorize_remote_input(call, &input_sensitivities, &mut activation)?;
            io.mark_effects_started()?;
            let options = self.invocation_options(context)?;
            let result = account_invocation_processes(
                invoke_for_graph(
                    &self.registry,
                    &call.operation,
                    parameters,
                    stdin,
                    GraphInvocationContext {
                        options: &options,
                        cancelled: io.cancellation_flag(),
                        module_session: self.module_session.as_ref(),
                        sensitivities: invocation_sensitivities,
                    },
                ),
                &context.metrics,
            )?;
            emit_applet_result(node, &result, io, &self.registry)?;
            return Ok(());
        }
        let mut emitted = BTreeMap::<String, usize>::new();
        let mut received = 0usize;
        let mut activation = ActivationCache::default();
        let mut options = self.options.clone();
        io.use_explicit_persistent_commits();
        loop {
            let Some(event) = io.recv_any()? else {
                break;
            };
            let input = event
                .input
                .as_ref()
                .map(|reference| reference.port.as_str())
                .ok_or_else(|| anyhow!("graph input message has no destination port"))?;
            if !streams.iter().any(|name| name == input) {
                continue;
            }
            let has_checkpoint = io.has_persistent_checkpoint();
            if has_checkpoint
                && event
                    .remote
                    .as_ref()
                    .and_then(|r| r.cursor.as_deref())
                    .is_some_and(|cursor| io.should_skip_persistent_cursor(cursor))
            {
                received = received.saturating_add(1);
                continue;
            }
            let event_cursor = if has_checkpoint {
                event.remote.as_ref().and_then(|r| r.cursor.clone())
            } else {
                None
            };
            let schema = node.inputs.get(input).expect("stream input declared");
            apply_input(&mut parameters, &mut stdin, input, schema, event.payload)?;
            received = received.saturating_add(1);
            let (input_sensitivities, invocation_sensitivities) =
                self.invocation_sensitivity_sets(node, call, io, &mut activation)?;
            self.authorize_remote_input(call, &input_sensitivities, &mut activation)?;
            io.mark_effects_started()?;
            refresh_invocation_deadline(&mut options, context.deadline)?;
            let result = account_invocation_processes(
                invoke_for_graph(
                    &self.registry,
                    &call.operation,
                    parameters.clone(),
                    std::mem::take(&mut stdin),
                    GraphInvocationContext {
                        options: &options,
                        cancelled: io.cancellation_flag(),
                        module_session: self.module_session.as_ref(),
                        sensitivities: invocation_sensitivities,
                    },
                ),
                &context.metrics,
            )?;
            emit_applet_result_counted_with_manifest(
                node,
                &result,
                io,
                &mut emitted,
                &self.registry,
                activation.manifest,
            )?;
            if has_checkpoint {
                let seq = io.next_local_persistent_sequence();
                io.commit_persistent_event(seq, event_cursor)?;
            }
        }
        if received == 0 && streams.iter().any(|name| node.inputs[name].required) {
            bail!(
                "required graph stream input on node {:?} closed without a value",
                node.id
            );
        }
        Ok(())
    }

    fn run_program_service(
        &self,
        node: &GraphNode,
        call: &Invocation,
        io: &mut NodeIo,
        context: &GraphContext,
    ) -> Result<()> {
        let manifest = self.registry.resolve_call(call)?;
        let session = self.module_session.as_ref().ok_or_else(|| {
            anyhow!(
                "graph program service node {:?} requires a preloaded program module session",
                node.id
            )
        })?;
        let loaded = session
            .get_for_manifest(&self.registry, manifest)
            .cloned()
            .ok_or_else(|| {
                anyhow!(
                    "program module source for graph service {:?} was not preloaded before graph actors started",
                    manifest.name
                )
            })?;
        if !loaded.is_program_service() {
            bail!(
                "graph node {:?} resolves to a finite program module, not a persistent service",
                node.id
            );
        }
        let service_registry = session
            .registry_for(&self.registry, manifest)
            .cloned()
            .ok_or_else(|| {
                anyhow!(
                    "program module registry scope for graph service {:?} was not preloaded",
                    manifest.name
                )
            })?;
        if !node.outputs.is_empty() || node.events.len() != 1 {
            bail!(
                "graph program service node {:?} must expose exactly one event and no finite outputs",
                node.id
            );
        }
        let event_port = node
            .events
            .keys()
            .next()
            .expect("the service event count was checked above")
            .clone();
        let mut parameters = call.parameters.clone();
        for (name, schema) in &node.inputs {
            if !io.has_input(name) {
                if schema.required && !parameters.contains_key(name) {
                    bail!("required graph input {}.{} was not supplied", node.id, name);
                }
                continue;
            }
            match io.recv(name)? {
                Some(event) => match event.payload {
                    PortValue::Value(value) => {
                        parameters.insert(name.clone(), value);
                    }
                    PortValue::Bytes(_) => {
                        bail!(
                            "program service startup input {}.{} must be a typed value",
                            node.id,
                            name
                        )
                    }
                },
                None if schema.required => {
                    bail!(
                        "required graph input {}.{} closed without a value",
                        node.id,
                        name
                    )
                }
                None => {}
            }
        }

        let mut activation = ActivationCache::default();
        let (input_sensitivities, invocation_sensitivities) =
            self.invocation_sensitivity_sets(node, call, io, &mut activation)?;
        self.authorize_remote_input(call, &input_sensitivities, &mut activation)?;
        let mut options = self.invocation_options(context)?;
        options.inputs = parameters;
        let output_status = manifest.success_status().unwrap_or(0);
        let outcome = manifest.outcome_for(output_status);
        let metrics = Arc::clone(&context.metrics);
        let process_observer: runtime::ProcessObserver =
            Arc::new(move |count| metrics.add_processes(count));
        let cancelled = io.cancellation_flag();
        let cancel_wake = io.token.cancellation_wake();
        let deadline = context.deadline;
        io.use_explicit_persistent_commits();
        crate::runtime::run_program_module_service(
            &loaded,
            &service_registry,
            &options,
            crate::runtime::ProgramServiceContext {
                cancelled: Arc::clone(&cancelled),
                cancel_wake,
                deadline,
                module_session: Arc::clone(session),
                additional_sensitivity: invocation_sensitivities,
                process_observer,
            },
            |bytes, run_cancelled, run_deadline| {
                if run_cancelled.load(Ordering::Acquire) {
                    return Err(service_cancellation_failure(
                        "graph-owned program service cancelled before event emission",
                    ));
                }
                if run_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                    bail!("graph execution deadline exceeded before service event emission");
                }
                let decoded = manifest
                    .decode_output(bytes, output_status)
                    .map_err(|error| {
                        crate::runtime::execution_result::contract_decode_failure(
                            &error,
                            outcome.clone(),
                            Some(bytes.to_vec()),
                            None,
                            Vec::new(),
                        )
                    })?;
                let payload = match decoded {
                    crate::contracts::AppletOutput::Value(value) => PortValue::Value(value),
                    crate::contracts::AppletOutput::Bytes(_) => {
                        let error = anyhow!(
                            "program service {:?} decoded output as raw bytes; its event port requires a typed value",
                            manifest.name
                        );
                        return Err(crate::runtime::execution_result::contract_decode_failure(
                            &error,
                            outcome.clone(),
                            Some(bytes.to_vec()),
                            None,
                            Vec::new(),
                        )
                        .into());
                    }
                };
                if io.has_persistent_checkpoint() {
                    let seq = io.next_local_persistent_sequence();
                    io.commit_persistent_event(seq, None)?;
                }
                if let Err(error) = io.emit(&event_port, payload) {
                    if run_cancelled.load(Ordering::Acquire)
                        && run_deadline.is_none_or(|deadline| Instant::now() < deadline)
                    {
                        return Err(service_cancellation_failure(
                            "graph-owned program service cancelled while emitting an event",
                        ));
                    }
                    return Err(error).context(format!(
                        "emitting program service event {}.{}",
                        node.id, event_port
                    ));
                }
                Ok(())
            },
        )?;
        Ok(())
    }

    /// The call's manifest, resolved once per activation.
    fn activation_manifest<'a>(
        &'a self,
        call: &Invocation,
        cache: &mut ActivationCache<'a>,
    ) -> Result<&'a Manifest> {
        if let Some(manifest) = cache.manifest {
            return Ok(manifest);
        }
        let manifest = self.registry.resolve_call(call)?;
        cache.manifest = Some(manifest);
        Ok(manifest)
    }

    /// The canonical working directory, canonicalized once per activation.
    fn activation_working_directory<'c, 'a>(
        &self,
        cache: &'c mut ActivationCache<'a>,
    ) -> Result<&'c Path> {
        if cache.working_directory.is_none() {
            cache.working_directory = Some(std::fs::canonicalize(&self.options.working_directory)?);
        }
        cache
            .working_directory
            .as_deref()
            .ok_or_else(|| anyhow!("canonical working directory was not cached"))
    }

    /// Static sensitivity labels derived from `call.parameters`,
    /// `node.outputs`, `node.events`, and `manifest` port declarations,
    /// computed once per activation (#563).
    fn activation_static_sensitivities<'c, 'a>(
        node: &GraphNode,
        call: &Invocation,
        manifest: &Manifest,
        cache: &'c mut ActivationCache<'a>,
    ) -> &'c (SensitivitySet, SensitivitySet) {
        cache.static_sensitivities.get_or_insert_with(|| {
            let ports = manifest
                .execution_contract()
                .and_then(|contract| contract.ports.as_ref());
            let mut input = SensitivitySet::empty();
            // Include literal parameters even for older applet contracts that do
            // not declare graph ports. Such values remain Unknown until labeled.
            for name in call.parameters.keys() {
                let sensitivity = node
                    .inputs
                    .get(name)
                    .map(|port| port.sensitivity)
                    .or_else(|| {
                        ports
                            .and_then(|ports| ports.inputs.get(name))
                            .map(|port| port.sensitivity)
                    })
                    .unwrap_or(Sensitivity::Unknown);
                input.insert(sensitivity);
            }
            let mut output = SensitivitySet::empty();
            for port in node.outputs.values().chain(node.events.values()) {
                output.insert(port.sensitivity);
            }
            if let Some(outputs) = ports.map(|ports| &ports.outputs) {
                for port in outputs.values() {
                    output.insert(port.sensitivity);
                }
            }
            (input, output)
        })
    }

    fn invocation_sensitivity_sets<'a>(
        &'a self,
        node: &GraphNode,
        call: &Invocation,
        io: &mut NodeIo,
        cache: &mut ActivationCache<'a>,
    ) -> Result<(SensitivitySet, SensitivitySet)> {
        let manifest = self.activation_manifest(call, cache)?;
        let mut sensitivities = io
            .input_sensitivity()
            .cloned()
            .unwrap_or_else(SensitivitySet::empty);

        // Only a pooled JSON-lines worker can retain process-local state from
        // an earlier runtime or graph session. Skip canonicalizing the working
        // directory and querying worker history for in-process, command,
        // program-module, and remote backends (#563).
        if manifest.execution_backend() == crate::contracts::AppletBackend::JsonLinesWorker {
            let cwd = self.activation_working_directory(cache)?;
            let worker_history = crate::runtime::worker_sensitivity_history_for_call(
                call,
                manifest,
                &self.registry,
                cwd,
            )?;
            sensitivities.extend(&worker_history);
        }

        let (static_input, static_output) =
            Self::activation_static_sensitivities(node, call, manifest, cache);
        sensitivities.extend(static_input);
        if crate::security::applet_has_declared_secret_environment(&self.registry, &manifest.name) {
            sensitivities.insert(Sensitivity::Secret);
        }
        if sensitivities.is_empty() {
            sensitivities.insert(Sensitivity::Unknown);
        }
        let input_sensitivities = sensitivities;
        let mut invocation_sensitivities = input_sensitivities.clone();
        invocation_sensitivities.extend(static_output);
        io.include_sensitivity_provenance(&input_sensitivities);
        Ok((input_sensitivities, invocation_sensitivities))
    }

    fn authorize_remote_input<'a>(
        &'a self,
        call: &Invocation,
        sensitivities: &SensitivitySet,
        cache: &mut ActivationCache<'a>,
    ) -> Result<()> {
        let manifest = self.activation_manifest(call, cache)?;
        let Some(remote) = manifest
            .execution_contract()
            .and_then(|contract| contract.remote.as_ref())
        else {
            return Ok(());
        };
        // A configured Bearer [REDACTED] is secret data sent to this
        // origin alongside the invocation input.
        let mut sensitivities = sensitivities.clone();
        if remote.auth.is_some() {
            sensitivities.insert(Sensitivity::Secret);
        }
        crate::security::authorize_data_flow_set(
            &self.registry,
            &manifest.name,
            &remote.endpoint,
            &sensitivities,
        )
        .map_err(|error| {
            anyhow!(
                "runtime data flow into remote applet {:?} was denied: {error}",
                manifest.name
            )
        })?;
        Ok(())
    }

    fn invocation_options(&self, context: &GraphContext) -> Result<RunOptions> {
        let mut options = self.options.clone();
        refresh_invocation_deadline(&mut options, context.deadline)?;
        Ok(options)
    }

    fn run_stream(
        &self,
        node: &GraphNode,
        source: &str,
        io: &mut NodeIo,
        context: &GraphContext,
        emit_status: bool,
    ) -> Result<()> {
        let stream = crate::stream::parse(source).context("parsing graph native stream")?;
        crate::stream::validate(&stream, &self.registry)?;
        // A native stream is one graph node but may invoke several applets.
        // Preserve every declared stage label in graph events emitted from
        // the stream, including applet-scoped secret environment inputs.
        // Share the canonical working directory across stages while keeping
        // each stage's manifest and static sensitivities scoped to its call.
        let mut sensitivity_floor = SensitivitySet::empty();
        let mut working_directory = None;
        for call in node.invocations() {
            let mut stage_cache = ActivationCache {
                working_directory: working_directory.take(),
                ..ActivationCache::default()
            };
            let (_, sensitivities) =
                self.invocation_sensitivity_sets(node, call, io, &mut stage_cache)?;
            working_directory = stage_cache.working_directory;
            sensitivity_floor.extend(&sensitivities);
            io.include_sensitivity_provenance(&sensitivities);
        }
        let final_call = stream
            .pipeline
            .steps
            .last()
            .and_then(|step| match &step.kind {
                StepKind::Invoke { call, .. } => Some(call),
                _ => None,
            })
            .ok_or_else(|| anyhow!("validated graph stream has no final applet"))?;
        let output_schema = self
            .registry
            .resolve_call(final_call)?
            .execution_contract()
            .and_then(|contract| contract.output.clone());
        let (sink_port, sink_schema, expected_delivery, raw_listener_records) = match &node.kind {
            GraphNodeKind::Listener {
                source: ListenSource::Applet(_),
                binding,
            } => (
                binding.as_str(),
                node.events.get(binding).ok_or_else(|| {
                    anyhow!("graph listener {:?} has no line event port", node.id)
                })?,
                PortDelivery::Events,
                true,
            ),
            _ => (
                "stdout",
                node.outputs
                    .get("stdout")
                    .ok_or_else(|| anyhow!("graph stream node {:?} has no stdout port", node.id))?,
                PortDelivery::Records,
                false,
            ),
        };
        let expected_schema = output_schema
            .as_ref()
            .map(super::plan::value_schema_from_output);
        if sink_schema.delivery != expected_delivery
            || (raw_listener_records && sink_schema.schema.kind != OutputType::Bytes)
            || (!raw_listener_records
                && (expected_schema
                    .as_ref()
                    .is_some_and(|schema| &sink_schema.schema != schema)
                    || (expected_schema.is_none() && sink_schema.schema.kind != OutputType::Bytes)))
        {
            bail!(
                "graph stream node {:?} stdout port does not match its final applet output contract",
                node.id
            );
        }
        let cancelled = io.cancellation_flag();
        let mut stream_context = runtime::StreamExecutionContext::new(Arc::clone(&cancelled))
            .with_deadline(context.deadline)
            .with_sensitivity_floor(sensitivity_floor);
        if let Some(module_session) = &self.module_session {
            stream_context = stream_context.with_module_session(Arc::clone(module_session));
        }
        let options = self.invocation_options(context)?;
        let metrics = Arc::clone(&context.metrics);
        let process_observer: runtime::ProcessObserver =
            Arc::new(move |count| metrics.add_processes(count));
        io.use_explicit_persistent_commits();
        let mut record_sequence: u64 = 0;
        runtime::run_stream_with_context_and_process_observer(
            &stream,
            &self.registry,
            &options,
            self.options.max_output_bytes,
            stream_context,
            Some(process_observer),
            |record, run_cancelled, deadline| {
                if run_cancelled.load(Ordering::Acquire) {
                    bail!("graph stream cancelled");
                }
                if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                    bail!("graph execution deadline exceeded");
                }
                record_sequence = record_sequence.saturating_add(1);
                if io.should_skip_persistent_sequence(record_sequence) {
                    return Ok(());
                }
                let payload = if raw_listener_records {
                    PortValue::Bytes(record.to_vec())
                } else {
                    match output_schema.as_ref() {
                        Some(schema) => match schema.decode(record)? {
                            crate::contracts::AppletOutput::Bytes(bytes) => PortValue::Bytes(bytes),
                            crate::contracts::AppletOutput::Value(value) => PortValue::Value(value),
                        },
                        None => PortValue::Bytes(record.to_vec()),
                    }
                };
                if io.has_persistent_checkpoint() {
                    io.commit_persistent_event(record_sequence, None)?;
                }
                io.emit(sink_port, payload)?;
                Ok(())
            },
        )?;
        if emit_status && node.outputs.contains_key("status") {
            io.emit("status", PortValue::Value(Value::Integer(0)))?;
        }
        Ok(())
    }

    fn run_stdin_listener(
        &self,
        node: &GraphNode,
        binding: &str,
        io: &mut NodeIo,
        context: &GraphContext,
    ) -> Result<()> {
        let source = self
            .stdin_source
            .as_ref()
            .ok_or_else(|| anyhow!("graph stdin listener has no injected GraphStdinSource"))?;
        if !node.events.contains_key(binding) {
            bail!("stdin listener {:?} has no event port {binding:?}", node.id);
        }
        let cancelled = io.cancellation_flag();
        io.use_explicit_persistent_commits();
        loop {
            if context
                .deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
            {
                bail!("graph execution deadline exceeded");
            }
            if io.is_cancelled() {
                return Ok(());
            }
            let record = match source.next_record(&cancelled, context.deadline) {
                Ok(record) => record,
                Err(_) if io.is_cancelled() => return Ok(()),
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("reading stdin source for graph node {:?}", node.id)
                    });
                }
            };
            let Some(record) = record else { return Ok(()) };
            if io.has_persistent_checkpoint() {
                let seq = io.next_local_persistent_sequence();
                io.commit_persistent_event(seq, None)?;
            }
            io.emit(binding, PortValue::Bytes(record))?;
        }
    }

    #[cfg(feature = "remote")]
    fn run_remote_listener(
        &self,
        node: &GraphNode,
        call: &Invocation,
        io: &mut NodeIo,
        context: &GraphContext,
    ) -> Result<()> {
        use crate::contracts::{AppletBackend, RemoteAuthSource};
        use crate::remote::RemoteClient;

        if context
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            bail!("graph execution deadline exceeded");
        }
        if io.is_cancelled() {
            return Ok(());
        }
        if !call.parameters.is_empty() {
            bail!(
                "remote event listener {:?} cannot pass applet parameters through the GET event protocol",
                node.id
            );
        }
        let manifest = self.registry.resolve_call(call)?;
        let contract = manifest
            .execution_contract()
            .context("remote event listener requires an execution contract")?;
        if contract.backend != AppletBackend::Remote {
            bail!("listener source {:?} is not remote", manifest.name);
        }
        let endpoint = contract
            .remote
            .as_ref()
            .context("remote event listener requires endpoint configuration")?;
        crate::capabilities::authorize_network_endpoint(
            &self.registry,
            &manifest.name,
            &endpoint.endpoint,
        )?;
        if let Some(RemoteAuthSource::BearerEnv { name }) = endpoint.auth.as_ref() {
            crate::capabilities::authorize_environment_variable(
                &self.registry,
                &manifest.name,
                name,
            )?;
        }
        if endpoint.auth.is_some() {
            let credential_sensitivity = SensitivitySet::from_label(Sensitivity::Secret);
            crate::security::authorize_data_flow_set(
                &self.registry,
                &manifest.name,
                &endpoint.endpoint,
                &credential_sensitivity,
            )
            .map_err(|error| {
                anyhow!(
                    "runtime authentication data flow into remote listener {:?} was denied: {error}",
                    node.id
                )
            })?;
        }

        let options = self.invocation_options(context)?;
        let cwd = std::fs::canonicalize(&options.working_directory)?;
        let credential_base = manifest
            .origin()
            .and_then(std::path::Path::parent)
            .unwrap_or(&cwd)
            .to_path_buf();
        let mut config = endpoint.clone();
        if let Some(timeout) = options.total_timeout {
            let remaining_ms = timeout.as_millis().clamp(1, u128::from(u64::MAX)) as u64;
            config.timeout_ms = config.timeout_ms.min(remaining_ms);
        }
        let cancelled = io.cancellation_flag();
        let metrics = Arc::clone(&context.metrics);
        let process_observer: runtime::ProcessObserver =
            Arc::new(move |count| metrics.add_processes(count));
        let resolver_helper = match &self.resolver_helper {
            Some(path) => path.clone(),
            None => std::env::current_exe()?,
        };
        let explicit_grant =
            runtime::scope_remote_fixture_loopback(&self.registry, &manifest.name, &mut config);
        let client = RemoteClient::new_with_credential_base(config, credential_base)?
            .with_secret_redactor(crate::security::secret_redactor(&self.registry))
            .with_resolver_helper(resolver_helper)
            .with_process_observer(process_observer)
            .with_ssrf_grant(explicit_grant);
        if let Some(path) = client.descriptor_cache_path() {
            crate::capabilities::authorize_applet_host_path(
                &self.registry,
                &manifest.name,
                &path,
                crate::capabilities::HostAccess::Read,
                &cwd,
            )?;
        }
        if let Some(path) = client.bearer_file_path() {
            crate::capabilities::authorize_applet_host_path(
                &self.registry,
                &manifest.name,
                &path,
                crate::capabilities::HostAccess::Read,
                &cwd,
            )?;
        }
        let descriptor = match client.load_configured_descriptor_cache()? {
            Some(descriptor) => {
                client.use_cached_descriptor(descriptor.clone())?;
                descriptor
            }
            None if endpoint.allow_discovery => {
                if context
                    .deadline
                    .is_some_and(|deadline| Instant::now() >= deadline)
                {
                    bail!("graph execution deadline exceeded");
                }
                if io.is_cancelled() {
                    return Ok(());
                }
                client.discover_cancellable(&cancelled)?
            }
            None => bail!(
                "remote event listener {:?} needs a pinned descriptor cache or allow_discovery:true",
                manifest.name
            ),
        };
        client.check_compatible(&manifest.name, contract)?;
        for name in node.events.keys() {
            if !descriptor.events.iter().any(|event| &event.port == name) {
                bail!(
                    "remote descriptor for {:?} does not expose declared event port {name:?}",
                    manifest.name
                );
            }
        }

        let ports = node.events.keys().cloned().collect::<Vec<_>>();
        if ports.is_empty() {
            bail!("remote listener {:?} has no event ports", node.id);
        }
        if context
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            bail!("graph execution deadline exceeded");
        }
        if io.is_cancelled() {
            return Ok(());
        }
        let port_count = ports.len();
        let (sender, receiver) = RemoteListenerChannel::new(port_count);
        let reader_cancelled = Arc::new(AtomicBool::new(false));
        let mut scope = TaskScope::new_with_cancellation(
            port_count,
            context.deadline,
            Arc::clone(&reader_cancelled),
        )?;
        let parent_wake = Arc::clone(&receiver.channel);
        io.token
            .on_cancel(Arc::new(move || parent_wake.wake_waiters()));
        let scope_wake = Arc::clone(&receiver.channel);
        scope
            .cancellation_token()
            .on_cancel(Arc::new(move || scope_wake.wake_waiters()));
        let resume_cursor = io
            .persistent_resume_state()
            .and_then(|state| state.last_cursor.clone());
        let resumable_port_count = ports
            .iter()
            .filter(|name| {
                descriptor
                    .events
                    .iter()
                    .any(|event| event.port == **name && event.resumable)
            })
            .count();
        for port in ports {
            let client = client.clone();
            let descriptor = descriptor.clone();
            let sender = sender.clone();
            let cancelled = Arc::clone(&reader_cancelled);
            let deadline = context.deadline;
            let port_resume_cursor = resume_cursor.clone().filter(|_| resumable_port_count == 1);
            scope.spawn(move |_| {
                let result = pump_remote_event_port(
                    &client,
                    &descriptor,
                    &port,
                    port_resume_cursor.as_deref(),
                    &sender,
                    &cancelled,
                    deadline,
                );
                let error = result.as_ref().err().map(|error| format!("{error:#}"));
                let _ = send_remote_listener_message(
                    &sender,
                    RemoteListenerMessage::Finished {
                        port: port.clone(),
                        error,
                    },
                    &cancelled,
                    deadline,
                );
                result
            })?;
        }
        drop(sender);

        let mut finished = 0usize;
        io.use_explicit_persistent_commits();
        while finished < port_count {
            if context
                .deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
            {
                bail!("graph execution deadline exceeded");
            }
            if io.is_cancelled() {
                scope.cancel_and_join()?;
                return Ok(());
            }
            match receiver.recv(&io.token, context.deadline)? {
                RemoteListenerRecv::Message(RemoteListenerMessage::Event { port, event }) => {
                    if io.has_persistent_checkpoint()
                        && event
                            .cursor
                            .as_deref()
                            .is_some_and(|cursor| io.should_skip_persistent_cursor(cursor))
                    {
                        continue;
                    }
                    if io.has_persistent_checkpoint() {
                        let seq = io.next_local_persistent_sequence();
                        io.commit_persistent_event(seq, event.cursor.clone())?;
                    }
                    let payload = PortValue::Value(crate::structured::from_json(event.data));
                    io.emit_remote_event(
                        &port,
                        payload,
                        RemoteEventMetadata {
                            event: event.event,
                            cursor: event.cursor,
                            duplicate_cursor: event.duplicate_cursor,
                        },
                    )?;
                }
                RemoteListenerRecv::Message(RemoteListenerMessage::Finished { port, error }) => {
                    finished += 1;
                    if let Some(error) = error {
                        if !io.is_cancelled() {
                            bail!("remote event port {port:?} failed: {error}");
                        }
                    }
                }
                RemoteListenerRecv::Disconnected => {
                    bail!("remote event readers stopped before reporting completion");
                }
                RemoteListenerRecv::Wake => {}
            }
        }
        drop(receiver);
        scope.join_all()?;
        Ok(())
    }

    #[cfg(not(feature = "remote"))]
    fn run_remote_listener(
        &self,
        node: &GraphNode,
        call: &Invocation,
        _io: &mut NodeIo,
        _context: &GraphContext,
    ) -> Result<()> {
        let _ = call;
        bail!(
            "remote event listener {:?} needs a remote backend, and this build has none; use the full build",
            node.id
        )
    }
}

#[cfg(feature = "remote")]
enum RemoteListenerMessage {
    Event {
        port: String,
        event: crate::remote::RemoteStreamEvent,
    },
    Finished {
        port: String,
        error: Option<String>,
    },
}

#[cfg(feature = "remote")]
struct RemoteListenerState {
    items: VecDeque<RemoteListenerMessage>,
    senders: usize,
    receiver_dropped: bool,
}

#[cfg(feature = "remote")]
struct RemoteListenerChannel {
    capacity: usize,
    state: Mutex<RemoteListenerState>,
    changed: Condvar,
}

#[cfg(feature = "remote")]
impl RemoteListenerChannel {
    fn new(capacity: usize) -> (RemoteListenerSender, RemoteListenerReceiver) {
        let channel = Arc::new(Self {
            capacity: capacity.max(1),
            state: Mutex::new(RemoteListenerState {
                items: VecDeque::new(),
                senders: 1,
                receiver_dropped: false,
            }),
            changed: Condvar::new(),
        });
        (
            RemoteListenerSender {
                channel: Arc::clone(&channel),
            },
            RemoteListenerReceiver { channel },
        )
    }

    fn wake_waiters(&self) {
        let _guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.changed.notify_all();
    }
}

#[cfg(feature = "remote")]
struct RemoteListenerSender {
    channel: Arc<RemoteListenerChannel>,
}

#[cfg(feature = "remote")]
impl Clone for RemoteListenerSender {
    fn clone(&self) -> Self {
        let mut state = self.channel.state.lock().unwrap_or_else(|e| e.into_inner());
        state.senders = state.senders.saturating_add(1);
        drop(state);
        Self {
            channel: Arc::clone(&self.channel),
        }
    }
}

#[cfg(feature = "remote")]
impl Drop for RemoteListenerSender {
    fn drop(&mut self) {
        let mut state = self.channel.state.lock().unwrap_or_else(|e| e.into_inner());
        state.senders = state.senders.saturating_sub(1);
        if state.senders == 0 {
            self.channel.changed.notify_all();
        }
    }
}

#[cfg(feature = "remote")]
enum RemoteListenerRecv {
    Message(RemoteListenerMessage),
    Disconnected,
    Wake,
}

#[cfg(feature = "remote")]
struct RemoteListenerReceiver {
    channel: Arc<RemoteListenerChannel>,
}

#[cfg(feature = "remote")]
impl RemoteListenerReceiver {
    fn recv(
        &self,
        token: &CancellationToken,
        deadline: Option<Instant>,
    ) -> Result<RemoteListenerRecv> {
        let mut state = self
            .channel
            .state
            .lock()
            .map_err(|_| anyhow!("remote listener channel lock poisoned"))?;
        loop {
            if token.is_cancelled() || deadline.is_some_and(|d| Instant::now() >= d) {
                return Ok(RemoteListenerRecv::Wake);
            }
            if let Some(message) = state.items.pop_front() {
                self.channel.changed.notify_all();
                return Ok(RemoteListenerRecv::Message(message));
            }
            if state.senders == 0 {
                return Ok(RemoteListenerRecv::Disconnected);
            }
            let until = wake_deadline(earliest(deadline, token.deadline()));
            let (next, _) = self
                .channel
                .changed
                .wait_timeout(state, until.saturating_duration_since(Instant::now()))
                .map_err(|_| anyhow!("remote listener channel lock poisoned"))?;
            state = next;
        }
    }
}

#[cfg(feature = "remote")]
impl Drop for RemoteListenerReceiver {
    fn drop(&mut self) {
        let mut state = self.channel.state.lock().unwrap_or_else(|e| e.into_inner());
        state.receiver_dropped = true;
        self.channel.changed.notify_all();
    }
}

#[cfg(feature = "remote")]
fn pump_remote_event_port(
    client: &crate::remote::RemoteClient,
    descriptor: &crate::remote::RemoteAppletDescriptor,
    port: &str,
    resume_cursor: Option<&str>,
    sender: &RemoteListenerSender,
    cancelled: &Arc<AtomicBool>,
    deadline: Option<Instant>,
) -> Result<()> {
    let resumable = descriptor
        .events
        .iter()
        .find(|event| event.port == port)
        .is_some_and(|event| event.resumable);
    let resume_after = if resumable { resume_cursor } else { None };
    let mut stream = client.open_events(descriptor, port, resume_after, Arc::clone(cancelled))?;
    loop {
        if check_remote_listener_budget(cancelled, deadline).is_err() {
            if cancelled.load(Ordering::Acquire) {
                return Ok(());
            }
            bail!("remote event listener deadline exceeded");
        }
        let next = match stream.next_event() {
            Ok(next) => next,
            Err(_) if cancelled.load(Ordering::Acquire) => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        match next {
            Some(event) => {
                if let Err(error) = send_remote_listener_message(
                    sender,
                    RemoteListenerMessage::Event {
                        port: port.to_owned(),
                        event,
                    },
                    cancelled,
                    deadline,
                ) {
                    if cancelled.load(Ordering::Acquire) {
                        return Ok(());
                    }
                    return Err(error);
                }
            }
            None => return Ok(()),
        }
    }
}

#[cfg(feature = "remote")]
fn send_remote_listener_message(
    sender: &RemoteListenerSender,
    message: RemoteListenerMessage,
    cancelled: &AtomicBool,
    deadline: Option<Instant>,
) -> Result<()> {
    let mut state = sender
        .channel
        .state
        .lock()
        .map_err(|_| anyhow!("remote listener channel lock poisoned"))?;
    loop {
        check_remote_listener_budget(cancelled, deadline)?;
        if state.receiver_dropped {
            bail!("remote listener event receiver closed");
        }
        if state.items.len() < sender.channel.capacity {
            state.items.push_back(message);
            sender.channel.changed.notify_all();
            return Ok(());
        }
        let until = wake_deadline(deadline);
        let (next, _) = sender
            .channel
            .changed
            .wait_timeout(state, until.saturating_duration_since(Instant::now()))
            .map_err(|_| anyhow!("remote listener channel lock poisoned"))?;
        state = next;
    }
}

#[cfg(feature = "remote")]
fn check_remote_listener_budget(cancelled: &AtomicBool, deadline: Option<Instant>) -> Result<()> {
    if cancelled.load(Ordering::Acquire) {
        bail!("remote event listener cancelled");
    }
    if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
        bail!("remote event listener deadline exceeded");
    }
    Ok(())
}

struct GraphInvocationContext<'a> {
    options: &'a RunOptions,
    cancelled: Arc<AtomicBool>,
    module_session: Option<&'a Arc<crate::modules::ProgramModuleSession>>,
    sensitivities: SensitivitySet,
}

fn account_invocation_processes(
    result: Result<AppletInvocationResult>,
    metrics: &GraphMetrics,
) -> Result<AppletInvocationResult> {
    match result {
        Ok(result) => {
            metrics.add_processes(result.launched_processes);
            Ok(result)
        }
        Err(error) => {
            if let Some(failure) = error.downcast_ref::<runtime::AppletInvocationError>() {
                metrics.add_processes(failure.launched_processes());
            }
            Err(error)
        }
    }
}

fn invoke_for_graph(
    registry: &Registry,
    name: &str,
    parameters: BTreeMap<String, Value>,
    input: Vec<u8>,
    context: GraphInvocationContext<'_>,
) -> Result<AppletInvocationResult> {
    let call = Invocation {
        operation: name.to_owned(),
        direct: false,
        discard_stderr: false,
        parameters: parameters.clone(),
        binding: None,
        cache: false,
        sensitive_binding: false,
        status_binding: Some("__flow_internal_status".to_owned()),
        result_binding: None,
        retry: None,
        timeout_ms: None,
        kill_after_ms: None,
        timeout_signal: None,
    };
    let session = match context.module_session {
        Some(session) => Arc::clone(session),
        None => Arc::new(crate::modules::ProgramModuleSession::preload_invocations(
            registry,
            std::iter::once(&call),
        )?),
    };
    runtime::invoke_applet_with_context(
        registry,
        name,
        parameters,
        input,
        context.options,
        context.cancelled,
        runtime::AppletInvocationContext::new(session, context.sensitivities),
    )
}

impl GraphExecutor for RuntimeGraphExecutor {
    fn execute(&self, node: &GraphNode, io: &mut NodeIo, context: &GraphContext) -> Result<()> {
        match &node.kind {
            GraphNodeKind::Applet { call } | GraphNodeKind::AppletResultEvent { call, .. } => {
                self.run_applet(node, call, io, context)
            }
            GraphNodeKind::ProgramService { call } => {
                self.run_program_service(node, call, io, context)
            }
            GraphNodeKind::Timer { interval_ms } => {
                let delay = Duration::from_millis(*interval_ms);
                io.use_explicit_persistent_commits();
                let (mut tick, mut due) = if let Some(resume) = io.persistent_resume_state() {
                    let tick = i64::try_from(resume.last_sequence)
                        .map_err(|_| anyhow!("timer tick counter exceeds i64 range"))?;
                    let due = match resume.next_due_ms {
                        Some(saved_due_ms) => {
                            let now_ms = unix_now_ms();
                            if saved_due_ms <= now_ms {
                                Instant::now()
                            } else {
                                let remaining = Duration::from_millis(saved_due_ms - now_ms);
                                Instant::now().checked_add(remaining).ok_or_else(|| {
                                    anyhow!("timer deadline exceeds monotonic clock range")
                                })?
                            }
                        }
                        None => Instant::now().checked_add(delay).ok_or_else(|| {
                            anyhow!("timer interval exceeds monotonic clock range")
                        })?,
                    };
                    (tick, due)
                } else {
                    let due = Instant::now()
                        .checked_add(delay)
                        .ok_or_else(|| anyhow!("timer interval exceeds monotonic clock range"))?;
                    (0i64, due)
                };
                loop {
                    // The epoch is read before the checks, so a cancellation after
                    // this point makes the wait below return at once.
                    let observed = io.input_signal.epoch();
                    if io.is_cancelled() {
                        break;
                    }
                    let remaining = due.saturating_duration_since(Instant::now());
                    if !remaining.is_zero() {
                        wait_for_timer_tick(io, observed, due);
                        continue;
                    }
                    tick = tick
                        .checked_add(1)
                        .ok_or_else(|| anyhow!("timer tick counter exhausted"))?;
                    let port = node
                        .events
                        .keys()
                        .next()
                        .ok_or_else(|| anyhow!("timer node has no event port"))?
                        .clone();
                    if io.has_persistent_checkpoint() {
                        let tick_ms = unix_now_ms();
                        let next_due_ms = tick_ms.saturating_add(*interval_ms);
                        io.commit_persistent_tick(tick as u64, tick_ms, next_due_ms)?;
                    }
                    io.emit(&port, PortValue::Value(Value::Integer(tick)))?;
                    let now = Instant::now();
                    while due <= now {
                        due = due.checked_add(delay).ok_or_else(|| {
                            anyhow!("timer deadline exceeds monotonic clock range")
                        })?;
                    }
                }
                Ok(())
            }
            GraphNodeKind::NativeStream { source, .. } => {
                self.run_stream(node, source, io, context, true)
            }
            GraphNodeKind::Listener {
                source: ListenSource::Applet(call),
                binding,
            } => {
                let manifest = self.registry.resolve_call(call)?;
                if manifest.execution_backend() == crate::contracts::AppletBackend::Remote {
                    self.run_remote_listener(node, call, io, context)
                } else {
                    if !node.events.contains_key(binding) {
                        bail!("listener node {:?} has no event port {binding:?}", node.id);
                    }
                    let source =
                        format!("stream from {}\nshow each line\n", format_invocation(call)?);
                    self.run_stream(node, &source, io, context, false)
                }
            }
            GraphNodeKind::Listener {
                source: ListenSource::Stdin,
                binding,
            } => self.run_stdin_listener(node, binding, io, context),
            GraphNodeKind::Renderer { backend } => {
                bail!("renderer backend {backend:?} is not installed in this executor")
            }
            GraphNodeKind::Zip => run_zip(io),
            GraphNodeKind::LatestOf => run_latest_of(node, io),
            GraphNodeKind::KeyedJoin {
                key_pointer,
                max_pending_per_side,
            } => run_keyed_join(io, key_pointer, *max_pending_per_side),
        }
    }
}

/// Pairs the nth record arriving on `left` with the nth record arriving on
/// `right`, in arrival order. A record waits in its own queue until its partner
/// arrives, so an unequal stream leaves its surplus unpaired and never emits it.
fn run_zip(io: &mut NodeIo) -> Result<()> {
    let mut left = VecDeque::new();
    let mut right = VecDeque::new();
    while let Some(event) = io.recv_any()? {
        let port = event
            .input
            .as_ref()
            .map(|input| input.port.as_str())
            .ok_or_else(|| anyhow!("zip node {:?} received an unrouted event", io.node))?;
        let PortValue::Value(value) = event.payload else {
            bail!("zip node {:?} pairs record values, not bytes", io.node);
        };
        match port {
            "left" => left.push_back(value),
            "right" => right.push_back(value),
            other => bail!("zip node {:?} has no input {other:?}", io.node),
        }
        while !left.is_empty() && !right.is_empty() {
            let l = left.pop_front().expect("checked non-empty");
            let r = right.pop_front().expect("checked non-empty");
            let pair = Value::List(vec![l, r]);
            io.emit("pairs", PortValue::Value(pair))?;
        }
    }
    Ok(())
}

/// Maintains the latest value seen on each bound streaming input port. Once
/// every required input (or every declared input when none is marked
/// `required`) has emitted at least once, emits a combined record keyed by
/// input port name on `latest` whenever any input emits. Exits cleanly when
/// all inputs reach EOF, or promptly on cancellation.
fn run_latest_of(node: &GraphNode, io: &mut NodeIo) -> Result<()> {
    let declared_inputs = &node.inputs;
    let has_explicit_required = declared_inputs.values().any(|port| port.required);
    let required_count = if has_explicit_required {
        declared_inputs
            .values()
            .filter(|port| port.required)
            .count()
    } else {
        declared_inputs.len()
    };
    let mut latest = BTreeMap::<String, Value>::new();
    let mut required_seen = BTreeSet::<String>::new();

    while let Some(event) = io.recv_any()? {
        let port = event
            .input
            .as_ref()
            .map(|input| input.port.as_str())
            .ok_or_else(|| anyhow!("latest_of node {:?} received an unrouted event", io.node))?;
        let Some(port_schema) = declared_inputs.get(port) else {
            bail!("latest_of node {:?} has no input {port:?}", io.node);
        };
        let PortValue::Value(value) = event.payload else {
            bail!(
                "latest_of node {:?} combines record/event values, not bytes",
                io.node
            );
        };
        if required_seen.len() < required_count
            && (!has_explicit_required || port_schema.required)
            && !required_seen.contains(port)
        {
            required_seen.insert(port.to_owned());
        }
        if let Some(slot) = latest.get_mut(port) {
            *slot = value;
        } else {
            latest.insert(port.to_owned(), value);
        }
        if required_seen.len() >= required_count {
            let combined = Value::Record(latest.clone());
            io.emit("latest", PortValue::Value(combined))?;
        }
    }
    Ok(())
}

/// Inner equi-join of records arriving on `left` and `right`, matched by the
/// RFC 6901 JSON pointer `key_pointer`. Matching pairs are consumed FIFO per
/// key (1-to-1) and emitted deterministically on `joined` as
/// `{ "key", "left", "right" }`. Unmatched records are buffered per side up to
/// `max_pending_per_side`; exceeding either buffer fails closed.
fn run_keyed_join(io: &mut NodeIo, key_pointer: &str, max_pending_per_side: usize) -> Result<()> {
    if max_pending_per_side == 0
        || max_pending_per_side > super::plan::MAX_KEYED_JOIN_PENDING_PER_SIDE
    {
        bail!(
            "keyed_join node {:?} max_pending_per_side {} must be in 1..={}",
            io.node,
            max_pending_per_side,
            super::plan::MAX_KEYED_JOIN_PENDING_PER_SIDE
        );
    }
    if key_pointer.len() > crate::contracts::JSON_POINTER_MAX_BYTES {
        bail!(
            "keyed_join node {:?} key_pointer exceeds {} bytes",
            io.node,
            crate::contracts::JSON_POINTER_MAX_BYTES
        );
    }
    let segments = crate::contracts::json_pointer_segments(key_pointer).with_context(|| {
        format!(
            "keyed_join node {:?} has invalid key_pointer {key_pointer:?}",
            io.node
        )
    })?;
    if segments.len() > crate::contracts::JSON_POINTER_MAX_SEGMENTS {
        bail!(
            "keyed_join node {:?} key_pointer exceeds {} segments",
            io.node,
            crate::contracts::JSON_POINTER_MAX_SEGMENTS
        );
    }

    let mut pending_left = BTreeMap::<String, VecDeque<Value>>::new();
    let mut pending_right = BTreeMap::<String, VecDeque<Value>>::new();
    let mut left_count = 0usize;
    let mut right_count = 0usize;

    while let Some(event) = io.recv_any()? {
        let port = event
            .input
            .as_ref()
            .map(|input| input.port.as_str())
            .ok_or_else(|| anyhow!("keyed_join node {:?} received an unrouted event", io.node))?;
        let PortValue::Value(value) = event.payload else {
            bail!(
                "keyed_join node {:?} joins record values, not bytes",
                io.node
            );
        };
        let key_value = lookup_json_pointer_segments(&value, &segments).with_context(|| {
            format!(
                "keyed_join node {:?} input {port:?} failed to extract key_pointer {key_pointer:?}",
                io.node
            )
        })?;
        let canonical_key =
            serde_json::to_string(&NaturalValueRef(key_value)).with_context(|| {
                format!(
                    "keyed_join node {:?} failed to canonicalize join key",
                    io.node
                )
            })?;

        match port {
            "left" => {
                let matched = if let Some(queue) = pending_right.get_mut(&canonical_key) {
                    let right = queue.pop_front();
                    if queue.is_empty() {
                        pending_right.remove(&canonical_key);
                    }
                    right
                } else {
                    None
                };
                if let Some(right) = matched {
                    right_count -= 1;
                    let key_owned = key_value.clone();
                    let joined = Value::Record(BTreeMap::from([
                        ("key".into(), key_owned),
                        ("left".into(), value),
                        ("right".into(), right),
                    ]));
                    io.emit("joined", PortValue::Value(joined))?;
                } else {
                    if left_count >= max_pending_per_side {
                        bail!(
                            "keyed_join node {:?} left pending buffer overflow (limit {max_pending_per_side})",
                            io.node
                        );
                    }
                    pending_left
                        .entry(canonical_key)
                        .or_default()
                        .push_back(value);
                    left_count += 1;
                }
            }
            "right" => {
                let matched = if let Some(queue) = pending_left.get_mut(&canonical_key) {
                    let left = queue.pop_front();
                    if queue.is_empty() {
                        pending_left.remove(&canonical_key);
                    }
                    left
                } else {
                    None
                };
                if let Some(left) = matched {
                    left_count -= 1;
                    let key_owned = key_value.clone();
                    let joined = Value::Record(BTreeMap::from([
                        ("key".into(), key_owned),
                        ("left".into(), left),
                        ("right".into(), value),
                    ]));
                    io.emit("joined", PortValue::Value(joined))?;
                } else {
                    if right_count >= max_pending_per_side {
                        bail!(
                            "keyed_join node {:?} right pending buffer overflow (limit {max_pending_per_side})",
                            io.node
                        );
                    }
                    pending_right
                        .entry(canonical_key)
                        .or_default()
                        .push_back(value);
                    right_count += 1;
                }
            }
            other => bail!("keyed_join node {:?} has no input {other:?}", io.node),
        }
    }
    Ok(())
}

fn lookup_json_pointer_segments<'a>(value: &'a Value, segments: &[String]) -> Result<&'a Value> {
    let mut current = value;
    for segment in segments {
        current = match current {
            Value::Record(fields) => fields
                .get(segment)
                .ok_or_else(|| anyhow!("record has no join key field {segment:?}"))?,
            Value::List(items) => {
                if segment == "-"
                    || segment.is_empty()
                    || (segment.len() > 1 && segment.starts_with('0'))
                    || !segment.bytes().all(|byte| byte.is_ascii_digit())
                {
                    bail!(
                        "JSON pointer list segment {segment:?} must be a canonical nonnegative index"
                    );
                }
                let index = segment
                    .parse::<usize>()
                    .context("JSON pointer list index is out of range")?;
                items
                    .get(index)
                    .ok_or_else(|| anyhow!("list has no join key index {index}"))?
            }
            _ => bail!("JSON pointer cannot traverse through a non-container value at {segment:?}"),
        };
    }
    Ok(current)
}

fn apply_input(
    parameters: &mut BTreeMap<String, Value>,
    stdin: &mut Vec<u8>,
    name: &str,
    schema: &PortSchema,
    payload: PortValue,
) -> Result<()> {
    if name == "stdin" {
        let bytes = match payload {
            PortValue::Bytes(bytes) => bytes,
            PortValue::Value(value) => encode_stdin_value(
                value,
                schema
                    .encoding
                    .ok_or_else(|| anyhow!("typed stdin requires an explicit encoding"))?,
            )?,
        };
        stdin.extend_from_slice(&bytes);
    } else {
        match payload {
            PortValue::Bytes(_) => {
                bail!("bytes cannot be passed through named applet parameter {name:?}")
            }
            PortValue::Value(value) => {
                parameters.insert(name.to_owned(), value);
            }
        }
    }
    Ok(())
}

fn refresh_invocation_deadline(options: &mut RunOptions, deadline: Option<Instant>) -> Result<()> {
    if let Some(deadline) = deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            bail!("graph execution deadline exceeded");
        }
        options.total_timeout = Some(remaining);
    }
    Ok(())
}

fn encode_stdin_value(value: Value, encoding: OutputEncoding) -> Result<Vec<u8>> {
    match encoding {
        OutputEncoding::Raw => match value {
            Value::String(text) => Ok(text.into_bytes()),
            _ => bail!("raw stdin encoding accepts only text or bytes"),
        },
        OutputEncoding::Json => Ok(serde_json::to_vec(&NaturalValueRef(&value))?),
    }
}

/// Borrowed JSON serializer for [`Value`] matching `value_to_json` /
/// `crate::structured::to_json` without cloning or allocating a
/// `serde_json::Value` tree (#563).
struct NaturalValueRef<'a>(&'a Value);

impl Serialize for NaturalValueRef<'_> {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::{SerializeMap, SerializeSeq};
        match self.0 {
            Value::String(value) => serializer.serialize_str(value),
            Value::Integer(value) => serializer.serialize_i64(*value),
            Value::Bool(value) => serializer.serialize_bool(*value),
            Value::Number(value) => value.serialize(serializer),
            Value::List(values) => {
                let mut seq = serializer.serialize_seq(Some(values.len()))?;
                for value in values {
                    seq.serialize_element(&NaturalValueRef(value))?;
                }
                seq.end()
            }
            Value::Record(fields) => {
                let mut map = serializer.serialize_map(Some(fields.len()))?;
                for (name, value) in fields {
                    map.serialize_entry(name, &NaturalValueRef(value))?;
                }
                map.end()
            }
            Value::Null => serializer.serialize_none(),
            Value::Reference(_) => Err(serde::ser::Error::custom(
                "unresolved graph references cannot be encoded",
            )),
        }
    }
}

fn contains_unresolved_reference(value: &Value) -> bool {
    match value {
        Value::Reference(_) => true,
        Value::List(values) => values.iter().any(contains_unresolved_reference),
        Value::Record(fields) => fields.values().any(contains_unresolved_reference),
        Value::String(_) | Value::Integer(_) | Value::Bool(_) | Value::Number(_) | Value::Null => {
            false
        }
    }
}

fn emit_applet_result(
    node: &GraphNode,
    result: &AppletInvocationResult,
    io: &mut NodeIo,
    registry: &Registry,
) -> Result<()> {
    emit_applet_result_counted_with_manifest(node, result, io, &mut BTreeMap::new(), registry, None)
}

fn emit_applet_result_counted_with_manifest(
    node: &GraphNode,
    result: &AppletInvocationResult,
    io: &mut NodeIo,
    emitted: &mut BTreeMap<String, usize>,
    registry: &Registry,
    cached_manifest: Option<&Manifest>,
) -> Result<()> {
    if let GraphNodeKind::AppletResultEvent { call, event_port } = &node.kind {
        let manifest = match cached_manifest {
            Some(manifest) => manifest,
            None => registry.resolve_call(call)?,
        };
        let contract = manifest.execution_contract().ok_or_else(|| {
            anyhow!(
                "result projection for node {:?} lost its applet contract",
                node.id
            )
        })?;
        if result.outcome.kind != OutcomeKind::Success && !contract.result_envelope {
            runtime::check_retained_status(
                runtime::CallSite {
                    call,
                    manifest,
                    line: node.line.unwrap_or(1),
                },
                runtime::RetainedStatus {
                    status: result.status,
                    diagnostic: &String::from_utf8_lossy(&result.stderr),
                    stdout: Some(result.output.clone()),
                    stderr: Some(result.stderr.clone()),
                },
                registry,
            )?;
            bail!(
                "result projection for node {:?} received a non-success outcome without a result envelope",
                node.id
            );
        }
        let schema = node.events.get(event_port).ok_or_else(|| {
            anyhow!(
                "result projection for node {:?} has no selected event port {:?}",
                node.id,
                event_port
            )
        })?;
        let payload = if schema.schema.kind == OutputType::Bytes {
            PortValue::Bytes(result.output.clone())
        } else {
            PortValue::Value(result.value.clone().ok_or_else(|| {
                anyhow!(
                    "applet result for node {:?} has no decoded value for event port {:?}",
                    node.id,
                    event_port
                )
            })?)
        };
        io.emit(event_port, payload)?;
        return Ok(());
    }
    for (name, schema) in &node.outputs {
        // Raw bytes go out unchanged for stdout and for any unpointed port.
        // Every other port selects its declared pointer, stdout included, and
        // a records port fans a selected list out one item per event.
        let raw_bytes = schema.schema.kind == OutputType::Bytes
            && (name == "stdout" || schema.pointer.is_none());
        let payloads = if name == "status" {
            vec![PortValue::Value(Value::Integer(i64::from(result.status)))]
        } else if raw_bytes {
            vec![PortValue::Bytes(result.output.clone())]
        } else {
            let value = match result.value.as_ref() {
                Some(value) => value,
                None if name == "stdout" => bail!(
                    "applet returned bytes but graph output {name:?} requires {:?}",
                    schema.schema.kind
                ),
                None => continue,
            };
            let selected = schema
                .pointer
                .as_deref()
                .map(|pointer| json_pointer(value, pointer))
                .transpose()?
                .unwrap_or(value)
                .clone();
            match (schema.delivery, selected) {
                (PortDelivery::Records, Value::List(items)) => {
                    items.into_iter().map(PortValue::Value).collect()
                }
                (_, selected) => vec![PortValue::Value(selected)],
            }
        };
        for payload in payloads {
            let count = emitted.entry(name.clone()).or_default();
            if schema.delivery == PortDelivery::Single && *count > 0 {
                bail!("single output {}.{} emitted more than once", node.id, name);
            }
            io.emit(name, payload)?;
            *count += 1;
        }
    }
    if !node.events.is_empty() {
        bail!(
            "generic one-shot invocation does not expose backend event payloads; events require a streaming or renderer adapter"
        );
    }
    Ok(())
}

fn json_pointer<'a>(value: &'a Value, pointer: &str) -> Result<&'a Value> {
    if pointer.is_empty() {
        return Ok(value);
    }
    if !pointer.starts_with('/') {
        bail!("invalid JSON Pointer {pointer:?}");
    }
    let mut current = value;
    for token in pointer[1..].split('/') {
        let token = token.replace("~1", "/").replace("~0", "~");
        current = match current {
            Value::Record(fields) => fields
                .get(&token)
                .ok_or_else(|| anyhow!("output has no JSON Pointer field {token:?}"))?,
            Value::List(items) => items
                .get(
                    token
                        .parse::<usize>()
                        .context("invalid list index in JSON Pointer")?,
                )
                .ok_or_else(|| anyhow!("output has no JSON Pointer index {token:?}"))?,
            _ => bail!("JSON Pointer traverses a scalar at {token:?}"),
        };
    }
    Ok(current)
}

fn format_invocation(call: &Invocation) -> Result<String> {
    let mut phrase = call.operation.clone();
    if !call.parameters.is_empty() {
        phrase.push_str(" with ");
        for (index, (name, value)) in call.parameters.iter().enumerate() {
            if index > 0 {
                phrase.push_str(" and ");
            }
            phrase.push_str(name);
            phrase.push(' ');
            phrase.push_str(&value_to_source(value)?);
        }
    }
    Ok(phrase)
}

fn value_to_source(value: &Value) -> Result<String> {
    Ok(match value {
        Value::String(value) => serde_json::to_string(value)?,
        Value::Integer(value) => value.to_string(),
        Value::Bool(value) => value.to_string(),
        Value::List(values) => format!(
            "[{}]",
            values
                .iter()
                .map(value_to_source)
                .collect::<Result<Vec<_>>>()?
                .join(", ")
        ),
        Value::Record(_) | Value::Null | Value::Number(_) | Value::Reference(_) => {
            bail!(
                "listener source parameter cannot be represented by the current program invocation grammar"
            )
        }
    })
}

/// Execute a finite graph with the shared applet backend adapter.
/// Run a finite graph without checkpoints. Terminal outputs keep arrival order.
pub fn run(
    plan: GraphPlan,
    registry: &Registry,
    options: &RunOptions,
    cancelled: Arc<AtomicBool>,
) -> Result<GraphRunResult> {
    run_plan(plan, registry, options, cancelled, None)
}

/// Render a terminal payload the way the published `graph-event.v1` schema
/// describes it: bytes as an integer array, every other value as natural
/// JSON. `Value` itself serializes as an externally tagged object
/// (`{"Integer": 42}`), which the schema's open `value` still accepts but
/// consumers do not expect; both the stream and the closing document use
/// this shape so a piped line matches its document entry.
pub fn graph_event_payload_json(payload: &PortValue) -> serde_json::Value {
    match payload {
        PortValue::Bytes(bytes) => serde_json::json!({"kind": "bytes", "value": bytes}),
        PortValue::Value(value) => {
            let natural = crate::structured::to_json(value)
                .unwrap_or_else(|_| serde_json::to_value(value).unwrap_or(serde_json::Value::Null));
            serde_json::json!({"kind": "value", "value": natural})
        }
    }
}

/// One streamed terminal event as a single JSON line on stdout. The shape
/// matches one entry of the closing `execute.graph-run/1` document's
/// `outputs` array, wrapped with the `execute.graph-event/1` protocol, the
/// graph name, and its generation/revision so a consumer can align a stream
/// with a document. Callers write the compact rendering followed by `\n`
/// and flush after every event so a tick is visible within milliseconds.
pub fn graph_event_line(
    graph_name: &str,
    generation: u64,
    revision: u64,
    event: &EventEnvelope,
) -> serde_json::Value {
    serde_json::json!({
        "protocol": "execute.graph-event/1",
        "graph": graph_name,
        "generation": generation,
        "revision": revision,
        "port": event.port,
        "sequence": event.sequence,
        "sensitivity": event.sensitivity,
        "payload": graph_event_payload_json(&event.payload)
    })
}

/// Bound for one serialized `execute.graph-event/1` line, derived from the
/// configured per-message payload bound instead of a new knob: a bytes
/// payload renders as a JSON integer array at up to four bytes per input
/// byte (`255,`), plus envelope overhead. Every payload admitted by `emit`
/// fits; anything larger is rejected before an unbounded allocation.
pub fn stream_event_byte_limit(max_message_bytes: usize) -> usize {
    max_message_bytes
        .checked_mul(4)
        .map(|expanded| expanded.saturating_add(4096))
        .unwrap_or(usize::MAX)
}

/// Borrowed serializer mirroring [`graph_event_payload_json`] without
/// allocating a `serde_json::Value` DOM (#563).
struct GraphEventPayloadRef<'a>(&'a PortValue);

impl Serialize for GraphEventPayloadRef<'_> {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(2))?;
        match self.0 {
            PortValue::Bytes(bytes) => {
                // Alphabetical key order matches `serde_json::json!` (`BTreeMap`).
                map.serialize_entry("kind", "bytes")?;
                map.serialize_entry("value", bytes)?;
            }
            PortValue::Value(value) => {
                map.serialize_entry("kind", "value")?;
                if contains_unresolved_reference(value) {
                    map.serialize_entry("value", value)?;
                } else {
                    map.serialize_entry("value", &NaturalValueRef(value))?;
                }
            }
        }
        map.end()
    }
}

/// Borrowed serializer mirroring [`graph_event_line`] with keys in exact
/// alphabetical order matching `serde_json::json!` (`BTreeMap`), avoiding any
/// intermediate `serde_json::Value` allocation when streaming (#563).
#[derive(Serialize)]
struct GraphEventLineRef<'a> {
    generation: u64,
    graph: &'a str,
    payload: GraphEventPayloadRef<'a>,
    port: &'a PortRef,
    protocol: &'static str,
    revision: u64,
    sensitivity: &'a SensitivitySet,
    sequence: u64,
}

/// Render [`graph_event_line`] as compact JSON without allocating past
/// `max_bytes`. A single huge bytes event must not serialize unbounded
/// JSON on the streaming path, which holds no collected outputs and so has
/// no total to exceed. Returns an error naming the port and the limit when
/// the line does not fit.
pub fn graph_event_line_json(
    graph_name: &str,
    generation: u64,
    revision: u64,
    event: &EventEnvelope,
    max_bytes: usize,
) -> Result<String> {
    let line = GraphEventLineRef {
        generation,
        graph: graph_name,
        payload: GraphEventPayloadRef(&event.payload),
        port: &event.port,
        protocol: "execute.graph-event/1",
        revision,
        sensitivity: &event.sensitivity,
        sequence: event.sequence,
    };
    let mut buffer = Vec::new();
    {
        let mut bounded = BoundedJsonWriter {
            inner: &mut buffer,
            limit: max_bytes,
            port: &event.port,
        };
        serde_json::to_writer(&mut bounded, &line)?;
    }
    String::from_utf8(buffer).map_err(|error| anyhow!("graph event JSON was not UTF-8: {error}"))
}

struct BoundedJsonWriter<'a> {
    inner: &'a mut Vec<u8>,
    limit: usize,
    port: &'a PortRef,
}

impl std::io::Write for BoundedJsonWriter<'_> {
    fn write(&mut self, chunk: &[u8]) -> std::io::Result<usize> {
        if self.inner.len().saturating_add(chunk.len()) > self.limit {
            return Err(std::io::Error::other(format!(
                "graph event for {}.{} exceeds stream limit of {} bytes",
                self.port.node, self.port.port, self.limit,
            )));
        }
        self.inner.extend_from_slice(chunk);
        Ok(chunk.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Start a live graph session with the same registry, policy, and module
/// preflight as [`run`], without collecting terminal outputs. Use this for
/// graphs with persistent nodes: consume terminal events through
/// [`GraphSession::recv_output`] and render each with
/// [`graph_event_line_json`] (bounded by
/// [`GraphSession::max_stream_event_bytes`]) as it arrives, so memory stays
/// flat no matter how many events flow. Checkpointed graphs are finite-only
/// and keep the closing document path.
pub fn start_session(
    plan: GraphPlan,
    registry: &Registry,
    options: &RunOptions,
    cancelled: Arc<AtomicBool>,
) -> Result<(String, GraphSession)> {
    let session = prepare_session(plan, registry, options, cancelled, None)?.0;
    let name = session.context().graph_name.clone();
    Ok((name, session))
}

/// Reconfigure a live session with the same whole-plan registry, capability,
/// data-flow, and module preflight as [`start_session`], run against the
/// whole resulting plan before the current generation is stopped. A
/// preflight refusal therefore leaves the current generation live and starts
/// no replacement node, including allowed ones; the error keeps the
/// underlying rule (for example the applet with no capability allowlist
/// entry) so the caller knows what to grant, remove, or replace. Generation
/// and revision advance by one, as in [`GraphSession::try_reconfigure`].
/// After preflight and admission succeed, activation stays nontransactional:
/// the current generation is cancelled and reaped before the replacement
/// starts, so a failure from that point does not restore it.
pub fn reconfigure_session(
    session: &mut GraphSession,
    plan: GraphPlan,
    registry: &Registry,
    options: &RunOptions,
    cancelled: Arc<AtomicBool>,
) -> Result<String> {
    let graph_name = plan.name.clone();
    let mut prepared =
        preflight_session(plan, registry, options, cancelled, None).with_context(|| {
            format!(
                "graph reconfiguration refused by whole-plan policy preflight for graph \
                 {graph_name:?}: the replacement plan as a whole failed registry, \
                 capability, data-flow, or module preflight (see the underlying rule \
                 below); grant, remove, or replace the named node or applet and retry \
                 — no replacement node was started and the current generation was left live"
            )
        })?;
    prepared.graph_options.generation = session
        .context()
        .generation
        .checked_add(1)
        .ok_or_else(|| anyhow!("graph generation exhausted"))?;
    prepared.graph_options.revision = session
        .context()
        .revision
        .checked_add(1)
        .ok_or_else(|| anyhow!("graph revision exhausted"))?;
    preflight_graph_admission(&prepared.plan, &prepared.graph_options)?;
    session.cancel_and_join()?;
    *session = GraphSession::start(prepared.plan, prepared.executor, prepared.graph_options)?;
    Ok(session.context().graph_name.clone())
}

/// Run a finite applet graph with its node completions recorded in `store` (#71
/// phase 1). Terminal outputs come in node completion order. A node recorded by an
/// earlier run replays its outputs instead of running. `retry_uncertain` lets a node
/// that was interrupted with side effects run again.
pub fn run_checkpointed(
    plan: GraphPlan,
    registry: &Registry,
    options: &RunOptions,
    cancelled: Arc<AtomicBool>,
    store: Arc<dyn GraphCheckpointStore>,
    retry_uncertain: bool,
) -> Result<GraphRunResult> {
    run_plan(
        plan,
        registry,
        options,
        cancelled,
        Some((store, retry_uncertain)),
    )
}

fn run_plan(
    plan: GraphPlan,
    registry: &Registry,
    options: &RunOptions,
    cancelled: Arc<AtomicBool>,
    checkpoint: Option<(Arc<dyn GraphCheckpointStore>, bool)>,
) -> Result<GraphRunResult> {
    let (session, ordering_store) =
        prepare_session(plan, registry, options, cancelled, checkpoint)?;
    let mut result = session.run_to_completion()?;
    if let Some(store) = ordering_store {
        super::checkpoint::order_by_completion(&mut result.outputs, store.as_ref())?;
    }
    Ok(result)
}

/// A replacement plan that passed whole-plan preflight but has not started
/// any worker yet, so a refusal cannot have replacement effects.
struct PreparedSession {
    plan: GraphPlan,
    executor: Arc<dyn GraphExecutor>,
    graph_options: GraphRunOptions,
    ordering_store: Option<Arc<dyn GraphCheckpointStore>>,
}

/// Shared activation path for [`run`] and [`start_session`]: budget, input,
/// registry, capability, data-flow, and module preflight, then worker start.
/// Returns the live session plus the checkpoint ordering store, if any.
fn prepare_session(
    plan: GraphPlan,
    registry: &Registry,
    options: &RunOptions,
    cancelled: Arc<AtomicBool>,
    checkpoint: Option<(Arc<dyn GraphCheckpointStore>, bool)>,
) -> Result<(GraphSession, Option<Arc<dyn GraphCheckpointStore>>)> {
    let prepared = preflight_session(plan, registry, options, cancelled, checkpoint)?;
    let session = GraphSession::start(prepared.plan, prepared.executor, prepared.graph_options)?;
    Ok((session, prepared.ordering_store))
}

/// Whole-plan preflight shared by [`prepare_session`] and
/// [`reconfigure_session`]: budget, input, registry, capability, data-flow,
/// and module checks, plus executor construction. Starts no workers.
fn preflight_session(
    plan: GraphPlan,
    registry: &Registry,
    options: &RunOptions,
    cancelled: Arc<AtomicBool>,
    checkpoint: Option<(Arc<dyn GraphCheckpointStore>, bool)>,
) -> Result<PreparedSession> {
    #[cfg(target_os = "linux")]
    let _sandbox_probe_run = crate::platform::sandbox::begin_probe_run();
    let deadline = options
        .total_timeout
        .map(|timeout| {
            Instant::now()
                .checked_add(timeout)
                .ok_or_else(|| anyhow!("graph total timeout is too large"))
        })
        .transpose()?;
    check_preflight_budget(&cancelled, deadline)?;
    // Match the CLI and module entrypoints: policy must approve every declared
    // host-environment input before complete resolution can read process env.
    crate::capabilities::authorize_environment_inputs(plan.input_declarations(), registry)?;
    let plan = plan.with_input_values(&options.inputs, true)?;
    plan.validate_with_registry(registry)?;
    let cwd = std::fs::canonicalize(&options.working_directory)?;
    crate::capabilities::preflight_invocations(plan.invocations(), registry, &cwd)?;
    check_preflight_budget(&cancelled, deadline)?;
    let mut module_session_value =
        crate::modules::ProgramModuleSession::preload_invocations(registry, plan.invocations())?;
    if checkpoint.is_some() {
        // Identify ordinary applets that module bodies call, as a checkpointed program
        // does. Any the checkpoint cannot identify are refused in `checkpoint_refusal`.
        module_session_value
            .fingerprint_body_calls(&cwd, crate::runtime::program_module_body_call_fingerprint)?;
    }
    let module_session = Arc::new(module_session_value);
    let graph_sensitivities = graph_module_sensitivity_floor(&plan, registry, &cwd)?;
    for (scope_registry, invocation) in module_session.scoped_body_invocations() {
        crate::capabilities::preflight_invocations(
            std::iter::once(invocation),
            scope_registry,
            &cwd,
        )
        .context("preflighting program module body capabilities")?;
        let manifest = scope_registry.resolve_call(invocation)?;
        if let Some(remote) = manifest
            .execution_contract()
            .and_then(|contract| contract.remote.as_ref())
        {
            let mut sensitivities = graph_sensitivities.clone();
            let ports = manifest
                .execution_contract()
                .and_then(|contract| contract.ports.as_ref());
            for name in invocation.parameters.keys() {
                if let Some(port) = ports.and_then(|ports| ports.inputs.get(name)) {
                    sensitivities.insert(port.sensitivity);
                } else {
                    sensitivities.insert(Sensitivity::Unknown);
                }
            }
            if crate::security::applet_has_declared_secret_environment(
                scope_registry,
                &manifest.name,
            ) {
                sensitivities.insert(Sensitivity::Secret);
            }
            if remote.auth.is_some() {
                // A configured Bearer [REDACTED] is secret data sent to
                // this origin alongside the invocation input.
                sensitivities.insert(Sensitivity::Secret);
            }
            crate::security::authorize_data_flow_set(
                scope_registry,
                &manifest.name,
                &remote.endpoint,
                &sensitivities,
            )
            .map_err(|error| {
                anyhow!(
                    "unclassified module data flow into remote applet {:?} was denied: {error}",
                    manifest.name
                )
            })?;
        }
    }
    check_preflight_budget(&cancelled, deadline)?;
    let checkpointing = match checkpoint {
        Some((store, retry_uncertain)) => Some(super::checkpoint::prepare(
            &plan,
            registry,
            &cwd,
            &module_session,
            store,
            retry_uncertain,
        )?),
        None => None,
    };
    let ordering_store = checkpointing.as_ref().map(Checkpointing::store);
    let executor: Arc<dyn GraphExecutor> = if plan
        .nodes()
        .iter()
        .any(|node| matches!(node.kind, GraphNodeKind::Renderer { .. }))
    {
        renderer_executor(&plan, registry.clone(), options.clone(), module_session)?
    } else {
        Arc::new(RuntimeGraphExecutor::with_module_session(
            registry.clone(),
            options.clone(),
            module_session,
        ))
    };
    let executor: Arc<dyn GraphExecutor> = match checkpointing {
        Some(checkpointing) => Arc::new(super::checkpoint::CheckpointedExecutor::new(
            executor,
            checkpointing,
        )),
        None => executor,
    };
    let graph_options = GraphRunOptions {
        cancelled,
        deadline,
        ..GraphRunOptions::default()
    };
    Ok(PreparedSession {
        plan,
        executor,
        graph_options,
        ordering_store,
    })
}

pub(super) fn graph_module_sensitivity_floor(
    plan: &GraphPlan,
    registry: &Registry,
    cwd: &Path,
) -> Result<SensitivitySet> {
    let mut sensitivities = SensitivitySet::empty();
    for labels in plan.effective_sensitivity_labels(registry)?.into_values() {
        sensitivities.extend(&labels);
    }
    for node in plan.nodes() {
        for port in node
            .inputs
            .values()
            .chain(node.outputs.values())
            .chain(node.events.values())
        {
            sensitivities.insert(port.sensitivity);
        }
        for call in node.invocations() {
            let manifest = registry.resolve_call(call)?;
            sensitivities.extend(&crate::runtime::worker_sensitivity_history_for_call(
                call, manifest, registry, cwd,
            )?);
            let ports = manifest
                .execution_contract()
                .and_then(|contract| contract.ports.as_ref());
            for name in call.parameters.keys() {
                sensitivities.insert(
                    node.inputs
                        .get(name)
                        .map(|port| port.sensitivity)
                        .or_else(|| {
                            ports
                                .and_then(|ports| ports.inputs.get(name))
                                .map(|port| port.sensitivity)
                        })
                        .unwrap_or(Sensitivity::Unknown),
                );
            }
            if crate::security::applet_has_declared_secret_environment(registry, &manifest.name) {
                sensitivities.insert(Sensitivity::Secret);
            }
        }
        for name in plan
            .initial_inputs()
            .get(&node.id)
            .into_iter()
            .flat_map(|values| values.keys())
        {
            if let Some(port) = node.inputs.get(name) {
                sensitivities.insert(port.sensitivity);
            }
        }
    }
    if sensitivities.is_empty() {
        sensitivities.insert(Sensitivity::Unknown);
    }
    Ok(sensitivities)
}

fn check_preflight_budget(cancelled: &AtomicBool, deadline: Option<Instant>) -> Result<()> {
    if cancelled.load(Ordering::Acquire) {
        bail!("graph execution cancelled during preflight");
    }
    if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
        bail!("graph execution deadline exceeded during preflight");
    }
    Ok(())
}

#[cfg(test)]
mod input_cursor_tests {
    use super::*;

    fn queued_event(source: String, sequence: u64) -> EventEnvelope {
        EventEnvelope {
            port: PortRef::new(source, "tick"),
            input: None,
            generation: 1,
            revision: 1,
            sequence,
            sensitivity: SensitivitySet::empty(),
            remote: None,
            payload: PortValue::Value(Value::Integer(sequence as i64)),
            encoded_bytes: None,
        }
    }

    pub(super) fn enqueue(
        queue: &BoundedQueue,
        source: String,
        input: &str,
        sequence: u64,
        token: &CancellationToken,
    ) {
        queue
            .send(
                queued_event(source, sequence),
                Some(PortRef::new("collector", input)),
                token,
            )
            .unwrap();
    }

    pub(super) fn node_io(
        inputs: BTreeMap<String, Vec<Arc<BoundedQueue>>>,
        token: CancellationToken,
    ) -> NodeIo {
        node_io_with_initial(inputs, BTreeMap::new(), BTreeMap::new(), token)
    }

    fn node_io_with_initial(
        inputs: BTreeMap<String, Vec<Arc<BoundedQueue>>>,
        initial_inputs: BTreeMap<String, Value>,
        input_schemas: BTreeMap<String, PortSchema>,
        token: CancellationToken,
    ) -> NodeIo {
        let cancelled = token.cancellation_flag();
        let input_names = cached_input_names(&inputs, &initial_inputs);
        let active_input_names = (0..input_names.len()).collect();
        let input_queue_cursors = vec![0; input_names.len()];
        NodeIo {
            node: "collector".into(),
            inputs,
            input_schemas,
            initial_inputs,
            input_names,
            active_input_names,
            input_name_cursor: 0,
            input_queue_cursors,
            output_sinks: BTreeMap::new(),
            schemas: BTreeMap::new(),
            generation: 1,
            revision: 1,
            next_sequence: Arc::new(AtomicU64::new(1)),
            token,
            external_cancelled: cancelled,
            deadline: None,
            input_sensitivity: None,
            max_message_bytes: 1024,
            recording: None,
            persistent_checkpoint: None,
            effects_started: None,
            input_signal: Arc::new(ScopeSignal::default()),
        }
    }

    pub(super) fn lossless_queue() -> Arc<BoundedQueue> {
        BoundedQueue::new(1, BufferPolicy::Lossless)
    }

    fn seeded_node_io(token: CancellationToken) -> NodeIo {
        let beta = lossless_queue();
        enqueue(&beta, "beta_source".into(), "beta", 20, &token);
        let gamma = lossless_queue();
        enqueue(&gamma, "gamma_source".into(), "gamma", 30, &token);
        let inputs = BTreeMap::from([("beta".into(), vec![beta]), ("gamma".into(), vec![gamma])]);
        let input_schemas = BTreeMap::from([(
            "alpha".into(),
            PortSchema::single(crate::contracts::ValueSchema {
                min_items: None,
                scalar_only: false,
                additional_properties: None,
                min_properties: None,
                max_properties: None,
                nonempty: false,
                kind: OutputType::Integer,
                nullable: false,
                items: None,
                fields: BTreeMap::new(),
                required: Vec::new(),
                enum_values: None,
                single_line: false,
                minimum: None,
                pattern: None,
            }),
        )]);
        node_io_with_initial(
            inputs,
            BTreeMap::from([("alpha".into(), Value::Integer(10))]),
            input_schemas,
            token,
        )
    }

    fn assert_input_order(io: &mut NodeIo, expected_ports: &[&str]) {
        for expected_port in expected_ports {
            let event = io.recv_any().unwrap().unwrap();
            assert_eq!(event.input.as_ref().unwrap().port.as_str(), *expected_port);
        }
    }

    #[test]
    fn seed_only_ports_leave_cached_rotation_at_the_compacted_position() {
        let task_scope = TaskScope::new(1, None).unwrap();
        let token = task_scope.cancellation_token();

        let mut named = seeded_node_io(token.clone());
        let seed = named.recv("alpha").unwrap().unwrap();
        assert_eq!(seed.payload, PortValue::Value(Value::Integer(10)));
        assert_input_order(&mut named, &["beta", "gamma"]);

        let mut any = seeded_node_io(token.clone());
        let seed = any.recv_any().unwrap().unwrap();
        assert_eq!(seed.input.as_ref().unwrap().port, "alpha");
        assert_input_order(&mut any, &["gamma", "beta"]);

        let mut timed = seeded_node_io(token);
        let seed = timed
            .recv_any_timeout(Duration::from_millis(1))
            .unwrap()
            .unwrap();
        assert_eq!(seed.input.as_ref().unwrap().port, "alpha");
        assert_input_order(&mut timed, &["gamma", "beta"]);
    }

    #[test]
    fn cached_seed_names_and_edge_cursors_survive_mixed_receive_methods() {
        let task_scope = TaskScope::new(1, None).unwrap();
        let token = task_scope.cancellation_token();
        let beta_queues = (0..2)
            .map(|index| {
                let queue = BoundedQueue::new(2, BufferPolicy::Lossless);
                for tick in 0..2 {
                    enqueue(
                        &queue,
                        format!("beta_source_{index}"),
                        "beta",
                        100 + (index * 10 + tick) as u64,
                        &token,
                    );
                }
                queue
            })
            .collect::<Vec<_>>();
        let gamma_queues = (0..2)
            .map(|index| {
                let queue = BoundedQueue::new(2, BufferPolicy::Lossless);
                for tick in 0..2 {
                    enqueue(
                        &queue,
                        format!("gamma_source_{index}"),
                        "gamma",
                        200 + (index * 10 + tick) as u64,
                        &token,
                    );
                }
                queue
            })
            .collect::<Vec<_>>();
        let inputs = BTreeMap::from([("beta".into(), beta_queues), ("gamma".into(), gamma_queues)]);
        let input_schemas = BTreeMap::from([(
            "alpha".into(),
            PortSchema::single(crate::contracts::ValueSchema {
                min_items: None,
                scalar_only: false,
                additional_properties: None,
                min_properties: None,
                max_properties: None,
                nonempty: false,
                kind: OutputType::Integer,
                nullable: false,
                items: None,
                fields: BTreeMap::new(),
                required: Vec::new(),
                enum_values: None,
                single_line: false,
                minimum: None,
                pattern: None,
            }),
        )]);
        let mut io = node_io_with_initial(
            inputs,
            BTreeMap::from([("alpha".into(), Value::Integer(10))]),
            input_schemas,
            token,
        );

        let seed = io.recv_any().unwrap().unwrap();
        assert_eq!(seed.input.as_ref().unwrap().port, "alpha");
        let beta_from_timeout = io
            .recv_timeout("beta", Duration::from_millis(1))
            .unwrap()
            .unwrap();
        assert_eq!(beta_from_timeout.sequence, 100);
        assert_eq!(beta_from_timeout.port.node, "beta_source_0");
        let gamma_from_any = io.recv_any().unwrap().unwrap();
        assert_eq!(gamma_from_any.sequence, 200);
        assert_eq!(gamma_from_any.port.node, "gamma_source_0");
        let beta_from_recv = io.recv("beta").unwrap().unwrap();
        assert_eq!(beta_from_recv.sequence, 110);
        assert_eq!(beta_from_recv.port.node, "beta_source_1");
        let beta_from_any_timeout = io
            .recv_any_timeout(Duration::from_millis(1))
            .unwrap()
            .unwrap();
        assert_eq!(beta_from_any_timeout.sequence, 101);
        assert_eq!(beta_from_any_timeout.port.node, "beta_source_0");
        let gamma_from_timeout = io
            .recv_timeout("gamma", Duration::from_millis(1))
            .unwrap()
            .unwrap();
        assert_eq!(gamma_from_timeout.sequence, 210);
        assert_eq!(gamma_from_timeout.port.node, "gamma_source_1");
        let gamma_from_any_again = io.recv_any().unwrap().unwrap();
        assert_eq!(gamma_from_any_again.sequence, 201);
        assert_eq!(gamma_from_any_again.port.node, "gamma_source_0");
    }

    #[test]
    fn single_queue_receive_paths_preserve_timeout_eof_and_cancellation() {
        let task_scope = TaskScope::new(1, None).unwrap();
        let token = task_scope.cancellation_token();
        let queue = BoundedQueue::new(4, BufferPolicy::Lossless);
        let mut io = node_io(
            BTreeMap::from([("events".into(), vec![Arc::clone(&queue)])]),
            token.clone(),
        );

        assert!(io.recv_timeout("events", Duration::ZERO).unwrap().is_none());
        assert!(io.recv_any_timeout(Duration::ZERO).unwrap().is_none());
        assert!(io
            .recv_timeout("events", Duration::from_millis(1))
            .unwrap()
            .is_none());
        assert!(io
            .recv_any_timeout(Duration::from_millis(1))
            .unwrap()
            .is_none());

        enqueue(&queue, "source".into(), "events", 41, &token);
        enqueue(&queue, "source".into(), "events", 42, &token);
        let first = io.recv_any_timeout(Duration::MAX).unwrap().unwrap();
        assert_eq!(first.sequence, 41);
        assert_eq!(first.input.as_ref().unwrap().port.as_str(), "events");
        let second = io
            .recv_timeout("events", Duration::from_millis(1))
            .unwrap()
            .unwrap();
        assert_eq!(second.sequence, 42);
        queue.close();
        assert!(io.recv_any().unwrap().is_none());

        let cancelled_scope = TaskScope::new(1, None).unwrap();
        let cancelled_token = cancelled_scope.cancellation_token();
        let cancelled_queue = lossless_queue();
        let mut cancelled_io = node_io(
            BTreeMap::from([("events".into(), vec![cancelled_queue])]),
            cancelled_token.clone(),
        );
        cancelled_token
            .cancellation_flag()
            .store(true, Ordering::Release);
        assert!(cancelled_io
            .recv_any()
            .unwrap_err()
            .to_string()
            .contains("cancelled"));

        let expired_scope = TaskScope::new(1, None).unwrap();
        let expired_token = expired_scope.cancellation_token();
        let expired_queue = lossless_queue();
        let mut expired_io = node_io(
            BTreeMap::from([("events".into(), vec![expired_queue])]),
            expired_token,
        );
        expired_io.deadline = Some(Instant::now() - Duration::from_millis(1));
        assert!(expired_io
            .recv_any_timeout(Duration::from_secs(1))
            .unwrap_err()
            .to_string()
            .contains("graph execution deadline exceeded"));
    }

    #[test]
    fn detaching_inputs_unblocks_a_sender_waiting_on_a_full_lossless_queue() {
        let task_scope = TaskScope::new(1, None).unwrap();
        let token = task_scope.cancellation_token();
        let queue = lossless_queue();
        enqueue(&queue, "source".into(), "events", 1, &token);
        let io = node_io(
            BTreeMap::from([("events".into(), vec![Arc::clone(&queue)])]),
            token.clone(),
        );

        // The capacity-one queue is full, so this send waits for a reader.
        let (sender, receiver) = std::sync::mpsc::channel();
        {
            let queue = Arc::clone(&queue);
            let token = token.clone();
            thread::spawn(move || {
                let delivered = queue.send(
                    queued_event("source".into(), 2),
                    Some(PortRef::new("collector", "events")),
                    &token,
                );
                let _ = sender.send(delivered);
            });
        }
        assert!(
            receiver.recv_timeout(Duration::from_millis(100)).is_err(),
            "the second send should wait while the lossless queue is full"
        );

        io.detach_inputs();
        let delivered = receiver
            .recv_timeout(Duration::from_secs(10))
            .expect("detaching the consumer did not unblock the sender")
            .unwrap();
        assert!(!delivered, "a send to a detached consumer drops");
        assert!(
            queue.try_recv().unwrap().is_none(),
            "buffered items for a detached consumer are discarded"
        );
    }

    #[test]
    fn zip_pairs_nth_records_in_order_and_holds_the_surplus() {
        let task_scope = TaskScope::new(1, None).unwrap();
        let token = task_scope.cancellation_token();
        let left = BoundedQueue::new(8, BufferPolicy::Lossless);
        let right = BoundedQueue::new(8, BufferPolicy::Lossless);
        for sequence in 0..3 {
            enqueue(&left, "timer".into(), "left", sequence, &token);
        }
        for sequence in 0..2 {
            enqueue(&right, "listener".into(), "right", 10 + sequence, &token);
        }
        left.close();
        right.close();
        let out = BoundedQueue::new(8, BufferPolicy::Lossless);
        let mut io = node_io(
            BTreeMap::from([
                ("left".into(), vec![Arc::clone(&left)]),
                ("right".into(), vec![Arc::clone(&right)]),
            ]),
            token.clone(),
        );
        let list_schema: crate::contracts::ValueSchema = serde_json::from_value(
            serde_json::json!({ "type": "list", "items": { "type": "json" } }),
        )
        .unwrap();
        io.output_sinks = BTreeMap::from([(
            "pairs".into(),
            vec![QueueSink {
                queue: Arc::clone(&out),
                input: Some(PortRef::new("sink", "pairs")),
            }],
        )]);
        io.schemas = BTreeMap::from([("pairs".into(), PortSchema::records(list_schema))]);

        run_zip(&mut io).unwrap();

        let mut pairs = Vec::new();
        while let Some(event) = out.try_recv().unwrap() {
            pairs.push(event.payload);
        }
        assert_eq!(
            pairs,
            vec![
                PortValue::Value(Value::List(vec![Value::Integer(0), Value::Integer(10)])),
                PortValue::Value(Value::List(vec![Value::Integer(1), Value::Integer(11)])),
            ],
            "the third left record has no partner and must not be emitted"
        );
    }

    #[test]
    fn recv_any_rotates_across_many_edges_on_one_port() {
        const EDGE_COUNT: usize = 64;
        let task_scope = TaskScope::new(1, None).unwrap();
        let token = task_scope.cancellation_token();
        let queues = (0..EDGE_COUNT)
            .map(|_| lossless_queue())
            .collect::<Vec<_>>();
        for (index, queue) in queues.iter().enumerate() {
            enqueue(
                queue,
                format!("source_{index:04}"),
                "ticks",
                index as u64,
                &token,
            );
        }
        let mut io = node_io(
            BTreeMap::from([("ticks".into(), queues.clone())]),
            token.clone(),
        );

        for turn in 0..EDGE_COUNT * 2 {
            let event = io.recv_any().unwrap().unwrap();
            let index = event
                .port
                .node
                .strip_prefix("source_")
                .unwrap()
                .parse::<usize>()
                .unwrap();
            assert_eq!(
                index,
                turn % EDGE_COUNT,
                "edge receive order at turn {turn}"
            );
            enqueue(
                &queues[index],
                format!("source_{index:04}"),
                "ticks",
                (EDGE_COUNT + turn) as u64,
                &token,
            );
        }
    }

    #[test]
    fn recv_any_timeout_rotates_each_port_and_its_edges_independently() {
        const EDGES_PER_PORT: usize = 4;
        let task_scope = TaskScope::new(1, None).unwrap();
        let token = task_scope.cancellation_token();
        let mut all_queues = BTreeMap::<String, Vec<Arc<BoundedQueue>>>::new();
        for port in ["alpha", "beta"] {
            let queues = (0..EDGES_PER_PORT)
                .map(|index| {
                    let queue = lossless_queue();
                    enqueue(
                        &queue,
                        format!("source_{port}_{index}"),
                        port,
                        index as u64,
                        &token,
                    );
                    queue
                })
                .collect();
            all_queues.insert(port.into(), queues);
        }
        let mut io = node_io(all_queues.clone(), token.clone());

        for turn in 0..EDGES_PER_PORT * 4 {
            let event = io
                .recv_any_timeout(Duration::from_millis(1))
                .unwrap()
                .unwrap();
            let port = event.input.as_ref().unwrap().port.as_str();
            let expected_port = if turn % 2 == 0 { "alpha" } else { "beta" };
            let expected_edge = (turn / 2) % EDGES_PER_PORT;
            assert_eq!(port, expected_port, "input port at turn {turn}");
            assert_eq!(
                event.port.node,
                format!("source_{expected_port}_{expected_edge}"),
                "input edge at turn {turn}"
            );
            enqueue(
                &all_queues[expected_port][expected_edge],
                format!("source_{expected_port}_{expected_edge}"),
                expected_port,
                (turn + EDGES_PER_PORT * 2) as u64,
                &token,
            );
        }
    }

    mod recv_any_preloaded_bench {
        use super::*;

        const EVENTS_PER_CASE: usize = 54_208;
        const SAMPLES_PER_CASE: usize = 3;
        const ORDER_ORACLE: &str =
            "sorted input-name round robin; per-input edge round robin; FIFO within each edge";

        #[derive(serde::Serialize)]
        struct ThroughputSample {
            case: String,
            source_count: usize,
            input_count: usize,
            messages_per_source: usize,
            sample_index: usize,
            events: usize,
            duration_ns: u64,
            ns_per_event: f64,
            checksum: u128,
            order_oracle: &'static str,
        }

        #[derive(serde::Serialize)]
        struct ThroughputCase {
            case: String,
            p50_ns_per_event: f64,
            samples: Vec<ThroughputSample>,
        }

        #[derive(serde::Serialize)]
        struct ThroughputReport {
            format_version: u32,
            harness: &'static str,
            cases: Vec<ThroughputCase>,
        }

        #[derive(Debug, PartialEq, Eq)]
        struct ExpectedReceive {
            source: String,
            input: String,
            sequence: u64,
        }

        fn reference_receive_order(
            mut queues: Vec<Vec<VecDeque<ExpectedReceive>>>,
        ) -> Vec<ExpectedReceive> {
            let total = queues
                .iter()
                .flat_map(|port_queues| port_queues.iter())
                .map(VecDeque::len)
                .sum();
            let mut expected = Vec::with_capacity(total);
            let mut input_cursor = 0usize;
            let mut queue_cursors = vec![0usize; queues.len()];

            while expected.len() < total {
                let mut selected = None;
                for input_offset in 0..queues.len() {
                    let input_index = (input_cursor + input_offset) % queues.len();
                    let port_queues = &mut queues[input_index];
                    if port_queues.is_empty() {
                        continue;
                    }
                    let queue_start = queue_cursors[input_index] % port_queues.len();
                    for queue_offset in 0..port_queues.len() {
                        let queue_index = (queue_start + queue_offset) % port_queues.len();
                        if let Some(message) = port_queues[queue_index].pop_front() {
                            selected = Some((input_index, queue_index, message));
                            break;
                        }
                    }
                    if selected.is_some() {
                        break;
                    }
                }

                let (input_index, queue_index, message) =
                    selected.expect("reference scheduler must find a preloaded event");
                input_cursor = input_index + 1;
                queue_cursors[input_index] = queue_index + 1;
                expected.push(message);
            }
            expected
        }

        fn run_preloaded_case(source_count: usize, input_count: usize) -> (Duration, u128) {
            assert!(source_count > 0);
            assert!(input_count > 0);
            assert_eq!(
                EVENTS_PER_CASE % source_count,
                0,
                "benchmark event count must divide evenly across sources"
            );
            let messages_per_source = EVENTS_PER_CASE / source_count;

            let task_scope = TaskScope::new(1, None).unwrap();
            let token = task_scope.cancellation_token();
            let input_names = (0..input_count)
                .map(|index| format!("port_{index:02}"))
                .collect::<Vec<_>>();
            let mut inputs = input_names
                .iter()
                .cloned()
                .map(|name| (name, Vec::new()))
                .collect::<BTreeMap<_, Vec<Arc<BoundedQueue>>>>();
            let mut expected_queues = (0..input_count)
                .map(|_| Vec::<VecDeque<ExpectedReceive>>::new())
                .collect::<Vec<_>>();
            let mut sequence = 1u64;

            for source_index in 0..source_count {
                let input_index = source_index % input_count;
                let input = &input_names[input_index];
                let source = format!("source_{source_index:04}");
                let queue = BoundedQueue::new(messages_per_source, BufferPolicy::Lossless);
                let mut queue_expected = VecDeque::with_capacity(messages_per_source);
                for _ in 0..messages_per_source {
                    enqueue(&queue, source.clone(), input, sequence, &token);
                    queue_expected.push_back(ExpectedReceive {
                        source: source.clone(),
                        input: input.clone(),
                        sequence,
                    });
                    sequence += 1;
                }
                inputs.get_mut(input).unwrap().push(Arc::clone(&queue));
                expected_queues[input_index].push(queue_expected);
            }

            let expected = reference_receive_order(expected_queues);
            let total = expected.len();
            let expected_checksum = expected
                .iter()
                .map(|message| u128::from(message.sequence))
                .sum::<u128>();
            let queues = inputs
                .values()
                .flat_map(|port_queues| port_queues.iter().cloned())
                .collect::<Vec<_>>();
            let mut io = node_io(inputs, token);
            let mut received = Vec::with_capacity(total);

            // All producers, queue setup, expected-order generation, and output
            // allocation happen before timing. The known event count avoids the
            // 2 ms idle receive wait; EOF is checked after the timer stops.
            let started = Instant::now();
            for _ in 0..total {
                received.push(io.recv_any().unwrap().expect("preloaded event"));
            }
            let elapsed = started.elapsed();

            let mut checksum = 0u128;
            for (turn, (event, expected)) in received.iter().zip(&expected).enumerate() {
                assert_eq!(event.port.node, expected.source, "source at turn {turn}");
                assert_eq!(event.port.port, "tick", "source port at turn {turn}");
                assert_eq!(
                    event.input.as_ref().map(|input| input.port.as_str()),
                    Some(expected.input.as_str()),
                    "destination input at turn {turn}"
                );
                assert_eq!(event.input.as_ref().unwrap().node, "collector");
                assert_eq!(event.generation, 1, "generation at turn {turn}");
                assert_eq!(event.revision, 1, "revision at turn {turn}");
                assert_eq!(event.sequence, expected.sequence, "sequence at turn {turn}");
                assert_eq!(
                    event.payload,
                    PortValue::Value(Value::Integer(expected.sequence as i64)),
                    "typed payload at turn {turn}"
                );
                let observed_value = match &event.payload {
                    PortValue::Value(Value::Integer(value)) => *value,
                    payload => panic!("unexpected payload at turn {turn}: {payload:?}"),
                };
                checksum += u128::from(observed_value as u64);
            }
            assert_eq!(received.len(), total, "all preloaded events were delivered");
            assert_eq!(checksum, expected_checksum, "exact event checksum");

            for queue in queues {
                queue.close();
            }
            assert!(io.recv_any().unwrap().is_none(), "closed queues reach EOF");
            (elapsed, checksum)
        }

        #[test]
        #[ignore = "diagnostic throughput measurement; run explicitly after a paired-baseline gate"]
        fn recv_any_preloaded_bounded_queue_throughput() {
            let mut report = ThroughputReport {
                format_version: 1,
                harness: "recv_any_preloaded_bounded_queue_throughput",
                cases: Vec::with_capacity(6),
            };
            for source_count in [1, 16, 847] {
                for input_count in [1, 8] {
                    let case = format!("sources={source_count},inputs={input_count}");
                    let events = EVENTS_PER_CASE;
                    let mut raw_samples = Vec::with_capacity(SAMPLES_PER_CASE);
                    let mut checksums = Vec::with_capacity(SAMPLES_PER_CASE);
                    for sample_index in 0..SAMPLES_PER_CASE {
                        let (elapsed, sample_checksum) =
                            run_preloaded_case(source_count, input_count);
                        checksums.push(sample_checksum);
                        raw_samples.push(ThroughputSample {
                            case: case.clone(),
                            source_count,
                            input_count,
                            messages_per_source: events / source_count,
                            sample_index,
                            events,
                            duration_ns: elapsed.as_nanos() as u64,
                            ns_per_event: elapsed.as_nanos() as f64 / events as f64,
                            checksum: sample_checksum,
                            order_oracle: ORDER_ORACLE,
                        });
                    }
                    assert!(
                        checksums.iter().all(|checksum| *checksum == checksums[0]),
                        "checksums must agree across samples for {case}"
                    );
                    let mut sorted_durations = raw_samples
                        .iter()
                        .map(|sample| sample.duration_ns)
                        .collect::<Vec<_>>();
                    sorted_durations.sort_unstable();
                    let p50_ns_per_event =
                        sorted_durations[SAMPLES_PER_CASE / 2] as f64 / events as f64;
                    for sample in &raw_samples {
                        eprintln!(
                            "recv_any_preloaded sample case={} index={} events={} duration_ns={} ns_per_event={:.1} checksum={} order={}",
                            sample.case,
                            sample.sample_index,
                            sample.events,
                            sample.duration_ns,
                            sample.ns_per_event,
                            sample.checksum,
                            sample.order_oracle
                        );
                    }
                    eprintln!(
                        "recv_any_preloaded case={} p50_ns_per_event={:.1} samples={}",
                        case, p50_ns_per_event, SAMPLES_PER_CASE
                    );
                    report.cases.push(ThroughputCase {
                        case,
                        p50_ns_per_event,
                        samples: raw_samples,
                    });
                }
            }
            if let Some(path) = std::env::var_os("FLOW_RECV_ANY_BENCH_JSON") {
                let path = PathBuf::from(path);
                assert!(
                    path.is_absolute(),
                    "FLOW_RECV_ANY_BENCH_JSON must be an absolute output path"
                );
                std::fs::write(path, serde_json::to_vec_pretty(&report).unwrap()).unwrap();
            }
        }
    }
}

#[cfg(test)]
mod emit_fanout_tests {
    use super::*;
    use crate::contracts::ValueSchema;

    fn value_schema(kind: OutputType) -> ValueSchema {
        ValueSchema {
            min_items: None,
            scalar_only: false,
            additional_properties: None,
            min_properties: None,
            max_properties: None,
            nonempty: false,
            kind,
            nullable: false,
            items: None,
            fields: BTreeMap::new(),
            required: Vec::new(),
            enum_values: None,
            single_line: false,
            minimum: None,
            pattern: None,
        }
    }

    fn test_io(
        sink_policies: &[(BufferPolicy, usize)],
        schema: ValueSchema,
        max_message_bytes: usize,
    ) -> (TaskScope, NodeIo, Vec<Arc<BoundedQueue>>) {
        let scope = TaskScope::new(1, None).expect("test task scope");
        let token = scope.cancellation_token();
        let queues = sink_policies
            .iter()
            .map(|(policy, capacity)| BoundedQueue::new(*capacity, *policy))
            .collect::<Vec<_>>();
        let sinks = queues
            .iter()
            .enumerate()
            .map(|(index, queue)| QueueSink {
                queue: Arc::clone(queue),
                input: Some(PortRef::new(format!("sink_{index:02}"), "in")),
            })
            .collect::<Vec<_>>();
        let mut output_schema = PortSchema::events(schema);
        output_schema.sensitivity = Sensitivity::Confidential;
        let cancelled = token.cancellation_flag();
        let io = NodeIo {
            node: "emitter".into(),
            inputs: BTreeMap::new(),
            input_schemas: BTreeMap::new(),
            initial_inputs: BTreeMap::new(),
            input_names: Vec::new(),
            active_input_names: Vec::new(),
            input_name_cursor: 0,
            input_queue_cursors: Vec::new(),
            output_sinks: BTreeMap::from([("out".into(), sinks)]),
            schemas: BTreeMap::from([("out".into(), output_schema)]),
            generation: 7,
            revision: 13,
            next_sequence: Arc::new(AtomicU64::new(41)),
            token,
            external_cancelled: cancelled,
            deadline: None,
            input_sensitivity: Some(SensitivitySet::from_label(Sensitivity::Internal)),
            max_message_bytes,
            recording: None,
            persistent_checkpoint: None,
            effects_started: None,
            input_signal: Arc::new(ScopeSignal::default()),
        };
        (scope, io, queues)
    }

    fn remote_metadata(index: usize) -> RemoteEventMetadata {
        RemoteEventMetadata {
            event: format!("event-{index}"),
            cursor: Some(format!("cursor-{index}")),
            duplicate_cursor: index == 2,
        }
    }

    fn expected_event(
        sink: usize,
        event_index: usize,
        payload: PortValue,
        remote: Option<RemoteEventMetadata>,
    ) -> EventEnvelope {
        EventEnvelope {
            port: PortRef::new("emitter", "out"),
            input: Some(PortRef::new(format!("sink_{sink:02}"), "in")),
            generation: 7,
            revision: 13,
            sequence: 41 + event_index as u64,
            sensitivity: SensitivitySet::from_labels([
                Sensitivity::Internal,
                Sensitivity::Confidential,
            ]),
            remote,
            payload,
            encoded_bytes: None,
        }
    }

    #[test]
    fn held_outputs_fail_at_checkpoint_record_limit_before_growing_past_it() {
        let (_scope, mut io, _queues) = test_io(
            &[(BufferPolicy::Lossless, 1)],
            value_schema(OutputType::Bytes),
            usize::MAX,
        );
        io.begin_recording(Arc::new(|| Ok(())));

        // Zero bytes encode as "0," in the record, so each 1 MiB output costs 2 MiB.
        let mut accepted = 0usize;
        let mut failure = None;
        for _ in 0..40 {
            match io.emit("out", PortValue::Bytes(vec![0; 1024 * 1024])) {
                Ok(_) => accepted += 1,
                Err(error) => {
                    failure = Some(error.to_string());
                    break;
                }
            }
        }
        let message = failure.expect("held outputs past the record limit must fail");
        assert!(
            message.contains("16 MiB checkpoint record limit"),
            "{message}"
        );
        assert!((1..=8).contains(&accepted), "accepted {accepted} outputs");
        let held = io.finish_recording();
        assert_eq!(held.len(), accepted);
    }

    #[test]
    fn held_outputs_share_checkpoint_record_budget_across_multiple_output_ports() {
        let (_scope, mut io, queues) = test_io(
            &[(BufferPolicy::Lossless, 1)],
            value_schema(OutputType::Bytes),
            usize::MAX,
        );
        let second_queue = BoundedQueue::new(1, BufferPolicy::Lossless);
        io.output_sinks.insert(
            "out_b".into(),
            vec![QueueSink {
                queue: Arc::clone(&second_queue),
                input: Some(PortRef::new("sink_b", "in")),
            }],
        );
        let out_schema = io.schemas.get("out").unwrap().clone();
        io.schemas.insert("out_b".into(), out_schema);
        io.begin_recording(Arc::new(|| Ok(())));

        // A 5 MiB zero-byte vector encodes as ~10 MiB of JSON array elements ("0,").
        // The first output fits under the 16 MiB budget; the second output on a
        // different port shares the same budget and must fail before delivery.
        let half = PortValue::Bytes(vec![0; 5 * 1024 * 1024]);
        io.emit("out", half.clone())
            .expect("first output fits within the shared checkpoint record budget");
        let error = io
            .emit("out_b", half)
            .expect_err("second output on another port must share the record budget");
        assert!(
            error.to_string().contains("16 MiB checkpoint record limit"),
            "{error}"
        );
        let held = io.finish_recording();
        assert_eq!(held.len(), 1);
        assert_eq!(held[0].port, "out");
        assert!(queues[0].try_recv().unwrap().is_none());
        assert!(second_queue.try_recv().unwrap().is_none());
    }

    #[test]
    fn single_sink_and_fanout_preserve_identity_order_sensitivity_and_metadata() {
        for sink_count in [1, 3] {
            let policies = vec![(BufferPolicy::Lossless, 3); sink_count];
            let (_scope, mut io, queues) =
                test_io(&policies, value_schema(OutputType::Integer), 1024);

            for event_index in 0..3 {
                let payload = PortValue::Value(Value::Integer(100 + event_index as i64));
                let report = if event_index % 2 == 0 {
                    io.emit_remote_event("out", payload, remote_metadata(event_index))
                } else {
                    io.emit("out", payload)
                }
                .expect("valid event should be emitted");
                assert_eq!(
                    report,
                    PortEmitReport {
                        delivered: sink_count,
                        dropped: 0,
                    }
                );
            }

            for (sink_index, queue) in queues.iter().enumerate() {
                for event_index in 0..3 {
                    assert_eq!(
                        queue.try_recv().unwrap().unwrap(),
                        expected_event(
                            sink_index,
                            event_index,
                            PortValue::Value(Value::Integer(100 + event_index as i64)),
                            (event_index % 2 == 0).then(|| remote_metadata(event_index)),
                        ),
                        "sink {sink_index} event {event_index}"
                    );
                }
                assert!(queue.try_recv().unwrap().is_none());
            }
        }
    }

    #[test]
    fn drop_policies_keep_their_existing_queue_contents_and_counts() {
        for (policy, expected_sequence, expected_deliveries) in [
            (BufferPolicy::DropNewest, 41_u64, [1_usize, 0, 0]),
            (BufferPolicy::DropOldest, 43_u64, [1_usize, 1, 1]),
            (BufferPolicy::Latest, 43_u64, [1_usize, 1, 1]),
        ] {
            let (_scope, mut io, queues) =
                test_io(&[(policy, 1)], value_schema(OutputType::Integer), 1024);
            for (index, delivered) in expected_deliveries.into_iter().enumerate() {
                let report = io
                    .emit("out", PortValue::Value(Value::Integer(100 + index as i64)))
                    .unwrap();
                assert_eq!(report.delivered, delivered, "{policy:?} event {index}");
                if policy == BufferPolicy::DropNewest && delivered == 0 {
                    assert_eq!(report.dropped, 2, "DropNewest rejected-event report");
                }
            }
            assert_eq!(queues[0].dropped.load(Ordering::Relaxed), 2, "{policy:?}");
            let event = queues[0].try_recv().unwrap().unwrap();
            assert_eq!(event.sequence, expected_sequence, "{policy:?}");
            assert_eq!(
                event.payload,
                PortValue::Value(Value::Integer(if expected_sequence == 41 {
                    100
                } else {
                    102
                }))
            );
            assert!(queues[0].try_recv().unwrap().is_none());
        }
    }

    #[test]
    fn validation_size_and_cancellation_failures_do_not_deliver_or_consume_sequence() {
        let (_scope, mut io, queues) = test_io(
            &[(BufferPolicy::Lossless, 1)],
            value_schema(OutputType::Integer),
            1024,
        );
        let next_sequence = Arc::clone(&io.next_sequence);
        let error = io
            .emit("out", PortValue::Value(Value::String("wrong type".into())))
            .unwrap_err()
            .to_string();
        assert!(error.contains("payload for emitter.out"), "{error}");
        assert_eq!(next_sequence.load(Ordering::Relaxed), 41);
        assert!(queues[0].try_recv().unwrap().is_none());

        let (_scope, mut io, queues) = test_io(
            &[(BufferPolicy::Lossless, 1)],
            value_schema(OutputType::Bytes),
            4,
        );
        let next_sequence = Arc::clone(&io.next_sequence);
        let error = io
            .emit("out", PortValue::Bytes(vec![0; 8]))
            .unwrap_err()
            .to_string();
        assert!(error.contains("exceeds graph message limit"), "{error}");
        assert_eq!(next_sequence.load(Ordering::Relaxed), 41);
        assert!(queues[0].try_recv().unwrap().is_none());

        let (_scope, mut io, queues) = test_io(
            &[(BufferPolicy::Lossless, 1)],
            value_schema(OutputType::Integer),
            1024,
        );
        let next_sequence = Arc::clone(&io.next_sequence);
        io.external_cancelled.store(true, Ordering::Release);
        let error = io
            .emit("out", PortValue::Value(Value::Integer(1)))
            .unwrap_err()
            .to_string();
        assert!(error.contains("task group cancelled"), "{error}");
        assert_eq!(next_sequence.load(Ordering::Relaxed), 41);
        assert!(queues[0].try_recv().unwrap().is_none());
    }

    #[test]
    fn fanout_error_keeps_prior_delivery_and_stops_before_later_sinks() {
        let policies = vec![(BufferPolicy::Lossless, 1); 3];
        let (_scope, mut io, queues) = test_io(&policies, value_schema(OutputType::Integer), 1024);
        queues[1].close();

        let error = io
            .emit("out", PortValue::Value(Value::Integer(9)))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("graph edge was closed while its producer was active"),
            "{error}"
        );
        assert_eq!(
            queues[0].try_recv().unwrap().unwrap(),
            expected_event(0, 0, PortValue::Value(Value::Integer(9)), None,)
        );
        assert!(queues[1].try_recv().unwrap().is_none());
        assert!(queues[2].try_recv().unwrap().is_none());
        assert_eq!(io.next_sequence.load(Ordering::Relaxed), 42);
    }

    #[test]
    fn fanout_shares_envelope_via_arc_and_single_sink_stays_owned() {
        let (_single_scope, mut single_io, single_queues) = test_io(
            &[(BufferPolicy::Lossless, 2)],
            value_schema(OutputType::Text),
            1024,
        );
        single_io
            .emit("out", PortValue::Value(Value::String("single".into())))
            .unwrap();
        {
            let state = single_queues[0].state.lock().unwrap();
            assert!(
                matches!(state.items.front(), Some(QueuedEnvelope::Owned(_))),
                "single-sink emit should stay inline without Arc allocation"
            );
        }

        let policies = vec![(BufferPolicy::Lossless, 2); 3];
        let (_scope, mut io, queues) = test_io(&policies, value_schema(OutputType::Text), 1024);
        io.emit("out", PortValue::Value(Value::String("fanout".into())))
            .unwrap();

        let mut ptrs = Vec::with_capacity(queues.len());
        for (index, queue) in queues.iter().enumerate() {
            let state = queue.state.lock().unwrap();
            match state.items.front() {
                Some(QueuedEnvelope::Shared { event, input }) => {
                    assert_eq!(
                        input.as_ref(),
                        Some(&PortRef::new(format!("sink_{index:02}"), "in"))
                    );
                    assert_eq!(Arc::strong_count(event), 3);
                    ptrs.push(Arc::as_ptr(event));
                }
                _ => panic!("fan-out sink {index} must store a shared Arc envelope"),
            }
        }
        assert!(ptrs.windows(2).all(|pair| pair[0] == pair[1]));

        for (index, queue) in queues.iter().enumerate() {
            let event = queue.try_recv().unwrap().unwrap();
            assert_eq!(
                event.input.as_ref(),
                Some(&PortRef::new(format!("sink_{index:02}"), "in"))
            );
            assert_eq!(
                event.payload,
                PortValue::Value(Value::String("fanout".into()))
            );
            assert!(event.encoded_bytes.is_some());
        }
    }
}

#[cfg(test)]
mod terminal_order_tests {
    use super::*;

    fn terminal_event(port: &str, generation: u64, sequence: u64) -> EventEnvelope {
        EventEnvelope {
            port: PortRef::new("graph", port),
            input: None,
            generation,
            revision: 1,
            sequence,
            sensitivity: SensitivitySet::empty(),
            remote: None,
            payload: PortValue::Value(Value::String(port.to_owned())),
            encoded_bytes: None,
        }
    }

    #[test]
    fn streaming_returns_earliest_sequence_across_ready_terminals() {
        let scope = TaskScope::new(1, None).unwrap();
        let token = scope.cancellation_token();
        let terminal_a = BoundedQueue::new(4, BufferPolicy::Lossless);
        let terminal_b = BoundedQueue::new(4, BufferPolicy::Lossless);
        let terminals = vec![
            (PortRef::new("graph", "a"), Arc::clone(&terminal_a)),
            (PortRef::new("graph", "b"), Arc::clone(&terminal_b)),
        ];
        // B is emitted first (sequence 1), then A (sequence 2). Both are queued
        // before the consumer scans, so plan order alone would return A first.
        terminal_b
            .send(terminal_event("b", 1, 1), None, &token)
            .unwrap();
        terminal_a
            .send(terminal_event("a", 1, 2), None, &token)
            .unwrap();

        let first = next_terminal_event(&terminals, 1, 1).unwrap().unwrap();
        assert_eq!(first.port.port, "b");
        assert_eq!(first.sequence, 1);
        let second = next_terminal_event(&terminals, 1, 1).unwrap().unwrap();
        assert_eq!(second.port.port, "a");
        assert_eq!(second.sequence, 2);
        assert!(next_terminal_event(&terminals, 1, 1).unwrap().is_none());
    }

    #[test]
    fn streaming_skips_stale_events_before_ready_terminal_events() {
        let scope = TaskScope::new(1, None).unwrap();
        let token = scope.cancellation_token();
        let terminal_a = BoundedQueue::new(4, BufferPolicy::Lossless);
        let terminal_b = BoundedQueue::new(4, BufferPolicy::Lossless);
        let terminals = vec![
            (PortRef::new("graph", "a"), Arc::clone(&terminal_a)),
            (PortRef::new("graph", "b"), Arc::clone(&terminal_b)),
        ];
        terminal_a
            .send(terminal_event("a", 0, 1), None, &token)
            .unwrap();
        terminal_b
            .send(terminal_event("b", 1, 2), None, &token)
            .unwrap();

        let event = next_terminal_event(&terminals, 1, 1).unwrap().unwrap();
        assert_eq!(event.port.port, "b");
        assert_eq!(event.sequence, 2);
        assert!(next_terminal_event(&terminals, 1, 1).unwrap().is_none());
    }

    #[test]
    fn stale_terminal_events_are_counted_and_skipped() {
        let scope = TaskScope::new(1, None).unwrap();
        let token = scope.cancellation_token();
        let terminal = BoundedQueue::new(4, BufferPolicy::Lossless);
        let terminals = vec![(PortRef::new("graph", "a"), Arc::clone(&terminal))];
        terminal
            .send(terminal_event("a", 0, 1), None, &token)
            .unwrap();
        terminal
            .send(terminal_event("a", 1, 2), None, &token)
            .unwrap();

        let event = next_terminal_event(&terminals, 1, 1).unwrap().unwrap();
        assert_eq!(event.sequence, 2);
        assert_eq!(terminal.stale.load(Ordering::Relaxed), 1);
        assert!(next_terminal_event(&terminals, 1, 1).unwrap().is_none());
        assert_eq!(terminal.stale.load(Ordering::Relaxed), 1);
    }
}

#[cfg(test)]
mod activation_cache_tests {
    use super::*;

    #[test]
    fn working_directory_is_canonicalized_once_per_activation() {
        let directory = tempfile::tempdir().unwrap();
        let executor = RuntimeGraphExecutor::new(
            Registry::default(),
            RunOptions::new(directory.path().to_path_buf()),
        );
        let mut activation = ActivationCache::default();
        let first = executor
            .activation_working_directory(&mut activation)
            .unwrap()
            .to_path_buf();
        assert!(first.is_absolute());

        // Once the directory is gone, canonicalizing it again would fail. Every
        // later event of the same activation must reuse the first result.
        drop(directory);
        for _ in 0..1_000 {
            let again = executor
                .activation_working_directory(&mut activation)
                .unwrap()
                .to_path_buf();
            assert_eq!(again, first);
        }

        // A fresh activation canonicalizes again and therefore sees the deletion.
        let mut fresh = ActivationCache::default();
        assert!(executor.activation_working_directory(&mut fresh).is_err());
    }

    #[test]
    fn in_process_sensitivity_sets_skip_canonicalize_and_cache_static_labels() {
        let directory = tempfile::tempdir().unwrap();
        let manifest = serde_json::json!({
            "name": "json.get",
            "binary": "@execute-applet",
            "accepts_stdin": true,
            "parameters": {
                "document": {"type": "json"},
                "pointer": {"type": "string"}
            },
            "arguments": [{"literal": "json.get"}, {"literal": "--args"}, {"json_arguments": true}],
            "contract": {
                "version": 1,
                "backend": "in_process",
                "lifecycle": {"kind": "oneshot"},
                "output": {"type": "json", "encoding": "json"}
            }
        });
        let registry = Registry::from_sources(&[manifest.to_string()]).unwrap();
        let executor =
            RuntimeGraphExecutor::new(registry, RunOptions::new(directory.path().to_path_buf()));
        let call = Invocation {
            operation: "json.get".into(),
            direct: false,
            discard_stderr: false,
            parameters: BTreeMap::from([("pointer".into(), Value::String("/x".into()))]),
            binding: None,
            cache: false,
            sensitive_binding: false,
            status_binding: None,
            result_binding: None,
            retry: None,
            timeout_ms: None,
            kill_after_ms: None,
            timeout_signal: None,
        };
        let mut input_port = PortSchema::events(crate::contracts::ValueSchema {
            min_items: None,
            scalar_only: false,
            additional_properties: None,
            min_properties: None,
            max_properties: None,
            nonempty: false,
            kind: OutputType::Json,
            nullable: false,
            items: None,
            fields: BTreeMap::new(),
            required: Vec::new(),
            enum_values: None,
            single_line: false,
            minimum: None,
            pattern: None,
        });
        input_port.sensitivity = Sensitivity::Internal;
        let node = GraphNode::applet(
            "transform",
            call.clone(),
            BTreeMap::from([("pointer".into(), input_port)]),
            BTreeMap::new(),
        );
        let scope = TaskScope::new(1, None).unwrap();
        let mut io = input_cursor_tests::node_io(BTreeMap::new(), scope.cancellation_token());
        let mut activation = ActivationCache::default();

        // Remove the directory before the very first sensitivity computation:
        // an in-process node must never canonicalize its working directory.
        drop(directory);
        for _ in 0..100 {
            let (input_labels, invocation_labels) = executor
                .invocation_sensitivity_sets(&node, &call, &mut io, &mut activation)
                .unwrap();
            assert!(input_labels.contains(&Sensitivity::Internal));
            assert!(invocation_labels.contains(&Sensitivity::Internal));
            assert!(activation.working_directory.is_none());
            assert!(activation.static_sensitivities.is_some());
        }

        // Dynamic provenance added later must still merge with cached static labels.
        io.include_sensitivity_provenance(&SensitivitySet::from_label(Sensitivity::Confidential));
        let (input_labels, invocation_labels) = executor
            .invocation_sensitivity_sets(&node, &call, &mut io, &mut activation)
            .unwrap();
        assert!(input_labels.contains(&Sensitivity::Internal));
        assert!(input_labels.contains(&Sensitivity::Confidential));
        assert!(invocation_labels.contains(&Sensitivity::Confidential));
        assert!(activation.working_directory.is_none());
    }
}

#[cfg(test)]
mod issue_556_wait_tests {
    use super::input_cursor_tests::{enqueue, lossless_queue, node_io};
    use super::*;
    use std::time::Duration;

    /// Wire a node's inputs the way `GraphSession::start` does: each input
    /// queue notifies the node's input signal.
    fn wired_node(token: CancellationToken, queues: &[&Arc<BoundedQueue>]) -> NodeIo {
        let inputs = BTreeMap::from([(
            "events".to_owned(),
            queues
                .iter()
                .map(|queue| Arc::clone(queue))
                .collect::<Vec<_>>(),
        )]);
        let io = node_io(inputs, token);
        for queue in queues {
            queue.attach_observer(Arc::clone(&io.input_signal));
        }
        io
    }

    #[test]
    fn idle_multi_input_receive_does_not_poll() -> Result<()> {
        let scope = TaskScope::new(1, None)?;
        let first = lossless_queue();
        let second = lossless_queue();
        let mut io = wired_node(scope.cancellation_token(), &[&first, &second]);
        let started = Instant::now();
        assert!(io
            .recv_timeout("events", Duration::from_millis(300))?
            .is_none());
        assert!(
            started.elapsed() >= Duration::from_millis(280),
            "receive returned before its timeout"
        );
        let wakeups = io.input_signal.wakeups();
        assert!(
            wakeups <= 2,
            "idle receive returned {wakeups} times in 300 ms"
        );
        Ok(())
    }

    #[test]
    fn idle_timer_wait_returns_once_per_tick() -> Result<()> {
        let scope = TaskScope::new(1, None)?;
        let io = node_io(BTreeMap::new(), scope.cancellation_token());
        let started = Instant::now();
        let due = started + Duration::from_millis(300);
        let observed = io.input_signal.epoch();
        wait_for_timer_tick(&io, observed, due);
        assert!(
            started.elapsed() >= Duration::from_millis(280),
            "timer wait returned before its tick was due"
        );
        let wakeups = io.input_signal.wakeups();
        assert!(
            wakeups <= 2,
            "idle timer wait returned {wakeups} times in 300 ms"
        );
        Ok(())
    }

    #[test]
    fn cancelled_timer_wait_returns_promptly() -> Result<()> {
        let scope = TaskScope::new(1, None)?;
        let token = scope.cancellation_token();
        let io = node_io(BTreeMap::new(), token.clone());
        let node_wake = Arc::clone(&io.input_signal);
        token.on_cancel(Arc::new(move || node_wake.notify()));
        let waiter = thread::spawn(move || {
            let observed = io.input_signal.epoch();
            wait_for_timer_tick(&io, observed, Instant::now() + Duration::from_secs(30));
            io.is_cancelled()
        });
        thread::sleep(Duration::from_millis(100));
        let requested = Instant::now();
        token.request_cancel();
        let cancelled = waiter
            .join()
            .map_err(|_| anyhow!("waiter thread panicked"))?;
        assert!(cancelled, "the timer wait must see the cancellation");
        assert!(
            requested.elapsed() < Duration::from_millis(500),
            "cancelled timer wait did not return promptly"
        );
        Ok(())
    }

    #[test]
    fn multi_input_receive_wakes_on_push_and_close() -> Result<()> {
        let scope = TaskScope::new(1, None)?;
        let token = scope.cancellation_token();
        let first = lossless_queue();
        let second = lossless_queue();
        let mut io = wired_node(token.clone(), &[&first, &second]);
        let producer_first = Arc::clone(&first);
        let producer_second = Arc::clone(&second);
        let producer_token = token.clone();
        let producer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            enqueue(
                &producer_second,
                "source".into(),
                "events",
                7,
                &producer_token,
            );
            thread::sleep(Duration::from_millis(100));
            producer_first.close();
            producer_second.close();
        });
        let pushed = io.recv("events")?;
        let closed = io.recv("events")?;
        producer
            .join()
            .map_err(|_| anyhow!("producer thread panicked"))?;
        assert_eq!(pushed.map(|event| event.sequence), Some(7));
        assert!(closed.is_none(), "closed inputs must end the receive");
        let wakeups = io.input_signal.wakeups();
        assert!(
            wakeups <= 4,
            "push and close returned the receive {wakeups} times"
        );
        Ok(())
    }

    #[test]
    fn queue_consumer_wakes_on_push_and_close() -> Result<()> {
        let scope = TaskScope::new(1, None)?;
        let token = scope.cancellation_token();
        let queue = lossless_queue();
        let producer_queue = Arc::clone(&queue);
        let producer_token = token.clone();
        let producer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            enqueue(
                &producer_queue,
                "source".into(),
                "events",
                3,
                &producer_token,
            );
            thread::sleep(Duration::from_millis(100));
            producer_queue.close();
        });
        let pushed = queue.recv(&token)?;
        let closed = queue.recv(&token)?;
        producer
            .join()
            .map_err(|_| anyhow!("producer thread panicked"))?;
        assert_eq!(pushed.map(|event| event.sequence), Some(3));
        assert!(
            closed.is_none(),
            "a closed empty queue must end the receive"
        );
        let wakeups = queue.wakeups.load(Ordering::Relaxed);
        assert!(
            wakeups <= 3,
            "push and close woke the consumer {wakeups} times"
        );
        Ok(())
    }

    #[test]
    fn full_queue_producer_wakes_on_pop() -> Result<()> {
        let scope = TaskScope::new(1, None)?;
        let token = scope.cancellation_token();
        let queue = lossless_queue();
        enqueue(&queue, "fill".into(), "events", 1, &token);
        let producer_queue = Arc::clone(&queue);
        let producer_token = token.clone();
        let producer = thread::spawn(move || {
            enqueue(&producer_queue, "late".into(), "events", 2, &producer_token);
        });
        thread::sleep(Duration::from_millis(100));
        let first = queue.try_recv()?;
        producer
            .join()
            .map_err(|_| anyhow!("producer thread panicked"))?;
        let second = queue.try_recv()?;
        assert_eq!(first.map(|event| event.sequence), Some(1));
        assert_eq!(second.map(|event| event.sequence), Some(2));
        let wakeups = queue.wakeups.load(Ordering::Relaxed);
        assert!(
            wakeups <= 3,
            "a pop woke the full-queue producer {wakeups} times"
        );
        Ok(())
    }

    #[test]
    fn blocked_queue_receive_returns_promptly_after_cancel() -> Result<()> {
        let scope = TaskScope::new(1, None)?;
        let token = scope.cancellation_token();
        let queue = lossless_queue();
        BoundedQueue::wake_on_cancel(&queue, &token);
        let waiter_queue = Arc::clone(&queue);
        let waiter_token = token.clone();
        let waiter = thread::spawn(move || {
            let started = Instant::now();
            let failed = waiter_queue.recv(&waiter_token).is_err();
            (failed, started.elapsed())
        });
        thread::sleep(Duration::from_millis(100));
        token.request_cancel();
        let (failed, elapsed) = waiter
            .join()
            .map_err(|_| anyhow!("waiter thread panicked"))?;
        assert!(failed, "a cancelled receive must fail");
        assert!(
            elapsed < Duration::from_secs(1),
            "cancelled queue receive returned after {elapsed:?}"
        );
        Ok(())
    }

    #[test]
    fn blocked_multi_input_receive_returns_promptly_after_cancel() -> Result<()> {
        let scope = TaskScope::new(1, None)?;
        let token = scope.cancellation_token();
        let first = lossless_queue();
        let second = lossless_queue();
        let mut io = wired_node(token.clone(), &[&first, &second]);
        let node_wake = Arc::clone(&io.input_signal);
        token.on_cancel(Arc::new(move || node_wake.notify()));
        let waiter = thread::spawn(move || {
            let started = Instant::now();
            let failed = io.recv("events").is_err();
            (failed, started.elapsed())
        });
        thread::sleep(Duration::from_millis(100));
        token.request_cancel();
        let (failed, elapsed) = waiter
            .join()
            .map_err(|_| anyhow!("waiter thread panicked"))?;
        assert!(failed, "a cancelled receive must fail");
        assert!(
            elapsed < Duration::from_secs(1),
            "cancelled multi-input receive returned after {elapsed:?}"
        );
        Ok(())
    }

    /// Store into the external flag exactly as the signal handler does: no
    /// notify call. The watcher must carry it to the blocked receive.
    #[test]
    fn external_flag_store_wakes_blocked_queue_receive_within_bound() -> Result<()> {
        let scope = TaskScope::new(1, None)?;
        let token = scope.cancellation_token();
        let external = Arc::new(AtomicBool::new(false));
        let watch = ExternalCancelWatch::start(token.clone(), Arc::clone(&external))?;
        let queue = lossless_queue();
        BoundedQueue::wake_on_cancel(&queue, &token);
        let waiter_queue = Arc::clone(&queue);
        let waiter_token = token.clone();
        let waiter = thread::spawn(move || waiter_queue.recv(&waiter_token).is_err());
        thread::sleep(Duration::from_millis(100));
        let stored = Instant::now();
        external.store(true, Ordering::Release);
        let failed = waiter
            .join()
            .map_err(|_| anyhow!("waiter thread panicked"))?;
        let elapsed = stored.elapsed();
        assert!(failed, "an external cancel must fail the receive");
        assert!(
            elapsed < Duration::from_millis(150),
            "external cancel woke the queue receive after {elapsed:?}"
        );
        drop(watch);
        Ok(())
    }

    #[test]
    fn external_flag_store_wakes_blocked_multi_input_receive_within_bound() -> Result<()> {
        let scope = TaskScope::new(1, None)?;
        let token = scope.cancellation_token();
        let external = Arc::new(AtomicBool::new(false));
        let watch = ExternalCancelWatch::start(token.clone(), Arc::clone(&external))?;
        let first = lossless_queue();
        let second = lossless_queue();
        let mut io = wired_node(token.clone(), &[&first, &second]);
        let node_wake = Arc::clone(&io.input_signal);
        token.on_cancel(Arc::new(move || node_wake.notify()));
        let waiter = thread::spawn(move || io.recv("events").is_err());
        thread::sleep(Duration::from_millis(100));
        let stored = Instant::now();
        external.store(true, Ordering::Release);
        let failed = waiter
            .join()
            .map_err(|_| anyhow!("waiter thread panicked"))?;
        let elapsed = stored.elapsed();
        assert!(failed, "an external cancel must fail the receive");
        assert!(
            elapsed < Duration::from_millis(150),
            "external cancel woke the multi-input receive after {elapsed:?}"
        );
        drop(watch);
        Ok(())
    }

    /// The watcher holds a clone of the external flag. Once the session's
    /// watcher is dropped, the thread has been joined and that clone is gone.
    #[test]
    fn dropped_cancel_watcher_releases_its_thread_and_clone() -> Result<()> {
        let scope = TaskScope::new(1, None)?;
        let token = scope.cancellation_token();
        let external = Arc::new(AtomicBool::new(false));
        let base = Arc::strong_count(&external);
        let watch = ExternalCancelWatch::start(token, Arc::clone(&external))?;
        assert_eq!(Arc::strong_count(&external), base + 1);
        drop(watch);
        assert_eq!(Arc::strong_count(&external), base);
        Ok(())
    }
}
