//! Typed event-source contract, decoders, coalescing, and supervision (issue #329).
//!
//! This module defines the pure building blocks of the `execute.event-source/1`
//! contract:
//!
//! - [`CoalescePolicy`] and [`Coalescer<T>`] for bounding bursts when producers
//!   outpace consumers.
//! - [`EventSourceKind`], [`BackoffPolicy`], [`EventSourceContract`], and
//!   [`TypedEvent`], matching `docs/schemas/event-source.v1.schema.json`.
//! - Typed parsers and stateful decoders for D-Bus (`dbus-monitor`), udev
//!   (`udevadm monitor --property`), NetworkManager (`nmcli monitor`), PipeWire
//!   (`pw-dump --monitor`), systemd (`journalctl -o json`), and `fs.watch`.
//! - [`SupervisionPolicy`], [`ProducerState`], [`LifecycleEvent`],
//!   [`StopSignal`], and [`SupervisedProducer<F>`] for supervising producer
//!   sessions across transient disconnects with exponential backoff, healthy
//!   window resets, bounded restart limits, coalescing, and cooperative stop
//!   with zero busy-wait polling.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::str::FromStr;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Current schema version for [`EventSourceContract`].
pub const EVENT_SOURCE_CONTRACT_VERSION: u32 = 1;

/// Wire protocol identifier for [`TypedEvent`].
pub const EVENT_SOURCE_PROTOCOL: &str = "execute.event-source/1";

/// How a queue of pending events is bounded when producers outpace the consumer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CoalescePolicy {
    /// Keep only the most recent pending event.
    LatestOnly,
    /// Keep at most `capacity` pending events; when full, the oldest is dropped.
    /// A capacity of zero behaves as one.
    DropOldest { capacity: usize },
}

/// A queue of pending events that applies a [`CoalescePolicy`] on every push.
#[derive(Debug, Clone)]
pub struct Coalescer<T> {
    policy: CoalescePolicy,
    queue: VecDeque<T>,
    dropped: usize,
}

impl<T> Coalescer<T> {
    /// Creates an empty queue governed by `policy`.
    pub fn new(policy: CoalescePolicy) -> Self {
        Self {
            policy,
            queue: VecDeque::new(),
            dropped: 0,
        }
    }

    /// Returns the active coalescing policy.
    pub fn policy(&self) -> CoalescePolicy {
        self.policy
    }

    /// Appends `event`, dropping the oldest pending events the policy requires.
    /// Returns how many older events were dropped by this push.
    pub fn push(&mut self, event: T) -> usize {
        let limit = match self.policy {
            CoalescePolicy::LatestOnly => 1,
            CoalescePolicy::DropOldest { capacity } => capacity.max(1),
        };
        let mut dropped_now = 0;
        while self.queue.len() >= limit {
            self.queue.pop_front();
            dropped_now += 1;
        }
        self.queue.push_back(event);
        self.dropped += dropped_now;
        dropped_now
    }

    /// Removes and returns the oldest pending event, if any.
    pub fn pop(&mut self) -> Option<T> {
        self.queue.pop_front()
    }

    /// Drains all pending events in oldest-to-newest order.
    pub fn drain(&mut self) -> Vec<T> {
        self.queue.drain(..).collect()
    }

    /// Number of pending events.
    pub fn len(&self) -> usize {
        self.queue.len()
    }

    /// True when no event is pending.
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// Total number of events dropped by the policy since creation.
    pub fn dropped(&self) -> usize {
        self.dropped
    }
}

/// Supported typed event-source producer families.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventSourceKind {
    Dbus,
    Udev,
    NetworkManager,
    #[serde(rename = "pipewire")]
    PipeWire,
    Systemd,
    FsWatch,
}

impl EventSourceKind {
    /// Canonical string identifier matching JSON serialization and schema enums.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dbus => "dbus",
            Self::Udev => "udev",
            Self::NetworkManager => "network_manager",
            Self::PipeWire => "pipewire",
            Self::Systemd => "systemd",
            Self::FsWatch => "fs_watch",
        }
    }

    /// Default schema identifier for contracts of this source kind.
    pub fn default_schema(self) -> String {
        format!("execute.event-source.{}/1", self.as_str())
    }
}

impl fmt::Display for EventSourceKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for EventSourceKind {
    type Err = EventSourceError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "dbus" => Ok(Self::Dbus),
            "udev" => Ok(Self::Udev),
            "network_manager" => Ok(Self::NetworkManager),
            "pipewire" => Ok(Self::PipeWire),
            "systemd" => Ok(Self::Systemd),
            "fs_watch" | "fs.watch" => Ok(Self::FsWatch),
            other => Err(EventSourceError::InvalidContract(format!(
                "unknown event source kind: {other}"
            ))),
        }
    }
}

/// Errors produced while validating contracts or decoding typed events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventSourceError {
    InvalidContract(String),
    MalformedEvent {
        kind: EventSourceKind,
        reason: String,
    },
    Serialization(String),
}

impl fmt::Display for EventSourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidContract(reason) => write!(f, "invalid event-source contract: {reason}"),
            Self::MalformedEvent { kind, reason } => {
                write!(f, "malformed {kind} event: {reason}")
            }
            Self::Serialization(reason) => {
                write!(f, "event-source JSON error: {reason}")
            }
        }
    }
}

impl std::error::Error for EventSourceError {}

/// Exponential reconnect backoff policy with a hard ceiling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackoffPolicy {
    pub initial_ms: u64,
    pub max_ms: u64,
    pub multiplier: u32,
}

impl Default for BackoffPolicy {
    fn default() -> Self {
        Self {
            initial_ms: 100,
            max_ms: 60_000,
            multiplier: 2,
        }
    }
}

impl BackoffPolicy {
    /// Returns the backoff delay for a 1-based restart attempt.
    /// Attempt `0` returns [`Duration::ZERO`].
    pub fn delay_for_attempt(&self, attempt: u32) -> Duration {
        if attempt == 0 {
            return Duration::ZERO;
        }
        let mult = u64::from(self.multiplier.max(1));
        let mut delay = self.initial_ms;
        for _ in 1..attempt {
            delay = delay.saturating_mul(mult).min(self.max_ms);
            if delay >= self.max_ms {
                break;
            }
        }
        Duration::from_millis(delay.min(self.max_ms))
    }

    /// Validates backoff bounds.
    pub fn validate(&self) -> Result<(), EventSourceError> {
        if self.initial_ms == 0 {
            return Err(EventSourceError::InvalidContract(
                "backoff.initial_ms must be >= 1".to_string(),
            ));
        }
        if self.max_ms < self.initial_ms {
            return Err(EventSourceError::InvalidContract(
                "backoff.max_ms must be >= backoff.initial_ms".to_string(),
            ));
        }
        if self.multiplier == 0 {
            return Err(EventSourceError::InvalidContract(
                "backoff.multiplier must be >= 1".to_string(),
            ));
        }
        Ok(())
    }
}

/// Declarative contract describing an event source and its supervision rules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventSourceContract {
    pub version: u32,
    pub kind: EventSourceKind,
    pub schema: String,
    pub coalesce_policy: CoalescePolicy,
    pub backoff: BackoffPolicy,
    pub max_restarts: Option<u32>,
    pub health_timeout_ms: u64,
}

impl EventSourceContract {
    /// Builds a default contract for `kind`.
    pub fn default_for(kind: EventSourceKind) -> Self {
        Self {
            version: EVENT_SOURCE_CONTRACT_VERSION,
            kind,
            schema: kind.default_schema(),
            coalesce_policy: CoalescePolicy::LatestOnly,
            backoff: BackoffPolicy::default(),
            max_restarts: Some(5),
            health_timeout_ms: 30_000,
        }
    }

    /// Validates all contract invariants against the published schema rules.
    pub fn validate(&self) -> Result<(), EventSourceError> {
        if self.version != EVENT_SOURCE_CONTRACT_VERSION {
            return Err(EventSourceError::InvalidContract(format!(
                "unsupported contract version {}; expected {EVENT_SOURCE_CONTRACT_VERSION}",
                self.version
            )));
        }
        if self.schema.trim().is_empty() {
            return Err(EventSourceError::InvalidContract(
                "schema must be non-empty".to_string(),
            ));
        }
        self.backoff.validate()?;
        if self.health_timeout_ms == 0 {
            return Err(EventSourceError::InvalidContract(
                "health_timeout_ms must be >= 1".to_string(),
            ));
        }
        Ok(())
    }

    /// Validates and serializes this contract as JSON.
    pub fn to_json(&self) -> Result<String, EventSourceError> {
        self.validate()?;
        serde_json::to_string(self).map_err(|e| EventSourceError::Serialization(e.to_string()))
    }

    /// Deserializes and validates a contract from JSON.
    pub fn from_json(input: &str) -> Result<Self, EventSourceError> {
        let contract: Self = serde_json::from_str(input)
            .map_err(|e| EventSourceError::Serialization(e.to_string()))?;
        contract.validate()?;
        Ok(contract)
    }
}

/// Envelope for a typed event emitted under protocol `execute.event-source/1`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TypedEvent {
    pub protocol: String,
    pub source: String,
    pub kind: EventSourceKind,
    pub topic: String,
    pub sequence: u64,
    pub timestamp_ms: u64,
    pub coalesced_count: u64,
    pub payload: Value,
}

impl TypedEvent {
    /// Constructs a new `execute.event-source/1` event envelope.
    pub fn new(
        source: impl Into<String>,
        kind: EventSourceKind,
        topic: impl Into<String>,
        sequence: u64,
        timestamp_ms: u64,
        payload: Value,
    ) -> Self {
        Self {
            protocol: EVENT_SOURCE_PROTOCOL.to_string(),
            source: source.into(),
            kind,
            topic: topic.into(),
            sequence,
            timestamp_ms,
            coalesced_count: 0,
            payload,
        }
    }

    /// Sets `coalesced_count` on this event.
    pub fn with_coalesced_count(mut self, count: u64) -> Self {
        self.coalesced_count = count;
        self
    }

    /// Serializes this event to a JSON object string.
    pub fn to_json(&self) -> Result<String, EventSourceError> {
        serde_json::to_string(self).map_err(|e| EventSourceError::Serialization(e.to_string()))
    }

    /// Deserializes an event from a JSON object string.
    pub fn from_json(input: &str) -> Result<Self, EventSourceError> {
        serde_json::from_str(input).map_err(|e| EventSourceError::Serialization(e.to_string()))
    }
}

fn malformed(kind: EventSourceKind, reason: impl Into<String>) -> EventSourceError {
    EventSourceError::MalformedEvent {
        kind,
        reason: reason.into(),
    }
}

fn serialize_payload<T: Serialize>(
    kind: EventSourceKind,
    payload: &T,
) -> Result<Value, EventSourceError> {
    serde_json::to_value(payload).map_err(|e| malformed(kind, e.to_string()))
}

// ---------------------------------------------------------------------------
// D-Bus signals (`dbus-monitor`)
// ---------------------------------------------------------------------------

/// Decoded D-Bus signal event payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DbusSignal {
    pub interface: String,
    pub member: String,
    pub path: String,
    pub sender: Option<String>,
    pub args: Vec<Value>,
}

/// Parses a single `dbus-monitor` signal header line (with optional inline
/// typed arguments after `member=<name>`).
pub fn parse_dbus_monitor_line(line: &str) -> Result<DbusSignal, EventSourceError> {
    let trimmed = line.trim();
    let Some(rest) = trimmed.strip_prefix("signal ") else {
        return Err(malformed(
            EventSourceKind::Dbus,
            "line does not start with 'signal '",
        ));
    };

    let mut sender: Option<String> = None;
    let mut path: Option<String> = None;
    let mut interface: Option<String> = None;
    let mut member: Option<String> = None;
    let mut args = Vec::new();

    for segment in rest.split(';') {
        let seg = segment.trim();
        if seg.is_empty() {
            continue;
        }
        if let Some(val) = seg.strip_prefix("interface=") {
            let trimmed_val = val.trim();
            if !trimmed_val.is_empty() {
                interface = Some(trimmed_val.to_string());
            }
            continue;
        }
        if let Some(val) = seg.strip_prefix("member=") {
            let val = val.trim();
            match val.split_once(char::is_whitespace) {
                Some((name, tail)) => {
                    if !name.is_empty() {
                        member = Some(name.to_string());
                    }
                    args.extend(parse_inline_dbus_args(tail));
                }
                None => {
                    if !val.is_empty() {
                        member = Some(val.to_string());
                    }
                }
            }
            continue;
        }
        if let Some(idx) = seg.find("sender=") {
            let after_sender = &seg[idx + "sender=".len()..];
            if !after_sender.starts_with("(null") {
                let token = after_sender
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .trim_matches(';');
                if !token.is_empty() {
                    sender = Some(token.to_string());
                }
            }
        }
        if let Some(idx) = seg.find("path=") {
            let after_path = &seg[idx + "path=".len()..];
            let token = after_path
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_matches(';');
            if !token.is_empty() {
                path = Some(token.to_string());
            }
        }
    }

    let interface =
        interface.ok_or_else(|| malformed(EventSourceKind::Dbus, "missing interface field"))?;
    let member = member.ok_or_else(|| malformed(EventSourceKind::Dbus, "missing member field"))?;
    let path = path.ok_or_else(|| malformed(EventSourceKind::Dbus, "missing path field"))?;

    Ok(DbusSignal {
        interface,
        member,
        path,
        sender,
        args,
    })
}

fn parse_quoted_string(input: &str) -> Option<(String, &str)> {
    let rest = input.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = rest.char_indices();
    while let Some((idx, ch)) = chars.next() {
        match ch {
            '\\' => {
                let (_, escaped) = chars.next()?;
                match escaped {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    other => out.push(other),
                }
            }
            '"' => return Some((out, &rest[idx + 1..])),
            other => out.push(other),
        }
    }
    None
}

fn parse_dbus_typed_value(input: &str) -> Option<(Value, &str)> {
    let s = input.trim_start();
    if s.is_empty() {
        return None;
    }
    for prefix in ["string ", "object path ", "signature "] {
        if let Some(after) = s.strip_prefix(prefix) {
            let (text, rem) = parse_quoted_string(after.trim_start())?;
            return Some((Value::String(text), rem));
        }
    }
    if let Some(after) = s.strip_prefix("boolean ") {
        let after = after.trim_start();
        let (tok, rem) = match after.split_once(char::is_whitespace) {
            Some((t, r)) => (t, r),
            None => (after, ""),
        };
        return match tok {
            "true" => Some((Value::Bool(true), rem)),
            "false" => Some((Value::Bool(false), rem)),
            _ => None,
        };
    }
    for prefix in ["byte ", "uint16 ", "uint32 ", "uint64 "] {
        if let Some(after) = s.strip_prefix(prefix) {
            let after = after.trim_start();
            let (tok, rem) = match after.split_once(char::is_whitespace) {
                Some((t, r)) => (t, r),
                None => (after, ""),
            };
            let n = tok.parse::<u64>().ok()?;
            return Some((Value::from(n), rem));
        }
    }
    for prefix in ["int16 ", "int32 ", "int64 "] {
        if let Some(after) = s.strip_prefix(prefix) {
            let after = after.trim_start();
            let (tok, rem) = match after.split_once(char::is_whitespace) {
                Some((t, r)) => (t, r),
                None => (after, ""),
            };
            let n = tok.parse::<i64>().ok()?;
            return Some((Value::from(n), rem));
        }
    }
    if let Some(after) = s.strip_prefix("double ") {
        let after = after.trim_start();
        let (tok, rem) = match after.split_once(char::is_whitespace) {
            Some((t, r)) => (t, r),
            None => (after, ""),
        };
        let n = tok.parse::<f64>().ok()?;
        let num = serde_json::Number::from_f64(n)?;
        return Some((Value::Number(num), rem));
    }
    None
}

fn parse_inline_dbus_args(input: &str) -> Vec<Value> {
    let mut args = Vec::new();
    let mut cursor = input.trim();
    while !cursor.is_empty() {
        let Some((val, rem)) = parse_dbus_typed_value(cursor) else {
            args.push(Value::String(cursor.to_string()));
            break;
        };
        args.push(val);
        cursor = rem.trim_start();
    }
    args
}

/// Stateful decoder that assembles single-line or multi-line `dbus-monitor`
/// signals into sequenced [`TypedEvent`] envelopes.
#[derive(Debug, Clone)]
pub struct DbusDecoder {
    source: String,
    next_sequence: u64,
    pending: Option<DbusSignal>,
}

impl DbusDecoder {
    pub fn new(source: impl Into<String>) -> Self {
        Self {
            source: source.into(),
            next_sequence: 1,
            pending: None,
        }
    }

    /// Consumes one line from `dbus-monitor`. Returns `Ok(Some(event))` when a
    /// complete signal is flushed by a blank line or the start of the next
    /// signal.
    pub fn decode_line(
        &mut self,
        line: &str,
        timestamp_ms: u64,
    ) -> Result<Option<TypedEvent>, EventSourceError> {
        let is_indented = line.starts_with([' ', '\t']);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return self.flush(timestamp_ms);
        }
        if trimmed.starts_with("signal ") {
            let next_signal = parse_dbus_monitor_line(trimmed)?;
            let prev = self.pending.replace(next_signal);
            return match prev {
                Some(sig) => self.wrap_signal(sig, timestamp_ms).map(Some),
                None => Ok(None),
            };
        }
        if trimmed.starts_with("method call ")
            || trimmed.starts_with("method return ")
            || trimmed.starts_with("error ")
        {
            return self.flush(timestamp_ms);
        }
        if is_indented {
            if let Some(pending) = &mut self.pending {
                let value = match parse_dbus_typed_value(trimmed) {
                    Some((v, _)) => v,
                    None => Value::String(trimmed.to_string()),
                };
                pending.args.push(value);
                return Ok(None);
            }
        }
        Err(malformed(
            EventSourceKind::Dbus,
            format!("unrecognized dbus-monitor line: {trimmed}"),
        ))
    }

    /// Flushes any buffered signal at end-of-stream.
    pub fn flush(&mut self, timestamp_ms: u64) -> Result<Option<TypedEvent>, EventSourceError> {
        match self.pending.take() {
            Some(sig) => self.wrap_signal(sig, timestamp_ms).map(Some),
            None => Ok(None),
        }
    }

    fn wrap_signal(
        &mut self,
        signal: DbusSignal,
        timestamp_ms: u64,
    ) -> Result<TypedEvent, EventSourceError> {
        let topic = format!("{}.{}", signal.interface, signal.member);
        let payload = serialize_payload(EventSourceKind::Dbus, &signal)?;
        let seq = self.next_sequence;
        self.next_sequence = self.next_sequence.saturating_add(1);
        Ok(TypedEvent::new(
            self.source.clone(),
            EventSourceKind::Dbus,
            topic,
            seq,
            timestamp_ms,
            payload,
        ))
    }
}

// ---------------------------------------------------------------------------
// udev (`udevadm monitor --property`)
// ---------------------------------------------------------------------------

/// Decoded udev device event payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UdevEvent {
    pub action: String,
    pub devpath: String,
    pub subsystem: String,
    pub properties: BTreeMap<String, String>,
}

fn parse_udev_header_line(line: &str) -> Option<(String, String, Option<String>)> {
    if !(line.starts_with("UDEV") || line.starts_with("KERNEL")) {
        return None;
    }
    let (_, after_bracket) = line.split_once(']')?;
    let mut parts = after_bracket.split_whitespace();
    let action = parts.next()?.to_string();
    let devpath = parts.next()?.to_string();
    let subsystem = parts
        .next()
        .map(|s| s.trim_start_matches('(').trim_end_matches(')').to_string())
        .filter(|s| !s.is_empty());
    Some((action, devpath, subsystem))
}

/// Parses a single `udevadm monitor --property` stanza (with or without its
/// leading `UDEV [...]` or `KERNEL [...]` header line).
pub fn parse_udevadm_monitor_stanza(stanza: &str) -> Result<UdevEvent, EventSourceError> {
    let mut header_action: Option<String> = None;
    let mut header_devpath: Option<String> = None;
    let mut header_subsystem: Option<String> = None;
    let mut properties = BTreeMap::new();
    let mut saw_content = false;

    for raw_line in stanza.lines() {
        let line = raw_line.trim_end_matches('\r');
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        saw_content = true;
        if let Some((action, devpath, subsystem)) = parse_udev_header_line(trimmed) {
            header_action = Some(action);
            header_devpath = Some(devpath);
            header_subsystem = subsystem;
            continue;
        }
        if let Some((key, value)) = trimmed.split_once('=') {
            let key = key.trim();
            if key.is_empty()
                || !key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.')
            {
                return Err(malformed(
                    EventSourceKind::Udev,
                    format!("invalid property key: {key}"),
                ));
            }
            properties.insert(key.to_string(), value.to_string());
            continue;
        }
        return Err(malformed(
            EventSourceKind::Udev,
            format!("unrecognized udevadm line: {trimmed}"),
        ));
    }

    if !saw_content {
        return Err(malformed(EventSourceKind::Udev, "empty udev stanza"));
    }

    let action = properties
        .get("ACTION")
        .cloned()
        .or(header_action)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| malformed(EventSourceKind::Udev, "missing ACTION"))?;
    let devpath = properties
        .get("DEVPATH")
        .cloned()
        .or(header_devpath)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| malformed(EventSourceKind::Udev, "missing DEVPATH"))?;
    let subsystem = properties
        .get("SUBSYSTEM")
        .cloned()
        .or(header_subsystem)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| malformed(EventSourceKind::Udev, "missing SUBSYSTEM"))?;

    Ok(UdevEvent {
        action,
        devpath,
        subsystem,
        properties,
    })
}

/// Stateful decoder for `udevadm monitor --property` stanzas.
#[derive(Debug, Clone)]
pub struct UdevDecoder {
    source: String,
    next_sequence: u64,
    buffer: Vec<String>,
}

impl UdevDecoder {
    pub fn new(source: impl Into<String>) -> Self {
        Self {
            source: source.into(),
            next_sequence: 1,
            buffer: Vec::new(),
        }
    }

    /// Decodes a complete stanza into a [`TypedEvent`].
    pub fn decode_stanza(
        &mut self,
        stanza: &str,
        timestamp_ms: u64,
    ) -> Result<TypedEvent, EventSourceError> {
        let event = parse_udevadm_monitor_stanza(stanza)?;
        self.wrap_event(event, timestamp_ms)
    }

    /// Buffers lines until a blank line terminates the current stanza.
    pub fn decode_line(
        &mut self,
        line: &str,
        timestamp_ms: u64,
    ) -> Result<Option<TypedEvent>, EventSourceError> {
        if line.trim().is_empty() {
            return self.flush(timestamp_ms);
        }
        self.buffer.push(line.to_string());
        Ok(None)
    }

    /// Parses and emits any buffered stanza lines at end-of-stream.
    pub fn flush(&mut self, timestamp_ms: u64) -> Result<Option<TypedEvent>, EventSourceError> {
        if self.buffer.is_empty() {
            return Ok(None);
        }
        let stanza = self.buffer.join("\n");
        self.buffer.clear();
        self.decode_stanza(&stanza, timestamp_ms).map(Some)
    }

    fn wrap_event(
        &mut self,
        event: UdevEvent,
        timestamp_ms: u64,
    ) -> Result<TypedEvent, EventSourceError> {
        let topic = format!("{}.{}", event.subsystem, event.action);
        let payload = serialize_payload(EventSourceKind::Udev, &event)?;
        let seq = self.next_sequence;
        self.next_sequence = self.next_sequence.saturating_add(1);
        Ok(TypedEvent::new(
            self.source.clone(),
            EventSourceKind::Udev,
            topic,
            seq,
            timestamp_ms,
            payload,
        ))
    }
}

// ---------------------------------------------------------------------------
// NetworkManager (`nmcli monitor`)
// ---------------------------------------------------------------------------

/// Decoded NetworkManager state event payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkManagerEvent {
    pub device: Option<String>,
    pub event: String,
    pub state: String,
}

fn strip_ascii_prefix_ignore_case<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
    if input.len() < prefix.len() {
        return None;
    }
    let (head, tail) = input.split_at(prefix.len());
    head.eq_ignore_ascii_case(prefix).then_some(tail)
}

fn extract_single_quoted(input: &str) -> Option<&str> {
    let (_, after_open) = input.split_once('\'')?;
    let (inner, _) = after_open.split_once('\'')?;
    (!inner.is_empty()).then_some(inner)
}

/// Parses one line emitted by `nmcli monitor`.
pub fn parse_nmcli_monitor_line(line: &str) -> Result<NetworkManagerEvent, EventSourceError> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Err(malformed(
            EventSourceKind::NetworkManager,
            "empty nmcli monitor line",
        ));
    }
    if let Some(rest) = strip_ascii_prefix_ignore_case(trimmed, "networkmanager is now in the ") {
        let state = extract_single_quoted(rest).ok_or_else(|| {
            malformed(
                EventSourceKind::NetworkManager,
                "missing quoted global state",
            )
        })?;
        return Ok(NetworkManagerEvent {
            device: None,
            event: "global_state".to_string(),
            state: state.to_string(),
        });
    }
    if let Some(rest) = strip_ascii_prefix_ignore_case(trimmed, "connectivity is now ") {
        let state = extract_single_quoted(rest).ok_or_else(|| {
            malformed(
                EventSourceKind::NetworkManager,
                "missing quoted connectivity state",
            )
        })?;
        return Ok(NetworkManagerEvent {
            device: None,
            event: "connectivity".to_string(),
            state: state.to_string(),
        });
    }

    let (device_raw, msg_raw) = trimmed.split_once(':').ok_or_else(|| {
        malformed(
            EventSourceKind::NetworkManager,
            "expected '<device>: <state>' format",
        )
    })?;
    let device = device_raw.trim();
    let msg = msg_raw.trim();
    if device.is_empty() || device.chars().any(char::is_whitespace) {
        return Err(malformed(
            EventSourceKind::NetworkManager,
            format!("invalid device name: {device}"),
        ));
    }
    if msg.is_empty() {
        return Err(malformed(
            EventSourceKind::NetworkManager,
            "missing state/event message after ':'",
        ));
    }

    let (event, state) = if let Some(rest) = msg.strip_prefix("using connection ") {
        let conn = rest.trim().trim_matches('\'');
        if conn.is_empty() {
            return Err(malformed(
                EventSourceKind::NetworkManager,
                "empty connection name",
            ));
        }
        ("connection_changed".to_string(), conn.to_string())
    } else if let Some(rest) = msg.strip_prefix("connection profile ") {
        let profile = rest.trim();
        if profile.is_empty() {
            return Err(malformed(
                EventSourceKind::NetworkManager,
                "empty connection profile description",
            ));
        }
        ("profile_changed".to_string(), profile.to_string())
    } else {
        ("state_changed".to_string(), msg.to_string())
    };

    Ok(NetworkManagerEvent {
        device: Some(device.to_string()),
        event,
        state,
    })
}

/// Stateful decoder for `nmcli monitor` lines.
#[derive(Debug, Clone)]
pub struct NetworkManagerDecoder {
    source: String,
    next_sequence: u64,
}

impl NetworkManagerDecoder {
    pub fn new(source: impl Into<String>) -> Self {
        Self {
            source: source.into(),
            next_sequence: 1,
        }
    }

    pub fn decode_line(
        &mut self,
        line: &str,
        timestamp_ms: u64,
    ) -> Result<TypedEvent, EventSourceError> {
        let event = parse_nmcli_monitor_line(line)?;
        let topic = match &event.device {
            Some(device) => format!("{device}.{}", event.event),
            None => format!("global.{}", event.event),
        };
        let payload = serialize_payload(EventSourceKind::NetworkManager, &event)?;
        let seq = self.next_sequence;
        self.next_sequence = self.next_sequence.saturating_add(1);
        Ok(TypedEvent::new(
            self.source.clone(),
            EventSourceKind::NetworkManager,
            topic,
            seq,
            timestamp_ms,
            payload,
        ))
    }
}

// ---------------------------------------------------------------------------
// PipeWire (`pw-dump --monitor`)
// ---------------------------------------------------------------------------

/// Decoded PipeWire graph object event payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PipeWireEvent {
    pub id: u64,
    #[serde(rename = "type")]
    pub object_type: String,
    pub node_name: Option<String>,
    pub media_class: Option<String>,
    pub props: Value,
}

/// Parses a single JSON object emitted by `pw-dump --monitor` (supporting both
/// nested `info.props` and flattened `props` layouts).
pub fn parse_pipewire_event_json(input: &str) -> Result<PipeWireEvent, EventSourceError> {
    let value: Value = serde_json::from_str(input.trim())
        .map_err(|e| malformed(EventSourceKind::PipeWire, e.to_string()))?;
    let obj = value
        .as_object()
        .ok_or_else(|| malformed(EventSourceKind::PipeWire, "expected a JSON object"))?;
    let id = obj
        .get("id")
        .and_then(Value::as_u64)
        .ok_or_else(|| malformed(EventSourceKind::PipeWire, "missing integer 'id' field"))?;
    let object_type = obj
        .get("type")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| malformed(EventSourceKind::PipeWire, "missing string 'type' field"))?
        .to_string();

    let props = match obj
        .get("info")
        .and_then(Value::as_object)
        .and_then(|info| info.get("props"))
        .or_else(|| obj.get("props"))
    {
        Some(Value::Object(map)) => Value::Object(map.clone()),
        Some(_) => {
            return Err(malformed(
                EventSourceKind::PipeWire,
                "'props' must be a JSON object",
            ));
        }
        None => Value::Object(Map::new()),
    };

    let props_obj = props.as_object();
    let node_name = props_obj
        .and_then(|p| p.get("node.name"))
        .or_else(|| obj.get("node_name"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let media_class = props_obj
        .and_then(|p| p.get("media.class"))
        .or_else(|| obj.get("media_class"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    Ok(PipeWireEvent {
        id,
        object_type,
        node_name,
        media_class,
        props,
    })
}

/// Stateful decoder for PipeWire JSON events.
#[derive(Debug, Clone)]
pub struct PipeWireDecoder {
    source: String,
    next_sequence: u64,
}

impl PipeWireDecoder {
    pub fn new(source: impl Into<String>) -> Self {
        Self {
            source: source.into(),
            next_sequence: 1,
        }
    }

    pub fn decode_line(
        &mut self,
        line: &str,
        timestamp_ms: u64,
    ) -> Result<TypedEvent, EventSourceError> {
        let event = parse_pipewire_event_json(line)?;
        let topic = match &event.media_class {
            Some(media_class) => format!("{}:{media_class}", event.object_type),
            None => event.object_type.clone(),
        };
        let payload = serialize_payload(EventSourceKind::PipeWire, &event)?;
        let seq = self.next_sequence;
        self.next_sequence = self.next_sequence.saturating_add(1);
        Ok(TypedEvent::new(
            self.source.clone(),
            EventSourceKind::PipeWire,
            topic,
            seq,
            timestamp_ms,
            payload,
        ))
    }
}

// ---------------------------------------------------------------------------
// systemd (`journalctl -o json`)
// ---------------------------------------------------------------------------

/// Decoded systemd unit/journal event payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SystemdEvent {
    pub unit: String,
    pub active_state: Option<String>,
    pub sub_state: Option<String>,
    pub message: String,
}

fn first_non_empty_str(obj: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        obj.get(*key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    })
}

fn extract_journal_message(obj: &Map<String, Value>) -> Option<String> {
    let value = obj.get("MESSAGE").or_else(|| obj.get("message"))?;
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Array(items) => {
            let bytes: Option<Vec<u8>> = items
                .iter()
                .map(|v| v.as_u64().and_then(|n| u8::try_from(n).ok()))
                .collect();
            bytes.map(|b| String::from_utf8_lossy(&b).into_owned())
        }
        _ => None,
    }
}

/// Parses a single `journalctl -o json` record.
pub fn parse_systemd_journal_json(input: &str) -> Result<SystemdEvent, EventSourceError> {
    let value: Value = serde_json::from_str(input.trim())
        .map_err(|e| malformed(EventSourceKind::Systemd, e.to_string()))?;
    let obj = value
        .as_object()
        .ok_or_else(|| malformed(EventSourceKind::Systemd, "expected a JSON object"))?;
    let unit = first_non_empty_str(
        obj,
        &[
            "UNIT",
            "_SYSTEMD_UNIT",
            "USER_UNIT",
            "_SYSTEMD_USER_UNIT",
            "unit",
        ],
    )
    .ok_or_else(|| malformed(EventSourceKind::Systemd, "missing unit field"))?;
    let active_state = first_non_empty_str(obj, &["ACTIVE_STATE", "active_state"]);
    let sub_state = first_non_empty_str(obj, &["SUB_STATE", "sub_state"]);
    let message = extract_journal_message(obj)
        .ok_or_else(|| malformed(EventSourceKind::Systemd, "missing MESSAGE field"))?;

    Ok(SystemdEvent {
        unit,
        active_state,
        sub_state,
        message,
    })
}

/// Stateful decoder for `journalctl -o json` lines.
#[derive(Debug, Clone)]
pub struct SystemdDecoder {
    source: String,
    next_sequence: u64,
}

impl SystemdDecoder {
    pub fn new(source: impl Into<String>) -> Self {
        Self {
            source: source.into(),
            next_sequence: 1,
        }
    }

    pub fn decode_line(
        &mut self,
        line: &str,
        timestamp_ms: u64,
    ) -> Result<TypedEvent, EventSourceError> {
        let event = parse_systemd_journal_json(line)?;
        let topic = match &event.active_state {
            Some(state) => format!("{}.{state}", event.unit),
            None => event.unit.clone(),
        };
        let payload = serialize_payload(EventSourceKind::Systemd, &event)?;
        let seq = self.next_sequence;
        self.next_sequence = self.next_sequence.saturating_add(1);
        Ok(TypedEvent::new(
            self.source.clone(),
            EventSourceKind::Systemd,
            topic,
            seq,
            timestamp_ms,
            payload,
        ))
    }
}

// ---------------------------------------------------------------------------
// File-system watch (`fs.watch`)
// ---------------------------------------------------------------------------

/// Normalized file-system change kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FsWatchKind {
    Create,
    Modify,
    Remove,
    Rename,
}

impl FsWatchKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Modify => "modify",
            Self::Remove => "remove",
            Self::Rename => "rename",
        }
    }

    fn parse_token(token: &str) -> Option<Self> {
        let head = token.split(',').next().unwrap_or(token).trim();
        match head.to_ascii_uppercase().as_str() {
            "CREATE" | "CREATED" => Some(Self::Create),
            "MODIFY" | "MODIFIED" | "CLOSE_WRITE" | "ATTRIB" => Some(Self::Modify),
            "REMOVE" | "REMOVED" | "DELETE" | "DELETED" | "DELETE_SELF" => Some(Self::Remove),
            "RENAME" | "RENAMED" | "MOVE" | "MOVED_TO" | "MOVED_FROM" | "MOVE_SELF" => {
                Some(Self::Rename)
            }
            _ => None,
        }
    }
}

impl fmt::Display for FsWatchKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Decoded file-system watch event payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FsWatchEvent {
    pub path: String,
    pub kind: FsWatchKind,
}

/// Parses a file-system watch event from either JSON (`{"path": ..., "kind": ...}`)
/// or a line format (`<EVENT> <path>`, including common `inotifywait` event names).
pub fn parse_fs_watch_event(input: &str) -> Result<FsWatchEvent, EventSourceError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(malformed(EventSourceKind::FsWatch, "empty fs.watch event"));
    }
    if trimmed.starts_with('{') {
        let value: Value = serde_json::from_str(trimmed)
            .map_err(|e| malformed(EventSourceKind::FsWatch, e.to_string()))?;
        let obj = value
            .as_object()
            .ok_or_else(|| malformed(EventSourceKind::FsWatch, "expected a JSON object"))?;
        let path = obj
            .get("path")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| malformed(EventSourceKind::FsWatch, "missing string 'path' field"))?
            .to_string();
        let kind_str = obj
            .get("kind")
            .and_then(Value::as_str)
            .ok_or_else(|| malformed(EventSourceKind::FsWatch, "missing string 'kind' field"))?;
        let kind = FsWatchKind::parse_token(kind_str).ok_or_else(|| {
            malformed(
                EventSourceKind::FsWatch,
                format!("unsupported fs.watch kind: {kind_str}"),
            )
        })?;
        return Ok(FsWatchEvent { path, kind });
    }
    let (token, rest) = trimmed.split_once(char::is_whitespace).ok_or_else(|| {
        malformed(
            EventSourceKind::FsWatch,
            "expected '<event> <path>' or JSON object",
        )
    })?;
    let kind = FsWatchKind::parse_token(token).ok_or_else(|| {
        malformed(
            EventSourceKind::FsWatch,
            format!("unsupported fs.watch event token: {token}"),
        )
    })?;
    let path = rest.trim();
    if path.is_empty() {
        return Err(malformed(
            EventSourceKind::FsWatch,
            "missing path in fs.watch event",
        ));
    }
    Ok(FsWatchEvent {
        path: path.to_string(),
        kind,
    })
}

/// Stateful decoder for `fs.watch` events.
#[derive(Debug, Clone)]
pub struct FsWatchDecoder {
    source: String,
    next_sequence: u64,
}

impl FsWatchDecoder {
    pub fn new(source: impl Into<String>) -> Self {
        Self {
            source: source.into(),
            next_sequence: 1,
        }
    }

    pub fn decode_line(
        &mut self,
        line: &str,
        timestamp_ms: u64,
    ) -> Result<TypedEvent, EventSourceError> {
        let event = parse_fs_watch_event(line)?;
        let topic = format!("fs.{}", event.kind.as_str());
        let payload = serialize_payload(EventSourceKind::FsWatch, &event)?;
        let seq = self.next_sequence;
        self.next_sequence = self.next_sequence.saturating_add(1);
        Ok(TypedEvent::new(
            self.source.clone(),
            EventSourceKind::FsWatch,
            topic,
            seq,
            timestamp_ms,
            payload,
        ))
    }
}

// ---------------------------------------------------------------------------
// Supervision
// ---------------------------------------------------------------------------

fn duration_to_u64_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Cooperative cancellation signal backed by a mutex and condition variable so
/// a supervisor waiting in backoff wakes immediately with zero busy-wait polling.
#[derive(Debug, Clone, Default)]
pub struct StopSignal {
    inner: Arc<(Mutex<bool>, Condvar)>,
}

impl StopSignal {
    pub fn new() -> Self {
        Self::default()
    }

    /// Requests shutdown and wakes any supervisor waiting in backoff.
    pub fn stop(&self) {
        let (lock, cvar) = &*self.inner;
        let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
        *stopped = true;
        cvar.notify_all();
    }

    /// Returns true once [`Self::stop`] has been called.
    pub fn is_stopped(&self) -> bool {
        let (lock, _) = &*self.inner;
        *lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Sleeps for up to `duration`, returning `true` immediately when stopped.
    pub fn wait_timeout(&self, duration: Duration) -> bool {
        let (lock, cvar) = &*self.inner;
        let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
        if *stopped {
            return true;
        }
        if duration.is_zero() {
            return false;
        }
        let deadline = Instant::now() + duration;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return *stopped;
            }
            let (guard, timeout_result) = cvar
                .wait_timeout(stopped, remaining)
                .unwrap_or_else(|e| e.into_inner());
            stopped = guard;
            if *stopped {
                return true;
            }
            if timeout_result.timed_out() {
                return false;
            }
        }
    }
}

/// Supervision policy governing reconnect backoff, restart limits, healthy
/// window resets, and event coalescing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SupervisionPolicy {
    pub backoff: BackoffPolicy,
    pub max_restarts: Option<u32>,
    pub reset_after: Duration,
    pub coalesce: CoalescePolicy,
}

impl Default for SupervisionPolicy {
    fn default() -> Self {
        Self {
            backoff: BackoffPolicy::default(),
            max_restarts: Some(5),
            reset_after: Duration::from_secs(30),
            coalesce: CoalescePolicy::LatestOnly,
        }
    }
}

impl SupervisionPolicy {
    /// Derives a supervision policy from a validated [`EventSourceContract`].
    pub fn from_contract(contract: &EventSourceContract) -> Self {
        Self {
            backoff: contract.backoff,
            max_restarts: contract.max_restarts,
            reset_after: Duration::from_millis(contract.health_timeout_ms),
            coalesce: contract.coalesce_policy,
        }
    }
}

/// Current state of a [`SupervisedProducer`] state machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ProducerState {
    Idle,
    Running {
        attempt: u32,
    },
    BackingOff {
        attempt: u32,
        restart_count: u32,
        delay_ms: u64,
    },
    Stopped,
    Failed {
        restarts: u32,
        reason: String,
    },
}

/// Structured lifecycle and reconnect events emitted by [`SupervisedProducer`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum LifecycleEvent {
    Started {
        attempt: u32,
    },
    Disconnected {
        attempt: u32,
        reason: String,
    },
    Reconnecting {
        attempt: u32,
        restart_count: u32,
        delay_ms: u64,
    },
    BackoffReset {
        after_ms: u64,
    },
    Stopped {
        restarts: u32,
    },
    Failed {
        restarts: u32,
        reason: String,
    },
}

/// Result of a single producer session attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionOutcome {
    /// Producer stopped cleanly (stream ended or cooperative stop honored).
    CleanStop,
    /// Producer disconnected transiently and may be supervised across a restart.
    Disconnected(String),
}

/// Context passed into each supervised producer session.
pub struct ProducerContext<'a> {
    attempt: u32,
    coalescer: &'a mut Coalescer<TypedEvent>,
    pending_dropped: &'a mut u64,
    stop: &'a StopSignal,
}

impl ProducerContext<'_> {
    /// 1-based attempt number for this session.
    pub fn attempt(&self) -> u32 {
        self.attempt
    }

    /// Pushes an event through the session's [`Coalescer`], returning how many
    /// older pending events were dropped.
    pub fn emit(&mut self, event: TypedEvent) -> usize {
        let dropped = self.coalescer.push(event);
        *self.pending_dropped = self.pending_dropped.saturating_add(dropped as u64);
        dropped
    }

    /// Pushes a burst of events through the session's [`Coalescer`], returning
    /// the total number of dropped events.
    pub fn emit_burst<I: IntoIterator<Item = TypedEvent>>(&mut self, events: I) -> usize {
        let mut dropped = 0;
        for event in events {
            dropped += self.emit(event);
        }
        dropped
    }

    /// True once cooperative stop has been requested.
    pub fn is_stopped(&self) -> bool {
        self.stop.is_stopped()
    }

    /// Returns a reference to the cooperative [`StopSignal`].
    pub fn stop_signal(&self) -> &StopSignal {
        self.stop
    }
}

/// Summary returned when [`SupervisedProducer::run`] completes.
#[derive(Debug, Clone)]
pub struct SupervisionReport {
    pub final_state: ProducerState,
    pub events: Vec<TypedEvent>,
    pub lifecycle: Vec<LifecycleEvent>,
    pub total_dropped: usize,
    pub restarts: u32,
    pub attempts: u32,
}

/// Supervises a producer closure across transient disconnects with exponential
/// backoff, healthy-window backoff resets, bounded restart escalation, burst
/// coalescing via [`Coalescer`], and cooperative stop.
pub struct SupervisedProducer<F> {
    policy: SupervisionPolicy,
    producer: F,
    coalescer: Coalescer<TypedEvent>,
    state: ProducerState,
    stop: StopSignal,
}

impl<F> SupervisedProducer<F>
where
    F: FnMut(&mut ProducerContext<'_>) -> SessionOutcome,
{
    pub fn new(policy: SupervisionPolicy, producer: F) -> Self {
        let coalescer = Coalescer::new(policy.coalesce);
        Self {
            policy,
            producer,
            coalescer,
            state: ProducerState::Idle,
            stop: StopSignal::new(),
        }
    }

    pub fn policy(&self) -> &SupervisionPolicy {
        &self.policy
    }

    pub fn state(&self) -> &ProducerState {
        &self.state
    }

    /// Returns a cloneable [`StopSignal`] to trigger cooperative shutdown from
    /// another thread or handler.
    pub fn stop_signal(&self) -> StopSignal {
        self.stop.clone()
    }

    /// Requests cooperative shutdown.
    pub fn stop(&self) {
        self.stop.stop();
    }

    /// Runs the supervision loop until the producer stops cleanly, cooperative
    /// stop is requested, or `max_restarts` is exhausted.
    pub fn run(&mut self) -> SupervisionReport {
        let mut events = Vec::new();
        let mut lifecycle = Vec::new();
        let mut pending_dropped = 0u64;
        let mut consecutive_restarts = 0u32;
        let mut total_restarts = 0u32;
        let mut attempts = 0u32;

        if self.stop.is_stopped() {
            self.state = ProducerState::Stopped;
            lifecycle.push(LifecycleEvent::Stopped { restarts: 0 });
            return SupervisionReport {
                final_state: self.state.clone(),
                events,
                lifecycle,
                total_dropped: self.coalescer.dropped(),
                restarts: 0,
                attempts: 0,
            };
        }

        loop {
            attempts = attempts.saturating_add(1);
            self.state = ProducerState::Running { attempt: attempts };
            lifecycle.push(LifecycleEvent::Started { attempt: attempts });

            let started_at = Instant::now();
            let outcome = {
                let mut ctx = ProducerContext {
                    attempt: attempts,
                    coalescer: &mut self.coalescer,
                    pending_dropped: &mut pending_dropped,
                    stop: &self.stop,
                };
                (self.producer)(&mut ctx)
            };
            let elapsed = started_at.elapsed();

            drain_with_coalesced_count(&mut self.coalescer, &mut pending_dropped, &mut events);

            if self.stop.is_stopped() || matches!(outcome, SessionOutcome::CleanStop) {
                self.state = ProducerState::Stopped;
                lifecycle.push(LifecycleEvent::Stopped {
                    restarts: total_restarts,
                });
                break;
            }

            let SessionOutcome::Disconnected(reason) = outcome else {
                unreachable!("CleanStop handled above")
            };

            lifecycle.push(LifecycleEvent::Disconnected {
                attempt: attempts,
                reason: reason.clone(),
            });

            if !self.policy.reset_after.is_zero()
                && elapsed >= self.policy.reset_after
                && consecutive_restarts > 0
            {
                consecutive_restarts = 0;
                lifecycle.push(LifecycleEvent::BackoffReset {
                    after_ms: duration_to_u64_ms(elapsed),
                });
            }

            if let Some(limit) = self.policy.max_restarts {
                if consecutive_restarts >= limit {
                    self.state = ProducerState::Failed {
                        restarts: total_restarts,
                        reason: reason.clone(),
                    };
                    lifecycle.push(LifecycleEvent::Failed {
                        restarts: total_restarts,
                        reason,
                    });
                    break;
                }
            }

            consecutive_restarts = consecutive_restarts.saturating_add(1);
            total_restarts = total_restarts.saturating_add(1);
            let delay = self.policy.backoff.delay_for_attempt(consecutive_restarts);
            let delay_ms = duration_to_u64_ms(delay);
            self.state = ProducerState::BackingOff {
                attempt: attempts,
                restart_count: consecutive_restarts,
                delay_ms,
            };
            lifecycle.push(LifecycleEvent::Reconnecting {
                attempt: attempts,
                restart_count: consecutive_restarts,
                delay_ms,
            });

            if self.stop.wait_timeout(delay) {
                self.state = ProducerState::Stopped;
                lifecycle.push(LifecycleEvent::Stopped {
                    restarts: total_restarts,
                });
                break;
            }
        }

        SupervisionReport {
            final_state: self.state.clone(),
            events,
            lifecycle,
            total_dropped: self.coalescer.dropped(),
            restarts: total_restarts,
            attempts,
        }
    }
}

fn drain_with_coalesced_count(
    coalescer: &mut Coalescer<TypedEvent>,
    pending_dropped: &mut u64,
    out: &mut Vec<TypedEvent>,
) {
    let mut drained = coalescer.drain();
    if let Some(first) = drained.first_mut() {
        if *pending_dropped > 0 {
            first.coalesced_count = first.coalesced_count.saturating_add(*pending_dropped);
            *pending_dropped = 0;
        }
    }
    out.extend(drained);
}

#[cfg(test)]
mod tests {
    use super::{CoalescePolicy, Coalescer};

    #[test]
    fn latest_only_burst_of_100_yields_one_event() {
        let mut queue = Coalescer::new(CoalescePolicy::LatestOnly);
        for n in 0..100 {
            queue.push(n);
        }
        assert_eq!(queue.len(), 1);
        assert_eq!(queue.dropped(), 99);
        assert_eq!(queue.pop(), Some(99));
        assert!(queue.is_empty());
    }

    #[test]
    fn drop_oldest_keeps_newest_capacity_events() {
        let mut queue = Coalescer::new(CoalescePolicy::DropOldest { capacity: 3 });
        assert_eq!(queue.push(1), 0);
        assert_eq!(queue.push(2), 0);
        assert_eq!(queue.push(3), 0);
        assert_eq!(queue.push(4), 1);
        assert_eq!(queue.push(5), 1);
        assert_eq!(queue.len(), 3);
        assert_eq!(queue.dropped(), 2);
        assert_eq!(queue.pop(), Some(3));
        assert_eq!(queue.pop(), Some(4));
        assert_eq!(queue.pop(), Some(5));
        assert_eq!(queue.pop(), None);
    }

    #[test]
    fn zero_capacity_behaves_as_one() {
        let mut queue = Coalescer::new(CoalescePolicy::DropOldest { capacity: 0 });
        queue.push("a");
        queue.push("b");
        assert_eq!(queue.len(), 1);
        assert_eq!(queue.pop(), Some("b"));
    }
}
