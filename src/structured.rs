//! Small, explicit JSON boundary for the byte-oriented runtime.
use crate::ast::{InputDeclaration, InputType, Value};
use anyhow::{anyhow, bail, Context, Result};
use serde::{
    de::{DeserializeSeed, MapAccess, SeqAccess, Visitor},
    Deserialize, Serialize,
};
use std::{borrow::Cow, collections::BTreeMap, io::Write};

pub(crate) fn from_json(value: serde_json::Value) -> Value {
    match value {
        serde_json::Value::Null => Value::Null,
        serde_json::Value::Bool(value) => Value::Bool(value),
        serde_json::Value::Number(value) => match value.as_i64() {
            Some(integer) => Value::Integer(integer),
            None => Value::Number(value),
        },
        serde_json::Value::String(value) => Value::String(value),
        serde_json::Value::Array(values) => {
            Value::List(values.into_iter().map(from_json).collect())
        }
        serde_json::Value::Object(values) => Value::Record(
            values
                .into_iter()
                .map(|(key, value)| (key, from_json(value)))
                .collect(),
        ),
    }
}

#[cfg(test)]
fn old_parse(bytes: &[u8]) -> Result<Value> {
    serde_json::from_slice(bytes)
        .map(from_json)
        .context("parsing JSON")
}

/// Serialize directly from the typed tree; no second JSON tree or intermediate string.
struct Plain<'a>(&'a Value);
impl Serialize for Plain<'_> {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::{SerializeMap, SerializeSeq};
        match self.0 {
            Value::Null => serializer.serialize_none(),
            Value::String(value) => serializer.serialize_str(value),
            Value::Integer(value) => serializer.serialize_i64(*value),
            Value::Number(value) => value.serialize(serializer),
            Value::Bool(value) => serializer.serialize_bool(*value),
            Value::List(values) => {
                let mut seq = serializer.serialize_seq(Some(values.len()))?;
                for value in values {
                    seq.serialize_element(&Plain(value))?;
                }
                seq.end()
            }
            Value::Record(values) => {
                let mut map = serializer.serialize_map(Some(values.len()))?;
                for (key, value) in values {
                    map.serialize_entry(key, &Plain(value))?;
                }
                map.end()
            }
            Value::Reference(_) => Err(serde::ser::Error::custom(
                "cannot encode an unresolved reference",
            )),
        }
    }
}

pub(crate) fn to_json(value: &Value) -> Result<serde_json::Value> {
    Ok(serde_json::to_value(Plain(value))?)
}

pub(crate) fn literal(value: &Value) -> bool {
    match value {
        Value::Reference(_) => false,
        Value::List(values) => values.iter().all(literal),
        Value::Record(values) => values.values().all(literal),
        _ => true,
    }
}

pub(crate) fn parse(bytes: &[u8]) -> Result<Value> {
    serde_json::from_slice::<JsonDocumentValue>(strip_utf8_bom(bytes))
        .map(|value| value.0)
        .context("parsing JSON")
}

/// Remove one UTF-8 byte-order mark from the beginning of a text document.
pub(crate) fn strip_utf8_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes)
}

/// Parse applet JSON directly into `serde_json::Value`, rejecting duplicate
/// object keys without an intermediate interpreter value.
pub(crate) fn parse_json_value(bytes: &[u8]) -> Result<serde_json::Value> {
    serde_json::from_slice::<JsonValueDocument>(strip_utf8_bom(bytes))
        .map(|document| document.0)
        .context("parsing JSON")
}

struct JsonValueDocument(serde_json::Value);

impl<'de> Deserialize<'de> for JsonValueDocument {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct ValueVisitor;

        impl<'de> Visitor<'de> for ValueVisitor {
            type Value = JsonValueDocument;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a JSON value")
            }

            fn visit_unit<E>(self) -> std::result::Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(JsonValueDocument(serde_json::Value::Null))
            }

            fn visit_none<E>(self) -> std::result::Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                self.visit_unit()
            }

            fn visit_bool<E>(self, value: bool) -> std::result::Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(JsonValueDocument(value.into()))
            }

            fn visit_i64<E>(self, value: i64) -> std::result::Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(JsonValueDocument(value.into()))
            }

            fn visit_u64<E>(self, value: u64) -> std::result::Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(JsonValueDocument(value.into()))
            }

            fn visit_f64<E>(self, value: f64) -> std::result::Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                serde_json::Number::from_f64(value)
                    .map(serde_json::Value::Number)
                    .map(JsonValueDocument)
                    .ok_or_else(|| E::custom("invalid JSON number"))
            }

            fn visit_str<E>(self, value: &str) -> std::result::Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(JsonValueDocument(value.into()))
            }

            fn visit_string<E>(self, value: String) -> std::result::Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(JsonValueDocument(value.into()))
            }

            fn visit_seq<A>(self, mut sequence: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut values = Vec::with_capacity(sequence.size_hint().unwrap_or(0));
                while let Some(value) = sequence.next_element::<JsonValueDocument>()? {
                    values.push(value.0);
                }
                Ok(JsonValueDocument(values.into()))
            }

            fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut values = serde_json::Map::new();
                while let Some((key, value)) = map.next_entry::<String, JsonValueDocument>()? {
                    match values.entry(key) {
                        serde_json::map::Entry::Vacant(entry) => {
                            entry.insert(value.0);
                        }
                        serde_json::map::Entry::Occupied(entry) => {
                            return Err(serde::de::Error::custom(format!(
                                "duplicate key {:?}",
                                entry.key()
                            )));
                        }
                    }
                }
                Ok(JsonValueDocument(values.into()))
            }
        }

        deserializer.deserialize_any(ValueVisitor)
    }
}

struct JsonDocumentValue(Value);

impl<'de> Deserialize<'de> for JsonDocumentValue {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct ValueVisitor;

        impl<'de> Visitor<'de> for ValueVisitor {
            type Value = JsonDocumentValue;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a JSON value")
            }

            fn visit_unit<E>(self) -> std::result::Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(JsonDocumentValue(Value::Null))
            }

            fn visit_none<E>(self) -> std::result::Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(JsonDocumentValue(Value::Null))
            }

            fn visit_bool<E>(self, value: bool) -> std::result::Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(JsonDocumentValue(Value::Bool(value)))
            }

            fn visit_i64<E>(self, value: i64) -> std::result::Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(JsonDocumentValue(Value::Integer(value)))
            }

            fn visit_u64<E>(self, value: u64) -> std::result::Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(JsonDocumentValue(i64::try_from(value).map_or_else(
                    |_| Value::Number(value.into()),
                    Value::Integer,
                )))
            }

            fn visit_f64<E>(self, value: f64) -> std::result::Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                serde_json::Number::from_f64(value)
                    .map(Value::Number)
                    .map(JsonDocumentValue)
                    .ok_or_else(|| E::custom("invalid JSON number"))
            }

            fn visit_str<E>(self, value: &str) -> std::result::Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(JsonDocumentValue(Value::String(value.to_owned())))
            }

            fn visit_string<E>(self, value: String) -> std::result::Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(JsonDocumentValue(Value::String(value)))
            }

            fn visit_seq<A>(self, mut sequence: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut values = Vec::with_capacity(sequence.size_hint().unwrap_or(0));
                while let Some(value) = sequence.next_element::<JsonDocumentValue>()? {
                    values.push(value.0);
                }
                Ok(JsonDocumentValue(Value::List(values)))
            }

            fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut values = BTreeMap::new();
                while let Some((key, value)) = map.next_entry::<String, JsonDocumentValue>()? {
                    match values.entry(key) {
                        std::collections::btree_map::Entry::Vacant(entry) => {
                            entry.insert(value.0);
                        }
                        std::collections::btree_map::Entry::Occupied(entry) => {
                            return Err(serde::de::Error::custom(format!(
                                "duplicate key {:?}",
                                entry.key()
                            )));
                        }
                    }
                }
                Ok(JsonDocumentValue(Value::Record(values)))
            }
        }

        deserializer.deserialize_any(ValueVisitor)
    }
}

pub(crate) fn validate_pointer(pointer: &str) -> Result<()> {
    if !pointer.is_empty() && !pointer.starts_with('/') {
        bail!("JSON pointer must be empty or start with / (for example /items/0/name)");
    }
    let mut chars = pointer.chars();
    while let Some(ch) = chars.next() {
        if ch == '~' && !matches!(chars.next(), Some('0' | '1')) {
            bail!("JSON pointer escape must be ~0 or ~1");
        }
    }
    Ok(())
}

pub(crate) fn take<'a>(
    pointer: &str,
    value: &'a Value,
    kind: InputType,
    line: usize,
) -> Result<&'a Value> {
    validate_pointer(pointer)?;
    let mut selected = value;
    if !pointer.is_empty() {
        for part in pointer[1..].split('/') {
            let key = part.replace("~1", "/").replace("~0", "~");
            selected = match selected {
                Value::Record(values) => values.get(&key),
                Value::List(values) => {
                    if key.is_empty()
                        || (key.len() > 1 && key.starts_with('0'))
                        || !key.bytes().all(|b| b.is_ascii_digit())
                    {
                        None
                    } else {
                        key.parse::<usize>()
                            .ok()
                            .and_then(|index| values.get(index))
                    }
                }
                _ => None,
            }
            .ok_or_else(|| anyhow!("JSON pointer {pointer:?} does not exist"))?;
        }
    }
    InputDeclaration {
        name: format!("JSON pointer {pointer}"),
        kind,
        default: None,
        source: None,
        public: false,
        line,
        description: None,
        choices: None,
        schema_path: None,
    }
    .validate_value(selected)?;
    Ok(selected)
}

pub(crate) fn source<'a>(
    value: &'a Value,
    bindings: &'a BTreeMap<String, Value>,
) -> Result<&'a Value> {
    match value {
        Value::Reference(name) => bindings
            .get(name)
            .ok_or_else(|| anyhow!("undefined result {name:?}")),
        value => Ok(value),
    }
}

pub(crate) fn encode(value: &Value, limit: usize) -> Result<Vec<u8>> {
    struct Bounded {
        bytes: Vec<u8>,
        limit: usize,
    }
    impl Write for Bounded {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.len() > self.limit.saturating_sub(self.bytes.len()) {
                return Err(std::io::Error::other(
                    "encoded JSON exceeds maximum output bytes",
                ));
            }
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut output = Bounded {
        bytes: Vec::new(),
        limit,
    };
    serde_json::to_writer(&mut output, &Plain(value)).context("encoding JSON")?;
    Ok(output.bytes)
}

/// What one JSON pointer identified in a document parsed by [`walk_pointer`].
pub(crate) enum PointerSelection {
    Absent,
    Found(serde_json::Value),
    /// The pointer cannot select a value; the text is the applet error message.
    Failed(String),
}

/// What one JSON pointer's type tag was in a document parsed by [`walk_pointer_type`].
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) enum PointerTypeSelection {
    Absent,
    Found(&'static str),
    /// The pointer cannot select a value; the text is the applet error message.
    Failed(String),
}

/// The result of [`walk_pointer`]: the whole document's measured size and depth, plus the
/// pointer's selection. The size is the compact length that `applets` checks against its limit.
pub(crate) struct PointerWalk {
    pub(crate) encoded_bytes: usize,
    pub(crate) max_depth: usize,
    pub(crate) selected: PointerSelection,
}

/// The result of [`walk_pointer_type`]: the whole document's measured size and depth,
/// plus the selected value's JSON type tag without materializing the value.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct PointerTypeWalk {
    pub(crate) encoded_bytes: usize,
    pub(crate) max_depth: usize,
    pub(crate) selected: PointerTypeSelection,
}

/// The summary returned by [`walk_map_array`] and [`walk_filter_array`].
pub(crate) struct ArrayWalk {
    pub(crate) encoded_bytes: usize,
    pub(crate) max_depth: usize,
    pub(crate) found_array: bool,
    pub(crate) array_error: Option<String>,
}

/// What a node does during the parse. `Skip` validates and measures a node that cannot
/// affect the selection, `Path(n)` follows the target pointer segment `n`, `Build`
/// materializes the value, `Exists` records presence without materializing the target,
/// `TypeOf` records the JSON type tag without materializing the target, `Multi(base, len)`
/// tracks multiple candidate pointers simultaneously via `Walk::multi_stack`,
/// `MapTarget`/`FilterTarget` stream over the selected array, and `MapSelect(n)` extracts
/// one item's projection pointer without building sibling fields.
#[derive(Clone, Copy)]
enum WalkMode {
    Skip,
    Path(usize),
    Build,
    Exists,
    TypeOf,
    Multi(usize, usize),
    MapTarget,
    MapSelect(usize),
    FilterTarget,
}

enum WalkGoal<'s, 'f> {
    Pointer,
    Exists,
    TypeOf,
    Multi,
    Skip,
    Map {
        select_segments: &'s [String],
        on_item: &'f mut dyn FnMut(usize, PointerSelection) -> bool,
    },
    Filter {
        on_item: &'f mut dyn FnMut(serde_json::Value) -> bool,
    },
}

const LINEAR_KEY_LIMIT: usize = 32;

struct Walk<'p, 'de, 's, 'f> {
    segments: &'p [String],
    multi_pointers: &'p [Vec<String>],
    goal: WalkGoal<'s, 'f>,
    encoded_bytes: usize,
    max_depth: usize,
    selected: Option<PointerSelection>,
    selected_type: Option<PointerTypeSelection>,
    elem_selected: Option<PointerSelection>,
    found_array: bool,
    keep_streaming: bool,
    /// Reusable buffer for duplicate-key checks on small objects in non-`Build` modes,
    /// avoiding a per-object `HashSet` allocation across large arrays.
    key_stack: Vec<Cow<'de, str>>,
    /// Active `(pointer_index, segment_index)` cursors for `WalkMode::Multi`.
    multi_stack: Vec<(usize, usize)>,
    /// Per-pointer outcomes for `WalkMode::Multi`, indexed by caller order.
    multi_outcomes: Vec<Option<PointerSelection>>,
    /// Smallest pointer index holding a `Failed` or non-null `Found` outcome; pointers at
    /// or after this index can never win and are skipped.
    multi_resolved_limit: usize,
}

impl<'p, 's, 'f> Walk<'p, '_, 's, 'f> {
    fn new(
        segments: &'p [String],
        multi_pointers: &'p [Vec<String>],
        goal: WalkGoal<'s, 'f>,
        keep_streaming: bool,
    ) -> Self {
        let multi_len = multi_pointers.len();
        Self {
            segments,
            multi_pointers,
            goal,
            encoded_bytes: 0,
            max_depth: 0,
            selected: None,
            selected_type: None,
            elem_selected: None,
            found_array: false,
            keep_streaming,
            key_stack: Vec::new(),
            multi_stack: Vec::new(),
            multi_outcomes: (0..multi_len).map(|_| None).collect(),
            multi_resolved_limit: multi_len,
        }
    }

    /// A pointer identifies at most one node, so the first outcome written is the only one.
    fn select(&mut self, outcome: PointerSelection) {
        if self.selected.is_none() {
            self.selected = Some(outcome);
        }
    }

    fn record_selection(&mut self, mode: WalkMode, outcome: PointerSelection) {
        match mode {
            WalkMode::MapSelect(_) => {
                if self.elem_selected.is_none() {
                    self.elem_selected = Some(outcome);
                }
            }
            _ => {
                if matches!(self.goal, WalkGoal::TypeOf) && self.selected_type.is_none() {
                    match &outcome {
                        PointerSelection::Absent => {
                            self.selected_type = Some(PointerTypeSelection::Absent);
                        }
                        PointerSelection::Failed(message) => {
                            self.selected_type =
                                Some(PointerTypeSelection::Failed(message.clone()));
                        }
                        PointerSelection::Found(_) => {}
                    }
                }
                self.select(outcome);
            }
        }
    }

    fn record_multi(&mut self, ptr_idx: usize, outcome: PointerSelection) {
        if ptr_idx >= self.multi_resolved_limit {
            return;
        }
        if self.multi_outcomes[ptr_idx].is_some() {
            return;
        }
        let resolves = match &outcome {
            PointerSelection::Failed(_) => true,
            PointerSelection::Found(value) => !value.is_null(),
            PointerSelection::Absent => false,
        };
        self.multi_outcomes[ptr_idx] = Some(outcome);
        if resolves {
            self.multi_resolved_limit = ptr_idx;
            for slot in &mut self.multi_outcomes[ptr_idx + 1..] {
                *slot = None;
            }
        }
    }

    /// Returns the lowest pointer index that finishes at this node, if any.
    fn begin_multi(&self, base: usize, len: usize) -> Option<usize> {
        let mut min_finished: Option<usize> = None;
        for &(ptr_idx, seg_idx) in &self.multi_stack[base..base + len] {
            if ptr_idx >= self.multi_resolved_limit {
                continue;
            }
            if seg_idx == self.multi_pointers[ptr_idx].len() {
                min_finished = Some(min_finished.map_or(ptr_idx, |current| current.min(ptr_idx)));
            }
        }
        min_finished
    }

    /// Records the materialized value for a node where at least one pointer finished, and
    /// resolves any higher-priority continuing pointers directly against that value.
    fn finish_multi(&mut self, base: usize, len: usize, win: usize, value: serde_json::Value) {
        if value.is_null() {
            for i in 0..len {
                let (ptr_idx, seg_idx) = self.multi_stack[base + i];
                if ptr_idx >= self.multi_resolved_limit {
                    continue;
                }
                if seg_idx == self.multi_pointers[ptr_idx].len() {
                    self.record_multi(ptr_idx, PointerSelection::Found(serde_json::Value::Null));
                } else {
                    self.record_multi(ptr_idx, PointerSelection::Absent);
                }
            }
            return;
        }
        for i in 0..len {
            let (ptr_idx, seg_idx) = self.multi_stack[base + i];
            if ptr_idx >= win || ptr_idx >= self.multi_resolved_limit {
                continue;
            }
            if seg_idx < self.multi_pointers[ptr_idx].len() {
                let outcome =
                    lookup_value_outcome(&value, &self.multi_pointers[ptr_idx][seg_idx..]);
                self.record_multi(ptr_idx, outcome);
            }
        }
        if win < self.multi_resolved_limit {
            self.record_multi(win, PointerSelection::Found(value));
        }
    }

    fn active_segment(&self, mode: WalkMode) -> Option<&str> {
        match (mode, &self.goal) {
            (WalkMode::Path(position), _) => self.segments.get(position).map(String::as_str),
            (
                WalkMode::MapSelect(position),
                WalkGoal::Map {
                    select_segments, ..
                },
            ) => select_segments.get(position).map(String::as_str),
            _ => None,
        }
    }

    fn descend_from(&self, mode: WalkMode) -> WalkMode {
        match (mode, &self.goal) {
            (WalkMode::Path(position), WalkGoal::Pointer) => {
                if position + 1 == self.segments.len() {
                    WalkMode::Build
                } else {
                    WalkMode::Path(position + 1)
                }
            }
            (WalkMode::Path(position), WalkGoal::Exists) => {
                if position + 1 == self.segments.len() {
                    WalkMode::Exists
                } else {
                    WalkMode::Path(position + 1)
                }
            }
            (WalkMode::Path(position), WalkGoal::TypeOf) => {
                if position + 1 == self.segments.len() {
                    WalkMode::TypeOf
                } else {
                    WalkMode::Path(position + 1)
                }
            }
            (WalkMode::Path(position), WalkGoal::Map { .. }) => {
                if position + 1 == self.segments.len() {
                    WalkMode::MapTarget
                } else {
                    WalkMode::Path(position + 1)
                }
            }
            (WalkMode::Path(position), WalkGoal::Filter { .. }) => {
                if position + 1 == self.segments.len() {
                    WalkMode::FilterTarget
                } else {
                    WalkMode::Path(position + 1)
                }
            }
            (
                WalkMode::MapSelect(position),
                WalkGoal::Map {
                    select_segments, ..
                },
            ) => {
                if position + 1 == select_segments.len() {
                    WalkMode::Build
                } else {
                    WalkMode::MapSelect(position + 1)
                }
            }
            _ => WalkMode::Skip,
        }
    }
}

fn lookup_value_outcome(root: &serde_json::Value, segments: &[String]) -> PointerSelection {
    let mut current = root;
    for segment in segments {
        current = match current {
            serde_json::Value::Object(fields) => match fields.get(segment) {
                Some(value) => value,
                None => return PointerSelection::Absent,
            },
            serde_json::Value::Array(items) => match index_status(segment) {
                IndexStatus::At(index) => match items.get(index) {
                    Some(value) => value,
                    None => return PointerSelection::Absent,
                },
                IndexStatus::Absent => return PointerSelection::Absent,
                IndexStatus::Failed(error) => return PointerSelection::Failed(error),
            },
            _ => return PointerSelection::Absent,
        };
    }
    if current.is_null() {
        PointerSelection::Found(serde_json::Value::Null)
    } else {
        PointerSelection::Found(current.clone())
    }
}

struct Node<'w, 'p, 'de, 's, 'f> {
    walk: &'w mut Walk<'p, 'de, 's, 'f>,
    mode: WalkMode,
    depth: usize,
}

/// Deserializes an object key without allocating when the JSON slice contains no escapes.
struct BorrowedKey;

impl<'de> DeserializeSeed<'de> for BorrowedKey {
    type Value = Cow<'de, str>;

    fn deserialize<D>(self, deserializer: D) -> std::result::Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct KeyVisitor;

        impl<'de> Visitor<'de> for KeyVisitor {
            type Value = Cow<'de, str>;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a JSON object key")
            }

            fn visit_borrowed_str<E>(self, value: &'de str) -> std::result::Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(Cow::Borrowed(value))
            }

            fn visit_str<E>(self, value: &str) -> std::result::Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(Cow::Owned(value.to_owned()))
            }

            fn visit_string<E>(self, value: String) -> std::result::Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(Cow::Owned(value))
            }
        }

        deserializer.deserialize_str(KeyVisitor)
    }
}

enum IndexStatus {
    Absent,
    At(usize),
    /// The pointer cannot select a value; the text is the applet error message.
    Failed(String),
}

/// Mirrors the list branch of the applet pointer lookup: `-`, names and empty segments
/// are absent; digit strings with a leading zero, or too large for `usize`, are errors.
fn index_status(segment: &str) -> IndexStatus {
    if segment == "-" || segment.is_empty() || !segment.bytes().all(|byte| byte.is_ascii_digit()) {
        return IndexStatus::Absent;
    }
    if segment.len() > 1 && segment.starts_with('0') {
        return IndexStatus::Failed(format!("invalid JSON Pointer array index {segment:?}"));
    }
    match segment.parse::<usize>() {
        Ok(index) => IndexStatus::At(index),
        Err(_) => IndexStatus::Failed(format!(
            "JSON Pointer array index is too large: {segment:?}"
        )),
    }
}

/// Counts the exact compact JSON-encoded byte length of `text` without allocating or
/// constructing a serializer.
fn encoded_str_len(text: &str) -> usize {
    let mut extra = 0usize;
    for &byte in text.as_bytes() {
        extra = extra.saturating_add(match byte {
            b'"' | b'\\' | b'\x08' | b'\t' | b'\n' | b'\x0c' | b'\r' => 1,
            0x00..=0x1f => 5,
            _ => 0,
        });
    }
    text.len().saturating_add(extra).saturating_add(2)
}

/// The length of a number's display form, as `applets` measures numbers.
fn display_len(value: impl std::fmt::Display) -> usize {
    use std::fmt::Write;
    struct Count(usize);
    impl Write for Count {
        fn write_str(&mut self, text: &str) -> std::fmt::Result {
            self.0 = self.0.saturating_add(text.len());
            Ok(())
        }
    }
    let mut count = Count(0);
    // Writing to a counter cannot fail.
    let _ = write!(count, "{value}");
    count.0
}

impl<'de> Node<'_, '_, 'de, '_, '_> {
    fn enter(&mut self, bytes: usize) {
        self.walk.max_depth = self.walk.max_depth.max(self.depth);
        self.walk.encoded_bytes = self.walk.encoded_bytes.saturating_add(bytes);
    }

    fn scalar<E: serde::de::Error>(
        mut self,
        length: usize,
        type_tag: &'static str,
        build: impl FnOnce() -> serde_json::Value,
    ) -> Result<serde_json::Value, E> {
        self.enter(length);
        match self.mode {
            WalkMode::Skip | WalkMode::MapTarget | WalkMode::FilterTarget => {
                Ok(serde_json::Value::Null)
            }
            WalkMode::Build => Ok(build()),
            WalkMode::Exists => {
                self.walk
                    .select(PointerSelection::Found(serde_json::Value::Null));
                Ok(serde_json::Value::Null)
            }
            WalkMode::TypeOf => {
                if self.walk.selected_type.is_none() {
                    self.walk.selected_type = Some(PointerTypeSelection::Found(type_tag));
                }
                Ok(serde_json::Value::Null)
            }
            WalkMode::Multi(base, len) => {
                if let Some(win) = self.walk.begin_multi(base, len) {
                    let value = build();
                    self.walk.finish_multi(base, len, win, value);
                }
                Ok(serde_json::Value::Null)
            }
            // A scalar has no children, so a pointer with segments left cannot reach a value.
            WalkMode::Path(_) | WalkMode::MapSelect(_) => {
                self.walk
                    .record_selection(self.mode, PointerSelection::Absent);
                Ok(serde_json::Value::Null)
            }
        }
    }

    fn sequence<A: SeqAccess<'de>>(mut self, mut seq: A) -> Result<serde_json::Value, A::Error> {
        self.enter(2);
        let mode = self.mode;
        let (multi_base, multi_len, multi_finished) = match mode {
            WalkMode::Multi(base, len) => (base, len, self.walk.begin_multi(base, len)),
            _ => (0, 0, None),
        };
        let effective_mode = if multi_finished.is_some() {
            WalkMode::Build
        } else {
            mode
        };
        match effective_mode {
            WalkMode::Exists => {
                self.walk
                    .select(PointerSelection::Found(serde_json::Value::Null));
            }
            WalkMode::TypeOf => {
                if self.walk.selected_type.is_none() {
                    self.walk.selected_type = Some(PointerTypeSelection::Found("array"));
                }
            }
            _ => {}
        }
        let is_empty_select = match effective_mode {
            WalkMode::MapTarget => {
                self.walk.found_array = true;
                matches!(
                    &self.walk.goal,
                    WalkGoal::Map {
                        select_segments,
                        ..
                    } if select_segments.is_empty()
                )
            }
            WalkMode::FilterTarget => {
                self.walk.found_array = true;
                false
            }
            _ => false,
        };
        let target = match effective_mode {
            WalkMode::Path(_) | WalkMode::MapSelect(_) => {
                match index_status(self.walk.active_segment(effective_mode).unwrap_or("")) {
                    IndexStatus::At(index) => Some(index),
                    IndexStatus::Absent => {
                        self.walk
                            .record_selection(effective_mode, PointerSelection::Absent);
                        None
                    }
                    IndexStatus::Failed(error) => {
                        self.walk
                            .record_selection(effective_mode, PointerSelection::Failed(error));
                        None
                    }
                }
            }
            WalkMode::Skip
            | WalkMode::Build
            | WalkMode::Exists
            | WalkMode::TypeOf
            | WalkMode::Multi(_, _)
            | WalkMode::MapTarget
            | WalkMode::FilterTarget => None,
        };
        let mut multi_targets = Vec::new();
        let mut max_multi_target: Option<usize> = None;
        if matches!(effective_mode, WalkMode::Multi(_, _)) {
            for i in 0..multi_len {
                let (ptr_idx, seg_idx) = self.walk.multi_stack[multi_base + i];
                if ptr_idx >= self.walk.multi_resolved_limit {
                    continue;
                }
                let segment = self
                    .walk
                    .multi_pointers
                    .get(ptr_idx)
                    .and_then(|segments| segments.get(seg_idx))
                    .map(String::as_str)
                    .unwrap_or("");
                match index_status(segment) {
                    IndexStatus::At(idx) => {
                        max_multi_target =
                            Some(max_multi_target.map_or(idx, |current| current.max(idx)));
                        multi_targets.push((idx, ptr_idx, seg_idx + 1));
                    }
                    IndexStatus::Absent => {
                        self.walk.record_multi(ptr_idx, PointerSelection::Absent);
                    }
                    IndexStatus::Failed(error) => {
                        self.walk
                            .record_multi(ptr_idx, PointerSelection::Failed(error));
                    }
                }
            }
        }
        let child_depth = self.depth + 1;
        let mut items = if matches!(effective_mode, WalkMode::Build) {
            Vec::with_capacity(seq.size_hint().unwrap_or(0))
        } else {
            Vec::new()
        };
        let mut index = 0usize;
        loop {
            let mut pushed_multi = None;
            let child_mode = match effective_mode {
                WalkMode::Skip | WalkMode::Exists | WalkMode::TypeOf => WalkMode::Skip,
                WalkMode::Build => WalkMode::Build,
                WalkMode::Multi(_, _) => {
                    if max_multi_target.is_some_and(|max_idx| index <= max_idx) {
                        let child_base = self.walk.multi_stack.len();
                        for &(target_idx, ptr_idx, next_seg) in &multi_targets {
                            if target_idx == index && ptr_idx < self.walk.multi_resolved_limit {
                                self.walk.multi_stack.push((ptr_idx, next_seg));
                            }
                        }
                        let child_len = self.walk.multi_stack.len() - child_base;
                        if child_len == 0 {
                            WalkMode::Skip
                        } else {
                            pushed_multi = Some(child_base);
                            WalkMode::Multi(child_base, child_len)
                        }
                    } else {
                        WalkMode::Skip
                    }
                }
                WalkMode::MapTarget => {
                    if !self.walk.keep_streaming {
                        WalkMode::Skip
                    } else if is_empty_select {
                        WalkMode::Build
                    } else {
                        self.walk.elem_selected = None;
                        WalkMode::MapSelect(0)
                    }
                }
                WalkMode::FilterTarget => {
                    if self.walk.keep_streaming {
                        WalkMode::Build
                    } else {
                        WalkMode::Skip
                    }
                }
                WalkMode::Path(_) | WalkMode::MapSelect(_) if target == Some(index) => {
                    self.walk.descend_from(effective_mode)
                }
                WalkMode::Path(_) | WalkMode::MapSelect(_) => WalkMode::Skip,
            };
            let next = seq.next_element_seed(Node {
                walk: &mut *self.walk,
                mode: child_mode,
                depth: child_depth,
            });
            if let Some(child_base) = pushed_multi {
                self.walk.multi_stack.truncate(child_base);
            }
            let Some(value) = next? else {
                break;
            };
            if index > 0 {
                self.enter(1);
            }
            match effective_mode {
                WalkMode::Build => items.push(value),
                WalkMode::MapTarget if self.walk.keep_streaming => {
                    let outcome = if is_empty_select {
                        PointerSelection::Found(value)
                    } else {
                        self.walk
                            .elem_selected
                            .take()
                            .unwrap_or(PointerSelection::Absent)
                    };
                    if let WalkGoal::Map { on_item, .. } = &mut self.walk.goal {
                        if !on_item(index, outcome) {
                            self.walk.keep_streaming = false;
                        }
                    }
                }
                WalkMode::FilterTarget if self.walk.keep_streaming => {
                    if let WalkGoal::Filter { on_item } = &mut self.walk.goal {
                        if !on_item(value) {
                            self.walk.keep_streaming = false;
                        }
                    }
                }
                WalkMode::Path(_) | WalkMode::MapSelect(_)
                    if matches!(child_mode, WalkMode::Build) =>
                {
                    self.walk
                        .record_selection(effective_mode, PointerSelection::Found(value));
                }
                _ => {}
            }
            index += 1;
        }
        if let Some(target) = target {
            if target >= index {
                self.walk
                    .record_selection(effective_mode, PointerSelection::Absent);
            }
        }
        if let Some(win) = multi_finished {
            self.walk
                .finish_multi(multi_base, multi_len, win, serde_json::Value::Array(items));
            return Ok(serde_json::Value::Null);
        }
        Ok(match effective_mode {
            WalkMode::Build => serde_json::Value::Array(items),
            _ => serde_json::Value::Null,
        })
    }

    fn object<A: MapAccess<'de>>(mut self, mut map: A) -> Result<serde_json::Value, A::Error> {
        self.enter(2);
        let mode = self.mode;
        let (multi_base, multi_len, multi_finished) = match mode {
            WalkMode::Multi(base, len) => (base, len, self.walk.begin_multi(base, len)),
            _ => (0, 0, None),
        };
        let effective_mode = if multi_finished.is_some() {
            WalkMode::Build
        } else {
            mode
        };
        match effective_mode {
            WalkMode::Exists => {
                self.walk
                    .select(PointerSelection::Found(serde_json::Value::Null));
            }
            WalkMode::TypeOf => {
                if self.walk.selected_type.is_none() {
                    self.walk.selected_type = Some(PointerTypeSelection::Found("object"));
                }
            }
            _ => {}
        }
        let child_depth = self.depth + 1;
        let mut fields = serde_json::Map::new();
        let key_base = self.walk.key_stack.len();
        let mut large_seen: Option<std::collections::HashSet<Cow<'de, str>>> = None;
        let mut count = 0usize;
        while let Some(key) = map.next_key_seed(BorrowedKey)? {
            if count > 0 {
                self.enter(1);
            }
            count += 1;
            self.enter(encoded_str_len(&key) + 1);
            let mut pushed_multi = None;
            let child_mode = match effective_mode {
                WalkMode::Build => WalkMode::Build,
                WalkMode::Multi(_, _) => {
                    let child_base = self.walk.multi_stack.len();
                    for i in 0..multi_len {
                        let (ptr_idx, seg_idx) = self.walk.multi_stack[multi_base + i];
                        if ptr_idx < self.walk.multi_resolved_limit
                            && self
                                .walk
                                .multi_pointers
                                .get(ptr_idx)
                                .and_then(|segments| segments.get(seg_idx))
                                .is_some_and(|segment| segment == key.as_ref())
                        {
                            self.walk.multi_stack.push((ptr_idx, seg_idx + 1));
                        }
                    }
                    let child_len = self.walk.multi_stack.len() - child_base;
                    if child_len == 0 {
                        WalkMode::Skip
                    } else {
                        pushed_multi = Some(child_base);
                        WalkMode::Multi(child_base, child_len)
                    }
                }
                WalkMode::Path(_) | WalkMode::MapSelect(_)
                    if self
                        .walk
                        .active_segment(effective_mode)
                        .is_some_and(|segment| segment == key.as_ref()) =>
                {
                    self.walk.descend_from(effective_mode)
                }
                WalkMode::Skip
                | WalkMode::Exists
                | WalkMode::TypeOf
                | WalkMode::Path(_)
                | WalkMode::MapSelect(_)
                | WalkMode::MapTarget
                | WalkMode::FilterTarget => WalkMode::Skip,
            };
            let next = map.next_value_seed(Node {
                walk: &mut *self.walk,
                mode: child_mode,
                depth: child_depth,
            });
            if let Some(child_base) = pushed_multi {
                self.walk.multi_stack.truncate(child_base);
            }
            let value = next?;
            // Duplicate keys are checked after each value, as the typed parser does.
            if matches!(effective_mode, WalkMode::Build) {
                match fields.entry(key.into_owned()) {
                    serde_json::map::Entry::Vacant(entry) => {
                        entry.insert(value);
                    }
                    serde_json::map::Entry::Occupied(entry) => {
                        self.walk.key_stack.truncate(key_base);
                        return Err(<A::Error as serde::de::Error>::custom(format!(
                            "duplicate key {:?}",
                            entry.key()
                        )));
                    }
                }
            } else {
                if let Some(seen) = &mut large_seen {
                    if let Some(existing) = seen.replace(key) {
                        self.walk.key_stack.truncate(key_base);
                        return Err(<A::Error as serde::de::Error>::custom(format!(
                            "duplicate key {existing:?}"
                        )));
                    }
                } else if self.walk.key_stack[key_base..]
                    .iter()
                    .any(|existing| existing.as_ref() == key.as_ref())
                {
                    self.walk.key_stack.truncate(key_base);
                    return Err(<A::Error as serde::de::Error>::custom(format!(
                        "duplicate key {key:?}"
                    )));
                } else {
                    self.walk.key_stack.push(key);
                    if self.walk.key_stack.len() - key_base >= LINEAR_KEY_LIMIT {
                        let mut seen =
                            std::collections::HashSet::with_capacity(LINEAR_KEY_LIMIT * 2);
                        for existing in self.walk.key_stack.drain(key_base..) {
                            seen.insert(existing);
                        }
                        large_seen = Some(seen);
                    }
                }
                if matches!(effective_mode, WalkMode::Path(_) | WalkMode::MapSelect(_))
                    && matches!(child_mode, WalkMode::Build)
                {
                    self.walk
                        .record_selection(effective_mode, PointerSelection::Found(value));
                }
            }
        }
        self.walk.key_stack.truncate(key_base);
        if matches!(effective_mode, WalkMode::Path(_) | WalkMode::MapSelect(_)) {
            // Reached only when no matching child selected anything.
            self.walk
                .record_selection(effective_mode, PointerSelection::Absent);
        }
        if let Some(win) = multi_finished {
            self.walk.finish_multi(
                multi_base,
                multi_len,
                win,
                serde_json::Value::Object(fields),
            );
            return Ok(serde_json::Value::Null);
        }
        Ok(match effective_mode {
            WalkMode::Build => serde_json::Value::Object(fields),
            _ => serde_json::Value::Null,
        })
    }
}

impl<'de> DeserializeSeed<'de> for Node<'_, '_, 'de, '_, '_> {
    type Value = serde_json::Value;

    fn deserialize<D>(self, deserializer: D) -> std::result::Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Node<'_, '_, 'de, '_, '_> {
    type Value = serde_json::Value;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_unit<E>(self) -> std::result::Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        self.scalar(4, "null", || serde_json::Value::Null)
    }

    fn visit_none<E>(self) -> std::result::Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        self.visit_unit()
    }

    fn visit_bool<E>(self, value: bool) -> std::result::Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        self.scalar(if value { 4 } else { 5 }, "boolean", || {
            serde_json::Value::Bool(value)
        })
    }

    fn visit_i64<E>(self, value: i64) -> std::result::Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        self.scalar(display_len(value), "number", || {
            serde_json::Value::from(value)
        })
    }

    fn visit_u64<E>(self, value: u64) -> std::result::Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        self.scalar(display_len(value), "number", || {
            serde_json::Value::from(value)
        })
    }

    fn visit_f64<E>(self, value: f64) -> std::result::Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        let number =
            serde_json::Number::from_f64(value).ok_or_else(|| E::custom("invalid JSON number"))?;
        self.scalar(display_len(&number), "number", move || {
            serde_json::Value::Number(number)
        })
    }

    fn visit_str<E>(self, value: &str) -> std::result::Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        self.scalar(encoded_str_len(value), "string", || {
            serde_json::Value::String(value.to_owned())
        })
    }

    fn visit_string<E>(self, value: String) -> std::result::Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        let length = encoded_str_len(&value);
        self.scalar(length, "string", move || serde_json::Value::String(value))
    }

    fn visit_seq<A>(self, seq: A) -> std::result::Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        self.sequence(seq)
    }

    fn visit_map<A>(self, map: A) -> std::result::Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        self.object(map)
    }
}

/// Parses `bytes` exactly as [`parse`] does (same syntax, duplicate-key and trailing-input
/// errors, same error text), but materializes only the value that `segments` identifies.
/// Every other node is still validated and measured, so the result reports the same
/// encoded size and depth as the typed tree would. The applet layer applies the limits
/// and the default, in the same order as `get_typed`.
///
/// For inputs at or above [`INDEXED_WALK_THRESHOLD`], a simdjson stage-1 SIMD/SWAR
/// structural index drives fast indexed navigation and skipping; any syntax, escape,
/// UTF-8, duplicate-key, or depth-boundary condition falls back seamlessly to the
/// `serde_json` walk to preserve 100% error parity.
pub(crate) fn walk_pointer(bytes: &[u8], segments: &[String]) -> Result<PointerWalk> {
    let trimmed = strip_utf8_bom(bytes);
    if trimmed.len() >= INDEXED_WALK_THRESHOLD && trimmed.len() <= u32::MAX as usize {
        if let Ok(result) = indexed_walk_pointer(trimmed, segments) {
            return Ok(result);
        }
    }
    let mut walk = Walk::new(segments, &[], WalkGoal::Pointer, false);
    let mode = if segments.is_empty() {
        WalkMode::Build
    } else {
        WalkMode::Path(0)
    };
    let mut deserializer = serde_json::Deserializer::from_slice(trimmed);
    let root = Node {
        walk: &mut walk,
        mode,
        depth: 0,
    }
    .deserialize(&mut deserializer)
    .context("parsing JSON")?;
    deserializer.end().context("parsing JSON")?;
    if segments.is_empty() {
        walk.select(PointerSelection::Found(root));
    }
    Ok(PointerWalk {
        encoded_bytes: walk.encoded_bytes,
        max_depth: walk.max_depth,
        selected: walk.selected.unwrap_or(PointerSelection::Absent),
    })
}

/// Parses `bytes` with full validation, duplicate-key checking, and size/depth measurement
/// while resolving multiple candidate JSON pointers in a single pass. Returns the first
/// present non-null value (or `Null` if a candidate was null and none was non-null, or the
/// first earlier error) without materializing unreferenced sibling branches.
pub(crate) fn walk_pointers(bytes: &[u8], pointers: &[Vec<String>]) -> Result<PointerWalk> {
    let mut walk = Walk::new(&[], pointers, WalkGoal::Multi, false);
    let mode = if pointers.is_empty() {
        WalkMode::Skip
    } else {
        walk.multi_stack
            .extend((0..pointers.len()).map(|ptr_idx| (ptr_idx, 0)));
        WalkMode::Multi(0, pointers.len())
    };
    let mut deserializer = serde_json::Deserializer::from_slice(strip_utf8_bom(bytes));
    Node {
        walk: &mut walk,
        mode,
        depth: 0,
    }
    .deserialize(&mut deserializer)
    .context("parsing JSON")?;
    deserializer.end().context("parsing JSON")?;
    let mut saw_null = false;
    let mut selected = PointerSelection::Absent;
    for outcome in walk.multi_outcomes.into_iter().flatten() {
        match outcome {
            PointerSelection::Failed(message) => {
                selected = PointerSelection::Failed(message);
                saw_null = false;
                break;
            }
            PointerSelection::Found(serde_json::Value::Null) => {
                saw_null = true;
            }
            PointerSelection::Found(value) => {
                selected = PointerSelection::Found(value);
                saw_null = false;
                break;
            }
            PointerSelection::Absent => {}
        }
    }
    if saw_null {
        selected = PointerSelection::Found(serde_json::Value::Null);
    }
    Ok(PointerWalk {
        encoded_bytes: walk.encoded_bytes,
        max_depth: walk.max_depth,
        selected,
    })
}

/// Parses `bytes` with full validation, duplicate-key checking, and size/depth measurement
/// while checking only whether `segments` identifies a value (including `null`), allocating
/// no `serde_json::Value` for the target or any sibling branch.
pub(crate) fn walk_pointer_exists(bytes: &[u8], segments: &[String]) -> Result<PointerWalk> {
    let trimmed = strip_utf8_bom(bytes);
    if trimmed.len() >= INDEXED_WALK_THRESHOLD && trimmed.len() <= u32::MAX as usize {
        if let Ok(result) = indexed_walk_exists(trimmed, segments) {
            return Ok(result);
        }
    }
    let mut walk = Walk::new(segments, &[], WalkGoal::Exists, false);
    let mode = if segments.is_empty() {
        WalkMode::Exists
    } else {
        WalkMode::Path(0)
    };
    let mut deserializer = serde_json::Deserializer::from_slice(trimmed);
    Node {
        walk: &mut walk,
        mode,
        depth: 0,
    }
    .deserialize(&mut deserializer)
    .context("parsing JSON")?;
    deserializer.end().context("parsing JSON")?;
    Ok(PointerWalk {
        encoded_bytes: walk.encoded_bytes,
        max_depth: walk.max_depth,
        selected: walk.selected.unwrap_or(PointerSelection::Absent),
    })
}

/// Parses `bytes` with full validation, duplicate-key checking, and size/depth measurement
/// while extracting only the JSON type tag (`"null"`, `"boolean"`, `"number"`, `"string"`,
/// `"array"`, or `"object"`) at `segments` without materializing the target or siblings.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn walk_pointer_type(bytes: &[u8], segments: &[String]) -> Result<PointerTypeWalk> {
    let trimmed = strip_utf8_bom(bytes);
    if trimmed.len() >= INDEXED_WALK_THRESHOLD && trimmed.len() <= u32::MAX as usize {
        if let Ok(result) = indexed_walk_type(trimmed, segments) {
            return Ok(result);
        }
    }
    let mut walk = Walk::new(segments, &[], WalkGoal::TypeOf, false);
    let mode = if segments.is_empty() {
        WalkMode::TypeOf
    } else {
        WalkMode::Path(0)
    };
    let mut deserializer = serde_json::Deserializer::from_slice(trimmed);
    Node {
        walk: &mut walk,
        mode,
        depth: 0,
    }
    .deserialize(&mut deserializer)
    .context("parsing JSON")?;
    deserializer.end().context("parsing JSON")?;
    Ok(PointerTypeWalk {
        encoded_bytes: walk.encoded_bytes,
        max_depth: walk.max_depth,
        selected: walk.selected_type.unwrap_or(PointerTypeSelection::Absent),
    })
}

/// Validates and measures `bytes` without materializing any `serde_json::Value`.
/// Used when a pointer argument is invalid so document errors are still reported first
/// without allocating the full tree.
pub(crate) fn walk_pointer_skip(bytes: &[u8]) -> Result<PointerWalk> {
    let trimmed = strip_utf8_bom(bytes);
    if trimmed.len() >= INDEXED_WALK_THRESHOLD && trimmed.len() <= u32::MAX as usize {
        if let Ok(result) = indexed_walk_skip(trimmed) {
            return Ok(result);
        }
    }
    let mut walk = Walk::new(&[], &[], WalkGoal::Skip, false);
    let mut deserializer = serde_json::Deserializer::from_slice(trimmed);
    Node {
        walk: &mut walk,
        mode: WalkMode::Skip,
        depth: 0,
    }
    .deserialize(&mut deserializer)
    .context("parsing JSON")?;
    deserializer.end().context("parsing JSON")?;
    Ok(PointerWalk {
        encoded_bytes: walk.encoded_bytes,
        max_depth: walk.max_depth,
        selected: PointerSelection::Absent,
    })
}

/// Streams through the array at `array_segments` and invokes `on_item` with only the value
/// selected by `select_segments` for each element, never materializing discarded sibling
/// fields or the surrounding document.
pub(crate) fn walk_map_array(
    bytes: &[u8],
    array_segments: &[String],
    select_segments: &[String],
    mut on_item: impl FnMut(usize, PointerSelection) -> bool,
) -> Result<ArrayWalk> {
    let mut walk = Walk::new(
        array_segments,
        &[],
        WalkGoal::Map {
            select_segments,
            on_item: &mut on_item,
        },
        true,
    );
    let mode = if array_segments.is_empty() {
        WalkMode::MapTarget
    } else {
        WalkMode::Path(0)
    };
    let mut deserializer = serde_json::Deserializer::from_slice(strip_utf8_bom(bytes));
    Node {
        walk: &mut walk,
        mode,
        depth: 0,
    }
    .deserialize(&mut deserializer)
    .context("parsing JSON")?;
    deserializer.end().context("parsing JSON")?;
    let array_error = match walk.selected {
        Some(PointerSelection::Failed(message)) => Some(message),
        _ => None,
    };
    Ok(ArrayWalk {
        encoded_bytes: walk.encoded_bytes,
        max_depth: walk.max_depth,
        found_array: walk.found_array,
        array_error,
    })
}

/// Streams through the array at `array_segments`, materializing one element at a time and
/// passing it to `on_item` so non-matching elements are dropped immediately instead of
/// holding the whole document tree in memory.
pub(crate) fn walk_filter_array(
    bytes: &[u8],
    array_segments: &[String],
    mut on_item: impl FnMut(serde_json::Value) -> bool,
) -> Result<ArrayWalk> {
    let mut walk = Walk::new(
        array_segments,
        &[],
        WalkGoal::Filter {
            on_item: &mut on_item,
        },
        true,
    );
    let mode = if array_segments.is_empty() {
        WalkMode::FilterTarget
    } else {
        WalkMode::Path(0)
    };
    let mut deserializer = serde_json::Deserializer::from_slice(strip_utf8_bom(bytes));
    Node {
        walk: &mut walk,
        mode,
        depth: 0,
    }
    .deserialize(&mut deserializer)
    .context("parsing JSON")?;
    deserializer.end().context("parsing JSON")?;
    let array_error = match walk.selected {
        Some(PointerSelection::Failed(message)) => Some(message),
        _ => None,
    };
    Ok(ArrayWalk {
        encoded_bytes: walk.encoded_bytes,
        max_depth: walk.max_depth,
        found_array: walk.found_array,
        array_error,
    })
}

/// Minimum trimmed JSON byte length that invokes the simdjson stage-1 SIMD/SWAR
/// structural index before stage-2 navigation.
const INDEXED_WALK_THRESHOLD: usize = 128;

/// Recursion depth below `serde_json`'s default 128-level limit where the
/// indexed walker delegates to `serde_json` so boundary error text matches
/// verbatim.
const MAX_INDEXED_DEPTH: usize = 127;

/// Sentinel returned by the stage-2 indexed walker on any malformed input,
/// duplicate key, lone surrogate, invalid UTF-8, or depth boundary so the
/// caller falls back to `serde_json` for 100% error-text parity.
#[derive(Debug)]
struct FallbackToSerde;

#[derive(Clone, Copy)]
enum IndexedGoal {
    Pointer,
    Exists,
    TypeOf,
    Skip,
}

#[derive(Clone, Copy)]
enum IndexedMode {
    Skip,
    Path(usize),
    Build,
    Exists,
    TypeOf,
}

struct IndexedWalk<'a, 'p> {
    bytes: &'a [u8],
    structurals: &'a [u32],
    cursor: usize,
    segments: &'p [String],
    goal: IndexedGoal,
    encoded_bytes: usize,
    max_depth: usize,
    selected: Option<PointerSelection>,
    selected_type: Option<PointerTypeSelection>,
    key_stack: Vec<Cow<'a, str>>,
}

#[inline]
fn is_json_ws(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r')
}

#[inline]
fn is_json_value_terminator(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | b',' | b']' | b'}')
}

#[inline]
fn parse_hex4(bytes: &[u8]) -> Option<u32> {
    if bytes.len() < 4 {
        return None;
    }
    let mut value = 0u32;
    for &byte in &bytes[..4] {
        let digit = match byte {
            b'0'..=b'9' => u32::from(byte - b'0'),
            b'a'..=b'f' => u32::from(byte - b'a' + 10),
            b'A'..=b'F' => u32::from(byte - b'A' + 10),
            _ => return None,
        };
        value = (value << 4) | digit;
    }
    Some(value)
}

/// Validates an escaped JSON string interior (bytes between opening and closing
/// `"`) and returns its exact compact re-encoded length including the two
/// surrounding quotes, without allocating. Returns `None` on any invalid
/// escape, control byte, lone surrogate, or invalid UTF-8 sequence.
fn scan_escaped_str_encoded_len(slice: &[u8]) -> Option<usize> {
    let mut encoded = 2usize;
    let mut pos = 0usize;
    while pos < slice.len() {
        let next_esc = crate::bytes::find_json_escape(&slice[pos..]);
        let end = match next_esc {
            Some(rel) => pos + rel,
            None => slice.len(),
        };
        let chunk = &slice[pos..end];
        if !chunk.is_empty() {
            if !crate::bytes::is_ascii_fast(chunk) && std::str::from_utf8(chunk).is_err() {
                return None;
            }
            encoded = encoded.saturating_add(chunk.len());
        }
        if end == slice.len() {
            break;
        }
        let byte = slice[end];
        if byte != b'\\' {
            // Either an unescaped control byte (< 0x20) or an unexpected quote.
            return None;
        }
        let escape = *slice.get(end + 1)?;
        match escape {
            b'"' | b'\\' | b'b' | b'f' | b'n' | b'r' | b't' => {
                encoded = encoded.saturating_add(2);
                pos = end + 2;
            }
            b'/' => {
                encoded = encoded.saturating_add(1);
                pos = end + 2;
            }
            b'u' => {
                let code = parse_hex4(slice.get(end + 2..end + 6)?)?;
                if (0xd800..=0xdbff).contains(&code) {
                    if slice.get(end + 6) != Some(&b'\\') || slice.get(end + 7) != Some(&b'u') {
                        return None;
                    }
                    let low = parse_hex4(slice.get(end + 8..end + 12)?)?;
                    if !(0xdc00..=0xdfff).contains(&low) {
                        return None;
                    }
                    encoded = encoded.saturating_add(4);
                    pos = end + 12;
                } else if (0xdc00..=0xdfff).contains(&code) {
                    return None;
                } else {
                    let ch = char::from_u32(code)?;
                    encoded = encoded.saturating_add(match ch {
                        '"' | '\\' | '\x08' | '\t' | '\n' | '\x0c' | '\r' => 2,
                        '\0'..='\x1f' => 6,
                        _ => ch.len_utf8(),
                    });
                    pos = end + 6;
                }
            }
            _ => return None,
        }
    }
    Some(encoded)
}

/// Validates a JSON number slice and returns its compact `serde_json::Number`
/// display length, optionally materializing a `serde_json::Value`.
/// Uses a zero-allocation fast path for canonical decimal integers and
/// delegates floats, exponents, `-0`, and 20-digit boundaries to `serde_json`.
fn parse_json_number(
    raw: &[u8],
    build: bool,
) -> std::result::Result<(usize, Option<serde_json::Value>), FallbackToSerde> {
    if raw.is_empty() {
        return Err(FallbackToSerde);
    }
    let (neg, digits) = match raw.first().copied() {
        Some(b'-') => (true, &raw[1..]),
        _ => (false, raw),
    };
    let fast_canonical_int = !digits.is_empty()
        && raw.len() <= 19
        && !(digits[0] == b'0' && (neg || digits.len() > 1))
        && digits.iter().all(|b| b.is_ascii_digit());
    if fast_canonical_int {
        let value = if build {
            let text = std::str::from_utf8(raw).map_err(|_| FallbackToSerde)?;
            if neg {
                let n = text.parse::<i64>().map_err(|_| FallbackToSerde)?;
                Some(serde_json::Value::from(n))
            } else {
                let n = text.parse::<u64>().map_err(|_| FallbackToSerde)?;
                Some(serde_json::Value::from(n))
            }
        } else {
            None
        };
        return Ok((raw.len(), value));
    }
    let number: serde_json::Number = serde_json::from_slice(raw).map_err(|_| FallbackToSerde)?;
    let len = display_len(&number);
    let value = build.then_some(serde_json::Value::Number(number));
    Ok((len, value))
}

impl<'a, 'p> IndexedWalk<'a, 'p> {
    fn new(
        bytes: &'a [u8],
        structurals: &'a [u32],
        segments: &'p [String],
        goal: IndexedGoal,
    ) -> Self {
        Self {
            bytes,
            structurals,
            cursor: 0,
            segments,
            goal,
            encoded_bytes: 0,
            max_depth: 0,
            selected: None,
            selected_type: None,
            key_stack: Vec::new(),
        }
    }

    #[inline]
    fn enter(&mut self, depth: usize, bytes: usize) {
        self.max_depth = self.max_depth.max(depth);
        self.encoded_bytes = self.encoded_bytes.saturating_add(bytes);
    }

    #[inline]
    fn select(&mut self, outcome: PointerSelection) {
        if matches!(self.goal, IndexedGoal::TypeOf) && self.selected_type.is_none() {
            match &outcome {
                PointerSelection::Absent => {
                    self.selected_type = Some(PointerTypeSelection::Absent);
                }
                PointerSelection::Failed(message) => {
                    self.selected_type = Some(PointerTypeSelection::Failed(message.clone()));
                }
                PointerSelection::Found(_) => {}
            }
        }
        if self.selected.is_none() {
            self.selected = Some(outcome);
        }
    }

    #[inline]
    fn descend_from(&self, mode: IndexedMode) -> IndexedMode {
        match (mode, self.goal) {
            (IndexedMode::Path(position), IndexedGoal::Pointer) => {
                if position + 1 == self.segments.len() {
                    IndexedMode::Build
                } else {
                    IndexedMode::Path(position + 1)
                }
            }
            (IndexedMode::Path(position), IndexedGoal::Exists) => {
                if position + 1 == self.segments.len() {
                    IndexedMode::Exists
                } else {
                    IndexedMode::Path(position + 1)
                }
            }
            (IndexedMode::Path(position), IndexedGoal::TypeOf) => {
                if position + 1 == self.segments.len() {
                    IndexedMode::TypeOf
                } else {
                    IndexedMode::Path(position + 1)
                }
            }
            _ => IndexedMode::Skip,
        }
    }

    #[inline]
    fn next_pos(&mut self) -> std::result::Result<usize, FallbackToSerde> {
        let &pos = self.structurals.get(self.cursor).ok_or(FallbackToSerde)?;
        self.cursor += 1;
        Ok(pos as usize)
    }

    #[inline]
    fn peek_pos(&self) -> std::result::Result<usize, FallbackToSerde> {
        let &pos = self.structurals.get(self.cursor).ok_or(FallbackToSerde)?;
        Ok(pos as usize)
    }

    /// Finds the closing quote byte index for a JSON string starting at
    /// `start` (`self.bytes[start] == b'"'`). Returns `(close_pos, has_escape)`.
    fn find_string_close(
        &self,
        start: usize,
    ) -> std::result::Result<(usize, bool), FallbackToSerde> {
        let mut pos = start + 1;
        let Some(first_rel) = crate::bytes::find_json_escape(&self.bytes[pos..]) else {
            return Err(FallbackToSerde);
        };
        let first_idx = pos + first_rel;
        let first_byte = self.bytes[first_idx];
        if first_byte == b'"' {
            return Ok((first_idx, false));
        }
        if first_byte < 0x20 {
            return Err(FallbackToSerde);
        }
        // String contains at least one backslash escape.
        pos = first_idx + 2;
        loop {
            if pos >= self.bytes.len() {
                return Err(FallbackToSerde);
            }
            let Some(rel) = crate::bytes::find_json_escape(&self.bytes[pos..]) else {
                return Err(FallbackToSerde);
            };
            let idx = pos + rel;
            let byte = self.bytes[idx];
            if byte == b'"' {
                return Ok((idx, true));
            }
            if byte < 0x20 {
                return Err(FallbackToSerde);
            }
            pos = idx + 2;
        }
    }

    fn read_string_cow(
        &self,
        start: usize,
    ) -> std::result::Result<(Cow<'a, str>, usize, usize), FallbackToSerde> {
        let (close_pos, has_escape) = self.find_string_close(start)?;
        if !has_escape {
            let slice = &self.bytes[start + 1..close_pos];
            let text = std::str::from_utf8(slice).map_err(|_| FallbackToSerde)?;
            return Ok((
                Cow::Borrowed(text),
                slice.len().saturating_add(2),
                close_pos + 1,
            ));
        }
        let decoded: String =
            serde_json::from_slice(&self.bytes[start..=close_pos]).map_err(|_| FallbackToSerde)?;
        let len = encoded_str_len(&decoded);
        Ok((Cow::Owned(decoded), len, close_pos + 1))
    }

    fn skip_string_measure(
        &self,
        start: usize,
    ) -> std::result::Result<(usize, usize), FallbackToSerde> {
        let (close_pos, has_escape) = self.find_string_close(start)?;
        let slice = &self.bytes[start + 1..close_pos];
        if !has_escape {
            if !crate::bytes::is_ascii_fast(slice) && std::str::from_utf8(slice).is_err() {
                return Err(FallbackToSerde);
            }
            return Ok((slice.len().saturating_add(2), close_pos + 1));
        }
        let len = scan_escaped_str_encoded_len(slice).ok_or(FallbackToSerde)?;
        Ok((len, close_pos + 1))
    }

    fn walk_value(
        &mut self,
        mode: IndexedMode,
        depth: usize,
    ) -> std::result::Result<(serde_json::Value, usize), FallbackToSerde> {
        let pos = self.next_pos()?;
        let byte = self.bytes[pos];
        match byte {
            b'{' => self.walk_object(mode, depth),
            b'[' => self.walk_array(mode, depth),
            b'"' => self.walk_string_value(pos, mode, depth),
            _ => self.walk_scalar(pos, mode, depth),
        }
    }

    fn walk_string_value(
        &mut self,
        pos: usize,
        mode: IndexedMode,
        depth: usize,
    ) -> std::result::Result<(serde_json::Value, usize), FallbackToSerde> {
        match mode {
            IndexedMode::Build => {
                let (text, len, end) = self.read_string_cow(pos)?;
                self.enter(depth, len);
                Ok((serde_json::Value::String(text.into_owned()), end))
            }
            IndexedMode::Exists => {
                let (len, end) = self.skip_string_measure(pos)?;
                self.enter(depth, len);
                self.select(PointerSelection::Found(serde_json::Value::Null));
                Ok((serde_json::Value::Null, end))
            }
            IndexedMode::TypeOf => {
                let (len, end) = self.skip_string_measure(pos)?;
                self.enter(depth, len);
                if self.selected_type.is_none() {
                    self.selected_type = Some(PointerTypeSelection::Found("string"));
                }
                Ok((serde_json::Value::Null, end))
            }
            IndexedMode::Path(_) => {
                let (len, end) = self.skip_string_measure(pos)?;
                self.enter(depth, len);
                self.select(PointerSelection::Absent);
                Ok((serde_json::Value::Null, end))
            }
            IndexedMode::Skip => {
                let (len, end) = self.skip_string_measure(pos)?;
                self.enter(depth, len);
                Ok((serde_json::Value::Null, end))
            }
        }
    }

    fn walk_scalar(
        &mut self,
        pos: usize,
        mode: IndexedMode,
        depth: usize,
    ) -> std::result::Result<(serde_json::Value, usize), FallbackToSerde> {
        let mut end = pos;
        while end < self.bytes.len() && !is_json_value_terminator(self.bytes[end]) {
            end += 1;
        }
        let raw = &self.bytes[pos..end];
        let build = matches!(mode, IndexedMode::Build);
        let (len, type_tag, built) = match raw {
            b"null" => (4usize, "null", build.then_some(serde_json::Value::Null)),
            b"true" => (
                4usize,
                "boolean",
                build.then_some(serde_json::Value::Bool(true)),
            ),
            b"false" => (
                5usize,
                "boolean",
                build.then_some(serde_json::Value::Bool(false)),
            ),
            _ => {
                let (num_len, num_value) = parse_json_number(raw, build)?;
                (num_len, "number", num_value)
            }
        };
        self.enter(depth, len);
        match mode {
            IndexedMode::Skip => Ok((serde_json::Value::Null, end)),
            IndexedMode::Build => Ok((built.unwrap_or(serde_json::Value::Null), end)),
            IndexedMode::Exists => {
                self.select(PointerSelection::Found(serde_json::Value::Null));
                Ok((serde_json::Value::Null, end))
            }
            IndexedMode::TypeOf => {
                if self.selected_type.is_none() {
                    self.selected_type = Some(PointerTypeSelection::Found(type_tag));
                }
                Ok((serde_json::Value::Null, end))
            }
            IndexedMode::Path(_) => {
                self.select(PointerSelection::Absent);
                Ok((serde_json::Value::Null, end))
            }
        }
    }

    fn walk_array(
        &mut self,
        mode: IndexedMode,
        depth: usize,
    ) -> std::result::Result<(serde_json::Value, usize), FallbackToSerde> {
        if depth >= MAX_INDEXED_DEPTH {
            return Err(FallbackToSerde);
        }
        self.enter(depth, 2);
        match mode {
            IndexedMode::Exists => {
                self.select(PointerSelection::Found(serde_json::Value::Null));
            }
            IndexedMode::TypeOf => {
                if self.selected_type.is_none() {
                    self.selected_type = Some(PointerTypeSelection::Found("array"));
                }
            }
            _ => {}
        }
        let target = match mode {
            IndexedMode::Path(position) => {
                let segment = self
                    .segments
                    .get(position)
                    .map(String::as_str)
                    .unwrap_or("");
                match index_status(segment) {
                    IndexStatus::At(index) => Some(index),
                    IndexStatus::Absent => {
                        self.select(PointerSelection::Absent);
                        None
                    }
                    IndexStatus::Failed(error) => {
                        self.select(PointerSelection::Failed(error));
                        None
                    }
                }
            }
            _ => None,
        };
        let next = self.peek_pos()?;
        if self.bytes[next] == b']' {
            self.cursor += 1;
            if target.is_some() {
                self.select(PointerSelection::Absent);
            }
            let out = if matches!(mode, IndexedMode::Build) {
                serde_json::Value::Array(Vec::new())
            } else {
                serde_json::Value::Null
            };
            return Ok((out, next + 1));
        }

        let child_depth = depth + 1;
        let mut items = Vec::new();
        let mut index = 0usize;
        loop {
            if index > 0 {
                self.enter(depth, 1);
            }
            let child_mode = match mode {
                IndexedMode::Build => IndexedMode::Build,
                IndexedMode::Path(_) if target == Some(index) => self.descend_from(mode),
                _ => IndexedMode::Skip,
            };
            let (value, _) = self.walk_value(child_mode, child_depth)?;
            match mode {
                IndexedMode::Build => items.push(value),
                IndexedMode::Path(_) if matches!(child_mode, IndexedMode::Build) => {
                    self.select(PointerSelection::Found(value));
                }
                _ => {}
            }
            index += 1;
            let sep_pos = self.next_pos()?;
            match self.bytes[sep_pos] {
                b',' => continue,
                b']' => {
                    if let Some(target_idx) = target {
                        if target_idx >= index {
                            self.select(PointerSelection::Absent);
                        }
                    }
                    let out = if matches!(mode, IndexedMode::Build) {
                        serde_json::Value::Array(items)
                    } else {
                        serde_json::Value::Null
                    };
                    return Ok((out, sep_pos + 1));
                }
                _ => return Err(FallbackToSerde),
            }
        }
    }

    fn walk_object(
        &mut self,
        mode: IndexedMode,
        depth: usize,
    ) -> std::result::Result<(serde_json::Value, usize), FallbackToSerde> {
        if depth >= MAX_INDEXED_DEPTH {
            return Err(FallbackToSerde);
        }
        self.enter(depth, 2);
        match mode {
            IndexedMode::Exists => {
                self.select(PointerSelection::Found(serde_json::Value::Null));
            }
            IndexedMode::TypeOf => {
                if self.selected_type.is_none() {
                    self.selected_type = Some(PointerTypeSelection::Found("object"));
                }
            }
            _ => {}
        }
        let next = self.peek_pos()?;
        if self.bytes[next] == b'}' {
            self.cursor += 1;
            if matches!(mode, IndexedMode::Path(_)) {
                self.select(PointerSelection::Absent);
            }
            let out = if matches!(mode, IndexedMode::Build) {
                serde_json::Value::Object(serde_json::Map::new())
            } else {
                serde_json::Value::Null
            };
            return Ok((out, next + 1));
        }

        let target_segment = match mode {
            IndexedMode::Path(position) => self.segments.get(position).map(String::as_str),
            _ => None,
        };
        let child_depth = depth + 1;
        let mut fields = serde_json::Map::new();
        let key_base = self.key_stack.len();
        let mut large_seen: Option<std::collections::HashSet<Cow<'a, str>>> = None;
        let mut count = 0usize;
        loop {
            let key_pos = self.next_pos()?;
            if self.bytes[key_pos] != b'"' {
                self.key_stack.truncate(key_base);
                return Err(FallbackToSerde);
            }
            let (key, key_encoded_len, _) = match self.read_string_cow(key_pos) {
                Ok(parsed) => parsed,
                Err(fallback) => {
                    self.key_stack.truncate(key_base);
                    return Err(fallback);
                }
            };
            let colon_pos = match self.next_pos() {
                Ok(pos) => pos,
                Err(fallback) => {
                    self.key_stack.truncate(key_base);
                    return Err(fallback);
                }
            };
            if self.bytes[colon_pos] != b':' {
                self.key_stack.truncate(key_base);
                return Err(FallbackToSerde);
            }
            if count > 0 {
                self.enter(depth, 1);
            }
            count += 1;
            self.enter(depth, key_encoded_len.saturating_add(1));
            let child_mode = match mode {
                IndexedMode::Build => IndexedMode::Build,
                IndexedMode::Path(_) if target_segment.is_some_and(|seg| seg == key.as_ref()) => {
                    self.descend_from(mode)
                }
                _ => IndexedMode::Skip,
            };
            let value = match self.walk_value(child_mode, child_depth) {
                Ok((val, _)) => val,
                Err(fallback) => {
                    self.key_stack.truncate(key_base);
                    return Err(fallback);
                }
            };
            if matches!(mode, IndexedMode::Build) {
                match fields.entry(key.into_owned()) {
                    serde_json::map::Entry::Vacant(entry) => {
                        entry.insert(value);
                    }
                    serde_json::map::Entry::Occupied(_) => {
                        self.key_stack.truncate(key_base);
                        return Err(FallbackToSerde);
                    }
                }
            } else {
                if let Some(seen) = &mut large_seen {
                    if !seen.insert(key) {
                        self.key_stack.truncate(key_base);
                        return Err(FallbackToSerde);
                    }
                } else if self.key_stack[key_base..]
                    .iter()
                    .any(|existing| existing.as_ref() == key.as_ref())
                {
                    self.key_stack.truncate(key_base);
                    return Err(FallbackToSerde);
                } else {
                    self.key_stack.push(key);
                    if self.key_stack.len() - key_base >= LINEAR_KEY_LIMIT {
                        let mut seen =
                            std::collections::HashSet::with_capacity(LINEAR_KEY_LIMIT * 2);
                        for existing in self.key_stack.drain(key_base..) {
                            seen.insert(existing);
                        }
                        large_seen = Some(seen);
                    }
                }
                if matches!(mode, IndexedMode::Path(_)) && matches!(child_mode, IndexedMode::Build)
                {
                    self.select(PointerSelection::Found(value));
                }
            }
            let sep_pos = match self.next_pos() {
                Ok(pos) => pos,
                Err(fallback) => {
                    self.key_stack.truncate(key_base);
                    return Err(fallback);
                }
            };
            match self.bytes[sep_pos] {
                b',' => continue,
                b'}' => {
                    self.key_stack.truncate(key_base);
                    if matches!(mode, IndexedMode::Path(_)) {
                        self.select(PointerSelection::Absent);
                    }
                    let out = if matches!(mode, IndexedMode::Build) {
                        serde_json::Value::Object(fields)
                    } else {
                        serde_json::Value::Null
                    };
                    return Ok((out, sep_pos + 1));
                }
                _ => {
                    self.key_stack.truncate(key_base);
                    return Err(FallbackToSerde);
                }
            }
        }
    }
}

fn run_indexed_walk(
    bytes: &[u8],
    segments: &[String],
    goal: IndexedGoal,
) -> std::result::Result<
    (
        usize,
        usize,
        Option<PointerSelection>,
        Option<PointerTypeSelection>,
    ),
    FallbackToSerde,
> {
    let mut structurals = Vec::with_capacity((bytes.len() / 16).clamp(16, 4096));
    if crate::bytes::json_build_structural_index(bytes, &mut structurals) || structurals.is_empty()
    {
        return Err(FallbackToSerde);
    }
    let root_mode = match goal {
        IndexedGoal::Pointer if segments.is_empty() => IndexedMode::Build,
        IndexedGoal::Exists if segments.is_empty() => IndexedMode::Exists,
        IndexedGoal::TypeOf if segments.is_empty() => IndexedMode::TypeOf,
        IndexedGoal::Skip => IndexedMode::Skip,
        _ => IndexedMode::Path(0),
    };
    let mut walk = IndexedWalk::new(bytes, &structurals, segments, goal);
    let (root, end) = walk.walk_value(root_mode, 0)?;
    if walk.cursor != structurals.len() || !bytes[end..].iter().all(|&b| is_json_ws(b)) {
        return Err(FallbackToSerde);
    }
    if matches!(goal, IndexedGoal::Pointer) && segments.is_empty() {
        walk.select(PointerSelection::Found(root));
    }
    Ok((
        walk.encoded_bytes,
        walk.max_depth,
        walk.selected,
        walk.selected_type,
    ))
}

fn indexed_walk_pointer(
    bytes: &[u8],
    segments: &[String],
) -> std::result::Result<PointerWalk, FallbackToSerde> {
    let (encoded_bytes, max_depth, selected, _) =
        run_indexed_walk(bytes, segments, IndexedGoal::Pointer)?;
    Ok(PointerWalk {
        encoded_bytes,
        max_depth,
        selected: selected.unwrap_or(PointerSelection::Absent),
    })
}

fn indexed_walk_exists(
    bytes: &[u8],
    segments: &[String],
) -> std::result::Result<PointerWalk, FallbackToSerde> {
    let (encoded_bytes, max_depth, selected, _) =
        run_indexed_walk(bytes, segments, IndexedGoal::Exists)?;
    Ok(PointerWalk {
        encoded_bytes,
        max_depth,
        selected: selected.unwrap_or(PointerSelection::Absent),
    })
}

fn indexed_walk_type(
    bytes: &[u8],
    segments: &[String],
) -> std::result::Result<PointerTypeWalk, FallbackToSerde> {
    let (encoded_bytes, max_depth, _, selected_type) =
        run_indexed_walk(bytes, segments, IndexedGoal::TypeOf)?;
    Ok(PointerTypeWalk {
        encoded_bytes,
        max_depth,
        selected: selected_type.unwrap_or(PointerTypeSelection::Absent),
    })
}

fn indexed_walk_skip(bytes: &[u8]) -> std::result::Result<PointerWalk, FallbackToSerde> {
    let (encoded_bytes, max_depth, _, _) = run_indexed_walk(bytes, &[], IndexedGoal::Skip)?;
    Ok(PointerWalk {
        encoded_bytes,
        max_depth,
        selected: PointerSelection::Absent,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_parser_matches_serde_reference() {
        let documents = [
            r#"null"#,
            r#"{"unicode":"雪 café","escaped":"line\nquote\"slash\\","nested":[{},[],{"x":true}]}"#,
            r#"[-9223372036854775808,9223372036854775807,9223372036854775808,18446744073709551615,-1,0,1,1.0,-2.5,1e20]"#,
            r#"{"same":1,"empty_object":{},"empty_array":[]}"#,
        ];
        for document in documents {
            let bytes = document.as_bytes();
            assert_eq!(
                parse(bytes).unwrap(),
                old_parse(bytes).unwrap(),
                "{document}"
            );
        }

        for bytes in [&b""[..], b"null trailing", b"{"] {
            assert_eq!(
                format!("{:#}", parse(bytes).unwrap_err()),
                format!("{:#}", old_parse(bytes).unwrap_err()),
                "{}",
                String::from_utf8_lossy(bytes)
            );
        }

        assert!(to_json(&Value::Reference("missing".into()))
            .unwrap_err()
            .to_string()
            .contains("cannot encode an unresolved reference"));
    }

    #[test]
    fn duplicate_json_object_keys_are_rejected_with_source_position() {
        let error = parse(br#"{"a":1,"a":2}"#).expect_err("duplicate key must fail");
        let message = format!("{error:#}");
        assert!(message.contains("duplicate key \"a\""), "{message}");
        assert!(message.contains("line 1 column"), "{message}");
    }

    #[test]
    fn indexed_walk_matches_serde_walk_across_edge_cases() {
        let padding = "p".repeat(160);
        let docs = [
            format!(
                r#"{{"pad":"{padding}","keep":{{"nested":[1,null,true,false,-0,1e2,1.0,18446744073709551615,-9223372036854775808,"plain","esc\n\t\"\\\/\u0041\u0007\uD83D\uDE00","utf8雪café😀"]}},"a/b":{{"c~d":42}},"empty_obj":{{}},"empty_arr":[]}}"#
            ),
            format!("\u{feff}{{\"pad\":\"{padding}\",\"arr\":[{{\"k\":1}},{{\"k\":2}}]}}"),
        ];
        let paths: Vec<Vec<String>> = vec![
            vec![],
            vec!["keep".into()],
            vec!["keep".into(), "nested".into(), "4".into()],
            vec!["keep".into(), "nested".into(), "5".into()],
            vec!["keep".into(), "nested".into(), "11".into()],
            vec!["keep".into(), "nested".into(), "12".into()],
            vec!["keep".into(), "nested".into(), "01".into()],
            vec!["keep".into(), "nested".into(), "-".into()],
            vec!["a/b".into(), "c~d".into()],
            vec!["missing".into()],
            vec!["empty_obj".into(), "x".into()],
            vec!["empty_arr".into(), "0".into()],
        ];
        for doc in &docs {
            let trimmed = strip_utf8_bom(doc.as_bytes());
            assert!(trimmed.len() >= INDEXED_WALK_THRESHOLD);
            for path in &paths {
                let indexed = indexed_walk_pointer(trimmed, path).expect("indexed walk succeeds");
                let mut walk = Walk::new(path, &[], WalkGoal::Pointer, false);
                let mode = if path.is_empty() {
                    WalkMode::Build
                } else {
                    WalkMode::Path(0)
                };
                let mut de = serde_json::Deserializer::from_slice(trimmed);
                let root = Node {
                    walk: &mut walk,
                    mode,
                    depth: 0,
                }
                .deserialize(&mut de)
                .expect("serde walk succeeds");
                de.end().expect("no trailing bytes");
                if path.is_empty() {
                    walk.select(PointerSelection::Found(root));
                }
                assert_eq!(indexed.encoded_bytes, walk.encoded_bytes, "bytes {path:?}");
                assert_eq!(indexed.max_depth, walk.max_depth, "depth {path:?}");
                match (
                    indexed.selected,
                    walk.selected.unwrap_or(PointerSelection::Absent),
                ) {
                    (PointerSelection::Absent, PointerSelection::Absent) => {}
                    (PointerSelection::Found(a), PointerSelection::Found(b)) => {
                        assert_eq!(a, b, "found {path:?}")
                    }
                    (PointerSelection::Failed(a), PointerSelection::Failed(b)) => {
                        assert_eq!(a, b, "failed {path:?}")
                    }
                    _ => panic!("mismatched selection for {path:?}"),
                }

                let idx_exists = indexed_walk_exists(trimmed, path).expect("indexed exists");
                assert_eq!(idx_exists.encoded_bytes, walk.encoded_bytes);
                assert_eq!(idx_exists.max_depth, walk.max_depth);

                let idx_type = indexed_walk_type(trimmed, path).expect("indexed type");
                assert_eq!(idx_type.encoded_bytes, walk.encoded_bytes);
                assert_eq!(idx_type.max_depth, walk.max_depth);
            }
            let idx_skip = indexed_walk_skip(trimmed).expect("indexed skip");
            let ref_skip = walk_pointer_skip(trimmed).expect("ref skip");
            assert_eq!(idx_skip.encoded_bytes, ref_skip.encoded_bytes);
            assert_eq!(idx_skip.max_depth, ref_skip.max_depth);
        }

        // Duplicate keys, trailing garbage, unclosed strings, invalid escapes,
        // and invalid UTF-8 must fall back to serde_json with exact errors.
        let mut bad_docs: Vec<Vec<u8>> = vec![
            format!(r#"{{"pad":"{padding}","dup":{{"x":1,"x":2}}}}"#).into_bytes(),
            format!(r#"{{"pad":"{padding}","ok":1}} trailing"#).into_bytes(),
            format!(r#"{{"pad":"{padding}","bad":"\uD800"}}"#).into_bytes(),
            format!(r#"{{"pad":"{padding}","bad":"\q"}}"#).into_bytes(),
            format!(r#"{{"pad":"{padding}","bad":"unclosed"#).into_bytes(),
            format!(r#"{{"pad":"{padding}","bad":01}}"#).into_bytes(),
            format!(r#"{{"pad":"{padding}","bad":123"abc"}}"#).into_bytes(),
        ];
        let mut bad_utf8 = format!(r#"{{"pad":"{padding}","bad":""#).into_bytes();
        bad_utf8.extend_from_slice(&[0xff, 0xfe]);
        bad_utf8.extend_from_slice(br#""}"#);
        bad_docs.push(bad_utf8);

        for raw in &bad_docs {
            assert!(
                indexed_walk_pointer(raw, &["pad".into()]).is_err(),
                "expected fallback for {:?}",
                String::from_utf8_lossy(raw)
            );
            assert!(
                walk_pointer(raw, &["pad".into()]).is_err(),
                "expected parse error for {:?}",
                String::from_utf8_lossy(raw)
            );
        }
    }
}
