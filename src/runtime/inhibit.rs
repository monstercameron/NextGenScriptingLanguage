//! Process-owned logind inhibitor registry and `systemd-inhibit` argument builder (#347).
//!
//! logind keeps an inhibitor lock alive for exactly as long as the descriptor returned
//! by `Inhibit()` (or the command wrapped by `systemd-inhibit`) stays open. Holding
//! that descriptor (or child handle) inside [`InhibitorRegistry`] guarantees that the
//! lock is released on explicit release, scope/registry drop, normal exit, and
//! `SIGKILL` (the kernel closes the descriptor immediately).
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::BTreeMap;
#[cfg(unix)]
use std::os::fd::OwnedFd;
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, OnceLock};

/// The `--what=` values systemd-inhibit accepts. Anything else is rejected before a
/// process is started or a handle is registered.
pub const INHIBIT_WHAT: &[&str] = &[
    "shutdown",
    "sleep",
    "idle",
    "handle-power-key",
    "handle-suspend-key",
    "handle-hibernate-key",
    "handle-lid-switch",
];

/// Default command held by `systemd-inhibit` when keeping a lock alive for the
/// lifetime of a registered handle.
const HOLD_COMMAND: &[&str] = &["sleep", "infinity"];

/// The `--mode=` values. `block` refuses the operation, `delay` only postpones it briefly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InhibitMode {
    Block,
    Delay,
}

impl InhibitMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "block" => Some(Self::Block),
            "delay" => Some(Self::Delay),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            InhibitMode::Block => "block",
            InhibitMode::Delay => "delay",
        }
    }
}

/// One inhibitor hold: what it blocks, who holds it, why, how, and the command it lives as.
pub struct InhibitRequest<'a> {
    pub what: &'a [&'a str],
    pub who: &'a str,
    pub why: &'a str,
    pub mode: InhibitMode,
    /// The program and its arguments. The first element is the program.
    pub command: &'a [&'a str],
}

/// Validates and deduplicates `what` values against [`INHIBIT_WHAT`], preserving
/// first-seen order.
pub fn validate_what(what: &[&str]) -> Result<Vec<String>> {
    if what.is_empty() {
        bail!("inhibitor needs at least one `what` value");
    }
    let mut normalized = Vec::with_capacity(what.len());
    for item in what {
        if !INHIBIT_WHAT.contains(item) {
            bail!(
                "unknown inhibitor `what` value `{item}`; expected one of {}",
                INHIBIT_WHAT.join(", ")
            );
        }
        if !normalized.iter().any(|existing: &String| existing == item) {
            normalized.push((*item).to_owned());
        }
    }
    Ok(normalized)
}

/// Validates a `--mode=` string.
pub fn validate_mode(mode: &str) -> Result<InhibitMode> {
    InhibitMode::parse(mode).ok_or_else(|| {
        anyhow::anyhow!("unknown inhibitor `mode` value `{mode}`; expected `block` or `delay`")
    })
}

/// Validates a non-empty, single-line metadata field (`who`, `why`, or handle `id`).
pub fn validate_label(field: &str, value: &str) -> Result<()> {
    if value.trim().is_empty() {
        bail!("inhibitor `{field}` must not be empty");
    }
    if value.chars().any(char::is_control) {
        bail!("inhibitor `{field}` must not contain control characters");
    }
    Ok(())
}

/// Builds the arguments for `systemd-inhibit` (the program name itself is not included):
/// `--what=a:b --who=.. --why=.. --mode=.. -- PROGRAM ARGS...`.
///
/// Errors when `what` is empty, when a `what` value is not in [`INHIBIT_WHAT`], or when
/// the command is empty or its program name is empty.
pub fn systemd_inhibit_args(req: &InhibitRequest<'_>) -> Result<Vec<String>> {
    if req.what.is_empty() {
        bail!("inhibitor needs at least one `what` value");
    }
    for what in req.what {
        if !INHIBIT_WHAT.contains(what) {
            bail!(
                "unknown inhibitor `what` value `{what}`; expected one of {}",
                INHIBIT_WHAT.join(", ")
            );
        }
    }
    if req.command.first().is_none_or(|program| program.is_empty()) {
        bail!("inhibitor needs a command to hold the lock for");
    }

    let mut args = vec![
        format!("--what={}", req.what.join(":")),
        format!("--who={}", req.who),
        format!("--why={}", req.why),
        format!("--mode={}", req.mode.as_str()),
        "--".to_string(),
    ];
    args.extend(req.command.iter().map(|arg| arg.to_string()));
    Ok(args)
}

/// Builds the full `systemd-inhibit` argv (including the program name) for a
/// runtime-owned hold.
pub fn build_hold_argv(
    what: &[&str],
    who: &str,
    why: &str,
    mode: InhibitMode,
) -> Result<Vec<String>> {
    let normalized = validate_what(what)?;
    validate_label("who", who)?;
    validate_label("why", why)?;
    let what_refs: Vec<&str> = normalized.iter().map(String::as_str).collect();
    let req = InhibitRequest {
        what: &what_refs,
        who,
        why,
        mode,
        command: HOLD_COMMAND,
    };
    let mut argv = Vec::with_capacity(HOLD_COMMAND.len() + 6);
    argv.push("systemd-inhibit".to_owned());
    argv.extend(systemd_inhibit_args(&req)?);
    Ok(argv)
}

/// Builds the argv used to list active inhibitors with `systemd-inhibit`.
pub fn systemd_inhibit_list_argv() -> Vec<String> {
    vec![
        "systemd-inhibit".to_owned(),
        "--list".to_owned(),
        "--no-pager".to_owned(),
    ]
}

/// Backing handle that keeps one inhibitor lock alive.
///
/// Dropping the handle immediately closes the descriptor or terminates and reaps the
/// `systemd-inhibit` child process. On `SIGKILL`, the kernel closes held descriptors.
pub enum InhibitorBackend {
    /// Offline deterministic handle used for `dry_run` and unit tests.
    DryRun,
    /// Open file descriptor representing a logind inhibitor lock (or a Unix socket/pipe
    /// descriptor in offline tests).
    #[cfg(unix)]
    Fd(OwnedFd),
    /// Running `systemd-inhibit` child process.
    Child(Child),
}

impl InhibitorBackend {
    pub fn name(&self) -> &'static str {
        match self {
            Self::DryRun => "dry_run",
            #[cfg(unix)]
            Self::Fd(_) => "fd",
            Self::Child(_) => "systemd-inhibit",
        }
    }

    pub fn is_dry_run(&self) -> bool {
        matches!(self, Self::DryRun)
    }
}

impl std::fmt::Debug for InhibitorBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InhibitorBackend")
            .field("backend", &self.name())
            .finish()
    }
}

impl Drop for InhibitorBackend {
    fn drop(&mut self) {
        if let Self::Child(child) = self {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Public metadata snapshot for one active inhibitor handle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InhibitorInfo {
    pub id: String,
    pub what: Vec<String>,
    pub who: String,
    pub why: String,
    pub mode: InhibitMode,
    pub backend: &'static str,
    pub dry_run: bool,
    pub argv: Vec<String>,
}

impl InhibitorInfo {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "what": self.what,
            "who": self.who,
            "why": self.why,
            "mode": self.mode.as_str(),
            "backend": self.backend,
            "dry_run": self.dry_run,
            "argv": self.argv,
        })
    }
}

struct InhibitorEntry {
    seq: u64,
    info: InhibitorInfo,
    #[allow(dead_code)]
    backend: InhibitorBackend,
}

#[derive(Default)]
struct RegistryState {
    next_id: u64,
    entries: BTreeMap<String, InhibitorEntry>,
}

/// Process-local registry tracking active runtime-owned inhibitor handles by ID.
///
/// Releasing an entry or dropping the registry releases the underlying handle outside
/// the mutex lock.
pub struct InhibitorRegistry {
    state: Mutex<RegistryState>,
}

impl Default for InhibitorRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl InhibitorRegistry {
    pub const fn new() -> Self {
        Self {
            state: Mutex::new(RegistryState {
                next_id: 1,
                entries: BTreeMap::new(),
            }),
        }
    }

    fn insert(
        &self,
        what: &[&str],
        who: &str,
        why: &str,
        mode: InhibitMode,
        backend: InhibitorBackend,
    ) -> Result<InhibitorInfo> {
        let normalized_what = validate_what(what)?;
        validate_label("who", who)?;
        validate_label("why", why)?;
        let what_refs: Vec<&str> = normalized_what.iter().map(String::as_str).collect();
        let argv = build_hold_argv(&what_refs, who, why, mode)?;
        let backend_name = backend.name();
        let dry_run = backend.is_dry_run();

        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let seq = state.next_id;
        state.next_id = state.next_id.checked_add(1).unwrap_or(1);
        let id = format!("inhibit-{seq}");
        let info = InhibitorInfo {
            id: id.clone(),
            what: normalized_what,
            who: who.to_owned(),
            why: why.to_owned(),
            mode,
            backend: backend_name,
            dry_run,
            argv,
        };
        state.entries.insert(
            id,
            InhibitorEntry {
                seq,
                info: info.clone(),
                backend,
            },
        );
        Ok(info)
    }

    /// Registers a deterministic offline dry-run inhibitor handle.
    pub fn acquire_dry_run(
        &self,
        what: &[&str],
        who: &str,
        why: &str,
        mode: InhibitMode,
    ) -> Result<InhibitorInfo> {
        self.insert(what, who, why, mode, InhibitorBackend::DryRun)
    }

    /// Registers an inhibitor handle backed by an owned OS file descriptor.
    #[cfg(unix)]
    pub fn acquire_with_fd(
        &self,
        what: &[&str],
        who: &str,
        why: &str,
        mode: InhibitMode,
        fd: OwnedFd,
    ) -> Result<InhibitorInfo> {
        self.insert(what, who, why, mode, InhibitorBackend::Fd(fd))
    }

    /// Spawns `systemd-inhibit` holding the lock and registers the child handle.
    pub fn acquire_systemd_inhibit(
        &self,
        what: &[&str],
        who: &str,
        why: &str,
        mode: InhibitMode,
    ) -> Result<InhibitorInfo> {
        let normalized_what = validate_what(what)?;
        validate_label("who", who)?;
        validate_label("why", why)?;
        let what_refs: Vec<&str> = normalized_what.iter().map(String::as_str).collect();
        let req = InhibitRequest {
            what: &what_refs,
            who,
            why,
            mode,
            command: HOLD_COMMAND,
        };
        let args = systemd_inhibit_args(&req)?;
        let mut child = Command::new("systemd-inhibit")
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("spawning systemd-inhibit")?;
        if let Some(status) = child
            .try_wait()
            .context("checking systemd-inhibit startup status")?
        {
            bail!("systemd-inhibit exited immediately with status {status}");
        }
        self.insert(&what_refs, who, why, mode, InhibitorBackend::Child(child))
    }

    /// Releases the inhibitor handle with `id`, dropping its backend outside the lock.
    /// Returns `true` if a handle was present and released, `false` if not found.
    pub fn release(&self, id: &str) -> bool {
        let removed = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.entries.remove(id)
        };
        removed.is_some()
    }

    /// Returns metadata for all active handles ordered by acquisition sequence.
    pub fn list(&self) -> Vec<InhibitorInfo> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut entries: Vec<&InhibitorEntry> = state.entries.values().collect();
        entries.sort_by_key(|entry| entry.seq);
        entries
            .into_iter()
            .map(|entry| entry.info.clone())
            .collect()
    }

    /// Reports whether an inhibitor handle with `id` is currently active.
    pub fn is_active(&self, id: &str) -> bool {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.entries.contains_key(id)
    }

    /// Returns the number of currently active inhibitor handles.
    pub fn active_count(&self) -> usize {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.entries.len()
    }

    /// Releases all active handles, dropping their backends outside the lock.
    pub fn clear(&self) {
        let drained: Vec<InhibitorEntry> = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::take(&mut state.entries).into_values().collect()
        };
        drop(drained);
    }
}

/// Process-global inhibitor registry shared by `inhibit.*` applets.
pub fn global_inhibitors() -> &'static InhibitorRegistry {
    static GLOBAL: OnceLock<InhibitorRegistry> = OnceLock::new();
    GLOBAL.get_or_init(InhibitorRegistry::new)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request<'a>(what: &'a [&'a str], command: &'a [&'a str]) -> InhibitRequest<'a> {
        InhibitRequest {
            what,
            who: "execute",
            why: "update running",
            mode: InhibitMode::Block,
            command,
        }
    }

    #[test]
    fn builds_block_vector_with_command_after_separator() {
        let req = request(&["sleep", "idle"], &["apt-get", "full-upgrade"]);
        let args = systemd_inhibit_args(&req).unwrap();
        assert_eq!(
            args,
            vec![
                "--what=sleep:idle",
                "--who=execute",
                "--why=update running",
                "--mode=block",
                "--",
                "apt-get",
                "full-upgrade",
            ]
        );
    }

    #[test]
    fn delay_mode_and_lid_switch_are_rendered() {
        let what = ["handle-lid-switch"];
        let command = ["sleep", "5"];
        let req = InhibitRequest {
            what: &what,
            who: "omarchy",
            why: "lid stays open",
            mode: InhibitMode::Delay,
            command: &command,
        };
        let args = systemd_inhibit_args(&req).unwrap();
        assert_eq!(args[0], "--what=handle-lid-switch");
        assert_eq!(args[3], "--mode=delay");
        assert_eq!(&args[4..], ["--", "sleep", "5"]);
    }

    #[test]
    fn every_accepted_what_value_is_allowed() {
        for what in INHIBIT_WHAT {
            let req = request(std::slice::from_ref(what), &["true"]);
            assert!(
                systemd_inhibit_args(&req).is_ok(),
                "`{what}` should be accepted"
            );
        }
    }

    #[test]
    fn unknown_what_value_is_rejected() {
        for bad in ["suspend", "sleep:idle", "", "Sleep", "lid"] {
            let what = [bad];
            let req = request(&what, &["true"]);
            let err = systemd_inhibit_args(&req).unwrap_err().to_string();
            assert!(err.contains("unknown inhibitor"), "{bad}: {err}");
        }
    }

    #[test]
    fn one_bad_value_in_a_list_rejects_the_whole_request() {
        let req = request(&["sleep", "reboot"], &["true"]);
        assert!(systemd_inhibit_args(&req).is_err());
    }

    #[test]
    fn empty_what_list_is_rejected() {
        let req = request(&[], &["true"]);
        assert!(systemd_inhibit_args(&req).is_err());
    }

    #[test]
    fn empty_command_is_rejected() {
        let req = request(&["sleep"], &[]);
        assert!(systemd_inhibit_args(&req).is_err());
    }

    #[test]
    fn empty_program_name_is_rejected() {
        let req = request(&["sleep"], &[""]);
        assert!(systemd_inhibit_args(&req).is_err());
    }

    #[test]
    fn command_arguments_pass_through_unchanged() {
        let command = ["rsync", "--delete", "--what=x", "a b", ""];
        let req = request(&["shutdown"], &command);
        let args = systemd_inhibit_args(&req).unwrap();
        assert_eq!(&args[5..], ["rsync", "--delete", "--what=x", "a b", ""]);
    }
}
