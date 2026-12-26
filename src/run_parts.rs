//! `execute run-parts DIR [OPTIONS]`: run the `*.program` files (plus any files matched
//! by `--interpreter`) directly inside DIR in lexical order, like `run-parts(8)`.
//!
//! Options:
//! - `--once STATE_DIR`: record completed entries (name and SHA-256 hash) in
//!   `STATE_DIR/state.json` under an exclusive `STATE_DIR/state.lock`, skipping unchanged
//!   completed entries and reporting modified ones as `changed` without rerunning them.
//! - `--scope once|boot|always|instance`: select state keying semantics (`once` uses the
//!   bare entry name, `boot` keys on `EXECUTE_BOOT_ID` or `/proc/sys/kernel/random/boot_id`,
//!   `instance` keys on `EXECUTE_INSTANCE_ID`, `/var/lib/cloud/data/instance-id`,
//!   `/etc/machine-id`, or `/var/lib/dbus/machine-id`, and `always` runs every time).
//! - `--pending`: list entries not covered by a completion record and exit 0 when any are
//!   pending, 1 when none are. It runs nothing and takes no lock.
//! - `--wait-for-lock FILE[:SECONDS]` (repeatable): wait up to `SECONDS` (default 30s)
//!   before running the first entry; exits with status 75 (`EX_TEMPFAIL`) on timeout.
//! - `--interpreter SUFFIX=ARGV` (repeatable): include foreign scripts matching `SUFFIX`
//!   in the same ordering and state, executed directly via `ARGV` (comma-separated).
//! - `--post-run HOOK`: run an executable or `.program` hook after the batch completes
//!   (on success or failure) with `EXECUTE_RUN_PARTS_*` status and summary env vars.
//! - `--continue`: keep running remaining entries after a failure.
//! - `--json`: print one JSON document to stdout; child output goes to stderr.

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const PROGRAM_SUFFIX: &str = ".program";
const STATE_FILE: &str = "state.json";
const LOCK_FILE: &str = "state.lock";
const DEFAULT_LOCK_WAIT_SECS: u64 = 30;
const LOCK_TIMEOUT_EXIT_CODE: i32 = 75;
const LOCK_POLL_INTERVAL: Duration = Duration::from_millis(50);
const BOOT_ID_ENV: &str = "EXECUTE_BOOT_ID";
const BOOT_ID_PATH: &str = "/proc/sys/kernel/random/boot_id";
const INSTANCE_ID_ENV: &str = "EXECUTE_INSTANCE_ID";
const INSTANCE_ID_PATHS: &[&str] = &[
    "/var/lib/cloud/data/instance-id",
    "/etc/machine-id",
    "/var/lib/dbus/machine-id",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scope {
    Once,
    Boot,
    Always,
    Instance,
}

impl Scope {
    fn parse(value: &str) -> Result<Self> {
        match value {
            "once" => Ok(Scope::Once),
            "boot" => Ok(Scope::Boot),
            "always" => Ok(Scope::Always),
            "instance" => Ok(Scope::Instance),
            _ => bail!("--scope must be once, boot, always, or instance; got {value:?}"),
        }
    }

    fn label(self) -> &'static str {
        match self {
            Scope::Once => "once",
            Scope::Boot => "boot",
            Scope::Always => "always",
            Scope::Instance => "instance",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LockWaitSpec {
    path: PathBuf,
    timeout: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Interpreter {
    suffix: String,
    argv: Vec<String>,
}

struct PartFile {
    name: String,
    path: PathBuf,
    interpreter: Option<Interpreter>,
}

#[derive(Default)]
struct Options {
    directory: Option<PathBuf>,
    once: Option<PathBuf>,
    continue_after_failure: bool,
    json: bool,
    pending: bool,
    manifest_dir: Option<PathBuf>,
    wait_for_locks: Vec<LockWaitSpec>,
    interpreters: Vec<Interpreter>,
    scope: Option<Scope>,
    post_run: Option<String>,
    policy: crate::execution_policy_options::ExecutionPolicyOptions,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Status {
    Ran,
    Skipped,
    Changed,
    Failed(Option<i32>),
    NotRun,
}

impl Status {
    fn label(&self) -> &'static str {
        match self {
            Status::Ran => "ran",
            Status::Skipped => "skipped",
            Status::Changed => "changed",
            Status::Failed(_) => "failed",
            Status::NotRun => "not_run",
        }
    }
}

#[derive(Debug)]
struct Entry {
    name: String,
    hash: String,
    foreign: bool,
    status: Status,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SummaryCounts {
    ran: usize,
    skipped: usize,
    changed: usize,
    failed: usize,
    not_run: usize,
}

impl SummaryCounts {
    fn from_entries(entries: &[Entry]) -> Self {
        let count = |label: &str| {
            entries
                .iter()
                .filter(|entry| entry.status.label() == label)
                .count()
        };
        Self {
            ran: count("ran"),
            skipped: count("skipped"),
            changed: count("changed"),
            failed: count("failed"),
            not_run: count("not_run"),
        }
    }

    fn to_json(self) -> Value {
        json!({
            "ran": self.ran,
            "skipped": self.skipped,
            "changed": self.changed,
            "failed": self.failed,
            "not_run": self.not_run,
        })
    }
}

struct BatchSummary<'a> {
    directory: &'a Path,
    scope: Scope,
    entries: &'a [Entry],
    failed: bool,
}

/// Entry point for `execute run-parts ...`. Exits with status 1 when an entry or
/// post-run hook fails, and with status 75 (`EX_TEMPFAIL`) when `--wait-for-lock`
/// times out.
pub fn cli(arguments: &[String]) -> Result<()> {
    let options = parse(arguments)?;
    let directory = options
        .directory
        .clone()
        .context("run-parts requires a directory")?;
    if options.pending {
        return report_pending(&directory, &options);
    }
    options.policy.load()?;
    // Resolve scope semantics before waiting on locks or executing anything, so
    // missing --once or unavailable boot/instance IDs fail fast.
    let scope_prefix = resolve_scope_for_run(&options)?;
    let report_scope = match (&options.scope, &options.once) {
        (Some(scope), _) => *scope,
        (None, Some(_)) => Scope::Once,
        (None, None) => Scope::Always,
    };
    let use_state = report_scope != Scope::Always;
    let parts = list_entries(&directory, &options.interpreters)?;

    for lock in &options.wait_for_locks {
        if let Some(waited) = wait_for_lock(lock)? {
            let message = format!(
                "run-parts: timed out waiting for lock {} after {:.3}s (limit {}s)",
                lock.path.display(),
                waited.as_secs_f64(),
                lock.timeout.as_secs()
            );
            if options.json {
                let report = json!({
                    "protocol": "execute.run-parts/1",
                    "directory": directory.display().to_string(),
                    "status": "locked",
                    "lock": lock.path.display().to_string(),
                    "waited_seconds": waited.as_secs_f64(),
                    "timeout_seconds": lock.timeout.as_secs(),
                    "exit": LOCK_TIMEOUT_EXIT_CODE,
                });
                writeln!(io::stdout(), "{}", serde_json::to_string_pretty(&report)?)?;
            }
            writeln!(io::stderr(), "{message}")?;
            std::process::exit(LOCK_TIMEOUT_EXIT_CODE);
        }
    }

    let executable = std::env::current_exe().context("locating the execute executable")?;

    let mut entries = Vec::new();
    let mut stopped = false;
    for part in parts {
        let content =
            fs::read(&part.path).with_context(|| format!("reading {}", part.path.display()))?;
        let hash = sha256_hex(&content);
        let foreign = part.interpreter.is_some();
        if stopped {
            entries.push(Entry {
                name: part.name,
                hash,
                foreign,
                status: Status::NotRun,
            });
            continue;
        }
        let run_entry = || match &part.interpreter {
            Some(interpreter) => run_foreign(
                interpreter,
                &part.path,
                &directory,
                &part.name,
                report_scope,
                options.json,
            ),
            None => run_program(&executable, &part.path, &options, &part.name),
        };
        let status = if use_state {
            let dir = options
                .once
                .as_deref()
                .context("state directory missing for scoped run")?;
            let key = state_key(scope_prefix.as_deref(), &part.name);
            // The lock covers the whole read, run and write of this entry. An
            // overlapping invocation waits here, then reads the completion record
            // and skips the entry instead of running it a second time.
            let _lock = StateLock::acquire(dir)?;
            let state_path = dir.join(STATE_FILE);
            let recorded = load_state(&state_path)?.get(&key).cloned();
            match recorded {
                Some(previous) if previous == hash => Status::Skipped,
                Some(_) => Status::Changed,
                None => {
                    let status = run_entry()?;
                    if status == Status::Ran {
                        record_completion(&state_path, &key, &hash)?;
                    }
                    status
                }
            }
        } else {
            run_entry()?
        };
        if matches!(status, Status::Failed(_)) && !options.continue_after_failure {
            stopped = true;
        }
        entries.push(Entry {
            name: part.name,
            hash,
            foreign,
            status,
        });
    }

    let failed = entries
        .iter()
        .any(|entry| matches!(entry.status, Status::Failed(_)));
    if options.json {
        writeln!(
            io::stdout(),
            "{}",
            serde_json::to_string_pretty(&json_report(
                &directory,
                options.scope,
                !options.interpreters.is_empty(),
                &entries
            ))?
        )?;
    } else {
        for entry in &entries {
            writeln!(
                io::stdout(),
                "run-parts: {} {}",
                entry.name,
                describe(&entry.status)
            )?;
        }
    }

    let mut hook_failed = false;
    if let Some(hook) = &options.post_run {
        let summary = BatchSummary {
            directory: &directory,
            scope: report_scope,
            entries: &entries,
            failed,
        };
        let command = build_post_run_command(&executable, hook, &options, &summary);
        let hook_error = match run_command(command, hook, options.json) {
            Ok(Status::Ran) => None,
            Ok(Status::Failed(Some(code))) => Some(anyhow::anyhow!(
                "post-run hook {hook:?} failed (exit {code})"
            )),
            Ok(Status::Failed(None)) => Some(anyhow::anyhow!(
                "post-run hook {hook:?} failed (killed by a signal)"
            )),
            Ok(_) => None,
            Err(error) => Some(error.context(format!("running post-run hook {hook:?}"))),
        };
        if let Some(error) = hook_error {
            hook_failed = true;
            writeln!(io::stderr(), "run-parts: {error:#}")?;
        }
    }

    if failed || hook_failed {
        std::process::exit(1);
    }
    Ok(())
}

/// `--pending`: print the entries that no completion record in the state directory
/// covers, in run order. Exits 1 when none are pending. The state is only read, so this
/// never waits on the lock held by a running invocation.
fn report_pending(directory: &Path, options: &Options) -> Result<()> {
    let scope = options.scope.unwrap_or(Scope::Once);
    let parts = list_entries(directory, &options.interpreters)?;
    let pending: Vec<String> = if scope == Scope::Always {
        parts.into_iter().map(|part| part.name).collect()
    } else {
        let state_dir = options
            .once
            .as_deref()
            .context("--pending requires --once STATE_DIR")?;
        let scope_prefix = resolve_scope_prefix(scope)?;
        let recorded = load_state(&state_dir.join(STATE_FILE))?;
        parts
            .into_iter()
            .map(|part| part.name)
            .filter(|name| !recorded.contains_key(&state_key(scope_prefix.as_deref(), name)))
            .collect()
    };
    if options.json {
        let mut report = json!({
            "protocol": "execute.run-parts/1",
            "directory": directory.display().to_string(),
            "pending": pending,
        });
        if let Some(explicit_scope) = options.scope {
            report["scope"] = json!(explicit_scope.label());
        }
        writeln!(io::stdout(), "{}", serde_json::to_string_pretty(&report)?)?;
    } else {
        for name in &pending {
            writeln!(io::stdout(), "{name}")?;
        }
    }
    if pending.is_empty() {
        std::process::exit(1);
    }
    Ok(())
}

fn parse(arguments: &[String]) -> Result<Options> {
    let mut options = Options::default();
    let mut index = 0;
    while index < arguments.len() {
        match arguments[index].as_str() {
            "--once" => {
                index += 1;
                options.once = Some(PathBuf::from(
                    arguments
                        .get(index)
                        .context("--once requires a state directory")?,
                ));
            }
            "--manifest-dir" => {
                index += 1;
                options.manifest_dir = Some(PathBuf::from(
                    arguments
                        .get(index)
                        .context("--manifest-dir requires a directory")?,
                ));
            }
            "--wait-for-lock" => {
                index += 1;
                let raw = arguments
                    .get(index)
                    .context("--wait-for-lock requires FILE[:SECONDS]")?;
                options.wait_for_locks.push(parse_lock_wait(raw)?);
            }
            "--interpreter" => {
                index += 1;
                let raw = arguments
                    .get(index)
                    .context("--interpreter requires SUFFIX=ARGV")?;
                let interpreter = parse_interpreter(raw)?;
                if options
                    .interpreters
                    .iter()
                    .any(|existing| existing.suffix == interpreter.suffix)
                {
                    bail!("duplicate --interpreter suffix {:?}", interpreter.suffix);
                }
                options.interpreters.push(interpreter);
            }
            "--scope" => {
                index += 1;
                let raw = arguments
                    .get(index)
                    .context("--scope requires once, boot, always, or instance")?;
                if options.scope.is_some() {
                    bail!("--scope may be specified only once");
                }
                options.scope = Some(Scope::parse(raw)?);
            }
            "--post-run" => {
                index += 1;
                let raw = arguments
                    .get(index)
                    .context("--post-run requires a hook executable or program")?;
                if raw.is_empty() || raw.starts_with("--") || raw.contains('\0') {
                    bail!("--post-run requires a valid hook executable or program");
                }
                if options.post_run.is_some() {
                    bail!("--post-run may be specified only once");
                }
                options.post_run = Some(raw.clone());
            }
            "--continue" => options.continue_after_failure = true,
            "--json" => options.json = true,
            "--pending" => options.pending = true,
            _ if options.policy.parse_option(arguments, &mut index)? => {}
            option if option.starts_with("--") => bail!("unknown run-parts option {option:?}"),
            directory => {
                if options.directory.is_some() {
                    bail!("run-parts accepts one directory");
                }
                options.directory = Some(PathBuf::from(directory));
            }
        }
        index += 1;
    }
    Ok(options)
}

fn parse_lock_wait(spec: &str) -> Result<LockWaitSpec> {
    if spec.is_empty() || spec.starts_with("--") {
        bail!("--wait-for-lock requires FILE[:SECONDS]");
    }
    if spec.contains('\0') {
        bail!("--wait-for-lock path must not contain NUL bytes");
    }
    let (path_str, secs) = match spec.rsplit_once(':') {
        // Treat Windows drive prefixes (e.g. `C:\dir\lock`) as part of the path.
        Some((_, rest)) if rest.contains(['/', '\\']) => (spec, DEFAULT_LOCK_WAIT_SECS),
        Some((path_part, rest)) => {
            if path_part.is_empty() {
                bail!("--wait-for-lock requires a file path before ':' in {spec:?}");
            }
            if rest.is_empty() || !rest.chars().all(|c| c.is_ascii_digit()) {
                bail!(
                    "--wait-for-lock timeout must be a non-negative integer number of seconds in {spec:?}"
                );
            }
            let seconds: u64 = rest
                .parse()
                .with_context(|| format!("parsing --wait-for-lock timeout in {spec:?}"))?;
            (path_part, seconds)
        }
        None => (spec, DEFAULT_LOCK_WAIT_SECS),
    };
    if path_str.is_empty() {
        bail!("--wait-for-lock requires a non-empty file path");
    }
    Ok(LockWaitSpec {
        path: PathBuf::from(path_str),
        timeout: Duration::from_secs(secs),
    })
}

fn parse_interpreter(spec: &str) -> Result<Interpreter> {
    if spec.is_empty() || spec.starts_with("--") {
        bail!("--interpreter requires SUFFIX=ARGV");
    }
    let (suffix, argv_str) = spec
        .split_once('=')
        .with_context(|| format!("--interpreter expects SUFFIX=ARGV, got {spec:?}"))?;
    validate_interpreter_suffix(suffix)?;
    if argv_str.is_empty() {
        bail!("--interpreter ARGV cannot be empty in {spec:?}");
    }
    let argv: Vec<String> = argv_str.split(',').map(str::to_owned).collect();
    if argv.iter().any(|arg| arg.is_empty()) {
        bail!("--interpreter ARGV contains an empty argument in {spec:?}");
    }
    if argv.iter().any(|arg| arg.contains('\0')) {
        bail!("--interpreter ARGV must not contain NUL bytes in {spec:?}");
    }
    Ok(Interpreter {
        suffix: suffix.to_owned(),
        argv,
    })
}

fn validate_interpreter_suffix(suffix: &str) -> Result<()> {
    if suffix.is_empty() || suffix.trim() != suffix {
        bail!("--interpreter suffix must be non-empty without surrounding whitespace: {suffix:?}");
    }
    if suffix.contains('\0') {
        bail!("--interpreter suffix must not contain NUL bytes: {suffix:?}");
    }
    if suffix.contains('/') || suffix.contains('\\') || suffix.contains("..") || suffix == "." {
        bail!("--interpreter suffix must not contain path separators or traversal: {suffix:?}");
    }
    if suffix == PROGRAM_SUFFIX {
        bail!("cannot override the built-in {PROGRAM_SUFFIX} suffix with --interpreter");
    }
    Ok(())
}

fn match_interpreter<'a>(name: &str, interpreters: &'a [Interpreter]) -> Option<&'a Interpreter> {
    interpreters
        .iter()
        .filter(|interp| name.ends_with(&interp.suffix))
        .max_by_key(|interp| interp.suffix.len())
}

fn resolve_scope_for_run(options: &Options) -> Result<Option<String>> {
    match options.scope {
        Some(Scope::Always) => Ok(None),
        Some(scope @ (Scope::Once | Scope::Boot | Scope::Instance)) => {
            if options.once.is_none() {
                bail!("--scope {} requires --once STATE_DIR", scope.label());
            }
            resolve_scope_prefix(scope)
        }
        None => Ok(None),
    }
}

fn resolve_scope_prefix(scope: Scope) -> Result<Option<String>> {
    match scope {
        Scope::Once | Scope::Always => Ok(None),
        Scope::Boot => Ok(Some(format!("boot:{}:", resolve_boot_id()?))),
        Scope::Instance => Ok(Some(format!("instance:{}:", resolve_instance_id()?))),
    }
}

fn state_key(scope_prefix: Option<&str>, name: &str) -> String {
    match scope_prefix {
        Some(prefix) => format!("{prefix}{name}"),
        None => name.to_owned(),
    }
}

fn read_token_env(var: &str) -> Result<Option<String>> {
    let Some(raw) = std::env::var_os(var) else {
        return Ok(None);
    };
    let text = raw
        .into_string()
        .map_err(|_| anyhow::anyhow!("{var} is not valid UTF-8"))?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.contains(['\0', '\n', '\r']) {
        bail!("{var} must not contain control newlines or NUL bytes");
    }
    Ok(Some(trimmed.to_owned()))
}

fn read_token_file(path: &Path) -> Result<Option<String>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
            ) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.contains(['\0', '\n', '\r']) {
        bail!("{} contains unexpected control characters", path.display());
    }
    Ok(Some(trimmed.to_owned()))
}

fn resolve_boot_id() -> Result<String> {
    if let Some(token) = read_token_env(BOOT_ID_ENV)? {
        return Ok(token);
    }
    if let Some(token) = read_token_file(Path::new(BOOT_ID_PATH))? {
        return Ok(token);
    }
    bail!(
        "--scope boot could not determine a boot id (set {BOOT_ID_ENV} or ensure {BOOT_ID_PATH} is readable)"
    );
}

fn resolve_instance_id() -> Result<String> {
    if let Some(token) = read_token_env(INSTANCE_ID_ENV)? {
        return Ok(token);
    }
    for path in INSTANCE_ID_PATHS {
        if let Some(token) = read_token_file(Path::new(path))? {
            return Ok(token);
        }
    }
    bail!(
        "--scope instance could not determine an instance id (set {INSTANCE_ID_ENV} or ensure one of {} is readable)",
        INSTANCE_ID_PATHS.join(", ")
    );
}

enum LockProbe {
    /// The lock file does not exist.
    Absent,
    /// The lock file exists and an OS advisory lock is currently held on it.
    OsLocked,
    /// The lock file exists and an OS advisory lock is not held (or cannot be probed
    /// due to permissions).
    PresentUnlocked,
}

fn open_for_lock_probe(path: &Path) -> io::Result<File> {
    let mut rw = OpenOptions::new();
    rw.read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        rw.custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    match rw.open(path) {
        Ok(file) => Ok(file),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            let mut ro = OpenOptions::new();
            ro.read(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                ro.custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC);
            }
            ro.open(path)
        }
        Err(error) => Err(error),
    }
}

fn probe_lock(path: &Path) -> Result<LockProbe> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(LockProbe::Absent),
        Err(error) => return Err(error).with_context(|| format!("inspecting {}", path.display())),
    };
    if metadata.is_dir() {
        bail!("lock path {} is a directory", path.display());
    }
    let file = match open_for_lock_probe(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(LockProbe::Absent),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            return Ok(LockProbe::PresentUnlocked);
        }
        Err(error) => return Err(error).with_context(|| format!("opening {}", path.display())),
    };
    match file.try_lock() {
        Ok(()) => {
            drop(file);
            Ok(LockProbe::PresentUnlocked)
        }
        Err(TryLockError::WouldBlock) => Ok(LockProbe::OsLocked),
        Err(TryLockError::Error(error)) if error.kind() == io::ErrorKind::PermissionDenied => {
            Ok(LockProbe::PresentUnlocked)
        }
        Err(TryLockError::Error(error)) => {
            Err(error).with_context(|| format!("probing lock {}", path.display()))
        }
    }
}

/// Wait until `spec.path` is free. Supports both presence-based lock files (like
/// pacman's `db.lck`) and OS advisory lock files (`flock` / `File::lock`). Returns
/// `Ok(None)` when free or `Ok(Some(elapsed))` on timeout.
fn wait_for_lock(spec: &LockWaitSpec) -> Result<Option<Duration>> {
    let started = Instant::now();
    let deadline = started.checked_add(spec.timeout);
    let mut observed_os_lock = false;
    loop {
        match probe_lock(&spec.path)? {
            LockProbe::Absent => return Ok(None),
            LockProbe::PresentUnlocked if observed_os_lock => return Ok(None),
            LockProbe::OsLocked => {
                observed_os_lock = true;
            }
            LockProbe::PresentUnlocked => {}
        }
        let now = Instant::now();
        if let Some(deadline) = deadline {
            if now >= deadline {
                return Ok(Some(now.saturating_duration_since(started)));
            }
            let remaining = deadline.saturating_duration_since(now);
            std::thread::sleep(remaining.min(LOCK_POLL_INTERVAL));
        } else {
            std::thread::sleep(LOCK_POLL_INTERVAL);
        }
    }
}

/// Programs directly inside `directory`, in lexical byte order. Subdirectories and
/// hidden files are not run, like `run-parts`.
#[allow(dead_code)]
pub fn list_programs(directory: &Path) -> Result<Vec<(String, PathBuf)>> {
    Ok(list_entries(directory, &[])?
        .into_iter()
        .map(|entry| (entry.name, entry.path))
        .collect())
}

fn list_entries(directory: &Path, interpreters: &[Interpreter]) -> Result<Vec<PartFile>> {
    if !directory.is_dir() {
        bail!("{} is not a directory", directory.display());
    }
    let mut entries = Vec::new();
    for entry in
        fs::read_dir(directory).with_context(|| format!("reading {}", directory.display()))?
    {
        let path = entry?.path();
        let Some(name) = path
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned)
        else {
            bail!("program name is not UTF-8: {}", path.display());
        };
        if name.starts_with('.') || !path.is_file() {
            continue;
        }
        if name.ends_with(PROGRAM_SUFFIX) {
            entries.push(PartFile {
                name,
                path,
                interpreter: None,
            });
        } else if let Some(interpreter) = match_interpreter(&name, interpreters) {
            entries.push(PartFile {
                name,
                path,
                interpreter: Some(interpreter.clone()),
            });
        }
    }
    entries.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(entries)
}

fn build_program_command(executable: &Path, path: &Path, options: &Options) -> Command {
    let mut command = Command::new(executable);
    command.arg(path);
    if let Some(manifest_dir) = &options.manifest_dir {
        command.arg("--manifest-dir").arg(manifest_dir);
    }
    options.policy.forward(&mut command);
    command
}

fn build_foreign_command(
    interpreter: &Interpreter,
    path: &Path,
    directory: &Path,
    name: &str,
    scope: Scope,
) -> Command {
    let mut command = Command::new(&interpreter.argv[0]);
    command.args(&interpreter.argv[1..]);
    command.arg(path);
    command.env("EXECUTE_RUN_PARTS_DIR", directory);
    command.env("EXECUTE_RUN_PARTS_NAME", name);
    command.env("EXECUTE_RUN_PARTS_PATH", path);
    command.env("EXECUTE_RUN_PARTS_SCOPE", scope.label());
    command
}

fn build_post_run_command(
    executable: &Path,
    hook: &str,
    options: &Options,
    summary: &BatchSummary<'_>,
) -> Command {
    let hook_path = Path::new(hook);
    let mut command = if hook_path.extension().and_then(|ext| ext.to_str()) == Some("program")
        && hook_path.is_file()
    {
        let mut cmd = Command::new(executable);
        cmd.arg(hook_path);
        if let Some(manifest_dir) = &options.manifest_dir {
            cmd.arg("--manifest-dir").arg(manifest_dir);
        }
        options.policy.forward(&mut cmd);
        cmd
    } else {
        Command::new(hook)
    };
    let counts = SummaryCounts::from_entries(summary.entries);
    let first_failed = summary
        .entries
        .iter()
        .find(|entry| matches!(entry.status, Status::Failed(_)))
        .map(|entry| entry.name.as_str())
        .unwrap_or("");
    command.env("EXECUTE_RUN_PARTS_DIR", summary.directory);
    command.env(
        "EXECUTE_RUN_PARTS_STATUS",
        if summary.failed { "failed" } else { "ok" },
    );
    command.env(
        "EXECUTE_RUN_PARTS_EXIT",
        if summary.failed { "1" } else { "0" },
    );
    command.env("EXECUTE_RUN_PARTS_SCOPE", summary.scope.label());
    command.env("EXECUTE_RUN_PARTS_TOTAL", summary.entries.len().to_string());
    command.env("EXECUTE_RUN_PARTS_RAN", counts.ran.to_string());
    command.env("EXECUTE_RUN_PARTS_SKIPPED", counts.skipped.to_string());
    command.env("EXECUTE_RUN_PARTS_CHANGED", counts.changed.to_string());
    command.env("EXECUTE_RUN_PARTS_FAILED", counts.failed.to_string());
    command.env("EXECUTE_RUN_PARTS_NOT_RUN", counts.not_run.to_string());
    command.env("EXECUTE_RUN_PARTS_FIRST_FAILED", first_failed);
    command.env(
        "EXECUTE_RUN_PARTS_SUMMARY_JSON",
        counts.to_json().to_string(),
    );
    command
}

fn run_program(executable: &Path, path: &Path, options: &Options, name: &str) -> Result<Status> {
    let command = build_program_command(executable, path, options);
    run_command(command, name, options.json)
}

fn run_foreign(
    interpreter: &Interpreter,
    path: &Path,
    directory: &Path,
    name: &str,
    scope: Scope,
    json: bool,
) -> Result<Status> {
    let command = build_foreign_command(interpreter, path, directory, name, scope);
    run_command(command, name, json)
}

fn run_command(mut command: Command, name: &str, json: bool) -> Result<Status> {
    let program = command.get_program().to_owned();
    // Output is copied through as it is written, so a long command shows progress and
    // holds no more than one chunk per stream in memory. In JSON mode stdout goes to
    // standard error so that standard output carries only the report.
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("starting {} for {name}", Path::new(&program).display()))?;
    let child_stdout = child
        .stdout
        .take()
        .context("capturing the program's standard output")?;
    let child_stderr = child
        .stderr
        .take()
        .context("capturing the program's standard error")?;
    let (stdout_result, stderr_result, status) = std::thread::scope(|scope| {
        let stdout_copy = scope.spawn(move || {
            if json {
                forward(child_stdout, &mut io::stderr().lock())
            } else {
                forward(child_stdout, &mut io::stdout().lock())
            }
        });
        let stderr_copy = scope.spawn(move || forward(child_stderr, &mut io::stderr().lock()));
        let status = child.wait();
        (stdout_copy.join(), stderr_copy.join(), status)
    });
    let status = status.with_context(|| format!("waiting for {name}"))?;
    stdout_result.map_err(|_| anyhow::anyhow!("copying the output of {name} panicked"))??;
    stderr_result.map_err(|_| anyhow::anyhow!("copying the output of {name} panicked"))??;
    if status.success() {
        Ok(Status::Ran)
    } else {
        Ok(Status::Failed(status.code()))
    }
}

/// Copy `from` to `to` as the bytes arrive, flushing after each chunk. If a write fails,
/// the rest of the stream is still read and discarded so the child never blocks on a full
/// pipe, and the first write error is returned.
fn forward(mut from: impl Read, to: &mut impl Write) -> io::Result<()> {
    let mut buffer = [0u8; 8192];
    let mut failure: Option<io::Error> = None;
    loop {
        let count = match from.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                if failure.is_none() {
                    failure = Some(error);
                }
                break;
            }
        };
        if failure.is_none() {
            if let Err(error) = to.write_all(&buffer[..count]).and_then(|()| to.flush()) {
                failure = Some(error);
            }
        }
    }
    failure.map_or(Ok(()), Err)
}

fn describe(status: &Status) -> String {
    match status {
        Status::Ran => "ran".to_owned(),
        Status::Skipped => "skipped (already completed)".to_owned(),
        Status::Changed => "changed since it completed; not run again".to_owned(),
        Status::Failed(Some(code)) => format!("failed (exit {code})"),
        Status::Failed(None) => "failed (killed by a signal)".to_owned(),
        Status::NotRun => "not run (an earlier program failed)".to_owned(),
    }
}

pub fn sha256_hex(content: &[u8]) -> String {
    Sha256::digest(content)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn load_state(path: &Path) -> Result<BTreeMap<String, String>> {
    if !path.exists() {
        return Ok(BTreeMap::new());
    }
    let text = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}

/// An exclusive lock on `STATE_DIR/state.lock`, held until dropped. It blocks while
/// another `--once` invocation holds it.
struct StateLock {
    _file: File,
}

impl StateLock {
    fn acquire(state_dir: &Path) -> Result<Self> {
        fs::create_dir_all(state_dir)
            .with_context(|| format!("creating {}", state_dir.display()))?;
        let path = state_dir.join(LOCK_FILE);
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("opening {}", path.display()))?;
        file.lock()
            .with_context(|| format!("locking {}", path.display()))?;
        Ok(Self { _file: file })
    }
}

/// Record a completed entry in the state file. The caller holds the `StateLock`; the
/// file is re-read first so records that another run wrote meanwhile are kept.
fn record_completion(state_path: &Path, key: &str, hash: &str) -> Result<()> {
    let mut state = load_state(state_path)?;
    state.insert(key.to_owned(), hash.to_owned());
    save_state(state_path, &state)
}

/// Write the state through a temporary file and a rename, so an interrupted write
/// cannot leave a truncated record behind.
fn save_state(path: &Path, state: &BTreeMap<String, String>) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    let temporary = path.with_extension("json.tmp");
    fs::write(&temporary, serde_json::to_string_pretty(state)?)
        .with_context(|| format!("writing {}", temporary.display()))?;
    fs::rename(&temporary, path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

fn json_report(
    directory: &Path,
    explicit_scope: Option<Scope>,
    include_foreign: bool,
    entries: &[Entry],
) -> Value {
    let counts = SummaryCounts::from_entries(entries);
    let results: Vec<Value> = entries
        .iter()
        .map(|entry| {
            let mut item = json!({
                "name": entry.name,
                "status": entry.status.label(),
                "hash": entry.hash,
                "exit": match entry.status {
                    Status::Failed(code) => json!(code),
                    _ => Value::Null,
                },
            });
            if include_foreign {
                item["foreign"] = json!(entry.foreign);
            }
            item
        })
        .collect();
    let mut report = json!({
        "protocol": "execute.run-parts/1",
        "directory": directory.display().to_string(),
        "summary": counts.to_json(),
        "results": results,
    });
    if let Some(scope) = explicit_scope {
        report["scope"] = json!(scope.label());
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn programs_are_listed_in_lexical_order_and_hidden_files_are_skipped() {
        let directory = tempfile::tempdir().unwrap();
        for name in [
            "20-second.program",
            "10-first.program",
            ".hidden.program",
            "notes.txt",
        ] {
            fs::write(directory.path().join(name), "").unwrap();
        }
        fs::create_dir(directory.path().join("30-dir.program")).unwrap();
        let names: Vec<String> = list_programs(directory.path())
            .unwrap()
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(names, vec!["10-first.program", "20-second.program"]);
    }

    #[test]
    fn state_round_trips_and_hashes_are_sha256() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("nested/state.json");
        let mut state = BTreeMap::new();
        state.insert("a.program".to_owned(), sha256_hex(b"abc"));
        save_state(&path, &state).unwrap();
        assert_eq!(load_state(&path).unwrap(), state);
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn options_require_one_directory_and_known_flags() {
        assert!(parse(&["a".into(), "b".into()]).is_err());
        assert!(parse(&["--bogus".into()]).is_err());
        let options = parse(&[
            "dir".into(),
            "--once".into(),
            "st".into(),
            "--continue".into(),
        ])
        .unwrap();
        assert!(options.continue_after_failure);
        assert_eq!(options.once, Some(PathBuf::from("st")));
    }

    #[test]
    fn parse_lock_wait_handles_default_explicit_and_windows_paths() {
        assert_eq!(
            parse_lock_wait("/var/lib/pacman/db.lck").unwrap(),
            LockWaitSpec {
                path: PathBuf::from("/var/lib/pacman/db.lck"),
                timeout: Duration::from_secs(DEFAULT_LOCK_WAIT_SECS),
            }
        );
        assert_eq!(
            parse_lock_wait("/var/lib/pacman/db.lck:0").unwrap(),
            LockWaitSpec {
                path: PathBuf::from("/var/lib/pacman/db.lck"),
                timeout: Duration::from_secs(0),
            }
        );
        assert_eq!(
            parse_lock_wait(r"C:\tmp\db.lck").unwrap(),
            LockWaitSpec {
                path: PathBuf::from(r"C:\tmp\db.lck"),
                timeout: Duration::from_secs(DEFAULT_LOCK_WAIT_SECS),
            }
        );
        assert_eq!(
            parse_lock_wait(r"C:\tmp\db.lck:12").unwrap(),
            LockWaitSpec {
                path: PathBuf::from(r"C:\tmp\db.lck"),
                timeout: Duration::from_secs(12),
            }
        );
        for bad in ["", "--json", ":5", "db.lck:", "db.lck:-1", "db.lck:abc"] {
            assert!(parse_lock_wait(bad).is_err(), "expected error for {bad:?}");
        }
    }

    #[test]
    fn parse_interpreter_validates_suffix_and_argv() {
        let parsed = parse_interpreter(".sh=/bin/bash,-euo,pipefail").unwrap();
        assert_eq!(parsed.suffix, ".sh");
        assert_eq!(parsed.argv, vec!["/bin/bash", "-euo", "pipefail"]);

        let win = parse_interpreter(r".py=C:\Program Files\Python\python.exe,-u").unwrap();
        assert_eq!(win.argv, vec![r"C:\Program Files\Python\python.exe", "-u"]);

        for bad in [
            "",
            ".sh",
            "=/bin/sh",
            "../sh=/bin/sh",
            "a/b=/bin/sh",
            r"a\b=/bin/sh",
            "..=/bin/sh",
            ".=/bin/sh",
            ".a..b=/bin/sh",
            " .sh=/bin/sh",
            ".program=/bin/sh",
            ".sh=",
            ".sh=/bin/sh,",
            ".sh=,/bin/sh",
        ] {
            assert!(
                parse_interpreter(bad).is_err(),
                "expected error for {bad:?}"
            );
        }
    }

    #[test]
    fn match_interpreter_prefers_longest_suffix() {
        let interpreters = vec![
            parse_interpreter(".sh=/bin/sh").unwrap(),
            parse_interpreter(".test.sh=/bin/bash,-e").unwrap(),
        ];
        assert_eq!(
            match_interpreter("01.test.sh", &interpreters)
                .unwrap()
                .suffix,
            ".test.sh"
        );
        assert_eq!(
            match_interpreter("02.sh", &interpreters).unwrap().suffix,
            ".sh"
        );
        assert!(match_interpreter("03.txt", &interpreters).is_none());
    }

    #[test]
    fn scope_parsing_and_state_keys() {
        assert_eq!(Scope::parse("once").unwrap(), Scope::Once);
        assert_eq!(Scope::parse("boot").unwrap(), Scope::Boot);
        assert_eq!(Scope::parse("always").unwrap(), Scope::Always);
        assert_eq!(Scope::parse("instance").unwrap(), Scope::Instance);
        assert!(Scope::parse("never").is_err());

        assert_eq!(state_key(None, "01.program"), "01.program");
        assert_eq!(
            state_key(Some("boot:abc:"), "01.program"),
            "boot:abc:01.program"
        );
        assert_eq!(
            state_key(Some("instance:i-1:"), "01.sh"),
            "instance:i-1:01.sh"
        );
    }

    #[test]
    fn state_lock_blocks_a_second_holder_until_the_first_is_dropped() {
        let directory = tempfile::tempdir().unwrap();
        let state_dir = directory.path().join("state");
        let holder = StateLock::acquire(&state_dir).unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        let waiter_dir = state_dir.clone();
        let waiter = std::thread::spawn(move || {
            let _lock = StateLock::acquire(&waiter_dir).unwrap();
            sender.send(()).unwrap();
        });
        assert!(
            receiver
                .recv_timeout(std::time::Duration::from_millis(300))
                .is_err(),
            "a second lock was granted while the first was still held"
        );
        drop(holder);
        receiver
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the waiting lock was never granted");
        waiter.join().unwrap();
    }

    #[test]
    fn a_completion_is_recorded_on_top_of_what_another_run_wrote() {
        let directory = tempfile::tempdir().unwrap();
        let state_path = directory.path().join(STATE_FILE);
        // This run loaded an empty state; another run then recorded "a" before the save.
        let mut other_run = BTreeMap::new();
        other_run.insert("a.program".to_owned(), sha256_hex(b"a"));
        save_state(&state_path, &other_run).unwrap();
        record_completion(&state_path, "b.program", &sha256_hex(b"b")).unwrap();
        let state = load_state(&state_path).unwrap();
        assert_eq!(state.get("a.program"), Some(&sha256_hex(b"a")));
        assert_eq!(state.get("b.program"), Some(&sha256_hex(b"b")));
    }

    /// Writer that records everything written so far in a shared buffer.
    struct Recorder(std::rc::Rc<std::cell::RefCell<Vec<u8>>>);

    impl Write for Recorder {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Reader that yields one chunk per call and notes how much output had already
    /// reached the writer when each read happened.
    struct Chunks {
        pending: std::collections::VecDeque<Vec<u8>>,
        written: std::rc::Rc<std::cell::RefCell<Vec<u8>>>,
        written_at_each_read: Vec<usize>,
    }

    impl Read for Chunks {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.written_at_each_read.push(self.written.borrow().len());
            match self.pending.pop_front() {
                Some(chunk) => {
                    buffer[..chunk.len()].copy_from_slice(&chunk);
                    Ok(chunk.len())
                }
                None => Ok(0),
            }
        }
    }

    #[test]
    fn program_output_is_forwarded_as_it_arrives() {
        let written = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut reader = Chunks {
            pending: vec![b"first\n".to_vec(), b"second\n".to_vec()].into(),
            written: written.clone(),
            written_at_each_read: Vec::new(),
        };
        let mut writer = Recorder(written.clone());
        forward(&mut reader, &mut writer).unwrap();
        assert_eq!(written.borrow().as_slice(), b"first\nsecond\n");
        // Each chunk reached the writer before the next read, so nothing waited for exit.
        assert_eq!(reader.written_at_each_read, vec![0, 6, 13]);
    }

    #[test]
    fn a_failed_write_still_drains_the_program_and_is_reported() {
        struct Broken;
        impl Write for Broken {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed"))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let written = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut reader = Chunks {
            pending: vec![b"a".to_vec(), b"b".to_vec(), b"c".to_vec()].into(),
            written,
            written_at_each_read: Vec::new(),
        };
        let error = forward(&mut reader, &mut Broken).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        assert!(reader.pending.is_empty(), "the program was not drained");
    }

    #[test]
    fn policy_and_execution_mode_are_parsed_and_forwarded_to_children() {
        let dir = tempfile::tempdir().unwrap();
        let cap = dir.path().join("cap.json");
        let flow = dir.path().join("flow.json");
        fs::write(&cap, r#"{"version":1,"applets":{}}"#).unwrap();
        fs::write(&flow, r#"{"version":1}"#).unwrap();
        let args = vec![
            dir.path().to_string_lossy().into_owned(),
            "--execution-mode".into(),
            "untrusted".into(),
            "--capability-policy".into(),
            cap.to_string_lossy().into_owned(),
            "--data-flow-policy".into(),
            flow.to_string_lossy().into_owned(),
        ];
        let options = parse(&args).unwrap();
        assert_eq!(
            options.policy.mode,
            Some(flow::capabilities::ExecutionMode::Untrusted)
        );
        let program = dir.path().join("01-task.program");
        let command = build_program_command(Path::new("/usr/bin/execute"), &program, &options);
        let forwarded: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let canonical_cap = fs::canonicalize(&cap)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let canonical_flow = fs::canonicalize(&flow)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            forwarded,
            vec![
                program.to_string_lossy().into_owned(),
                "--capability-policy".into(),
                canonical_cap,
                "--data-flow-policy".into(),
                canonical_flow,
                "--execution-mode".into(),
                "untrusted".into(),
            ]
        );
    }

    #[test]
    fn untrusted_mode_without_policy_and_invalid_flags_fail_closed() {
        let options = parse(&[
            "parts".into(),
            "--execution-mode".into(),
            "untrusted".into(),
        ])
        .unwrap();
        let err = options.policy.load().unwrap_err();
        assert!(err
            .to_string()
            .contains("untrusted execution requires a capability policy"));
        assert!(parse(&["parts".into(), "--execution-mode".into(), "sandbox".into()]).is_err());
        assert!(parse(&["parts".into(), "--allow".into(), "filesystem.read".into()]).is_err());
    }
}
