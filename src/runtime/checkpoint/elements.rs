//! Per-element checkpoint records for top-level `for each` and `parallel for each`.
//!
//! A top-level `for each` (a `Loop` step) and a `parallel for each` (a `TaskGroup`
//! step with `each`) are one in-flight node. While such a node runs, each element
//! gets a `begin` line before it starts and a `commit` line once it has succeeded.
//! The lines live in `elements.jsonl`, separate from the completed-node log, and
//! only the in-flight node's log is ever read.
//!
//! Resume replays the log. Committed elements are skipped and their results are
//! restored: a sequential loop continues from the state after its last committed
//! element, and a parallel group takes the recorded results of its committed
//! elements. A committed element whose list entry changed refuses resume. Entries
//! appended after the committed ones run normally. A `begin` without a `commit`
//! is an element that may have started; it needs `--retry-uncertain` when its body
//! can have side effects.

use super::*;
use crate::ast::{LoopKind, Program, StepKind, TaskEach};
use crate::contracts::{EffectCertainty, Outcome, OutcomeKind};
use crate::manifest::Registry;
use crate::runtime::loops::LoopStack;
use crate::runtime::resume::{retry_safe, uncertain_on_failure};
use crate::runtime::tasks::GroupSink;
use crate::runtime::AppletInvocationResult;
use std::collections::BTreeSet;

const ELEMENT_LOG: &str = "elements.jsonl";

// The directory entry must be durable before any begin record is relied on.
#[cfg_attr(unix, allow(dead_code))]
fn open_synced_element_file(
    directory: &Path,
    sync: impl FnOnce(&Path) -> Result<()>,
) -> Result<File> {
    let path = directory.join(ELEMENT_LOG);
    let file = open_regular(&path, "checkpoint element log", true)?;
    restrict_file(&file)?;
    // Also sync existing entries: a prior attempt may have created the file but
    // failed before making its name durable.
    sync(directory)?;
    Ok(file)
}

/// The longest element-log line a run writes and resume reads back (#187). A commit
/// holds its output and stderr inline as hex and a parallel element's value inline,
/// so the bound scales with the output limit. Writing refuses a longer line, so a
/// line the reader rejects was not written by a run with the same output limit.
pub(crate) fn element_line_limit(max_output_bytes: usize) -> usize {
    max_output_bytes
        .saturating_mul(64)
        .saturating_add(super::MAX_CHECKPOINT_LOG_LINE)
}

/// Where the element log stood at the last journal write. Element commits do not
/// write the journal, so lines after the anchor are covered by the chain alone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ElementAnchor {
    pub lines: usize,
    pub chain: String,
}
const ELEMENT_CHAIN_LABEL: &str = "execute-checkpoint-elements/v4";
const ELEMENT_FINGERPRINT_LABEL: &str = "execute-element-v1";

#[cfg(test)]
mod lane_v3_tests {
    use super::super::lane_v3_tests::{journal, measured};
    use super::*;

    fn open_elements(journal: &mut Journal) {
        journal.elements_file = Some(
            fs::OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .open(journal.directory.join(ELEMENT_LOG))
                .unwrap(),
        );
    }

    fn legacy_fingerprint(node: &str, index: usize, item: &Value) -> String {
        let mut hash = Sha256::new();
        hash.update(ELEMENT_FINGERPRINT_LABEL.as_bytes());
        hash.update(b"\n");
        hash.update(node.as_bytes());
        hash.update(b"\n");
        hash.update(index.to_string().as_bytes());
        hash.update(b"\n");
        hash.update(serde_json::to_vec(item).unwrap());
        format!("{:x}", hash.finalize())
    }

    #[test]
    fn element_log_entry_is_synced_before_begin_can_be_written() {
        let (_temp, _options, mut journal) = journal();
        let directory = journal.directory.clone();
        let mut sync_called = false;
        journal
            .write_element_bytes_with_sync(&mut b"begin".to_vec(), true, |synced| {
                assert_eq!(synced, directory);
                assert_eq!(fs::metadata(synced.join(ELEMENT_LOG)).unwrap().len(), 0);
                sync_called = true;
                Ok(())
            })
            .unwrap();
        assert!(sync_called);
        assert_eq!(fs::read(directory.join(ELEMENT_LOG)).unwrap(), b"begin\n");
        journal.elements_file = None;
        let error = journal.write_element_bytes_with_sync(&mut b"another".to_vec(), true, |_| {
            anyhow::bail!("sync failed")
        });
        assert!(error.is_err());
        assert_eq!(fs::read(directory.join(ELEMENT_LOG)).unwrap(), b"begin\n");
    }

    #[test]
    fn fingerprint_parity_and_allocation_reduction() {
        for item in [
            Value::Integer(i64::MIN),
            Value::String("雪\n\"\\".repeat(4096)),
            Value::List(vec![
                Value::Bool(true),
                Value::List(vec![Value::Integer(0)]),
            ]),
        ] {
            for index in [0, 9, 10, usize::MAX] {
                let (old, old_calls, _) = measured(|| legacy_fingerprint("node", index, &item));
                let (new, calls, _) =
                    measured(|| element_fingerprint("node", index, &item).unwrap());
                assert_eq!(new, old);
                assert!(calls < old_calls, "old={old_calls}, new={calls}");
            }
        }
    }

    #[test]
    fn element_line_has_no_second_buffer() {
        let (_temp, _options, mut journal) = journal();
        open_elements(&mut journal);
        journal
            .write_element_bytes(&mut b"{}".to_vec(), false)
            .unwrap();
        let mut line = vec![b'x'; 128 * 1024];
        line.reserve(1);
        let (result, _, bytes) = measured(|| journal.write_element_bytes(&mut line, false));
        result.unwrap();
        assert!(bytes < line.len(), "allocated {bytes} bytes");
    }

    #[test]
    fn element_serialization_reuses_capacity() {
        let (_temp, _options, mut journal) = journal();
        open_elements(&mut journal);
        let entry = ElementLine::Begin {
            index: 0,
            fingerprint: "x".repeat(128 * 1024),
            uncertain: false,
        };
        journal.write_element_line(&entry, false).unwrap();
        let (result, _, bytes) = measured(|| journal.write_element_line(&entry, false));
        result.unwrap();
        assert!(bytes < 4096, "allocated {bytes} bytes");
    }

    #[test]
    fn collection_preserves_every_element_state_until_node_commits() {
        let (_temp, _options, mut journal) = journal();
        let cwd = journal.directory.parent().unwrap().to_path_buf();
        journal
            .begin_node_record(NodeBegin {
                fingerprint: "loop",
                start: 0,
                end: 2,
                line: 1,
                cwd_before: &cwd,
                retry_safe: true,
                step_id: None,
                element_kind: None,
            })
            .unwrap();
        open_elements(&mut journal);
        for index in 0..3 {
            let bindings =
                BTreeMap::from([("acc".to_owned(), Value::String(format!("state-{index}")))]);
            journal
                .commit_state(index, format!("element-{index}"), &cwd, b"", &bindings)
                .unwrap();
        }
        journal.sync_elements().unwrap();
        journal.collect_unreferenced_blobs();
        for index in 0..3 {
            let bytes = serde_json::to_vec(&Value::String(format!("state-{index}"))).unwrap();
            assert!(
                journal.blobs_directory.join(hex_digest(&bytes)).exists(),
                "lost state blob for element {index}"
            );
        }
        journal.load_elements().unwrap();
        assert_eq!(journal.element_replay.as_ref().unwrap().commits.len(), 3);
        journal
            .complete_node_parts(&cwd, b"", std::iter::empty())
            .unwrap();
        assert_eq!(fs::read_dir(&journal.blobs_directory).unwrap().count(), 1);
    }

    #[test]
    fn element_framing_and_chain_stay_identical() {
        let (_temp, _options, mut journal) = journal();
        open_elements(&mut journal);
        let entry = ElementLine::Begin {
            index: 17,
            fingerprint: "雪\nquoted\"".to_owned(),
            uncertain: true,
        };
        let mut expected = serde_json::to_vec(&entry).unwrap();
        let expected_chain = chain_step(&journal.elements_chain, &expected);
        journal.write_element_line(&entry, true).unwrap();
        expected.push(b'\n');
        assert_eq!(
            fs::read(journal.directory.join(ELEMENT_LOG)).unwrap(),
            expected
        );
        assert_eq!(journal.elements_chain, expected_chain);
        assert_eq!(journal.elements_bytes, expected.len() as u64);
        assert_eq!(journal.elements_lines, 1);
        assert!(journal.element_buffer.is_empty());
    }

    fn legacy_write_element(journal: &mut Journal, entry: &ElementLine) {
        let line = serde_json::to_vec(entry).unwrap();
        let mut record = Vec::with_capacity(line.len() + 1);
        record.extend_from_slice(&line);
        record.push(b'\n');
        journal
            .elements_file
            .as_mut()
            .unwrap()
            .write_all(&record)
            .unwrap();
        journal.elements_chain = chain_step(&journal.elements_chain, &line);
        journal.elements_bytes += record.len() as u64;
        journal.elements_lines += 1;
        if journal.elements_synced_at.elapsed() >= ELEMENT_SYNC_INTERVAL {
            journal.sync_open_element_file().unwrap();
        } else {
            journal.elements_dirty = true;
        }
    }

    #[test]
    #[ignore = "explicit checkpoint allocation and elapsed-time microbenchmark"]
    fn checkpoint_memory_microbenchmark() {
        for size in [16, 4096] {
            let item = Value::String("x".repeat(size));
            for optimized in [false, true] {
                let started = std::time::Instant::now();
                let (_, calls, bytes) = measured(|| {
                    for index in 0..1000 {
                        std::hint::black_box(if optimized {
                            element_fingerprint("node", index, &item).unwrap()
                        } else {
                            legacy_fingerprint("node", index, &item)
                        });
                    }
                });
                eprintln!(
                    "fingerprint size={size} optimized={optimized}: {:?}, {calls} allocations, {bytes} bytes",
                    started.elapsed()
                );
                let (_temp, _options, mut journal) = journal();
                open_elements(&mut journal);
                let entry = ElementLine::Begin {
                    index: 0,
                    fingerprint: "x".repeat(size),
                    uncertain: false,
                };
                // Warm both file and reusable buffer before measuring steady commits.
                journal.write_element_line(&entry, false).unwrap();
                let started = std::time::Instant::now();
                let (_, calls, bytes) = measured(|| {
                    for _ in 0..1000 {
                        if optimized {
                            journal.write_element_line(&entry, false).unwrap();
                        } else {
                            legacy_write_element(&mut journal, &entry);
                        }
                    }
                });
                journal.sync_elements().unwrap();
                eprintln!(
                    "element size={size} optimized={optimized}: {:?}, {calls} allocations, {bytes} bytes",
                    started.elapsed()
                );
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum ElementLine {
    Begin {
        index: usize,
        fingerprint: String,
        uncertain: bool,
    },
    Commit {
        index: usize,
        fingerprint: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        state: Option<ElementStateDisk>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<Box<ElementResultDisk>>,
    },
}

/// A sequential element's state after it. Output is inline, so the commit line is
/// the only record that needs to be durable. Bindings reference blobs, which are
/// reused while the bindings stay the same.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ElementStateDisk {
    /// Absent when the cwd equals the one this log last recorded; the reader restores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cwd: Option<ElementCwd>,
    output: String,
    bindings: BTreeMap<String, BlobRef>,
}

/// The working directory on a sequential commit line. A path whose bytes are text is
/// written as a JSON string. Any other path keeps the byte-array form that earlier
/// builds wrote, so old lines still read, and both forms decode to the same bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ElementCwd(EncodedPath);

impl ElementCwd {
    /// The path as text when its bytes are text: UTF-8 on Unix, UTF-16 on Windows.
    /// A Windows path with an unpaired surrogate is not text and keeps the array form.
    fn text(&self) -> Option<String> {
        #[cfg(unix)]
        {
            std::str::from_utf8(&self.0 .0).ok().map(str::to_owned)
        }
        #[cfg(windows)]
        {
            let units: Vec<u16> = self
                .0
                 .0
                .as_chunks::<2>()
                .0
                .iter()
                .map(|v| u16::from_le_bytes([v[0], v[1]]))
                .collect();
            String::from_utf16(&units).ok()
        }
    }

    fn from_text(text: &str) -> Self {
        #[cfg(unix)]
        let bytes = text.as_bytes().to_vec();
        #[cfg(windows)]
        let bytes: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        Self(EncodedPath(bytes))
    }
}

impl Serialize for ElementCwd {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        match self.text() {
            Some(text) => serializer.serialize_str(&text),
            None => self.0 .0.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for ElementCwd {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Wire {
            Text(String),
            Bytes(EncodedPath),
        }
        Ok(match Wire::deserialize(deserializer)? {
            Wire::Text(text) => Self::from_text(&text),
            Wire::Bytes(path) => Self(path),
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ElementResultDisk {
    status: i32,
    outcome: OutcomeDisk,
    value: Option<Value>,
    uncertain: bool,
    launched_processes: usize,
    output: String,
    stderr: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OutcomeDisk {
    status: i32,
    name: String,
    kind: OutcomeKind,
    effect_certainty: EffectCertainty,
}

/// A parallel element's recorded result, as the group reports it.
#[derive(Debug, Clone)]
pub(in crate::runtime) struct ElementOutcome {
    pub output: Vec<u8>,
    pub stderr: Vec<u8>,
    pub status: i32,
    pub outcome: Outcome,
    pub value: Option<Value>,
    pub uncertain: bool,
    pub launched_processes: usize,
}

impl ElementOutcome {
    pub(in crate::runtime) fn from_result(
        result: &AppletInvocationResult,
        launched_processes: usize,
    ) -> Self {
        Self {
            output: result.output.clone(),
            stderr: result.stderr.clone(),
            status: result.status,
            outcome: result.outcome.clone(),
            value: result.value.clone(),
            uncertain: result.uncertain,
            launched_processes,
        }
    }

    pub(in crate::runtime) fn into_result(self) -> AppletInvocationResult {
        AppletInvocationResult {
            output: self.output,
            status: self.status,
            outcome: self.outcome,
            value: self.value,
            stderr: self.stderr,
            uncertain: self.uncertain,
            launched_processes: self.launched_processes,
        }
    }
}

struct ElementCommit {
    index: usize,
    fingerprint: String,
    /// Sequential elements: the state after the element, loaded for the last commit.
    state: Option<ExecutionState>,
    /// Parallel elements: the recorded result.
    outcome: Option<ElementOutcome>,
    state_ref: Option<ElementStateDisk>,
}

/// Binding references from the last sequential commit, reused while the bindings and
/// cwd are unchanged.
pub(super) struct ElementStateCache {
    cwd: PathBuf,
    bindings: BTreeMap<String, Value>,
    pub(super) refs: BTreeMap<String, BlobRef>,
}

struct PendingElement {
    index: usize,
    uncertain: bool,
}

/// The element log of the in-flight node, replayed when the journal opens.
pub(super) struct ElementReplay {
    commits: Vec<ElementCommit>,
    pending: Vec<PendingElement>,
}

/// What a sequential `for each` needs to continue after its committed elements.
pub(in crate::runtime) struct ForEachResume {
    pub binding: String,
    pub outer: BTreeSet<String>,
    pub items: Vec<Value>,
    pub consumed: usize,
    pub state: ExecutionState,
}

/// Records a parallel group's element begins and commits through the journal.
pub(in crate::runtime) struct GroupJournal<'a> {
    journal: &'a mut Journal,
    node_fingerprint: String,
    items: Vec<Value>,
    uncertain: bool,
}

impl GroupSink for GroupJournal<'_> {
    fn begin(&mut self, index: usize) -> Result<()> {
        if !self.uncertain {
            return Ok(());
        }
        // A resumed run refuses an unresolved uncertain element before it
        // starts, naming it (#536). Committed elements were already skipped
        // through the replay, so reaching begin means retry or refusal.
        if self.journal.is_resuming() {
            let step_id = self
                .journal
                .data
                .in_flight
                .as_ref()
                .and_then(|node| node.step_id.clone());
            let resolutions = super::resolutions::read_resolutions(
                &self.journal.directory,
                self.journal.max_output_bytes,
            )?;
            if !element_may_start(self.journal, &resolutions, step_id.as_deref(), index) {
                bail!(
                    "for each element {index} may contain an interrupted side effect; pass --retry-uncertain to retry"
                );
            }
            consume_element_retry(self.journal, &resolutions, step_id.as_deref(), index)?;
        }
        let fingerprint = element_fingerprint(&self.node_fingerprint, index, &self.items[index])?;
        self.journal.append_element(&ElementLine::Begin {
            index,
            fingerprint,
            uncertain: self.uncertain,
        })
    }

    fn commit(&mut self, index: usize, outcome: &ElementOutcome) -> Result<()> {
        let fingerprint = element_fingerprint(&self.node_fingerprint, index, &self.items[index])?;
        self.journal.commit_outcome(index, fingerprint, outcome)
    }

    fn mark_uncertain(&mut self, index: usize) -> Result<()> {
        // Durable before the refusal propagates: a crash after this line still
        // resumes behind `--retry-uncertain`. Re-recording the begin replaces
        // any entry already recorded for this element with an uncertain one.
        let fingerprint = element_fingerprint(&self.node_fingerprint, index, &self.items[index])?;
        self.journal.append_element(&ElementLine::Begin {
            index,
            fingerprint,
            uncertain: true,
        })
    }
}

/// Whether the top-level statement at `index` is an element node.
fn is_element_node(program: &Program, index: usize) -> bool {
    matches!(
        program.steps.get(index).map(|step| &step.kind),
        Some(StepKind::Loop {
            kind: LoopKind::ForEach { .. },
            ..
        }) | Some(StepKind::TaskGroup { each: Some(_), .. })
    )
}

/// Whether a node that is about to begin should keep element records instead of
/// a single node-level uncertainty decision.
pub(in crate::runtime) fn tracks_new_node(
    journal: &Journal,
    program: &Program,
    index: usize,
) -> bool {
    journal.element_tracking() && is_element_node(program, index)
}

/// Whether the node in flight at `index` keeps element records.
fn tracks_in_flight(journal: &Journal, program: &Program, index: usize) -> bool {
    tracks_new_node(journal, program, index) && journal.in_flight_start() == Some(index)
}

/// Stable identity for one element: the node, its position and its list entry.
fn element_fingerprint(node_fingerprint: &str, index: usize, item: &Value) -> Result<String> {
    let mut hash = Sha256::new();
    hash.update(ELEMENT_FINGERPRINT_LABEL.as_bytes());
    hash.update(b"\n");
    hash.update(node_fingerprint.as_bytes());
    hash.update(b"\n");
    let mut digits = [0u8; 3 * std::mem::size_of::<usize>()];
    let mut position = digits.len();
    let mut number = index;
    loop {
        position -= 1;
        digits[position] = b'0' + (number % 10) as u8;
        number /= 10;
        if number == 0 {
            break;
        }
    }
    hash.update(&digits[position..]);
    hash.update(b"\n");
    let mut writer = DigestWriter(hash);
    serde_json::to_writer(&mut writer, item).context("encoding element identity")?;
    Ok(format!("{:x}", writer.0.finalize()))
}

/// Uncertainty of one element body: anything that can leave an effect unknown.
fn element_uncertain(
    program: &Program,
    start: usize,
    end: usize,
    registry: &Registry,
) -> Result<bool> {
    Ok(!retry_safe(program, start, end, registry)?
        || uncertain_on_failure(program, start, end, registry)?)
}

fn list_items(values: &Value, bindings: &BTreeMap<String, Value>) -> Result<Vec<Value>> {
    match crate::runtime::resolve(values, bindings)? {
        Value::List(items) => Ok(items),
        _ => bail!("for each requires a JSON array or list of text"),
    }
}

/// Check every committed element against the list as it resolves now.
fn verify_commits(
    node_fingerprint: &str,
    commits: &[ElementCommit],
    items: &[Value],
    sequential: bool,
) -> Result<()> {
    for (position, commit) in commits.iter().enumerate() {
        if sequential && commit.index != position {
            bail!("checkpoint element log is out of order at element {position}");
        }
        let changed = || {
            anyhow!(
                "for each list changed at element {}; use a fresh checkpoint",
                commit.index
            )
        };
        let item = items.get(commit.index).ok_or_else(changed)?;
        if element_fingerprint(node_fingerprint, commit.index, item)? != commit.fingerprint {
            return Err(anyhow!(
                "for each list changed at element {}; use a fresh checkpoint",
                commit.index
            ));
        }
    }
    Ok(())
}

/// An element that may have started without committing blocks resume unless the
/// operator explicitly allowed retrying uncertain work, either in bulk with
/// `--retry-uncertain` or per element with a `checkpoint resolve` record (#536).
/// A node-level record never covers an element node: each uncertain element
/// needs its own record. A torn or duplicate resolutions log is reported as
/// corrupt, never as a missing override.
fn check_pending(journal: &Journal, pending: &[PendingElement]) -> Result<()> {
    if journal.retry_uncertain {
        return Ok(());
    }
    let step_id = journal
        .data
        .in_flight
        .as_ref()
        .and_then(|node| node.step_id.clone());
    let resolutions = match &step_id {
        Some(_) => {
            super::resolutions::read_resolutions(&journal.directory, journal.max_output_bytes)?
        }
        None => Vec::new(),
    };
    for element in pending.iter().filter(|element| element.uncertain) {
        let allowed = match &step_id {
            Some(id) => {
                super::resolutions::element_resolution(&resolutions, id, element.index).is_some()
            }
            None => false,
        };
        if !allowed {
            bail!(
                "for each element {} may contain an interrupted side effect; pass --retry-uncertain to retry",
                element.index
            );
        }
    }
    Ok(())
}

/// Spend one element's `retry` resolution as its authorized attempt starts
/// (#709), before the begin record below is appended and before the element
/// runs. The bulk `--retry-uncertain` flag spends no per-element record,
/// and `committed` records are never consumed.
fn consume_element_retry(
    journal: &Journal,
    resolutions: &[super::resolutions::ResolutionRecord],
    step_id: Option<&str>,
    index: usize,
) -> Result<()> {
    if journal.retry_uncertain {
        return Ok(());
    }
    let Some(id) = step_id else {
        return Ok(());
    };
    let is_retry = super::resolutions::element_resolution(resolutions, id, index)
        .is_some_and(|record| record.decision == super::resolutions::ResolutionDecision::Retry);
    if is_retry {
        super::resolutions::consume_retry_resolution(
            &journal.directory,
            id,
            Some(index),
            journal.max_output_bytes,
        )?;
    }
    Ok(())
}

/// Whether one uncertain element may start during a resumed run: bulk retry or
/// its own per-element record (#536). A node-level record never covers an
/// element node. Fresh runs never need the flag.
fn element_may_start(
    journal: &Journal,
    resolutions: &[super::resolutions::ResolutionRecord],
    step_id: Option<&str>,
    index: usize,
) -> bool {
    if journal.retry_uncertain {
        return true;
    }
    let Some(id) = step_id else {
        return false;
    };
    super::resolutions::element_resolution(resolutions, id, index).is_some()
}

/// Sequential `for each`: when the in-flight loop has committed elements, the
/// state to continue from and the iterator position. `None` runs the loop normally.
pub(in crate::runtime) fn for_each_resume(
    journal: &mut Journal,
    program: &Program,
    index: usize,
    start: &ExecutionState,
    registry: &Registry,
) -> Result<Option<ForEachResume>> {
    if !tracks_in_flight(journal, program, index) {
        return Ok(None);
    }
    // Only a sequential for each resumes here. A parallel group takes its replay in
    // group_journal, so this must not consume it.
    let StepKind::Loop {
        kind: LoopKind::ForEach { binding, values },
        ..
    } = &program.steps[index].kind
    else {
        return Ok(None);
    };
    let Some(replay) = journal.take_element_replay() else {
        return Ok(None);
    };
    let items = list_items(values, &start.bindings)?;
    let node_fingerprint = journal.element_node_fingerprint()?;
    if replay.commits.is_empty() && replay.pending.is_empty() {
        // A committed resolution for a future element is refused at resolve
        // time (it carries no fingerprint to verify the list entry), so an
        // empty log means there is nothing to skip.
        return Ok(None);
    }
    verify_commits(&node_fingerprint, &replay.commits, &items, true)?;
    let step_id = journal
        .data
        .in_flight
        .as_ref()
        .and_then(|node| node.step_id.clone());
    let resolutions = match &step_id {
        Some(_) => {
            super::resolutions::read_resolutions(&journal.directory, journal.max_output_bytes)?
        }
        None => Vec::new(),
    };
    // Pending elements marked `committed` become synthetic commits in log
    // order. Only the next element can be skipped this way; a gap means the
    // operator resolved an element the loop cannot reach yet.
    let mut commits = replay.commits;
    let mut pending = replay.pending;
    let mut next = commits.len();
    if let Some(id) = step_id.as_deref() {
        while let Some(position) = pending.iter().position(|element| element.index == next) {
            let element = pending.remove(position);
            let Some(record) = super::resolutions::element_resolution(&resolutions, id, next)
            else {
                pending.insert(position, element);
                break;
            };
            if record.decision != super::resolutions::ResolutionDecision::Committed {
                pending.insert(position, element);
                break;
            }
            let expected = element_fingerprint(
                &node_fingerprint,
                next,
                items
                    .get(next)
                    .context("checkpoint resolution names a missing for each element")?,
            )?;
            if record.fingerprint.as_deref() != Some(expected.as_str()) {
                bail!("for each list changed at element {next}; use a fresh checkpoint");
            }
            let output = record.output_bytes(journal.max_output_bytes)?;
            let bindings = record.bindings_map(journal.max_output_bytes)?;
            let cwd = commits
                .last()
                .and_then(|commit| commit.state.as_ref())
                .map(|state| state.cwd.clone())
                .unwrap_or_else(|| start.cwd.clone());
            // Materialize the operator's decision as this element's commit, so
            // later resumes replay it as ordinary progress instead of
            // re-deriving (and possibly re-running) the loop. The
            // resolutions log keeps who decided what, when and why.
            journal.commit_state(next, expected.clone(), &cwd, &output, &bindings)?;
            commits.push(ElementCommit {
                index: next,
                fingerprint: expected,
                state: Some(ExecutionState {
                    cwd,
                    output,
                    bindings,
                }),
                outcome: None,
                state_ref: None,
            });
            next += 1;
        }
    }
    // A `committed` record past the skipped prefix can never be honored: the
    // begin path below only authorizes elements, it never synthesizes their
    // committed output. Refuse loudly instead of re-running an effect the
    // operator said already happened. Resolve the next element first, or retry
    // the gapped one; `--retry-uncertain` remains the bulk escape.
    if let Some(id) = step_id.as_deref() {
        if let Some(gap) = pending.iter().find(|element| {
            super::resolutions::element_resolution(&resolutions, id, element.index).is_some_and(
                |record| record.decision == super::resolutions::ResolutionDecision::Committed,
            )
        }) {
            bail!(
                "checkpoint has a committed resolution for for each element {} before element {next} is resolved; resolve element {next} as committed first or retry element {}",
                gap.index,
                gap.index
            );
        }
    }
    check_pending(journal, &pending)?;
    let _ = registry;
    let consumed = commits.len();
    if consumed == 0 {
        return Ok(None);
    }
    let state = commits
        .last()
        .and_then(|commit| commit.state.clone())
        .context("checkpoint element log has no state for its last element")?;
    Ok(Some(ForEachResume {
        binding: binding.clone(),
        outer: start.bindings.keys().cloned().collect(),
        items,
        consumed,
        state,
    }))
}

/// Record the begin of the element the loop header just yielded.
pub(in crate::runtime) fn for_each_element_begin(
    journal: &mut Journal,
    program: &Program,
    registry: &Registry,
    loops: &LoopStack,
    header: usize,
) -> Result<()> {
    if !tracks_in_flight(journal, program, header) {
        return Ok(());
    }
    let Some((element, item)) = loops.current_element(header) else {
        return Ok(());
    };
    let StepKind::Loop { end, .. } = &program.steps[header].kind else {
        return Ok(());
    };
    let uncertain = element_uncertain(program, header + 1, header + end, registry)?;
    // Retry-safe elements need no begin record: a crashed one simply runs again.
    if !uncertain {
        return Ok(());
    }
    // A resumed run refuses an unresolved uncertain element before it starts,
    // naming it, so the operator can resolve it per element (#536).
    if journal.is_resuming() {
        let step_id = journal
            .data
            .in_flight
            .as_ref()
            .and_then(|node| node.step_id.clone());
        let resolutions =
            super::resolutions::read_resolutions(&journal.directory, journal.max_output_bytes)?;
        if !element_may_start(journal, &resolutions, step_id.as_deref(), element) {
            bail!(
                "for each element {element} may contain an interrupted side effect; pass --retry-uncertain to retry"
            );
        }
        consume_element_retry(journal, &resolutions, step_id.as_deref(), element)?;
    }
    let fingerprint = element_fingerprint(&journal.element_node_fingerprint()?, element, item)?;
    journal.append_element(&ElementLine::Begin {
        index: element,
        fingerprint,
        uncertain,
    })
}

/// Whether the loop end at `header` closes a tracked element, so the caller can
/// materialize the output the element leaves behind.
pub(in crate::runtime) fn for_each_element_due(
    journal: &Journal,
    program: &Program,
    header: usize,
) -> bool {
    tracks_in_flight(journal, program, header)
}

/// Record that the element ending at the loop end for `header` already ran
/// before a post-effect checkpoint refusal, so resume requires
/// `--retry-uncertain`. Re-recording the begin replaces any entry already
/// recorded for this element with an uncertain one.
pub(in crate::runtime) fn for_each_element_mark_uncertain(
    journal: &mut Journal,
    loops: &LoopStack,
    header: usize,
) -> Result<()> {
    let Some((element, item)) = loops.current_element(header) else {
        return Ok(());
    };
    let fingerprint = element_fingerprint(&journal.element_node_fingerprint()?, element, item)?;
    journal.append_element(&ElementLine::Begin {
        index: element,
        fingerprint,
        uncertain: true,
    })
}

/// Commit the element that just ended at the loop end for `header`.
pub(in crate::runtime) fn for_each_element_commit(
    journal: &mut Journal,
    loops: &LoopStack,
    header: usize,
    cwd: &Path,
    output: &[u8],
    bindings: &BTreeMap<String, Value>,
) -> Result<()> {
    let Some((element, item)) = loops.current_element(header) else {
        return Ok(());
    };
    let fingerprint = element_fingerprint(&journal.element_node_fingerprint()?, element, item)?;
    journal.commit_state(element, fingerprint, cwd, output, bindings)
}

/// Parallel `parallel for each`: the journal sink for this group, and the
/// results of elements that already committed.
pub(in crate::runtime) fn group_journal<'a>(
    journal: Option<&'a mut Journal>,
    program: &Program,
    index: usize,
    each: &TaskEach,
    bindings: &BTreeMap<String, Value>,
    registry: &Registry,
    sensitivities: &crate::security::SensitivitySet,
) -> Result<Option<(GroupJournal<'a>, BTreeMap<usize, ElementOutcome>)>> {
    let Some(journal) = journal else {
        return Ok(None);
    };
    if !tracks_in_flight(journal, program, index) {
        return Ok(None);
    }
    // Fail before any element runs when the static floor already denies
    // persistence: launching workers first would execute external side effects
    // solely to reproduce a knowable refusal. Runtime-revealed secrets (a
    // literal or transformed echo recognizable only after the element ran) are
    // still refused per-element in `run_each` with an uncertain marker
    // (`--retry-uncertain`); the journal stays clean either way because both
    // paths refuse before any line is written.
    //
    // The template's reference to its loop binding contributes Unknown to the
    // floor even for Public literal lists, so an Unknown-only floor here is a
    // possible false positive. When declared manifest secrets exist, defer it
    // to the per-element gates, which compare actual bytes/inputs against the
    // pre-registered secrets (fail-closed, uncertain marker, no line written).
    // Secret floors still fail here before any worker launches.
    if !crate::runtime::defer_unknown_checkpoint_denial(registry, sensitivities, true) {
        crate::runtime::authorize_checkpoint_persistence(registry, sensitivities)?;
    }
    let items = list_items(&each.values, bindings)?;
    let node_fingerprint = journal.element_node_fingerprint()?;
    let step_id = journal
        .data
        .in_flight
        .as_ref()
        .and_then(|node| node.step_id.clone());
    let resolutions = match &step_id {
        Some(_) => {
            super::resolutions::read_resolutions(&journal.directory, journal.max_output_bytes)?
        }
        None => Vec::new(),
    };
    let mut skip = BTreeMap::new();
    if let Some(replay) = journal.take_element_replay() {
        verify_commits(&node_fingerprint, &replay.commits, &items, false)?;
        check_pending(journal, &replay.pending)?;
        for commit in replay.commits {
            let outcome = commit
                .outcome
                .context("checkpoint element log has no result for a parallel element")?;
            skip.insert(commit.index, outcome);
        }
        // A `committed` record for a parallel element is refused, never
        // synthesized. A parallel result carries a value, stderr and outcome
        // the resolution cannot faithfully reproduce (the old code invented a
        // certain success with empty stderr and no value and dropped bindings
        // after only a size check), so honoring it would silently change what
        // later nodes read. Resolve parallel elements as `retry`.
        if let Some(id) = step_id.as_deref() {
            for pending in &replay.pending {
                if let Some(record) =
                    super::resolutions::element_resolution(&resolutions, id, pending.index)
                {
                    if record.decision == super::resolutions::ResolutionDecision::Committed {
                        bail!(
                            "parallel for each element {} has a committed resolution; parallel elements resolve as retry",
                            pending.index
                        );
                    }
                }
            }
        }
    }
    let uncertain = element_uncertain(program, index, index + 1, registry)?;
    Ok(Some((
        GroupJournal {
            journal,
            node_fingerprint,
            items,
            uncertain,
        },
        skip,
    )))
}

/// Early resume gate for a parallel `parallel for each` group: verify the
/// replayed commits and pending elements against the program as it resolves
/// now, before the group node is re-begun and before any element launches.
/// This is the same verification `group_journal` performs when the group step
/// executes; running it at restore time makes a refusal happen before any
/// other step of the resumed run can execute, and keeps the refusal intact
/// even if the group step is reached through a path that does not journal it.
/// The replay is only peeked, not taken: `group_journal` still consumes it
/// and re-verifies when the group actually runs (e.g. under
/// `--retry-uncertain`, where the pending check passes).
pub(in crate::runtime) fn group_resume_gate(
    journal: &Journal,
    program: &Program,
    index: usize,
    bindings: &BTreeMap<String, Value>,
) -> Result<()> {
    if !tracks_in_flight(journal, program, index) {
        return Ok(());
    }
    let StepKind::TaskGroup {
        each: Some(each), ..
    } = &program.steps[index].kind
    else {
        return Ok(());
    };
    let Some(replay) = journal.element_replay() else {
        return Ok(());
    };
    let items = list_items(&each.values, bindings)?;
    let node_fingerprint = journal.element_node_fingerprint()?;
    verify_commits(&node_fingerprint, &replay.commits, &items, false)?;
    check_pending(journal, &replay.pending)?;
    Ok(())
}

/// Commits are group-synced: at most one sync per interval while elements run, and
/// always before the journal is written and when the journal is dropped.
const ELEMENT_SYNC_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);

fn hex_encode(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut text, byte| {
            let _ = write!(text, "{byte:02x}");
            text
        })
}

fn hex_decode(text: &str) -> Result<Vec<u8>> {
    if !text.is_ascii() || !text.len().is_multiple_of(2) {
        bail!("checkpoint element output is malformed");
    }
    (0..text.len())
        .step_by(2)
        .map(|index| {
            u8::from_str_radix(&text[index..index + 2], 16)
                .context("checkpoint element output is malformed")
        })
        .collect()
}

impl Journal {
    fn element_chain_start(fingerprint: &str, start: usize, end: usize) -> String {
        hex_digest(format!("{ELEMENT_CHAIN_LABEL}\n{fingerprint}\n{start}\n{end}").as_bytes())
    }

    /// Whether this journal keeps element records. Services have their own event
    /// lifecycle, so only finite runs track elements.
    pub(super) fn element_tracking(&self) -> bool {
        self.data.identity.mode == "finite"
    }

    fn element_node_fingerprint(&self) -> Result<String> {
        self.data
            .in_flight
            .as_ref()
            .map(|node| {
                node.element_fingerprint
                    .clone()
                    .unwrap_or_else(|| node.fingerprint.clone())
            })
            .context("no checkpoint node is in flight")
    }

    /// Start an empty element log for a new node. A missing log stays missing.
    /// `inject_failpoints` is false for best-effort completion cleanup.
    pub(super) fn reset_elements(
        &mut self,
        fingerprint: &str,
        start: usize,
        end: usize,
        _inject_failpoints: bool,
    ) -> Result<()> {
        self.elements_file = None;
        #[cfg(not(unix))]
        #[cfg(not(unix))]
        let path = self.directory.join(ELEMENT_LOG);
        #[cfg(unix)]
        let exists = super::checkpoint_child_exists(&self.directory_handle, ELEMENT_LOG)?;
        #[cfg(not(unix))]
        let exists = path
            .try_exists()
            .context("checking checkpoint element log")?;
        if exists {
            #[cfg(unix)]
            let file = super::open_regular_at(
                &self.directory_handle,
                ELEMENT_LOG,
                "checkpoint element log",
                true,
            )?;
            #[cfg(not(unix))]
            let file = open_regular(&path, "checkpoint element log", true)?;
            #[cfg(feature = "failpoints")]
            if _inject_failpoints {
                crate::failpoint::hit("checkpoint.elements.reset.truncate")?;
            }
            file.set_len(0).context("clearing checkpoint element log")?;
            #[cfg(feature = "failpoints")]
            if _inject_failpoints {
                crate::failpoint::hit("checkpoint.elements.reset.sync")?;
            }
            super::sync_file_data(&file).context("syncing checkpoint element log")?;
        }
        self.elements_chain = Self::element_chain_start(fingerprint, start, end);
        self.elements_bytes = 0;
        self.elements_lines = 0;
        self.elements_dirty = false;
        self.elements_synced_at = std::time::Instant::now();
        self.element_state_cache = None;
        self.element_replay = None;
        self.element_cwd_reference = None;
        Ok(())
    }

    /// Replay the element log of the in-flight node. A torn final line from an
    /// interrupted append is not committed and is dropped by the next append.
    pub(super) fn load_elements(&mut self) -> Result<()> {
        self.element_cwd_reference = None;
        let Some(node) = self.data.in_flight.clone() else {
            self.element_replay = None;
            return Ok(());
        };
        let node_fingerprint = node
            .element_fingerprint
            .clone()
            .unwrap_or_else(|| node.fingerprint.clone());
        let element_start = node.element_start.unwrap_or(node.start);
        let element_end = node.element_end.unwrap_or(node.end);
        self.elements_file = None;
        self.elements_chain =
            Self::element_chain_start(&node_fingerprint, element_start, element_end);
        self.elements_bytes = 0;
        self.elements_lines = 0;
        self.elements_dirty = false;
        // The anchor is verified once the count reaches it. A log that ends before
        // the anchor was truncated below a state the journal already acknowledged.
        let anchor = node.elements.clone();
        let anchor_lines = anchor.as_ref().map_or(0, |anchor| anchor.lines);
        let mut anchor_seen = anchor_lines == 0;
        let mut lines = 0usize;
        // The last cwd the log records, which an omitted cwd refers to (#542).
        let mut last_cwd: Option<EncodedPath> = None;
        let mut replay = ElementReplay {
            commits: Vec::new(),
            pending: Vec::new(),
        };
        #[cfg(not(unix))]
        #[cfg(not(unix))]
        let path = self.directory.join(ELEMENT_LOG);
        #[cfg(unix)]
        let exists = super::checkpoint_child_exists(&self.directory_handle, ELEMENT_LOG)?;
        #[cfg(not(unix))]
        let exists = path
            .try_exists()
            .context("checking checkpoint element log")?;
        if exists {
            #[cfg(unix)]
            let file = super::open_regular_at(
                &self.directory_handle,
                ELEMENT_LOG,
                "checkpoint element log",
                false,
            )?;
            #[cfg(not(unix))]
            let file = open_regular(&path, "checkpoint element log", false)?;
            restrict_file(&file)?;
            let mut reader = io::BufReader::new(file);
            let mut line = Vec::new();
            let element_limit = element_line_limit(self.max_output_bytes);
            loop {
                line.clear();
                let read = super::read_bounded_line(&mut reader, &mut line, element_limit)
                    .map_err(|error| {
                        anyhow!("checkpoint element log line is too long or unreadable: {error}")
                    })?;
                if read == 0 || line.last() != Some(&b'\n') {
                    break;
                }
                line.pop();
                self.elements_chain = chain_step(&self.elements_chain, &line);
                self.elements_bytes += read as u64;
                lines += 1;
                if let Some(anchor) = anchor.as_ref().filter(|anchor| anchor.lines == lines) {
                    if anchor.chain != self.elements_chain {
                        bail!(
                            "checkpoint element log does not match its journal anchor; it was rewritten"
                        );
                    }
                    anchor_seen = true;
                }
                let entry: ElementLine = serde_json::from_slice(&line)
                    .context("checkpoint element log is malformed or corrupt")?;
                match entry {
                    ElementLine::Begin {
                        index, uncertain, ..
                    } => {
                        replay.pending.retain(|element| element.index != index);
                        replay.pending.push(PendingElement { index, uncertain });
                    }
                    ElementLine::Commit {
                        index,
                        fingerprint,
                        mut state,
                        result,
                    } => {
                        replay.pending.retain(|element| element.index != index);
                        if let Some(disk) = state.as_mut() {
                            if let Some(cwd) = disk.cwd.as_ref() {
                                last_cwd = Some(cwd.0.clone());
                            } else {
                                let restored = last_cwd.clone().context(
                                    "checkpoint element log omits a working directory before any commit records one",
                                )?;
                                disk.cwd = Some(ElementCwd(restored));
                            }
                        }
                        let outcome = match result {
                            Some(disk) => Some(self.load_element_outcome(&disk)?),
                            None => None,
                        };
                        replay.commits.push(ElementCommit {
                            index,
                            fingerprint,
                            state: None,
                            outcome,
                            state_ref: state,
                        });
                    }
                }
            }
        }
        if !anchor_seen {
            bail!("checkpoint element log is shorter than its journal anchor; it was truncated");
        }
        self.element_cwd_reference = last_cwd;
        self.elements_lines = lines;
        if let Some(last) = replay.commits.last_mut() {
            if let Some(disk) = last.state_ref.clone() {
                last.state = Some(self.load_element_state(&disk)?);
            }
        }
        self.element_replay = Some(replay);
        Ok(())
    }

    pub(super) fn take_element_replay(&mut self) -> Option<ElementReplay> {
        self.element_replay.take()
    }

    /// The replayed element log without consuming it, for the early resume gate.
    pub(super) fn element_replay(&self) -> Option<&ElementReplay> {
        self.element_replay.as_ref()
    }

    fn load_element_state(&self, disk: &ElementStateDisk) -> Result<ExecutionState> {
        let output = hex_decode(&disk.output)?;
        if output.len() > self.max_output_bytes {
            bail!(
                "checkpoint element output exceeds maximum of {} bytes",
                self.max_output_bytes
            );
        }
        let encoded_limit = self.max_output_bytes.saturating_mul(6).saturating_add(16);
        let mut bindings = BTreeMap::new();
        for (name, reference) in &disk.bindings {
            let bytes = load_blob(&self.blobs_directory, reference, encoded_limit)
                .with_context(|| format!("loading checkpoint binding {name:?}"))?;
            let value: Value = serde_json::from_slice(&bytes)
                .with_context(|| format!("decoding checkpoint binding {name:?}"))?;
            if value_size(&value) > self.max_output_bytes {
                bail!(
                    "checkpoint binding {name:?} exceeds maximum of {} bytes",
                    self.max_output_bytes
                );
            }
            bindings.insert(name.clone(), value);
        }
        let cwd = disk
            .cwd
            .as_ref()
            .context("checkpoint element state names no working directory")?;
        Ok(ExecutionState {
            cwd: cwd.0.to_path(),
            output,
            bindings,
        })
    }

    fn load_element_outcome(&self, disk: &ElementResultDisk) -> Result<ElementOutcome> {
        let output = hex_decode(&disk.output)?;
        let stderr = hex_decode(&disk.stderr)?;
        if output.len() > self.max_output_bytes || stderr.len() > self.max_output_bytes {
            bail!(
                "checkpoint element output exceeds maximum of {} bytes",
                self.max_output_bytes
            );
        }
        Ok(ElementOutcome {
            output,
            stderr,
            status: disk.status,
            outcome: Outcome {
                status: disk.outcome.status,
                name: disk.outcome.name.clone(),
                kind: disk.outcome.kind,
                effect_certainty: disk.outcome.effect_certainty,
            },
            value: disk.value.clone(),
            uncertain: disk.uncertain,
            launched_processes: disk.launched_processes,
        })
    }

    /// Write one element line and sync it before returning. Used for begin records,
    /// which must be durable before their element starts.
    fn append_element(&mut self, entry: &ElementLine) -> Result<()> {
        self.write_element_line(entry, true)
    }

    /// Write one element line without an immediate sync. Commits use this: they are
    /// group-synced, and a lost commit only makes its element run again.
    fn append_element_buffered(&mut self, entry: &ElementLine) -> Result<()> {
        self.write_element_line(entry, false)
    }

    fn write_element_line(&mut self, entry: &ElementLine, durable: bool) -> Result<()> {
        let mut line = std::mem::take(&mut self.element_buffer);
        line.clear();
        let result = self.encode_and_write_element(entry, durable, &mut line);
        // Values can be embedded in a line. Erase the used bytes before retaining
        // its allocation for the next commit, including on serialization failure.
        line.fill(0);
        line.clear();
        self.element_buffer = line;
        result
    }

    fn encode_and_write_element(
        &mut self,
        entry: &ElementLine,
        durable: bool,
        line: &mut Vec<u8>,
    ) -> Result<()> {
        serde_json::to_writer(&mut *line, entry).context("encoding checkpoint element")?;
        let limit = element_line_limit(self.max_output_bytes);
        if line.len() > limit {
            // Resume reads lines up to this bound, so a longer one is never written.
            self.persistence_failed = true;
            bail!("checkpoint element record exceeds the {limit}-byte element log line limit");
        }
        if let Err(error) = self.write_element_bytes(line, durable) {
            // The element may have run; keep the durable in-flight record for resume.
            self.persistence_failed = true;
            return Err(error);
        }
        Ok(())
    }

    fn write_element_bytes(&mut self, line: &mut Vec<u8>, durable: bool) -> Result<()> {
        self.write_element_bytes_with_sync(line, durable, sync_directory)
    }

    fn write_element_bytes_with_sync(
        &mut self,
        line: &mut Vec<u8>,
        durable: bool,
        sync: impl FnOnce(&Path) -> Result<()>,
    ) -> Result<()> {
        #[cfg(all(unix, not(test)))]
        let _ = &sync;
        if self.elements_file.is_none() {
            #[cfg(unix)]
            let mut file = {
                let file = super::open_regular_at(
                    &self.directory_handle,
                    ELEMENT_LOG,
                    "checkpoint element log",
                    true,
                )?;
                restrict_file(&file)?;
                #[cfg(test)]
                sync(&self.directory)?;
                #[cfg(not(test))]
                super::sync_directory_handle(&self.directory_handle)
                    .with_context(|| format!("syncing directory {}", self.directory.display()))?;
                file
            };
            #[cfg(not(unix))]
            let mut file = open_synced_element_file(&self.directory, sync)?;
            // Bytes past the verified prefix, left by an interrupted append, go first.
            #[cfg(feature = "failpoints")]
            crate::failpoint::hit("checkpoint.elements.truncate")?;
            file.set_len(self.elements_bytes)
                .context("truncating checkpoint element log")?;
            file.seek(SeekFrom::Start(self.elements_bytes))
                .context("seeking checkpoint element log")?;
            self.elements_file = Some(file);
        }
        let file = self
            .elements_file
            .as_mut()
            .context("checkpoint element log is not open")?;
        // Frame in the existing serialization allocation, then restore the exact
        // line before hashing it. This also keeps one file write per element.
        line.push(b'\n');
        // Begin records are durable before effects; commits are group-synced. Keep
        // their partial-write points distinct so each protocol transition is tested.
        #[cfg(feature = "failpoints")]
        let write_point = if durable {
            "checkpoint.elements.begin.write"
        } else {
            "checkpoint.elements.commit.write"
        };
        #[cfg(feature = "failpoints")]
        let written = crate::failpoint::write_all(write_point, file, line);
        #[cfg(not(feature = "failpoints"))]
        let written = file.write_all(line);
        line.pop();
        written.context("appending checkpoint element")?;
        self.elements_chain = chain_step(&self.elements_chain, line);
        self.elements_bytes += line.len() as u64 + 1;
        self.elements_lines += 1;
        if durable || self.elements_synced_at.elapsed() >= ELEMENT_SYNC_INTERVAL {
            #[cfg(feature = "failpoints")]
            crate::failpoint::hit("checkpoint.elements.sync")?;
            self.sync_open_element_file()?;
        } else {
            self.elements_dirty = true;
        }
        Ok(())
    }

    fn sync_open_element_file(&mut self) -> Result<()> {
        if let Some(file) = self.elements_file.as_ref() {
            super::sync_file_data(file).context("syncing checkpoint element log")?;
        }
        self.elements_dirty = false;
        self.elements_synced_at = std::time::Instant::now();
        Ok(())
    }

    /// Make every buffered element line durable. Called before the journal is
    /// written, so the anchor never names lines that could still be lost.
    pub(super) fn sync_elements(&mut self) -> Result<()> {
        if self.elements_dirty {
            self.sync_open_element_file()?;
        }
        Ok(())
    }

    /// Binding references for `bindings`. Unchanged bindings reuse the previous
    /// references, so a steady loop writes no blobs. Changed values are stored, and
    /// synced by the blob write, before the commit that names them.
    fn element_state_refs(
        &mut self,
        cwd: &Path,
        bindings: &BTreeMap<String, Value>,
    ) -> Result<BTreeMap<String, BlobRef>> {
        if let Some(cache) = self.element_state_cache.as_ref() {
            if cache.cwd == cwd && cache.bindings == *bindings {
                return Ok(cache.refs.clone());
            }
        }
        let mut refs = BTreeMap::new();
        for (name, value) in bindings {
            if value_size(value) > self.max_output_bytes {
                bail!(
                    "checkpoint binding {name:?} exceeds maximum of {} bytes",
                    self.max_output_bytes
                );
            }
            let encoded_limit = self.max_output_bytes.saturating_mul(6).saturating_add(16);
            refs.insert(
                name.clone(),
                store_value_blob(
                    &self.blobs_directory,
                    value,
                    encoded_limit,
                    &mut self.element_buffer,
                )
                .with_context(|| format!("encoding checkpoint binding {name:?}"))?,
            );
        }
        self.element_state_cache = Some(ElementStateCache {
            cwd: cwd.to_path_buf(),
            bindings: bindings.clone(),
            refs: refs.clone(),
        });
        Ok(refs)
    }

    /// Commit a sequential element: the state after it. The output is inline.
    fn commit_state(
        &mut self,
        index: usize,
        fingerprint: String,
        cwd: &Path,
        output: &[u8],
        bindings: &BTreeMap<String, Value>,
    ) -> Result<()> {
        if output.len() > self.max_output_bytes {
            self.persistence_failed = true;
            bail!(
                "checkpoint element output exceeds maximum of {} bytes",
                self.max_output_bytes
            );
        }
        let bindings = match self.element_state_refs(cwd, bindings) {
            Ok(bindings) => bindings,
            Err(error) => {
                self.persistence_failed = true;
                return Err(error);
            }
        };
        // The binding blobs are published but no log line names them yet. A fault here
        // leaves them unreferenced, which reopen-time collection reclaims.
        #[cfg(feature = "failpoints")]
        if let Err(error) = crate::failpoint::hit("checkpoint.elements.commit_state.published") {
            self.persistence_failed = true;
            return Err(error.into());
        }
        // A cwd equal to the one this log last recorded is omitted. The reference moves
        // only after the line is written, so a failed write leaves it unchanged.
        let cwd_bytes = EncodedPath::from_path(cwd);
        let cwd_field = (self.element_cwd_reference.as_ref() != Some(&cwd_bytes))
            .then(|| ElementCwd(cwd_bytes.clone()));
        self.append_element_buffered(&ElementLine::Commit {
            index,
            fingerprint,
            state: Some(ElementStateDisk {
                cwd: cwd_field,
                output: hex_encode(output),
                bindings,
            }),
            result: None,
        })?;
        self.element_cwd_reference = Some(cwd_bytes);
        Ok(())
    }

    /// Commit a parallel element: its recorded result, output and stderr inline.
    fn commit_outcome(
        &mut self,
        index: usize,
        fingerprint: String,
        outcome: &ElementOutcome,
    ) -> Result<()> {
        if outcome.output.len() > self.max_output_bytes
            || outcome.stderr.len() > self.max_output_bytes
        {
            self.persistence_failed = true;
            bail!(
                "checkpoint element output exceeds maximum of {} bytes",
                self.max_output_bytes
            );
        }
        self.append_element_buffered(&ElementLine::Commit {
            index,
            fingerprint,
            state: None,
            result: Some(Box::new(ElementResultDisk {
                status: outcome.status,
                outcome: OutcomeDisk {
                    status: outcome.outcome.status,
                    name: outcome.outcome.name.clone(),
                    kind: outcome.outcome.kind,
                    effect_certainty: outcome.outcome.effect_certainty,
                },
                value: outcome.value.clone(),
                uncertain: outcome.uncertain,
                launched_processes: outcome.launched_processes,
                output: hex_encode(&outcome.output),
                stderr: hex_encode(&outcome.stderr),
            })),
        })
    }
}

impl Drop for Journal {
    fn drop(&mut self) {
        self.cleanup_active_recorder_on_drop();
        // A normal exit makes the buffered element commits durable.
        let _ = self.sync_elements();
    }
}

/// Fuzz entry: replay `bytes` as the element log of an in-flight node, in a fresh
/// `scratch` directory. Only the log's own reader runs, so a bad line must fail there.
#[cfg(feature = "fuzzing")]
pub(crate) fn fuzz_replay_element_log(scratch: &Path, bytes: &[u8]) -> Result<()> {
    let options = CheckpointOptions {
        directory: scratch.join("checkpoint"),
        program_path: scratch.join("flow.txt"),
        resume: false,
        retry_uncertain: false,
    };
    fs::write(&options.program_path, "workflow")?;
    let cwd = scratch.join("work");
    fs::create_dir_all(&cwd)?;
    let mut journal = Journal::open_with_inputs(&options, &cwd, "finite", 1024, None)?;
    journal.begin_node_record(NodeBegin {
        fingerprint: "fuzz-node",
        start: 0,
        end: 2,
        line: 1,
        cwd_before: &cwd,
        retry_safe: true,
        step_id: None,
        element_kind: None,
    })?;
    fs::write(options.directory.join(ELEMENT_LOG), bytes)?;
    journal.load_elements()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn options(directory: &Path) -> CheckpointOptions {
        let program_path = directory.join("flow.txt");
        fs::write(&program_path, "workflow").unwrap();
        CheckpointOptions {
            directory: directory.join("checkpoint"),
            program_path,
            resume: false,
            retry_uncertain: false,
        }
    }

    fn open(options: &CheckpointOptions, cwd: &Path) -> Journal {
        Journal::open_with_inputs(options, cwd, "finite", 1024, None).unwrap()
    }

    fn start_node(journal: &mut Journal, cwd: &Path, fingerprint: &str) {
        journal.begin_node(fingerprint, 0, 2, 1, cwd, true).unwrap();
    }

    #[test]
    fn interrupted_commits_leave_blobs_that_reopen_reclaims() {
        let temp = tempdir().unwrap();
        let options = options(temp.path());
        let cwd = temp.path().join("work");
        fs::create_dir(&cwd).unwrap();
        let mut journal = open(&options, &cwd);
        start_node(&mut journal, &cwd, "loop-node");
        // Each interrupted attempt publishes its binding blob, then stops before its
        // commit line is appended. Every attempt binds a different value.
        let mut orphans = Vec::new();
        for attempt in 0..3 {
            let value = Value::String(format!("attempt-{attempt}"));
            let bindings = BTreeMap::from([("acc".to_owned(), value.clone())]);
            journal.element_state_refs(&cwd, &bindings).unwrap();
            orphans.push(hex_digest(&serde_json::to_vec(&value).unwrap()));
        }
        for name in &orphans {
            assert!(journal.blobs_directory.join(name).exists());
        }
        // The attempt that commits names its own blob, and survives the reopen.
        let committed = Value::String("committed".into());
        let bindings = BTreeMap::from([("acc".to_owned(), committed.clone())]);
        let first = element_fingerprint("loop-node", 0, &Value::String("a".into())).unwrap();
        journal
            .append_element(&ElementLine::Begin {
                index: 0,
                fingerprint: first.clone(),
                uncertain: false,
            })
            .unwrap();
        journal
            .commit_state(0, first, &cwd, b"done", &bindings)
            .unwrap();
        journal.sync_elements().unwrap();
        drop(journal);

        let mut reopened = open(&resuming(&options), &cwd);
        for name in &orphans {
            assert!(
                !reopened.blobs_directory.join(name).exists(),
                "orphaned blob {name} survived reopen"
            );
        }
        let committed_name = hex_digest(&serde_json::to_vec(&committed).unwrap());
        assert!(reopened.blobs_directory.join(committed_name).exists());
        let replay = reopened.take_element_replay().unwrap();
        assert_eq!(replay.commits.len(), 1);
        assert_eq!(replay.commits[0].state.as_ref().unwrap().output, b"done");
    }

    #[test]
    fn element_commits_replay_in_order_with_their_state() {
        let temp = tempdir().unwrap();
        let options = options(temp.path());
        let cwd = temp.path().join("work");
        fs::create_dir(&cwd).unwrap();
        let mut journal = open(&options, &cwd);
        start_node(&mut journal, &cwd, "loop-node");
        let first = element_fingerprint("loop-node", 0, &Value::String("a".into())).unwrap();
        journal
            .append_element(&ElementLine::Begin {
                index: 0,
                fingerprint: first.clone(),
                uncertain: false,
            })
            .unwrap();
        journal
            .commit_state(0, first, &cwd, b"one", &BTreeMap::new())
            .unwrap();
        let second = element_fingerprint("loop-node", 1, &Value::String("b".into())).unwrap();
        journal
            .append_element(&ElementLine::Begin {
                index: 1,
                fingerprint: second.clone(),
                uncertain: true,
            })
            .unwrap();
        drop(journal);

        let mut reopened = open(&resuming(&options), &cwd);
        let replay = reopened.take_element_replay().unwrap();
        assert_eq!(replay.commits.len(), 1);
        assert_eq!(replay.commits[0].index, 0);
        assert_eq!(replay.commits[0].state.as_ref().unwrap().output, b"one");
        assert_eq!(replay.pending.len(), 1);
        assert_eq!(replay.pending[0].index, 1);
        assert!(replay.pending[0].uncertain);
    }

    #[test]
    fn changed_node_keeps_stable_element_identity_for_future_resumes() {
        let temp = tempdir().unwrap();
        let options = options(temp.path());
        let cwd = temp.path().join("work");
        fs::create_dir(&cwd).unwrap();
        let mut journal = open(&options, &cwd);
        start_node(&mut journal, &cwd, "old-loop");
        let first = element_fingerprint("old-loop", 0, &Value::String("a".into())).unwrap();
        journal
            .commit_state(0, first, &cwd, b"a", &BTreeMap::new())
            .unwrap();
        journal.sync_elements().unwrap();
        journal.load_elements().unwrap();
        journal
            .begin_node("edited-loop", 0, 2, 1, &cwd, true)
            .unwrap();
        let items = vec![
            Value::String("a".into()),
            Value::String("b".into()),
            Value::String("c".into()),
        ];
        let replay = journal.take_element_replay().unwrap();
        let stable = journal.element_node_fingerprint().unwrap();
        assert_eq!(stable, "old-loop");
        verify_commits(&stable, &replay.commits, &items, true).unwrap();
        journal.load_elements().unwrap();
        journal
            .begin_node("edited-loop-again", 0, 3, 1, &cwd, true)
            .unwrap();
        let replay = journal.take_element_replay().unwrap();
        assert_eq!(journal.element_node_fingerprint().unwrap(), "old-loop");
        verify_commits("old-loop", &replay.commits, &items, true).unwrap();
    }

    #[test]
    fn changed_node_does_not_rebind_a_changed_committed_list_entry() {
        let temp = tempdir().unwrap();
        let options = options(temp.path());
        let cwd = temp.path().join("work");
        fs::create_dir(&cwd).unwrap();
        let mut journal = open(&options, &cwd);
        start_node(&mut journal, &cwd, "old-loop");
        let fingerprint = element_fingerprint("old-loop", 0, &Value::String("a".into())).unwrap();
        journal
            .commit_state(0, fingerprint, &cwd, b"a", &BTreeMap::new())
            .unwrap();
        journal.sync_elements().unwrap();
        journal.load_elements().unwrap();
        journal
            .begin_node("edited-loop", 0, 2, 1, &cwd, true)
            .unwrap();
        let replay = journal.take_element_replay().unwrap();
        let changed_items = vec![Value::String("changed".into())];
        assert!(verify_commits("old-loop", &replay.commits, &changed_items, true).is_err());
    }

    #[test]
    fn torn_final_element_line_is_not_committed_and_is_truncated_on_append() {
        let temp = tempdir().unwrap();
        let options = options(temp.path());
        let cwd = temp.path().join("work");
        fs::create_dir(&cwd).unwrap();
        let mut journal = open(&options, &cwd);
        start_node(&mut journal, &cwd, "loop-node");
        journal
            .append_element(&ElementLine::Begin {
                index: 0,
                fingerprint: "f0".into(),
                uncertain: false,
            })
            .unwrap();
        drop(journal);
        let log = options.directory.join(ELEMENT_LOG);
        let mut bytes = fs::read(&log).unwrap();
        bytes.extend_from_slice(b"{\"kind\":\"commit\",\"index\":0");
        fs::write(&log, bytes).unwrap();

        let mut reopened = open(&resuming(&options), &cwd);
        let replay = reopened.take_element_replay().unwrap();
        assert!(replay.commits.is_empty());
        assert_eq!(replay.pending.len(), 1);
        reopened
            .append_element(&ElementLine::Begin {
                index: 0,
                fingerprint: "f0".into(),
                uncertain: false,
            })
            .unwrap();
        drop(reopened);
        let text = fs::read_to_string(&log).unwrap();
        assert_eq!(text.lines().count(), 2);
        assert!(text
            .lines()
            .all(|line| line.starts_with("{\"kind\":\"begin\"")));
    }

    #[test]
    fn uncertain_pending_element_requires_explicit_retry() {
        let temp = tempdir().unwrap();
        let options = options(temp.path());
        let cwd = temp.path().join("work");
        fs::create_dir(&cwd).unwrap();
        let mut journal = open(&options, &cwd);
        start_node(&mut journal, &cwd, "loop-node");
        journal
            .append_element(&ElementLine::Begin {
                index: 0,
                fingerprint: "f0".into(),
                uncertain: true,
            })
            .unwrap();
        drop(journal);

        let reopened = open(&resuming(&options), &cwd);
        assert!(check_pending(
            &reopened,
            &[PendingElement {
                index: 0,
                uncertain: true
            }]
        )
        .is_err());
        drop(reopened);
        let mut retry = options.clone();
        retry.resume = true;
        retry.retry_uncertain = true;
        let allowed = Journal::open_with_inputs(&retry, &cwd, "finite", 1024, None).unwrap();
        assert!(check_pending(
            &allowed,
            &[PendingElement {
                index: 0,
                uncertain: true
            }]
        )
        .is_ok());
    }

    fn retry_record(
        node: &str,
        element: Option<usize>,
    ) -> crate::runtime::checkpoint::resolutions::ResolutionRecord {
        use crate::runtime::checkpoint::resolutions::{ResolutionDecision, RESOLUTION_VERSION};
        crate::runtime::checkpoint::resolutions::ResolutionRecord {
            version: RESOLUTION_VERSION,
            node: node.to_owned(),
            element,
            decision: ResolutionDecision::Retry,
            reason: "checked".to_owned(),
            actor: "tester".to_owned(),
            at: 1,
            output: None,
            bindings: None,
            fingerprint: None,
        }
    }

    /// #709: a node-level retry resolution authorizes exactly one attempt.
    /// After that attempt fails, a later resume is refused until a fresh
    /// retry decision is recorded.
    #[test]
    fn retry_resolution_authorizes_one_node_attempt_only() {
        let temp = tempdir().unwrap();
        let options = options(temp.path());
        let cwd = temp.path().join("work");
        fs::create_dir(&cwd).unwrap();
        let begin = |journal: &mut Journal| {
            journal
                .begin_node_record(NodeBegin {
                    fingerprint: "effect-node",
                    start: 0,
                    end: 1,
                    line: 1,
                    cwd_before: &cwd,
                    retry_safe: false,
                    step_id: Some("step:effect#1".to_owned()),
                    element_kind: None,
                })
                .unwrap();
        };
        let mut journal = open(&options, &cwd);
        begin(&mut journal);
        journal.fail("attempt interrupted", true).unwrap();
        drop(journal);

        crate::runtime::checkpoint::resolutions::append_resolution(
            &options.directory,
            &retry_record("step:effect#1", None),
        )
        .unwrap();

        // The resolution allows one attempt, which then fails.
        let mut journal = open(&resuming(&options), &cwd);
        assert!(journal.ensure_retry_allowed().is_ok());
        begin(&mut journal);
        journal.fail("retry attempt failed", false).unwrap();
        drop(journal);

        // The spent resolution must not authorize another attempt.
        let journal = open(&resuming(&options), &cwd);
        assert!(
            journal.ensure_retry_allowed().is_err(),
            "a spent retry resolution authorized a second attempt"
        );
        drop(journal);

        // A fresh decision authorizes one more attempt.
        crate::runtime::checkpoint::resolutions::append_resolution(
            &options.directory,
            &retry_record("step:effect#1", None),
        )
        .unwrap();
        let journal = open(&resuming(&options), &cwd);
        assert!(journal.ensure_retry_allowed().is_ok());
    }

    /// #709, element counterpart: a per-element retry resolution authorizes
    /// exactly one attempt of that element (parallel begin path).
    #[test]
    fn retry_resolution_authorizes_one_element_attempt_only() {
        let temp = tempdir().unwrap();
        let options = options(temp.path());
        let cwd = temp.path().join("work");
        fs::create_dir(&cwd).unwrap();
        let mut journal = open(&options, &cwd);
        journal
            .begin_node_record(NodeBegin {
                fingerprint: "loop-node",
                start: 0,
                end: 2,
                line: 1,
                cwd_before: &cwd,
                retry_safe: true,
                step_id: Some("step:loop#1".to_owned()),
                element_kind: Some(ElementNodeKind::ParallelForEach),
            })
            .unwrap();
        journal
            .append_element(&ElementLine::Begin {
                index: 0,
                fingerprint: "f0".into(),
                uncertain: true,
            })
            .unwrap();
        journal.fail("attempt interrupted", true).unwrap();
        drop(journal);

        crate::runtime::checkpoint::resolutions::append_resolution(
            &options.directory,
            &retry_record("step:loop#1", Some(0)),
        )
        .unwrap();

        // The resolution allows one attempt of element 0, which then fails.
        let mut journal = open(&resuming(&options), &cwd);
        let replay = journal.take_element_replay().unwrap();
        assert!(check_pending(&journal, &replay.pending).is_ok());
        {
            let mut sink = GroupJournal {
                journal: &mut journal,
                node_fingerprint: "loop-node".to_owned(),
                items: vec![Value::String("a".into())],
                uncertain: true,
            };
            <GroupJournal as crate::runtime::tasks::GroupSink>::begin(&mut sink, 0).unwrap();
        }
        journal.fail("retry attempt failed", false).unwrap();
        drop(journal);

        // The spent resolution must not authorize another attempt.
        let mut journal = open(&resuming(&options), &cwd);
        let replay = journal.take_element_replay().unwrap();
        assert!(
            check_pending(&journal, &replay.pending).is_err(),
            "a spent retry resolution authorized a second element attempt"
        );
        drop(journal);

        // A fresh decision authorizes one more attempt.
        crate::runtime::checkpoint::resolutions::append_resolution(
            &options.directory,
            &retry_record("step:loop#1", Some(0)),
        )
        .unwrap();
        let mut journal = open(&resuming(&options), &cwd);
        let replay = journal.take_element_replay().unwrap();
        assert!(check_pending(&journal, &replay.pending).is_ok());
    }

    /// Two element lines are covered by a journal write; a third is only covered by
    /// the chain. Returns the element log path after the write.
    fn anchored_log(options: &CheckpointOptions, cwd: &Path) -> PathBuf {
        let mut journal = open(options, cwd);
        start_node(&mut journal, cwd, "loop-node");
        journal
            .append_element(&ElementLine::Begin {
                index: 0,
                fingerprint: "f0".into(),
                uncertain: false,
            })
            .unwrap();
        journal
            .append_element(&ElementLine::Commit {
                index: 0,
                fingerprint: "f0".into(),
                state: None,
                result: None,
            })
            .unwrap();
        journal.persist().unwrap();
        journal
            .append_element(&ElementLine::Begin {
                index: 1,
                fingerprint: "f1".into(),
                uncertain: false,
            })
            .unwrap();
        drop(journal);
        options.directory.join(ELEMENT_LOG)
    }

    fn resuming(options: &CheckpointOptions) -> CheckpointOptions {
        let mut resume = options.clone();
        resume.resume = true;
        resume
    }

    #[test]
    fn a_log_shorter_than_its_anchor_is_refused_as_truncated() {
        let temp = tempdir().unwrap();
        let options = options(temp.path());
        let cwd = temp.path().join("work");
        fs::create_dir(&cwd).unwrap();
        let log = anchored_log(&options, &cwd);
        let text = fs::read_to_string(&log).unwrap();
        let first = text.lines().next().unwrap();
        fs::write(&log, format!("{first}\n")).unwrap();

        let error = Journal::open_with_inputs(&resuming(&options), &cwd, "finite", 1024, None)
            .err()
            .expect("a log below its anchor must be refused");
        assert!(
            error
                .to_string()
                .contains("shorter than its journal anchor"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn a_rewritten_anchored_prefix_is_refused_by_its_chain() {
        let temp = tempdir().unwrap();
        let options = options(temp.path());
        let cwd = temp.path().join("work");
        fs::create_dir(&cwd).unwrap();
        let log = anchored_log(&options, &cwd);
        let text = fs::read_to_string(&log).unwrap();
        fs::write(&log, text.replacen("\"f0\"", "\"fx\"", 1)).unwrap();

        let error = Journal::open_with_inputs(&resuming(&options), &cwd, "finite", 1024, None)
            .err()
            .expect("a rewritten prefix must be refused");
        assert!(
            error
                .to_string()
                .contains("does not match its journal anchor"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn lines_after_the_anchor_replay_when_the_chain_holds() {
        let temp = tempdir().unwrap();
        let options = options(temp.path());
        let cwd = temp.path().join("work");
        fs::create_dir(&cwd).unwrap();
        anchored_log(&options, &cwd);
        let mut reopened =
            Journal::open_with_inputs(&resuming(&options), &cwd, "finite", 1024, None).unwrap();
        let replay = reopened.take_element_replay().unwrap();
        assert_eq!(replay.commits.len(), 1);
        assert_eq!(replay.pending.len(), 1);
        assert_eq!(replay.pending[0].index, 1);
    }

    #[test]
    fn a_new_node_starts_with_an_empty_element_log() {
        let temp = tempdir().unwrap();
        let options = options(temp.path());
        let cwd = temp.path().join("work");
        fs::create_dir(&cwd).unwrap();
        let mut journal = open(&options, &cwd);
        start_node(&mut journal, &cwd, "loop-node");
        journal
            .append_element(&ElementLine::Begin {
                index: 0,
                fingerprint: "f0".into(),
                uncertain: false,
            })
            .unwrap();
        journal
            .complete_node_parts(&cwd, b"", std::iter::empty::<(&str, &Value)>())
            .unwrap();
        journal
            .begin_node("next-node", 2, 3, 2, &cwd, true)
            .unwrap();
        drop(journal);
        let text = fs::read_to_string(options.directory.join(ELEMENT_LOG)).unwrap_or_default();
        assert!(
            text.is_empty(),
            "stale element records survived a new node: {text}"
        );
    }

    #[test]
    fn loop_deferral_keeps_checkpoint_policy_for_known_labels() {
        use crate::contracts::Sensitivity;
        use crate::security::{DataFlowPolicy, SensitivitySet};

        // Public-only checkpoint policy (no persistence grants) with an
        // unrelated declared-secret applet: the setup that used to defer.
        let registry = Registry::default();
        registry.set_host_state(
            DataFlowPolicy::from_json(
                br#"{"version":1,"secrets":{"environment":{"remote.call":["API_TOKEN"]}}}"#,
            )
            .unwrap(),
        );
        // A Secret (or otherwise ungranted known) label beside the loop
        // reference's Unknown must not defer: the full checkpoint policy
        // still runs at the gate and denies before any element persists.
        for floor in [
            SensitivitySet::from_labels([Sensitivity::Unknown, Sensitivity::Secret]),
            SensitivitySet::from_labels([Sensitivity::Unknown, Sensitivity::Internal]),
            SensitivitySet::from_labels([Sensitivity::Unknown, Sensitivity::Confidential]),
        ] {
            assert!(
                !crate::runtime::defer_unknown_checkpoint_denial(&registry, &floor, true),
                "known labels beside Unknown must not defer: {floor:?}"
            );
            assert!(
                crate::runtime::authorize_checkpoint_persistence(&registry, &floor).is_err(),
                "full checkpoint policy must deny: {floor:?}"
            );
        }
        // The case deferral was meant for stays deferred: a loop reference
        // over-approximates Public literals as Unknown beside Public.
        let public_floor = SensitivitySet::from_labels([Sensitivity::Unknown, Sensitivity::Public]);
        assert!(crate::runtime::defer_unknown_checkpoint_denial(
            &registry,
            &public_floor,
            true
        ));
    }
}

#[cfg(test)]
mod cwd_compact_tests {
    use super::*;
    use tempfile::tempdir;

    /// A cwd whose bytes are not text: an invalid UTF-8 byte on Unix, a lone surrogate on Windows.
    #[cfg(unix)]
    const NON_TEXT_CWD: &[u8] = b"/tmp/\xff-work";
    #[cfg(windows)]
    const NON_TEXT_CWD: &[u8] = &[0x00, 0xd8, 0x2f, 0x00];

    /// Commit lines as the writer before #542 serialized them: the same field order,
    /// with the working directory as a byte array.
    #[derive(Serialize)]
    #[serde(tag = "kind", rename_all = "snake_case")]
    enum LegacyLine {
        Commit {
            index: usize,
            fingerprint: String,
            state: LegacyState,
        },
    }

    #[derive(Serialize)]
    struct LegacyState {
        cwd: EncodedPath,
        output: String,
        bindings: BTreeMap<String, BlobRef>,
    }

    fn legacy_line(index: usize, cwd: &EncodedPath, output: &[u8]) -> String {
        serde_json::to_string(&LegacyLine::Commit {
            index,
            fingerprint: format!("fp-{index}"),
            state: LegacyState {
                cwd: cwd.clone(),
                output: hex_encode(output),
                bindings: BTreeMap::new(),
            },
        })
        .unwrap()
    }

    /// A log exactly as the previous build wrote it, with a cwd on every commit line.
    const PREVIOUS_BUILD_LOG: &str = concat!(
        r#"{"kind":"begin","index":0,"fingerprint":"fp-0","uncertain":false}"#,
        "\n",
        r#"{"kind":"commit","index":0,"fingerprint":"fp-0","state":{"cwd":[97,98],"output":"","bindings":{}}}"#,
        "\n",
        r#"{"kind":"begin","index":1,"fingerprint":"fp-1","uncertain":false}"#,
        "\n",
        r#"{"kind":"commit","index":1,"fingerprint":"fp-1","state":{"cwd":[97,98],"output":"4930","bindings":{}}}"#,
        "\n",
    );

    fn setup() -> (tempfile::TempDir, CheckpointOptions, PathBuf) {
        let temp = tempdir().unwrap();
        let program_path = temp.path().join("flow.txt");
        fs::write(&program_path, "workflow").unwrap();
        let options = CheckpointOptions {
            directory: temp.path().join("checkpoint"),
            program_path,
            resume: false,
            retry_uncertain: false,
        };
        let cwd = temp.path().join("work");
        fs::create_dir(&cwd).unwrap();
        (temp, options, cwd)
    }

    fn open(options: &CheckpointOptions, cwd: &Path) -> Journal {
        Journal::open_with_inputs(options, cwd, "finite", 1024, None).unwrap()
    }

    fn resuming(options: &CheckpointOptions) -> CheckpointOptions {
        CheckpointOptions {
            resume: true,
            ..options.clone()
        }
    }

    /// Reopen the journal and return each commit's cwd bytes and output hex, as restored.
    fn read_replay(options: &CheckpointOptions, cwd: &Path) -> Vec<(usize, Vec<u8>, String)> {
        let mut journal = open(&resuming(options), cwd);
        let replay = journal.take_element_replay().unwrap();
        replay
            .commits
            .iter()
            .filter_map(|commit| {
                let state = commit.state_ref.as_ref()?;
                Some((
                    commit.index,
                    state.cwd.as_ref()?.0 .0.clone(),
                    state.output.clone(),
                ))
            })
            .collect()
    }

    /// Write `bytes` as the element log of an in-flight node, then replay it.
    fn replay_log(
        options: &CheckpointOptions,
        cwd: &Path,
        bytes: &[u8],
    ) -> Vec<(usize, Vec<u8>, String)> {
        let mut journal = open(options, cwd);
        journal.begin_node("loop-node", 0, 2, 1, cwd, true).unwrap();
        fs::write(journal.directory.join(ELEMENT_LOG), bytes).unwrap();
        drop(journal);
        read_replay(options, cwd)
    }

    fn records() -> Vec<(usize, PathBuf, Vec<u8>)> {
        let text = PathBuf::from("C:/work/text-é");
        let raw = EncodedPath(NON_TEXT_CWD.to_vec()).to_path();
        vec![
            (0, text.clone(), b"I0".to_vec()),
            (1, text.clone(), Vec::new()),
            (2, raw.clone(), Vec::new()),
            (3, raw, b"ok".to_vec()),
            (4, text, b"x".to_vec()),
        ]
    }

    fn expected(records: &[(usize, PathBuf, Vec<u8>)]) -> Vec<(usize, Vec<u8>, String)> {
        records
            .iter()
            .map(|(index, cwd, output)| (*index, EncodedPath::from_path(cwd).0, hex_encode(output)))
            .collect()
    }

    #[test]
    fn previous_build_commit_lines_are_pinned_and_still_replay() {
        let cwd = EncodedPath(b"ab".to_vec());
        assert_eq!(
            legacy_line(0, &cwd, b""),
            r#"{"kind":"commit","index":0,"fingerprint":"fp-0","state":{"cwd":[97,98],"output":"","bindings":{}}}"#
        );
        assert_eq!(
            legacy_line(1, &cwd, b"I0"),
            r#"{"kind":"commit","index":1,"fingerprint":"fp-1","state":{"cwd":[97,98],"output":"4930","bindings":{}}}"#
        );
        let (_temp, options, cwd) = setup();
        let commits = replay_log(&options, &cwd, PREVIOUS_BUILD_LOG.as_bytes());
        assert_eq!(
            commits,
            vec![
                (0, b"ab".to_vec(), String::new()),
                (1, b"ab".to_vec(), "4930".to_owned()),
            ]
        );
    }

    #[test]
    fn new_and_previous_shapes_round_trip_to_equal_records() {
        let (_temp, options, cwd) = setup();
        let records = records();
        // Phase one: a fresh node writes the first three records, then the journal reopens.
        let mut journal = open(&options, &cwd);
        journal
            .begin_node("loop-node", 0, 2, 1, &cwd, true)
            .unwrap();
        for (index, path, output) in &records[..3] {
            journal
                .commit_state(
                    *index,
                    format!("fp-{index}"),
                    path,
                    output,
                    &BTreeMap::new(),
                )
                .unwrap();
        }
        journal.sync_elements().unwrap();
        drop(journal);
        // Phase two: after the reopen, record 3 repeats record 2's cwd and must still omit it.
        let mut journal = open(&resuming(&options), &cwd);
        for (index, path, output) in &records[3..] {
            journal
                .commit_state(
                    *index,
                    format!("fp-{index}"),
                    path,
                    output,
                    &BTreeMap::new(),
                )
                .unwrap();
        }
        journal.sync_elements().unwrap();
        let log = fs::read_to_string(journal.directory.join(ELEMENT_LOG)).unwrap();
        drop(journal);

        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(lines.len(), 5);
        assert!(
            lines[0].contains(r#""cwd":"C:/work/text-é""#),
            "{}",
            lines[0]
        );
        assert!(!lines[1].contains("\"cwd\""), "{}", lines[1]);
        assert!(lines[2].contains(r#""cwd":["#), "{}", lines[2]);
        assert!(!lines[3].contains("\"cwd\""), "{}", lines[3]);
        assert!(
            lines[4].contains(r#""cwd":"C:/work/text-é""#),
            "{}",
            lines[4]
        );
        assert_eq!(read_replay(&options, &cwd), expected(&records));
    }

    #[test]
    fn previous_shape_of_the_same_records_reads_equal() {
        let (_temp, options, cwd) = setup();
        let records = records();
        let mut journal = open(&options, &cwd);
        journal
            .begin_node("loop-node", 0, 2, 1, &cwd, true)
            .unwrap();
        let body: String = records
            .iter()
            .map(|(index, path, output)| {
                legacy_line(*index, &EncodedPath::from_path(path), output) + "\n"
            })
            .collect();
        fs::write(journal.directory.join(ELEMENT_LOG), body).unwrap();
        drop(journal);
        assert_eq!(read_replay(&options, &cwd), expected(&records));
    }

    #[test]
    fn omitted_cwd_before_any_recorded_cwd_is_refused() {
        let (_temp, options, cwd) = setup();
        let mut journal = open(&options, &cwd);
        journal
            .begin_node("loop-node", 0, 2, 1, &cwd, true)
            .unwrap();
        fs::write(
            journal.directory.join(ELEMENT_LOG),
            concat!(
                r#"{"kind":"commit","index":0,"fingerprint":"fp-0","state":{"output":"","bindings":{}}}"#,
                "\n"
            ),
        )
        .unwrap();
        assert!(journal.load_elements().is_err());
    }

    #[test]
    fn commit_lines_stay_far_below_the_byte_array_form() {
        let (_temp, options, cwd) = setup();
        let long = PathBuf::from(format!("C:/{}", "long-directory-name/".repeat(12)));
        let long_bytes = EncodedPath::from_path(&long);
        let mut journal = open(&options, &cwd);
        journal
            .begin_node("loop-node", 0, 2, 1, &cwd, true)
            .unwrap();
        let mut previous_bytes = 0usize;
        for index in 0..2000 {
            previous_bytes += legacy_line(index, &long_bytes, b"I0").len() + 1;
            journal
                .commit_state(index, format!("fp-{index}"), &long, b"I0", &BTreeMap::new())
                .unwrap();
        }
        journal.sync_elements().unwrap();
        let written = fs::metadata(journal.directory.join(ELEMENT_LOG))
            .unwrap()
            .len();
        assert!(
            written * 5 < previous_bytes as u64,
            "written {written} bytes, previous shape {previous_bytes} bytes"
        );
    }
}
