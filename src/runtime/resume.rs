//! Resume compatibility is based on completed node semantics, not source lines.
use super::*;
use checkpoint::Journal;
use std::collections::{HashMap, HashSet};

#[cfg(test)]
mod bench;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

#[derive(PartialEq, Eq)]
struct BinaryIdentity {
    device: u64,
    inode: u64,
    length: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}
impl From<std::fs::Metadata> for BinaryIdentity {
    fn from(value: std::fs::Metadata) -> Self {
        #[cfg(unix)]
        return Self {
            device: value.dev(),
            inode: value.ino(),
            length: value.size(),
            modified: (value.mtime(), value.mtime_nsec()),
            changed: (value.ctime(), value.ctime_nsec()),
        };
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            Self {
                device: 0,
                inode: 0,
                length: value.file_size(),
                modified: (value.last_write_time() as i64, 0),
                changed: (
                    value.creation_time() as i64,
                    i64::from(value.file_attributes()),
                ),
            }
        }
    }
}
type BinaryDigests = HashMap<PathBuf, (BinaryIdentity, [u8; 32])>;

/// Environment variable delivering a deterministic, per-attempt idempotency key
/// to commands spawned inside a checkpointed run (issue #535).
#[cfg_attr(not(unix), allow(dead_code))]
pub(super) const IDEMPOTENCY_KEY_ENV: &str = "EXECUTE_IDEMPOTENCY_KEY";
const MAX_IDEMPOTENCY_KEY_LEN: usize = 256;

#[derive(Clone)]
struct ActiveNodeIdempotency {
    start: usize,
    end: usize,
    node_fingerprint: String,
    is_element_node: bool,
    last_element: Option<(usize, String)>,
    call_ordinal: u64,
}

#[derive(Clone)]
struct ActiveIdempotencyContext {
    run_id: String,
    checkpoint_dir: PathBuf,
    node: Option<ActiveNodeIdempotency>,
}

thread_local! {
    static ACTIVE_IDEMPOTENCY_CONTEXT: std::cell::RefCell<Option<ActiveIdempotencyContext>> =
        const { std::cell::RefCell::new(None) };
}

struct ActiveIdempotencyGuard(Option<ActiveIdempotencyContext>);

impl Drop for ActiveIdempotencyGuard {
    fn drop(&mut self) {
        let previous = self.0.take();
        ACTIVE_IDEMPOTENCY_CONTEXT.with(|slot| {
            *slot.borrow_mut() = previous;
        });
    }
}

fn install_active_idempotency(
    checkpoint_dir: &Path,
    lineage_digest: Option<&str>,
) -> ActiveIdempotencyGuard {
    let canonical =
        fs::canonicalize(checkpoint_dir).unwrap_or_else(|_| checkpoint_dir.to_path_buf());
    let run_id = derive_checkpoint_run_id(&canonical, lineage_digest);
    let context = ActiveIdempotencyContext {
        run_id,
        checkpoint_dir: canonical,
        node: None,
    };
    let previous = ACTIVE_IDEMPOTENCY_CONTEXT.with(|slot| slot.borrow_mut().replace(context));
    ActiveIdempotencyGuard(previous)
}

/// Derive a stable run identity for a checkpoint directory. The identity stays
/// constant across resumes (including `--retry-uncertain`) even as
/// `journal.json` is atomically replaced, and changes when a fresh checkpoint
/// directory is created (including delete-and-recreate at the same path).
fn derive_checkpoint_run_id(checkpoint_dir: &Path, lineage_digest: Option<&str>) -> String {
    let mut hash = Sha256::new();
    hash_field(&mut hash, b"execute-checkpoint-run-id-v1");
    hash_field(&mut hash, checkpoint_dir.as_os_str().as_encoded_bytes());
    if let Ok(meta) = fs::metadata(checkpoint_dir) {
        #[cfg(unix)]
        {
            hash_field(&mut hash, &meta.dev().to_le_bytes());
            hash_field(&mut hash, &meta.ino().to_le_bytes());
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            hash_field(&mut hash, &meta.creation_time().to_le_bytes());
        }
    }
    if let Some(lineage) = lineage_digest {
        hash_field(&mut hash, lineage.as_bytes());
    }
    format!("{:x}", hash.finalize())
}

fn update_active_idempotency_node(
    program: &Program,
    start: usize,
    end: usize,
    node_fingerprint: &str,
) {
    let is_element_node = program.steps.get(start).is_some_and(|step| {
        matches!(
            &step.kind,
            StepKind::Loop {
                kind: crate::ast::LoopKind::ForEach { .. },
                ..
            } | StepKind::TaskGroup { each: Some(_), .. }
        )
    });
    ACTIVE_IDEMPOTENCY_CONTEXT.with(|slot| {
        let mut borrow = slot.borrow_mut();
        let Some(context) = borrow.as_mut() else {
            return;
        };
        context.node = Some(ActiveNodeIdempotency {
            start,
            end,
            node_fingerprint: node_fingerprint.to_owned(),
            is_element_node,
            last_element: None,
            call_ordinal: 0,
        });
    });
}

#[cfg_attr(not(unix), allow(dead_code))]
pub(super) fn is_valid_idempotency_key(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_IDEMPOTENCY_KEY_LEN
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b':' | b'-'))
}

#[cfg_attr(not(unix), allow(dead_code))]
fn derive_stage_idempotency_key(
    run_id: &str,
    node: &ActiveNodeIdempotency,
    element: Option<&(usize, String)>,
    call_ordinal: u64,
    stage_index: usize,
) -> String {
    let mut hash = Sha256::new();
    hash_field(&mut hash, b"execute-node-attempt-idempotency-key-v1");
    hash_field(&mut hash, run_id.as_bytes());
    hash_field(&mut hash, node.node_fingerprint.as_bytes());
    hash_field(&mut hash, &(node.start as u64).to_le_bytes());
    hash_field(&mut hash, &(node.end as u64).to_le_bytes());
    match element {
        Some((index, fingerprint)) => {
            hash_field(&mut hash, b"element");
            hash_field(&mut hash, &(*index as u64).to_le_bytes());
            hash_field(&mut hash, fingerprint.as_bytes());
        }
        None => {
            hash_field(&mut hash, b"node");
        }
    }
    hash_field(&mut hash, &call_ordinal.to_le_bytes());
    hash_field(&mut hash, &(stage_index as u64).to_le_bytes());
    format!("{:x}", hash.finalize())
}

#[cfg_attr(not(unix), allow(dead_code))]
fn read_last_element_begin(checkpoint_dir: &Path) -> Option<(usize, String)> {
    use std::io::{Seek, SeekFrom};
    const TAIL_BYTES: u64 = 64 * 1024;
    let path = checkpoint_dir.join("elements.jsonl");
    let mut file = File::open(&path).ok()?;
    let len = file.metadata().ok()?.len();
    if len == 0 {
        return None;
    }
    let start = len.saturating_sub(TAIL_BYTES);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::with_capacity((len - start) as usize);
    file.read_to_end(&mut buf).ok()?;
    let slice = if start > 0 {
        // Skip the partial first line when seeking into the middle of the log.
        match buf.iter().position(|byte| *byte == b'\n') {
            Some(pos) => &buf[pos + 1..],
            None => return None,
        }
    } else {
        buf.as_slice()
    };
    #[derive(serde::Deserialize)]
    struct ElementBeginMarker {
        kind: String,
        #[serde(default)]
        index: Option<usize>,
        #[serde(default)]
        fingerprint: Option<String>,
    }
    for raw in slice.split(|byte| *byte == b'\n').rev() {
        if raw.is_empty() {
            continue;
        }
        let Ok(marker) = serde_json::from_slice::<ElementBeginMarker>(raw) else {
            continue;
        };
        if marker.kind == "begin" {
            if let (Some(index), Some(fingerprint)) = (marker.index, marker.fingerprint) {
                return Some((index, fingerprint));
            }
        }
        // If the most recent complete record is a commit (for example, a
        // non-uncertain element skipped writing begin), do not attribute this
        // invocation to an earlier element's begin record.
        if marker.kind == "commit" {
            return None;
        }
    }
    None
}

/// Derive one validated `EXECUTE_IDEMPOTENCY_KEY` per pipeline stage for the
/// current checkpointed node attempt. Returns `None` outside a checkpointed run
/// or before a node has started, so keys never leak to unrelated invocations.
#[cfg_attr(not(unix), allow(dead_code))]
pub(super) fn next_group_idempotency_keys(stage_count: usize) -> Option<Vec<String>> {
    ACTIVE_IDEMPOTENCY_CONTEXT.with(|slot| {
        let mut borrow = slot.borrow_mut();
        let context = borrow.as_mut()?;
        let element = context
            .node
            .as_ref()
            .filter(|node| node.is_element_node)
            .and_then(|_| read_last_element_begin(&context.checkpoint_dir));
        let node = context.node.as_mut()?;
        if node.is_element_node && element != node.last_element {
            node.last_element = element.clone();
            node.call_ordinal = 0;
        }
        let ordinal = node.call_ordinal;
        node.call_ordinal = node.call_ordinal.saturating_add(1);
        let keys = (0..stage_count)
            .map(|stage_index| {
                derive_stage_idempotency_key(
                    &context.run_id,
                    node,
                    element.as_ref(),
                    ordinal,
                    stage_index,
                )
            })
            .collect();
        Some(keys)
    })
}

/// The end (exclusive) of the top-level checkpoint node starting at `start`.
/// Nodes are the atomic unit of resume: a redirect with its command, an
/// environment step with its command, a conditional/loop/call node, a try with a
/// catch, or one piped invocation. Exposed crate-wide so repair and
/// resume-from-record agree with checkpoint resume on node boundaries.
pub(crate) fn node_end(program: &Program, start: usize) -> usize {
    // A redirect is one node with the command it routes, which validation keeps
    // as the single following invocation. Splitting them would let resume run the
    // command without its routing state.
    if matches!(
        program.steps[start].kind,
        StepKind::Redirect { .. } | StepKind::Interactive
    ) {
        return start + 2;
    }
    // An environment step is one node with the redirect and command it applies to.
    if matches!(
        program.steps[start].kind,
        StepKind::Environment {
            workflow_scope: false,
            ..
        }
    ) {
        let redirect = matches!(
            program.steps.get(start + 1).map(|step| &step.kind),
            Some(StepKind::Redirect { .. })
        );
        return start + if redirect { 3 } else { 2 };
    }
    if let StepKind::If { end, .. }
    | StepKind::IfCommand { end, .. }
    | StepKind::CallProgram { end, .. }
    | StepKind::Loop { end, .. } = program.steps[start].kind
    {
        return start + end;
    }
    // A try with a catch is one node, like a conditional: a resume runs it again from
    // its start, so a caught failure and its handler are never split across a resume.
    if let StepKind::Try {
        catch: Some(_),
        end,
        ..
    } = program.steps[start].kind
    {
        return start + end;
    }
    // A try without a catch (an `on exit` block is one) keeps a node per statement in
    // its body: its opener is a node of its own, and its finally body through the end
    // marker is one node, the cleanup. Resume rebuilds the open frame (frame_tries_at).
    if matches!(program.steps[start].kind, StepKind::Finally) {
        if let Some(end) = cleanup_end(program, start) {
            return end;
        }
    }
    // A job handle is never serialized, so a spawn's node runs through the statement
    // that awaits or cancels the job. Validation refuses a spawn with no such statement.
    if let StepKind::SpawnJob { name, .. } = &program.steps[start].kind {
        if let Some(end) = job_end(program, start, name) {
            return end;
        }
    }
    let mut end = start + 1;
    if matches!(program.steps[start].kind, StepKind::Invoke { .. }) {
        while pipe_at(program, end) {
            end += 1;
        }
    }
    end
}

/// The end of the try block whose finally marker is at `finally`: one past its end
/// marker.
fn cleanup_end(program: &Program, finally: usize) -> Option<usize> {
    (0..finally)
        .rev()
        .find_map(|header| match program.steps[header].kind {
            StepKind::Try {
                finally: Some(offset),
                end,
                ..
            } if header + offset == finally => Some(header + end),
            _ => None,
        })
}

/// The try blocks without a catch whose body contains the top-level node that starts
/// at `index`, outermost first, as (opener, finally marker, end). A resume enters
/// them again before continuing, so their cleanup runs as it would have. Fails when
/// `index` is not where a top-level node starts.
pub(super) fn frame_tries_at(
    program: &Program,
    index: usize,
) -> Result<Vec<(usize, Option<usize>, usize)>> {
    let mut frames = Vec::new();
    let mut at = 0;
    while at < index {
        if let StepKind::Try {
            catch: None,
            finally,
            end,
        } = program.steps[at].kind
        {
            if at + end > index {
                frames.push((at, finally.map(|offset| at + offset), at + end));
            }
        }
        at = node_end(program, at);
    }
    if at != index {
        bail!("checkpoint resumes inside a statement; use a fresh checkpoint");
    }
    Ok(frames)
}

/// The index just past the top-level statement that awaits or cancels the job
/// spawned at `start`, if one exists.
fn job_end(program: &Program, start: usize, name: &str) -> Option<usize> {
    let mut index = start + 1;
    while index < program.steps.len() {
        let end = node_end(program, index).min(program.steps.len());
        if program.steps[index..end]
            .iter()
            .any(|step| ends_job(&step.kind, name))
        {
            return Some(end);
        }
        index = end;
    }
    None
}

fn ends_job(kind: &StepKind, name: &str) -> bool {
    matches!(
        kind,
        StepKind::AwaitJob { name: job, .. } | StepKind::CancelJob { name: job } if job == name
    )
}

fn is_job_step(kind: &StepKind) -> bool {
    matches!(
        kind,
        StepKind::SpawnJob { .. }
            | StepKind::InspectJob { .. }
            | StepKind::AwaitJob { .. }
            | StepKind::CancelJob { .. }
    )
}

/// Whether a checkpointed program's job operations can be recorded. Each spawn must
/// be awaited or cancelled in the same checkpoint node, so its handle never crosses a
/// checkpoint. Jobs inside reusable program definitions are not supported yet.
pub(super) fn validate_checkpoint_jobs(program: &Program) -> Result<()> {
    if program
        .definitions
        .values()
        .flat_map(|definition| &definition.steps)
        .any(|step| is_job_step(&step.kind))
    {
        bail!("checkpointed and resumed programs do not support background jobs inside reusable program definitions: job handles cannot cross checkpoint nodes; move the job spawn and its await/cancel to top level so they form one checkpoint node, or run without --checkpoint");
    }
    let mut index = 0;
    while index < program.steps.len() {
        let end = node_end(program, index).min(program.steps.len());
        let node = &program.steps[index..end];
        for step in node {
            if let StepKind::SpawnJob { name, .. } = &step.kind {
                if !node.iter().any(|other| ends_job(&other.kind, name)) {
                    bail!(
                        "line {}: checkpointed job {name:?} must be awaited or cancelled in the same statement: job handles are not serialized in the checkpoint journal and cannot cross node boundaries; keep `spawn`, `await`, or `cancel` for {name:?} in one statement, or run without --checkpoint",
                        step.line
                    );
                }
            }
        }
        index = end;
    }
    Ok(())
}

/// Whether a checkpointed run can record its job operations.
pub(super) fn checkpoint_jobs_supported(program: &Program) -> bool {
    validate_checkpoint_jobs(program).is_ok()
}
fn manifest_identity(
    hash: &mut Sha256,
    call: &Invocation,
    registry: &Registry,
    cwd: &Path,
    path_override: Option<Option<&OsStr>>,
    binary_digests: &mut BinaryDigests,
    allow_absent: bool,
) -> Result<()> {
    let manifest = registry.resolve_call(call)?;
    hash_field(hash, &manifest.checkpoint_identity(call)?);
    if manifest.execution_backend() == AppletBackend::ProgramModule {
        // Module source and transitive package identities are preloaded as an
        // immutable session and appended by node_fingerprint_with_modules.
        // The manifest's @program-module sentinel is metadata, not an
        // executable that should be resolved from PATH.
        hash_field(hash, b"execute-program-module-preloaded-v1");
        hash_field(hash, manifest.name.as_bytes());
        return Ok(());
    }
    if manifest.execution_backend() == AppletBackend::Remote {
        // The manifest's @remote-applet sentinel is metadata, not a local
        // executable that should be resolved from PATH. Its endpoint and
        // contract are already covered by `manifest.checkpoint_identity(call)`.
        hash_field(hash, b"execute-remote-applet-v1");
        hash_field(hash, manifest.name.as_bytes());
        return Ok(());
    }
    if manifest.builtin.is_none() {
        let binary_result = match path_override {
            Some(None) => bail!(
                "checkpoint executable identity cannot use a runtime-derived PATH: the journal cannot verify which binary ran on resume; set PATH to a literal or immutable top-level binding, use a fresh checkpoint, or run without --checkpoint"
            ),
            Some(Some(path)) => binary_path_for_applet_with_path(manifest, call, cwd, Some(path)),
            None => binary_path_for_applet(manifest, call, cwd),
        };
        let binary = match binary_result {
            Ok(binary) => binary,
            Err(_) if allow_absent => {
                // A different branch may legitimately use a platform-specific
                // tool that is absent here. Pin that absence; installing it later
                // changes the completed conditional's identity on resume.
                hash_field(hash, b"\0execute-unresolved-conditional-binary-v1");
                hash_field(hash, manifest.binary_for(call).as_bytes());
                hash_field(hash, cwd.as_os_str().as_encoded_bytes());
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        hash_field(hash, binary.as_os_str().as_encoded_bytes());
        let identity = BinaryIdentity::from(fs::metadata(&binary)?);
        #[cfg(unix)]
        let cached = binary_digests
            .get(&binary)
            .filter(|(observed, _)| observed == &identity);
        #[cfg(windows)]
        let cached: Option<&(BinaryIdentity, [u8; 32])> = None;
        let contents = if let Some((_, contents)) = cached {
            *contents
        } else {
            let mut file = File::open(&binary)?;
            if BinaryIdentity::from(file.metadata()?) != identity {
                bail!(
                    "executable changed while fingerprinting {}",
                    binary.display()
                );
            }
            let mut chunk = [0u8; 32768];
            let mut contents = Sha256::new();
            loop {
                let count = file.read(&mut chunk)?;
                if count == 0 {
                    break;
                }
                contents.update(&chunk[..count]);
            }
            let contents: [u8; 32] = contents.finalize().into();
            if BinaryIdentity::from(file.metadata()?) != identity {
                bail!(
                    "executable changed while fingerprinting {}",
                    binary.display()
                );
            }
            binary_digests.insert(binary, (identity, contents));
            contents
        };
        hash_field(hash, &contents);
    }
    Ok(())
}

/// Identity for an ordinary call made from a preloaded program-module body.
/// Program-module imports are represented by the package graph itself. A
/// remote call without a pinned descriptor cannot provide a stable checkpoint
/// identity and therefore makes the containing module identity incomplete.
pub(super) fn module_body_call_identity(
    call: &Invocation,
    registry: &Registry,
    cwd: &Path,
) -> Result<Option<String>> {
    let manifest = registry.resolve_call(call)?;
    if manifest.execution_backend() == AppletBackend::ProgramModule {
        return Ok(None);
    }

    let mut hash = Sha256::new();
    hash_field(&mut hash, b"execute-module-body-call-v1");
    if manifest.execution_backend() == AppletBackend::Remote {
        let Some(remote) = manifest
            .execution_contract()
            .and_then(|contract| contract.remote.as_ref())
        else {
            bail!(
                "remote applet {:?} has no endpoint configuration",
                manifest.name
            );
        };
        if remote.descriptor_sha256.is_none() {
            return Ok(None);
        }
        hash_field(&mut hash, &manifest.checkpoint_identity(call)?);
    } else {
        manifest_identity(
            &mut hash,
            call,
            registry,
            cwd,
            None,
            &mut HashMap::new(),
            false,
        )?;
    }
    Ok(Some(format!("{:x}", hash.finalize())))
}
#[cfg(test)]
pub(super) fn node_fingerprint(
    program: &Program,
    start: usize,
    end: usize,
    registry: &Registry,
    cwd: &Path,
) -> Result<String> {
    node_fingerprint_with_bindings(program, start, end, registry, cwd, &BTreeMap::new())
}

fn node_fingerprint_with_bindings(
    program: &Program,
    start: usize,
    end: usize,
    registry: &Registry,
    cwd: &Path,
    bindings: &BTreeMap<String, Value>,
) -> Result<String> {
    node_fingerprint_with_digests_and_bindings(
        program,
        start,
        end,
        registry,
        cwd,
        &mut HashMap::new(),
        bindings,
    )
}

pub(super) fn node_fingerprint_with_modules_and_bindings(
    program: &Program,
    start: usize,
    end: usize,
    registry: &Registry,
    cwd: &Path,
    module_fingerprints: &BTreeMap<String, String>,
    bindings: &BTreeMap<String, Value>,
) -> Result<String> {
    let base = node_fingerprint_with_bindings(program, start, end, registry, cwd, bindings)?;
    let fingerprint = with_module_fingerprints(base, module_fingerprints);
    update_active_idempotency_node(program, start, end, &fingerprint);
    Ok(fingerprint)
}

fn with_module_fingerprints(
    base: String,
    module_fingerprints: &BTreeMap<String, String>,
) -> String {
    if module_fingerprints.is_empty() {
        return base;
    }
    let mut hash = Sha256::new();
    hash_field(&mut hash, b"execute-node-module-snapshot-v1");
    hash_field(&mut hash, base.as_bytes());
    // BTreeMap iteration is canonical and the module session was completely
    // loaded before any checkpoint or workflow effect.
    if let Ok(bytes) = serde_json::to_vec(module_fingerprints) {
        hash_field(&mut hash, &bytes);
    }
    format!("{:x}", hash.finalize())
}

/// The environment PATH in force at a call site, represented as `None` for the
/// inherited process PATH, `Some(Some(path))` for a static override, and
/// `Some(None)` for a value that depends on runtime output.
fn workflow_path_at(
    program: &Program,
    target: usize,
    bindings: &BTreeMap<String, Value>,
) -> Result<Option<Option<OsString>>> {
    let mut workflow_path: Option<Option<OsString>> = None;
    let mut command_path: Option<Option<OsString>> = None;
    let mut scopes = Vec::new();
    let mut control_depth = 0usize;
    for (index, step) in program.steps.iter().enumerate().take(target + 1) {
        match &step.kind {
            StepKind::If { .. }
            | StepKind::IfCommand { .. }
            | StepKind::Loop { .. }
            | StepKind::Try { .. }
            | StepKind::CallProgram { .. } => control_depth += 1,
            StepKind::EndIf | StepKind::EndLoop { .. } | StepKind::EndTry | StepKind::EndCall => {
                control_depth = control_depth.saturating_sub(1)
            }
            _ => {}
        }
        match &step.kind {
            StepKind::Environment {
                set,
                unset,
                workflow_scope,
            } => {
                let update = if let Some((_, value)) = set.iter().rev().find(|(name, _)| {
                    name.as_str() == "PATH" || (cfg!(windows) && name.eq_ignore_ascii_case("PATH"))
                }) {
                    Some(
                        resolve_environment_value(value, bindings).and_then(|value| match value {
                            Value::String(path) => Some(OsString::from(path)),
                            _ => None,
                        }),
                    )
                } else if unset.iter().any(|name| {
                    name.as_str() == "PATH" || (cfg!(windows) && name.eq_ignore_ascii_case("PATH"))
                }) {
                    Some(Some(OsString::new()))
                } else {
                    None
                };
                if *workflow_scope {
                    if let Some(update) = update {
                        if control_depth > 0 && environment_changes_path(set, unset) {
                            bail!(
                                "line {}: checkpoint executable identity cannot replay a workflow PATH change inside conditional, loop, try, or reusable-program control flow; move it to top level",
                                step.line
                            );
                        }
                        workflow_path = Some(update);
                    }
                } else {
                    command_path = update;
                }
            }
            StepKind::CallProgram { .. } => scopes.push(workflow_path.clone()),
            StepKind::EndCall => {
                if let Some(saved) = scopes.pop() {
                    workflow_path = saved;
                }
            }
            StepKind::Invoke { .. } if index < target => command_path = None,
            _ => {}
        }
    }
    Ok(command_path.take().or(workflow_path))
}

fn environment_changes_path(set: &BTreeMap<String, Value>, unset: &[String]) -> bool {
    set.keys()
        .any(|name| name == "PATH" || (cfg!(windows) && name.eq_ignore_ascii_case("PATH")))
        || unset
            .iter()
            .any(|name| name == "PATH" || (cfg!(windows) && name.eq_ignore_ascii_case("PATH")))
}

fn resolve_environment_value(value: &Value, bindings: &BTreeMap<String, Value>) -> Option<Value> {
    let mut value = value;
    let mut seen = HashSet::new();
    while let Value::Reference(name) = value {
        if !seen.insert(name.as_str()) {
            return None;
        }
        value = bindings.get(name)?;
    }
    Some(value.clone())
}

#[cfg(all(test, unix))]
fn node_fingerprint_with_digests(
    program: &Program,
    start: usize,
    end: usize,
    registry: &Registry,
    cwd: &Path,
    binary_digests: &mut BinaryDigests,
) -> Result<String> {
    node_fingerprint_with_digests_and_bindings(
        program,
        start,
        end,
        registry,
        cwd,
        binary_digests,
        &BTreeMap::new(),
    )
}

fn node_fingerprint_with_digests_and_bindings(
    program: &Program,
    start: usize,
    end: usize,
    registry: &Registry,
    cwd: &Path,
    binary_digests: &mut BinaryDigests,
    bindings: &BTreeMap<String, Value>,
) -> Result<String> {
    let mut hash = Sha256::new();
    hash_field(&mut hash, b"execute-node-semantics-v1");
    let mut serialized = Vec::with_capacity(128);
    for (offset, step) in program.steps[start..end].iter().enumerate() {
        let step_index = start + offset;
        serialized.clear();
        if let StepKind::CallProgram {
            call,
            inputs,
            end,
            connection,
        } = &step.kind
        {
            let inputs = inputs
                .iter()
                .cloned()
                .map(|mut input| {
                    input.line = 0;
                    input
                })
                .collect();
            serde_json::to_writer(
                &mut serialized,
                &StepKind::CallProgram {
                    call: call.clone(),
                    inputs,
                    end: *end,
                    connection: *connection,
                },
            )?;
        } else {
            serde_json::to_writer(&mut serialized, &step.kind)?;
        }
        hash_field(&mut hash, &serialized);
        // A command condition's binary identity is part of its node, like an
        // invocation's. Its node is always compound, so an absent binary is
        // allowed here exactly as for other conditional bodies.
        if let StepKind::IfCommand { call, .. }
        | StepKind::Loop {
            kind: crate::ast::LoopKind::WhileCommand { call, .. },
            ..
        } = &step.kind
        {
            let path = workflow_path_at(program, step_index, bindings)?;
            manifest_identity(
                &mut hash,
                call,
                registry,
                cwd,
                path.as_ref().map(|path| path.as_deref()),
                binary_digests,
                true,
            )?;
        }
        if let StepKind::Invoke { call, .. } = &step.kind {
            manifest_identity(
                &mut hash,
                call,
                registry,
                cwd,
                workflow_path_at(program, step_index, bindings)?
                    .as_ref()
                    .map(|path| path.as_deref()),
                binary_digests,
                matches!(
                    program.steps[start].kind,
                    StepKind::If { .. }
                        | StepKind::IfCommand { .. }
                        | StepKind::CallProgram { .. }
                        | StepKind::Loop { .. }
                        | StepKind::Try { catch: Some(_), .. }
                ),
            )?;
        }
        if let StepKind::TaskGroup { tasks, .. } = &step.kind {
            for call in tasks {
                let path = workflow_path_at(program, step_index, bindings)?;
                manifest_identity(
                    &mut hash,
                    call,
                    registry,
                    cwd,
                    path.as_ref().map(|path| path.as_deref()),
                    binary_digests,
                    false,
                )?;
            }
        }
    }
    Ok(format!("{:x}", hash.finalize()))
}
/// A graph node's checkpoint fingerprint, built as a checkpointed program node's is:
/// the node's own definition (`base`), its invocation's manifest, executable path and
/// content digest, and every preloaded program module's fingerprint.
#[cfg(feature = "graph")]
pub(crate) fn graph_node_fingerprint(
    base: &[u8],
    call: Option<&Invocation>,
    registry: &Registry,
    cwd: &Path,
    module_fingerprints: &BTreeMap<String, String>,
) -> Result<String> {
    let mut hash = Sha256::new();
    hash_field(&mut hash, b"execute-graph-node-v1");
    hash_field(&mut hash, base);
    if let Some(call) = call {
        manifest_identity(
            &mut hash,
            call,
            registry,
            cwd,
            None,
            &mut HashMap::new(),
            false,
        )?;
    }
    Ok(with_module_fingerprints(
        format!("{:x}", hash.finalize()),
        module_fingerprints,
    ))
}

/// Whether re-running one applet call repeats no external side effect the checkpoint
/// cannot see. Builtins and cacheable applets with declared read-only effects are reusable. An
/// in-process applet is retry-safe when every effect it declares is a read, or it
/// declares none: a re-run of a read has no side effect. A write, process, network,
/// system, or undeclared effect stays uncertain, and so does every native or external
/// command, whose real effects are unknown.
pub(crate) fn applet_retry_safe(manifest: &Manifest) -> bool {
    if manifest.uncertain_on_failure {
        return false;
    }
    if manifest.builtin.is_some() || manifest.cacheable_with_read_only_effects() {
        return true;
    }
    manifest.execution_backend() == AppletBackend::InProcess
        && manifest
            .execution_contract()
            .is_some_and(|contract| crate::contracts::effects_are_read_only(&contract.effects))
}

pub(super) fn retry_safe(
    program: &Program,
    start: usize,
    end: usize,
    registry: &Registry,
) -> Result<bool> {
    for step in &program.steps[start..end] {
        if matches!(
            step.kind,
            StepKind::Save { .. }
                | StepKind::Append { .. }
                | StepKind::Redirect { .. }
                | StepKind::ReadStdin { .. }
                | StepKind::CallProgram { .. }
        ) {
            return Ok(false);
        }
        if let StepKind::Invoke { call, .. }
        | StepKind::IfCommand { call, .. }
        | StepKind::Loop {
            kind: crate::ast::LoopKind::WhileCommand { call, .. },
            ..
        } = &step.kind
        {
            let manifest = registry.resolve_call(call)?;
            if !applet_retry_safe(manifest) {
                return Ok(false);
            }
        }
        if let StepKind::TaskGroup { tasks, .. } = &step.kind {
            for call in tasks {
                let manifest = registry.resolve_call(call)?;
                if !applet_retry_safe(manifest) {
                    return Ok(false);
                }
            }
        }
        if let StepKind::SpawnJob { stages, .. } = &step.kind {
            for stage in stages {
                let manifest = registry.resolve_call(&stage.call)?;
                if !applet_retry_safe(manifest) {
                    return Ok(false);
                }
            }
        }
    }
    Ok(true)
}

pub(super) fn uncertain_on_failure(
    program: &Program,
    start: usize,
    end: usize,
    registry: &Registry,
) -> Result<bool> {
    for step in &program.steps[start..end] {
        if let StepKind::Invoke { call, .. }
        | StepKind::IfCommand { call, .. }
        | StepKind::Loop {
            kind: crate::ast::LoopKind::WhileCommand { call, .. },
            ..
        } = &step.kind
        {
            if registry.resolve_call(call)?.uncertain_on_failure {
                return Ok(true);
            }
        }
        if let StepKind::TaskGroup { tasks, .. } = &step.kind {
            for call in tasks {
                if registry.resolve_call(call)?.uncertain_on_failure {
                    return Ok(true);
                }
            }
        }
        if let StepKind::SpawnJob { stages, .. } = &step.kind {
            for stage in stages {
                if registry.resolve_call(&stage.call)?.uncertain_on_failure {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}
pub(super) fn validate_checkpoint_controls(program: &Program, registry: &Registry) -> Result<()> {
    if let Some(input) = program
        .inputs
        .iter()
        .chain(
            program
                .definitions
                .values()
                .flat_map(|definition| &definition.inputs),
        )
        .find(|input| crate::ast::is_sensitive(input))
    {
        bail!(
            "checkpointed and resumed programs do not support sensitive input {:?}: a journal would keep the value or data computed from it; pass sensitive values only in non-checkpointed runs (or read them inside the step that needs them without binding them to a program input)",
            input.name
        );
    }
    if let Some(step) = program
        .steps
        .iter()
        .find(|step| matches!(step.kind, StepKind::OnInterrupt { .. }))
    {
        bail!(
            "line {}: on interrupt is not supported with checkpointed runs: drain-on-interrupt state is not persisted in the checkpoint journal, so resume cannot replay an interrupted drain; use `on exit` for checkpoint-compatible cleanup (resume rebuilds `on exit` frames), or run without --checkpoint",
            step.line
        );
    }
    // Byte captures live outside the journal and would be lost on resume.
    if let Some(step) = program.steps.iter().find(|step| {
        matches!(
            step.kind,
            StepKind::CaptureBytes { .. } | StepKind::UseBytes { .. }
        )
    }) {
        bail!(
            "line {}: byte captures are not supported with checkpointed runs: raw byte bindings live outside the checkpoint journal and would be lost on resume; write raw bytes to a file with `then save to`, bind UTF-8 text with `as NAME`, or run without --checkpoint",
            step.line
        );
    }
    if let Some(step) = program
        .steps
        .iter()
        .find(|step| matches!(step.kind, StepKind::Interactive))
    {
        bail!(
            "line {}: checkpointed and resumed programs do not support interactively: terminal handoff depends on live terminal and user input that cannot be replayed across resume; run the command non-interactively with explicit arguments or flags, or run without --checkpoint",
            step.line
        );
    }
    validate_checkpoint_jobs(program)?;
    // Checkpoints record one node per top-level statement. An exit nested in a
    // compound node, a try block or a reusable call would end partway through
    // a node that resume cannot re-enter, so only top-level exits are supported.
    let mut nested = 0usize;
    for (step_index, step) in program.steps.iter().enumerate() {
        match &step.kind {
            StepKind::If { .. }
            | StepKind::IfCommand { .. }
            | StepKind::CallProgram { .. }
            | StepKind::Loop { .. }
            | StepKind::Try { .. } => nested += 1,
            StepKind::EndIf | StepKind::EndCall | StepKind::EndLoop { .. } | StepKind::EndTry => {
                nested = nested.saturating_sub(1)
            }
            StepKind::Exit { .. } | StepKind::Fail { .. } if nested > 0 => {
                bail!(
                    "line {}: checkpointed programs can exit or fail only at top level: nested exits end partway through a compound node that resume cannot re-enter; move `exit` or `fail` out of if, loop, try, and reusable-program bodies, or run without --checkpoint",
                    step.line
                );
            }
            StepKind::Environment {
                set,
                workflow_scope: true,
                ..
            } => {
                if nested > 0 {
                    bail!(
                        "line {}: checkpointed workflow environment changes must be at top level: executable identity cannot replay conditional or nested environment overlays on resume; move `use environment` to top level, use a per-command `and environment` suffix, or run without --checkpoint",
                        step.line
                    );
                }
                for (name, value) in set {
                    if !matches!(value, Value::String(_) | Value::Reference(_)) {
                        bail!(
                            "line {}: checkpointed workflow environment value for {name:?} must be text or a text binding",
                            step.line
                        );
                    }
                    if let Value::Reference(binding) = value {
                        if program.steps[step_index + 1..]
                            .iter()
                            .any(|later| step_writes_binding(&later.kind, binding))
                        {
                            bail!(
                                "line {}: checkpointed workflow environment binding {binding:?} cannot be reassigned after it is used; its value is needed to verify completed executable identities on resume",
                                step.line
                            );
                        }
                    }
                }
            }
            _ => {}
        }
    }
    let mut depth = 0;
    // Whether each open try is one compound node (it has a catch).
    let mut tries = Vec::new();
    for step in &program.steps {
        match &step.kind {
            StepKind::If { .. }
            | StepKind::IfCommand { .. }
            | StepKind::CallProgram { .. }
            | StepKind::Loop { .. } => depth += 1,
            StepKind::EndIf | StepKind::EndCall | StepKind::EndLoop { .. } => depth -= 1,
            StepKind::Try { catch, .. } => {
                tries.push(catch.is_some());
                if catch.is_some() {
                    depth += 1;
                }
            }
            StepKind::EndTry => {
                if tries.pop() == Some(true) {
                    depth -= 1;
                }
            }
            StepKind::UseFolder { .. } if depth > 0 => {
                bail!(
                    "line {}: checkpointed conditionals cannot change directory; loops and reusable calls also require directory setup outside their bodies: executable identity and cwd tracking cannot replay directory changes inside compound nodes; move `use folder` to top level before the block or pass explicit paths to each command",
                    step.line
                );
            }
            StepKind::Invoke { call, .. }
                if depth > 0 && registry.resolve_call(call)?.builtin == Some(Builtin::Cd) =>
            {
                bail!(
                    "line {}: checkpointed conditionals cannot change directory; loops and reusable calls also require cd outside their bodies: executable identity and cwd tracking cannot replay directory changes inside compound nodes; move `cd` to top level before the block or pass explicit paths to each command",
                    step.line
                );
            }
            _ => {}
        }
    }
    Ok(())
}

fn invocation_writes_binding(call: &Invocation, name: &str) -> bool {
    call.binding.as_deref() == Some(name)
        || call.status_binding.as_deref() == Some(name)
        || call.result_binding.as_deref() == Some(name)
}

fn step_writes_binding(step: &StepKind, name: &str) -> bool {
    match step {
        StepKind::Invoke { call, .. }
        | StepKind::IfCommand { call, .. }
        | StepKind::CallProgram { call, .. } => invocation_writes_binding(call, name),
        StepKind::Loop {
            kind: crate::ast::LoopKind::WhileCommand { call, .. },
            ..
        } => invocation_writes_binding(call, name),
        StepKind::TaskGroup { binding, tasks, .. } => {
            binding == name
                || tasks
                    .iter()
                    .any(|call| invocation_writes_binding(call, name))
        }
        StepKind::SpawnJob { stages, .. } => stages
            .iter()
            .any(|stage| invocation_writes_binding(&stage.call, name)),
        StepKind::InspectJob { binding, .. }
        | StepKind::Catch { binding, .. }
        | StepKind::TempScope { binding, .. }
        | StepKind::CaptureBytes { binding }
        | StepKind::ParseJson { binding }
        | StepKind::TakeJson { binding, .. }
        | StepKind::TakeJsonDynamic { binding, .. } => binding == name,
        StepKind::AwaitJob {
            status_binding,
            result_binding,
            ..
        } => status_binding.as_deref() == Some(name) || result_binding.as_deref() == Some(name),
        StepKind::Read { binding, .. }
        | StepKind::ReadStdin { binding }
        | StepKind::ReadCallInput { binding } => binding.as_deref() == Some(name),
        StepKind::BindValue { binding, .. } => binding == name,
        _ => false,
    }
}

/// Rebuilds the non-persisted workflow overlay from completed top-level source
/// steps. Runtime references are resolved from the checkpoint's authorized
/// binding snapshot; the overlay itself is never written to the journal.
pub(super) fn restored_workflow_environment(
    program: &Program,
    target: usize,
    bindings: &BTreeMap<String, Value>,
) -> Result<crate::capabilities::CommandEnvOverlay> {
    let mut environment = crate::capabilities::CommandEnvOverlay::default();
    let mut control_depth = 0usize;
    for step in program.steps.iter().take(target) {
        match &step.kind {
            StepKind::If { .. }
            | StepKind::IfCommand { .. }
            | StepKind::Loop { .. }
            | StepKind::Try { .. }
            | StepKind::CallProgram { .. } => control_depth += 1,
            StepKind::EndIf | StepKind::EndLoop { .. } | StepKind::EndTry | StepKind::EndCall => {
                control_depth = control_depth.saturating_sub(1)
            }
            _ => {}
        }
        let StepKind::Environment {
            set,
            unset,
            workflow_scope: true,
        } = &step.kind
        else {
            continue;
        };
        if control_depth > 0 {
            bail!(
                "line {}: cannot restore a checkpoint after a workflow environment change inside conditional, loop, try, or reusable-program control flow; use a fresh checkpoint",
                step.line
            );
        }
        let mut update = crate::capabilities::CommandEnvOverlay {
            set: BTreeMap::new(),
            unset: unset
                .iter()
                .map(|name| normalize_environment_name(name))
                .collect(),
        };
        for (name, value) in set {
            let Some(Value::String(value)) = resolve_environment_value(value, bindings) else {
                bail!(
                    "line {}: checkpointed workflow environment value must resolve to text in the restored state",
                    step.line
                );
            };
            update
                .set
                .insert(normalize_environment_name(name), value.clone());
        }
        super::step_loop::merge_environment_overlay(&mut environment, update);
    }
    Ok(environment)
}

fn normalize_environment_name(name: &str) -> String {
    #[cfg(windows)]
    {
        name.to_ascii_uppercase()
    }
    #[cfg(not(windows))]
    {
        name.to_owned()
    }
}

pub(super) fn prepare(program: &Program, registry: &Registry, journal: &Journal) -> Result<()> {
    prepare_with_modules(program, registry, journal, &BTreeMap::new())
}

pub(super) fn prepare_with_modules(
    program: &Program,
    registry: &Registry,
    journal: &Journal,
    module_fingerprints: &BTreeMap<String, String>,
) -> Result<()> {
    let restored_bindings = journal.restored_state()?.bindings;
    let mut start = 0;
    // Reuse content digests only while selected path metadata still matches.
    // Never retain the memo across resume attempts or execution boundaries.
    let mut binary_digests = HashMap::new();
    // Journals that name their nodes' first steps match each node by that id. A node
    // must then sit exactly where the completed prefix puts it, so a statement inserted
    // or removed above it is refused with its old and new line.
    let step_ids = journal
        .completed_nodes()
        .iter()
        .any(|node| node.step_id.is_some())
        .then(|| crate::ast::step_ids(&program.steps));
    let recorded_ids = journal
        .completed_nodes()
        .iter()
        .filter_map(|node| node.step_id.as_deref())
        .collect::<HashSet<_>>();
    for node in journal.completed_nodes() {
        // Set when the node's recorded id is gone but the step at its position may be
        // the same statement with a label added, removed or renamed (#186).
        let mut relabelled = None;
        if let (Some(id), Some(ids)) = (&node.step_id, &step_ids) {
            let old_line = node
                .line
                .map_or_else(|| "unknown".to_owned(), |line| line.to_string());
            match ids.iter().position(|candidate| candidate == id) {
                Some(index) if index == start => {}
                Some(index) => bail!(
                    "completed checkpoint node {id:?} moved from line {old_line} to line {new_line}: a statement was inserted or removed above completed node {id:?}; use a fresh checkpoint",
                    new_line = program.steps[index].line,
                ),
                // Labels are aliases for a node's id, so a relabelled statement keeps
                // its place only when the step now at that place is not another
                // completed node (which would mean a statement above it was removed)
                // and its content digest still matches below.
                None if ids
                    .get(start)
                    .is_some_and(|current| !recorded_ids.contains(current.as_str())) =>
                {
                    relabelled = Some((id, old_line));
                }
                None => bail!(
                    "completed checkpoint node {id:?} (line {old_line}) is no longer in the script: a statement was inserted or removed above completed node {id:?}, or its content changed; use a fresh checkpoint",
                ),
            }
        }
        if start >= program.steps.len() {
            bail!("completed checkpoint node changed: script lost a completed step");
        }
        let end = node_end(program, start);
        if node.start != start
            || node.end != end
            || node.fingerprint
                != with_module_fingerprints(
                    node_fingerprint_with_digests_and_bindings(
                        program,
                        start,
                        end,
                        registry,
                        &node.cwd_before,
                        &mut binary_digests,
                        &restored_bindings,
                    )?,
                    module_fingerprints,
                )
        {
            if let Some((id, old_line)) = relabelled {
                bail!(
                    "completed checkpoint node {id:?} (line {old_line}) is no longer in the script: a statement was inserted or removed above completed node {id:?}, or its content changed; use a fresh checkpoint",
                );
            }
            bail!(
                "completed checkpoint node changed at line {}; use a fresh checkpoint",
                program.steps[start].line
            );
        }
        start = end;
    }
    // A completed top-level exit or fail is terminal: the steps after it never
    // run, so the chain legitimately stops before the end of the program.
    let terminal = journal.completed_nodes().last().is_some_and(|node| {
        node.end == node.start + 1
            && program.steps.get(node.start).is_some_and(|step| {
                matches!(step.kind, StepKind::Exit { .. } | StepKind::Fail { .. })
            })
    });
    if journal.is_finished() && !terminal && start != program.steps.len() {
        bail!("completed checkpoint program changed: use a fresh checkpoint for additional steps");
    }
    // Program-aware pre-marking guard: on a journal without the version 6
    // marker, the marker and element log cannot tell a plain node from a loop
    // killed before its first begin. When the program says the in-flight node
    // is a loop, a node-level record is refused here instead of authorizing
    // the re-begin below or skipping the loop later.
    if let Some(start) = journal.in_flight_start() {
        let is_element_step = program.steps.get(start).is_some_and(|step| {
            matches!(step.kind, crate::ast::StepKind::Loop { .. })
                || matches!(
                    step.kind,
                    crate::ast::StepKind::TaskGroup { ref each, .. } if each.is_some()
                )
        });
        journal.refuse_node_level_resolution_for_element_step(is_element_step)?;
    }
    journal.ensure_retry_allowed()
}
pub(super) fn trigger_fingerprint(
    trigger: &Trigger,
    registry: &Registry,
    cwd: &Path,
) -> Result<String> {
    let mut hash = Sha256::new();
    hash_field(&mut hash, b"execute-trigger-semantics-v1");
    let mut value = serde_json::to_value(trigger)?;
    // The enum uses external tagging; line numbers are parser diagnostics only.
    if let Some(variants) = value.as_object_mut() {
        for variant in variants.values_mut() {
            if let Some(fields) = variant.as_object_mut() {
                fields.remove("line");
            }
        }
    }
    hash_field(&mut hash, &serde_json::to_vec(&value)?);
    let mut binary_digests = HashMap::new();
    if let Trigger::Listen {
        source: ListenSource::Applet(call),
        ..
    } = trigger
    {
        manifest_identity(
            &mut hash,
            call,
            registry,
            cwd,
            None,
            &mut binary_digests,
            false,
        )?;
    }
    Ok(format!("{:x}", hash.finalize()))
}

/// Additional options controlling how an interrupted checkpoint is resumed.
#[derive(Debug, Clone, Copy, Default)]
pub struct ResumeOptions {
    /// Terminate verified-identity still-running processes recorded in the
    /// checkpoint's in-flight node (SIGTERM, grace wait, then SIGKILL) before
    /// resuming.
    pub kill_orphans: bool,
}

/// Run with durable state at each finite node boundary. Completed effects are skipped.
pub fn run_checkpointed(
    program: &Program,
    registry: &Registry,
    options: &RunOptions,
    checkpoint: &CheckpointOptions,
) -> Result<RunResult> {
    run_checkpointed_with_options(
        program,
        registry,
        options,
        checkpoint,
        ResumeOptions::default(),
    )
}

/// Like [`run_checkpointed`], with explicit [`ResumeOptions`] (such as `kill_orphans`).
pub fn run_checkpointed_with_options(
    program: &Program,
    registry: &Registry,
    options: &RunOptions,
    checkpoint: &CheckpointOptions,
    resume_options: ResumeOptions,
) -> Result<RunResult> {
    #[cfg(target_os = "linux")]
    let _sandbox_probe_run = crate::platform::sandbox::begin_probe_run();
    let mut signals =
        Signals::register_with_deadline(deadline_after(options.total_timeout, "total timeout")?)?;
    signals.fs_timeout = options.fs_timeout;
    check_execution_budget(&signals.cancelled, signals.deadline)?;
    validate(program, registry)?;
    check_execution_budget(&signals.cancelled, signals.deadline)?;
    validate_checkpoint_controls(program, registry)?;
    super::handoff::validate(program, true)?;
    check_execution_budget(&signals.cancelled, signals.deadline)?;
    let configured = configured_inputs(program, registry, options)?;
    let options = configured.as_ref();
    if program.trigger.is_some() {
        bail!("triggered programs require run_service_checkpointed");
    }
    let cwd = fs::canonicalize(&options.working_directory)?;
    check_execution_budget(&signals.cancelled, signals.deadline)?;
    crate::capabilities::preflight_with_cache_directory(
        program,
        registry,
        &cwd,
        options.cache_directory.as_deref(),
    )?;
    check_execution_budget(&signals.cancelled, signals.deadline)?;
    let module_session = preload_program_modules(program, registry, &signals, &cwd)?;
    if module_session.has_background_job_operations() {
        bail!("checkpointed and resumed programs do not support background job operations inside imported program modules: job handles cannot cross checkpoint nodes; move the job spawn and its await/cancel to the top-level program, or run without --checkpoint");
    }
    module_session.validate_checkpoint_identity()?;
    let sensitivity_floor =
        workflow_sensitivity_floor(program, registry, &module_session, &cwd, None)?;
    signals.set_sensitivity_floor(sensitivity_floor.clone());
    // Fail before any effect when the static floor already denies persistence:
    // running loop bodies or task elements first would execute external side
    // effects solely to reproduce a refusal that was knowable up front. The
    // per-element commit gates stay in place for refusals that only become
    // known after execution (runtime-revealed secret content), and those keep
    // their uncertain marker (`--retry-uncertain`).
    //
    // Loop-item references over-approximate the floor as Unknown: a `parallel
    // for each`/`for each` template referencing its loop binding contributes
    // Unknown even when the list holds Public literals, so an Unknown-only
    // floor for a loop program is a possible false positive. When declared
    // manifest secrets exist, defer that Unknown-only denial to the
    // per-element gates, which compare the actual element bytes/inputs against
    // the pre-registered secrets (fail-closed, uncertain marker, journal stays
    // clean). Secret floors still fail here before any effect; non-loop
    // programs keep the upfront denial so no effect precedes the refusal.
    if !super::defer_unknown_checkpoint_denial(
        registry,
        &sensitivity_floor,
        super::program_has_for_each(program),
    ) {
        authorize_checkpoint_persistence(registry, &sensitivity_floor)?;
    }
    let mut checkpoint = checkpoint.clone();
    checkpoint.directory = cwd.join(&checkpoint.directory);
    crate::capabilities::authorize_host_path(
        registry,
        &checkpoint.directory,
        crate::capabilities::HostAccess::Write,
        &cwd,
    )?;
    let mut journal = Journal::open_with_input_key(
        &checkpoint,
        &cwd,
        "finite",
        options.max_output_bytes,
        &|key| input_signature(program, &options.inputs, key),
    )?;
    if journal.is_resuming() {
        journal.check_or_kill_active_processes(resume_options.kill_orphans, options.kill_grace)?;
    }
    prepare_with_modules(program, registry, &journal, module_session.fingerprints())?;
    // Issue #536: a node-level `committed` resolution completes the in-flight
    // node with operator-supplied output before execution resumes.
    journal.apply_committed_node_resolution()?;
    let already_finished = journal.is_finished();
    #[cfg(feature = "records")]
    let lineage_digest = journal.lineage_digest().ok();
    #[cfg(not(feature = "records"))]
    let lineage_digest: Option<String> = None;
    let _idempotency_guard =
        install_active_idempotency(&checkpoint.directory, lineage_digest.as_deref());
    let result = run_finite_inner(
        FiniteRun {
            program,
            registry,
            options,
            signals: &signals,
        },
        Input::Empty,
        None,
        Some(&mut journal),
    )?;
    if !already_finished {
        // Under the Unknown-only deferral every node commit was already
        // gated on its actual persisted bytes and bindings, so the static
        // floor must not re-impose the deferred denial after a clean run.
        if !super::defer_unknown_checkpoint_denial(
            registry,
            &sensitivity_floor,
            super::program_has_for_each(program),
        ) {
            authorize_checkpoint_persistence(registry, &sensitivity_floor)?;
        }
        journal.finish()?;
    }
    Ok(result)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::ast::{Connection, Invocation, Step};
    use std::collections::BTreeMap;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn checkpoint_path_reconstruction_rejects_nested_workflow_path_changes() {
        let sources = [
            "if true is true\n  use environment {\"PATH\": \"/first\"}\notherwise\n  use environment {\"PATH\": \"/second\"}\nrun \"true\"\n",
            "repeat 2 times\n  use environment {\"PATH\": \"/loop\"}\nrun \"true\"\n",
        ];
        for source in sources {
            let program = crate::parser::parse(source).unwrap();
            let error = workflow_path_at(
                &program,
                program.steps.len().saturating_sub(1),
                &BTreeMap::new(),
            )
            .unwrap_err();
            assert!(
                error.to_string().contains("workflow PATH change"),
                "{error}"
            );

            let error =
                restored_workflow_environment(&program, program.steps.len(), &BTreeMap::new())
                    .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("workflow environment change inside"),
                "{error}"
            );
        }
    }

    #[test]
    fn prefix_digest_reuse_preserves_identities_paths_and_fresh_validation() {
        let temp = tempfile::tempdir().unwrap();
        let left = temp.path().join("left");
        let right = temp.path().join("right");
        for (directory, bytes) in [(&left, b"first".as_slice()), (&right, b"other".as_slice())] {
            std::fs::create_dir(directory).unwrap();
            std::fs::write(directory.join("tool"), bytes).unwrap();
            std::fs::set_permissions(
                directory.join("tool"),
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
        }
        let registry = Registry::default();
        let program = crate::parser::parse("run \"./tool\"\nthen \"./tool\"\n").unwrap();
        let mut memo = HashMap::new();
        let mut original = Vec::new();
        for index in 0..2 {
            let expected = node_fingerprint(&program, index, index + 1, &registry, &left).unwrap();
            let reused = node_fingerprint_with_digests(
                &program,
                index,
                index + 1,
                &registry,
                &left,
                &mut memo,
            )
            .unwrap();
            assert_eq!(reused, expected);
            original.push(reused);
        }
        assert_eq!(memo.len(), 1);
        let right_identity =
            node_fingerprint_with_digests(&program, 0, 1, &registry, &right, &mut memo).unwrap();
        assert_ne!(right_identity, original[0]);
        assert_eq!(
            memo.len(),
            2,
            "relative binaries in distinct cwd values must not collide"
        );
        let before = std::fs::metadata(left.join("tool")).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        std::fs::write(left.join("tool"), b"FIRST").unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(left.join("tool"))
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(before.modified().unwrap()))
            .unwrap();
        let after = std::fs::metadata(left.join("tool")).unwrap();
        assert_eq!(after.len(), before.len());
        assert_eq!(after.modified().unwrap(), before.modified().unwrap());
        let same_size_replacement =
            node_fingerprint_with_digests(&program, 0, 1, &registry, &left, &mut memo).unwrap();
        assert_ne!(
            same_size_replacement, original[0],
            "ctime must catch same-size writes with restored mtime"
        );
        std::fs::write(left.join("tool"), b"changed executable").unwrap();
        let changed_within_pass =
            node_fingerprint_with_digests(&program, 0, 1, &registry, &left, &mut memo).unwrap();
        assert_ne!(
            changed_within_pass, original[0],
            "metadata changes must invalidate even the current pass"
        );
        let mut next_validation = HashMap::new();
        for (index, old) in original.iter().enumerate() {
            let fresh = node_fingerprint_with_digests(
                &program,
                index,
                index + 1,
                &registry,
                &left,
                &mut next_validation,
            )
            .unwrap();
            assert_ne!(
                &fresh, old,
                "later validation must re-read executable content"
            );
            assert_eq!(
                fresh,
                node_fingerprint(&program, index, index + 1, &registry, &left).unwrap()
            );
        }
    }

    #[test]
    fn checkpoint_identity_resolves_executables_through_workflow_path() {
        let temp = tempfile::tempdir().unwrap();
        let left = temp.path().join("left-bin");
        let right = temp.path().join("right-bin");
        std::fs::create_dir(&left).unwrap();
        std::fs::create_dir(&right).unwrap();
        for (directory, output) in [(&left, "left"), (&right, "right")] {
            let executable = directory.join("checkpoint-path-tool");
            std::fs::write(&executable, format!("#!/bin/sh\nprintf '%s' {output}\n")).unwrap();
            std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let registry = Registry::default();
        let source = |path: &Path| {
            format!(
                "use environment {{\"PATH\": {}}}\nrun \"checkpoint-path-tool\"\n",
                serde_json::to_string(path.to_str().unwrap()).unwrap()
            )
        };
        let left_program = crate::parser::parse(&source(&left)).unwrap();
        let right_program = crate::parser::parse(&source(&right)).unwrap();
        let left_identity = node_fingerprint(&left_program, 1, 2, &registry, temp.path()).unwrap();
        let right_identity =
            node_fingerprint(&right_program, 1, 2, &registry, temp.path()).unwrap();
        assert_ne!(left_identity, right_identity);
    }

    #[test]
    fn environment_hash_is_order_independent_and_uses_last_duplicate_value() {
        use std::ffi::OsString;
        fn digest(entries: &[(&str, &str)]) -> Vec<u8> {
            let mut hash = Sha256::new();
            hash_environment(
                &mut hash,
                entries
                    .iter()
                    .map(|(key, value)| (OsString::from(key), OsString::from(value))),
            );
            hash.finalize().to_vec()
        }
        assert_eq!(
            digest(&[("B", "2"), ("A", "1")]),
            digest(&[("A", "1"), ("B", "2")])
        );
        assert_eq!(
            digest(&[("A", "old"), ("B", "2"), ("A", "new")]),
            digest(&[("B", "2"), ("A", "new")])
        );
        assert_ne!(digest(&[("A", "1")]), digest(&[("A", "2")]));
        assert_ne!(digest(&[("A", "bc")]), digest(&[("Ab", "c")]));
    }

    #[test]
    fn binary_digest_reuse_preserves_fingerprint_and_is_scoped_to_one_pass() {
        let temp = tempfile::tempdir().unwrap();
        let manifest_dir = temp.path().join("manifests");
        std::fs::create_dir(&manifest_dir).unwrap();
        let binary = temp.path().join("probe");
        std::fs::write(&binary, b"first binary contents").unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(
            manifest_dir.join("probe.json"),
            serde_json::json!({
                "name": "probe",
                "binary": binary.to_str().unwrap(),
                "arguments": []
            })
            .to_string(),
        )
        .unwrap();
        let registry = Registry::load(&manifest_dir).unwrap();
        let call = Invocation {
            operation: "probe".to_owned(),
            direct: false,
            discard_stderr: false,
            parameters: BTreeMap::new(),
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
        let program = Program {
            definitions: Default::default(),
            inputs: Vec::new(),
            steps: vec![
                Step {
                    line: 1,
                    label: None,
                    kind: StepKind::Invoke {
                        call: call.clone(),
                        connection: Connection::Start,
                    },
                },
                Step {
                    line: 2,
                    label: None,
                    kind: StepKind::Invoke {
                        call,
                        connection: Connection::Pipe,
                    },
                },
            ],
            output: None,
            trigger: None,
        };

        let first = node_fingerprint(&program, 0, 2, &registry, temp.path()).unwrap();
        let mut expected = Sha256::new();
        hash_field(&mut expected, b"execute-node-semantics-v1");
        for step in &program.steps {
            hash_field(&mut expected, &serde_json::to_vec(&step.kind).unwrap());
            if let StepKind::Invoke { call, .. } = &step.kind {
                let manifest = registry.resolve_call(call).unwrap();
                hash_field(&mut expected, &serde_json::to_vec(manifest).unwrap());
                hash_field(&mut expected, binary.as_os_str().as_encoded_bytes());
                let contents = Sha256::digest(std::fs::read(&binary).unwrap());
                hash_field(&mut expected, &contents);
            }
        }
        assert_eq!(first, format!("{:x}", expected.finalize()));

        std::fs::write(&binary, b"second binary contents").unwrap();
        let after_change = node_fingerprint(&program, 0, 2, &registry, temp.path()).unwrap();
        assert_ne!(first, after_change);
    }
}

#[cfg(test)]
mod retry_rule_tests {
    use super::applet_retry_safe;
    use crate::contracts::effects_are_read_only;
    use crate::manifest::Registry;
    use std::path::Path;

    #[test]
    fn in_process_applets_are_retry_safe_only_when_they_declare_reads_or_nothing() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");
        let registry = Registry::load_default(&dir, crate::manifest::ManifestCheck::Lazy).unwrap();
        let safe = |name: &str| applet_retry_safe(registry.resolve(name).unwrap());
        assert!(safe("text.upper"), "a pure transform declares no effects");
        assert!(safe("fs.test"), "a read of the filesystem");
        assert!(safe("env.load"), "a read of the environment");
        assert!(
            !safe("fs.write_atomic"),
            "a write, lock, and native command stay uncertain"
        );
    }

    #[test]
    fn native_commands_stay_uncertain_unless_they_are_declared_deterministic() {
        let plain =
            Registry::from_sources(&[r#"{"name":"native.tool","binary":"tool","arguments":[]}"#])
                .unwrap();
        assert!(!applet_retry_safe(plain.resolve("native.tool").unwrap()));
        let cacheable = Registry::from_sources(&[
            r#"{"name":"native.pure","binary":"tool","cacheable":true,"arguments":[]}"#,
        ])
        .unwrap();
        assert!(!applet_retry_safe(
            cacheable.resolve("native.pure").unwrap()
        ));
        let declared = Registry::from_sources(&[
            r#"{"name":"native.declared","binary":"tool","cacheable":true,"arguments":[],"contract":{"version":1,"effects":[],"capabilities":[]}}"#,
        ]).unwrap();
        assert!(applet_retry_safe(
            declared.resolve("native.declared").unwrap()
        ));
    }

    #[test]
    fn explicitly_uncertain_in_process_reads_are_not_retry_safe() {
        let registry = Registry::from_sources(&[
            r#"{"name":"read","binary":"@execute-applet","uncertain_on_failure":true,"arguments":[],"contract":{"version":1,"backend":"in_process","effects":[],"capabilities":[]}}"#,
        ]).unwrap();
        assert!(!applet_retry_safe(registry.resolve("read").unwrap()));
    }

    #[test]
    fn only_read_effects_keep_a_stage_retry_safe() {
        let reads = |effects: &[&str]| {
            let effects: Vec<String> = effects.iter().map(|e| e.to_string()).collect();
            effects_are_read_only(&effects)
        };
        assert!(reads(&[]));
        assert!(reads(&["fs.read.file"]));
        assert!(reads(&["clock.read"]));
        assert!(!reads(&["filesystem.write"]));
        assert!(!reads(&["filesystem.lock"]));
        assert!(!reads(&["process.spawn"]));
        assert!(!reads(&["network.loopback"]));
        assert!(!reads(&["package.install"]));
        assert!(
            !reads(&["desktop.notify"]),
            "an undeclared effect stays uncertain"
        );
        assert!(
            !reads(&["fs.read.file", "fs.write.file"]),
            "one write makes the stage uncertain"
        );
    }
}

#[cfg(all(test, unix))]
mod active_process_resume_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::CommandExt;

    fn wait_for_exit(child: &mut std::process::Child, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    fn setup_in_flight_checkpoint(
        root: &Path,
        record: checkpoint::ProcessRecord,
    ) -> (Program, Registry, RunOptions, CheckpointOptions) {
        let cwd = root.join("work");
        let ckpt = root.join("ckpt");
        fs::create_dir_all(&cwd).unwrap();
        fs::create_dir_all(&ckpt).unwrap();
        fs::set_permissions(&ckpt, fs::Permissions::from_mode(0o700)).unwrap();
        let tool = cwd.join("ok.sh");
        fs::write(&tool, "#!/bin/sh\nprintf done\n").unwrap();
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
        let program_path = cwd.join("main.program");
        let source = "run \"./ok.sh\"\n";
        fs::write(&program_path, source).unwrap();
        let program = crate::parser::parse(source).unwrap();
        let registry = Registry::default();
        let options = RunOptions {
            kill_grace: Duration::from_millis(150),
            ..RunOptions::new(cwd.clone())
        };
        let checkpoint = CheckpointOptions {
            directory: ckpt,
            program_path,
            resume: false,
            retry_uncertain: false,
        };
        let mut journal =
            Journal::open_with_inputs(&checkpoint, &cwd, "finite", options.max_output_bytes, None)
                .unwrap();
        journal.begin_node("effect", 0, 1, 1, &cwd, false).unwrap();
        journal
            .set_in_flight_processes_for_test(vec![record])
            .unwrap();
        drop(journal);
        (program, registry, options, checkpoint)
    }

    #[test]
    fn resume_with_kill_orphans_terminates_live_child_and_applies_uncertain_rules() {
        let temp = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let record = checkpoint::capture_process_record(child.id(), Some("step-1".to_owned()));
        let (program, registry, options, mut checkpoint) =
            setup_in_flight_checkpoint(temp.path(), record);

        checkpoint.resume = true;
        // Without kill_orphans, resume refuses and names the live PID.
        let refused = run_checkpointed(&program, &registry, &options, &checkpoint)
            .err()
            .expect("resume must refuse while recorded child is alive");
        let message = format!("{refused:#}");
        assert!(message.contains(&child.id().to_string()), "{message}");
        assert!(message.contains("--kill-orphans"), "{message}");
        assert!(child.try_wait().unwrap().is_none(), "child must stay alive");

        // With kill_orphans and retry_uncertain=false, orphan is terminated and
        // the usual uncertain-node rule still applies.
        let uncertain = run_checkpointed_with_options(
            &program,
            &registry,
            &options,
            &checkpoint,
            ResumeOptions { kill_orphans: true },
        )
        .err()
        .expect("uncertain node still requires --retry-uncertain");
        assert!(
            format!("{uncertain:#}").contains("--retry-uncertain"),
            "{uncertain:#}"
        );
        assert!(
            wait_for_exit(&mut child, Duration::from_secs(2)),
            "kill_orphans must terminate the live child"
        );
    }

    #[test]
    fn resume_with_kill_orphans_escalates_from_sigterm_to_sigkill() {
        let temp = tempfile::tempdir().unwrap();
        let ready = temp.path().join("ready");
        let script = format!("trap '' TERM\ntouch '{}'\nsleep 30\n", ready.display());
        let mut child = std::process::Command::new("sh")
            .arg("-c")
            .arg(&script)
            .process_group(0)
            .spawn()
            .unwrap();
        let wait_deadline = Instant::now() + Duration::from_secs(2);
        while !ready.exists() && Instant::now() < wait_deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(ready.exists(), "stubborn child did not install TERM trap");
        let record = checkpoint::capture_process_record(child.id(), Some("step-term".to_owned()));
        let (program, registry, options, mut checkpoint) =
            setup_in_flight_checkpoint(temp.path(), record);

        checkpoint.resume = true;
        checkpoint.retry_uncertain = true;
        let result = run_checkpointed_with_options(
            &program,
            &registry,
            &options,
            &checkpoint,
            ResumeOptions { kill_orphans: true },
        )
        .unwrap();
        assert_eq!(result.output, b"done");
        assert!(
            wait_for_exit(&mut child, Duration::from_secs(2)),
            "kill_orphans must escalate to SIGKILL after grace"
        );
    }
}
