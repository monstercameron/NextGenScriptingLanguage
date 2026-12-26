//! Process handoff (`hand over to`) and detached launch (`launch detached`).
//!
//! Both take the `Command` that the capability command builder produces for the
//! native program, so the environment is cleared and rebuilt from the grant and
//! any required OS sandbox wraps the process exactly as for other native commands.
//!
//! A hand-over replaces the script with one program. On Unix this is `execve`
//! after flushing our output; the process keeps its pid and exit status. Windows
//! has no in-place replacement, so the child runs in a job object with
//! `KILL_ON_JOB_CLOSE` and inherited stdio, is waited on together with the
//! run's cancellation flag and workflow deadline, and its exit code becomes
//! the script's exit code.
//!
//! A detached launch starts a program that the script does not own. The child
//! gets its own session on Unix and its own hidden console (`CREATE_NO_WINDOW`,
//! never the parent's) on Windows, and is never assigned to a job object, so
//! cancellation and exit of this script do not reach it.

use crate::ast::{Connection, Program, Step, StepKind, Value};
use anyhow::{bail, Context, Result};
use std::fs::File;
use std::io::Write;
use std::process::{Command, Stdio};

/// Detached launches allowed in one run. Each one is an owned child until it exits,
/// so the cap bounds the waiter threads and process-table entries a loop can create.
pub(crate) const MAX_DETACHED_LAUNCHES: usize = 64;

/// The process-level request a marker step left for the next native command.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ProcessRequest {
    HandOver,
    /// Detached launch with the optional output target, resolved like a redirect.
    Detach(Option<Value>),
}

/// Static rules for process handoff, checked before the program has any effect.
/// The parser already limits each marker to one fresh native command; this adds
/// the mode and placement rules that need the whole program.
pub(crate) fn validate(program: &Program, checkpointed: bool) -> Result<()> {
    // Under Actions hardening the handed-over program inherits the terminal and
    // writes to the job log after `exec`, bypassing sanitization. Fail closed
    // before any step runs: the program must `run` the command instead. The
    // handover contract itself is unchanged without hardening.
    if crate::github_actions::enabled() {
        if let Some(step) = program
            .steps
            .iter()
            .find(|step| matches!(step.kind, StepKind::HandOver))
        {
            bail!(
                "line {}: `hand over to` is refused while GitHub Actions hardening is enabled (GITHUB_ACTIONS=true): the handed-over program inherits the terminal and its output cannot be sanitized; run the command instead",
                step.line
            );
        }
    }
    // Temporary scopes hold ephemeral paths that are removed on exit and cannot be
    // replayed across resume, so they are refused under --checkpoint with an
    // actionable diagnostic, as hand-over and detached launch are.
    if checkpointed {
        if let Some(step) = program
            .steps
            .iter()
            .find(|step| matches!(step.kind, StepKind::TempScope { .. }))
        {
            bail!(
                "line {}: temporary scopes are not supported under --checkpoint: temporary paths are ephemeral and removed when a run exits, so a checkpoint cannot replay or preserve them across resume; use an explicit path in the working directory and clean it up in `on exit`, or run without --checkpoint",
                step.line
            );
        }
    }
    for (index, step) in program.steps.iter().enumerate() {
        let verb = match step.kind {
            StepKind::HandOver => "hand over to",
            StepKind::LaunchDetached { .. } => "launch detached",
            _ => continue,
        };
        if checkpointed {
            match step.kind {
                StepKind::HandOver => bail!(
                    "line {}: `hand over to` is not supported under --checkpoint: it replaces the current process via exec, ending the interpreter before the journal can record completion or resume; `run` the command normally so its completion is journaled, or run without --checkpoint",
                    step.line
                ),
                StepKind::LaunchDetached { .. } => bail!(
                    "line {}: `launch detached` is not supported under --checkpoint: it starts an unowned process outside this run's session and active-process tracking, so a checkpoint cannot wait for, verify, or resume it; use a bounded background job awaited or cancelled in the same statement, `run` the command directly, or run without --checkpoint",
                    step.line
                ),
                _ => unreachable!("filtered above"),
            }
        }
        if program.trigger.is_some() {
            bail!(
                "line {}: `{verb}` is not supported in triggered, service, or listener programs",
                step.line
            );
        }
        match step.kind {
            // The command replaces the script, so nothing may follow it.
            StepKind::HandOver => {
                if index + 2 != program.steps.len() {
                    bail!(
                        "line {}: `hand over to` must be the last statement of the program; use `launch detached` to start a program and continue",
                        step.line
                    );
                }
            }
            // A detached command produces no pipeline data, so none may feed from it.
            _ => {
                if let Some(Step {
                    kind: StepKind::Invoke { connection, .. },
                    ..
                }) = program.steps.get(index + 2)
                {
                    if *connection != Connection::Start {
                        bail!(
                            "line {}: `launch detached` cannot feed a pipeline; the detached command produces no output",
                            step.line
                        );
                    }
                }
            }
        }
    }
    Ok(())
}

/// Flush what this process has already written, so the handed-over program
/// starts after our earlier output and nothing is lost in a buffer.
fn flush_output() -> Result<()> {
    std::io::stdout()
        .flush()
        .context("flushing stdout before handing over")?;
    std::io::stderr()
        .flush()
        .context("flushing stderr before handing over")
}

/// Stdio for a detached child: its stdout and stderr share the opened output
/// file, or go to null when there is none. The caller opened the file through the
/// redirect checks, so this only hands it to the child.
fn detached_stdio(output: Option<File>) -> Result<(Stdio, Stdio, Stdio)> {
    let Some(file) = output else {
        return Ok((Stdio::null(), Stdio::null(), Stdio::null()));
    };
    let stderr = file.try_clone().context("duplicating detached output")?;
    Ok((Stdio::null(), Stdio::from(file), Stdio::from(stderr)))
}

/// Refuse hand-over and detached launch anywhere in a program that runs live, where a
/// process cannot take over or outlive the live session. Checks the whole program,
/// including statements before a live cursor, so an edit cannot hide a marker there.
#[cfg(feature = "live")]
pub(crate) fn reject_in_live(program: &Program) -> Result<()> {
    if let Some(step) = program.steps.iter().find(|step| {
        matches!(
            step.kind,
            StepKind::HandOver | StepKind::LaunchDetached { .. } | StepKind::TempScope { .. }
        )
    }) {
        bail!(
            "line {}: live programs do not support hand over, detached launch, or temporary scopes",
            step.line
        );
    }
    Ok(())
}

/// Hand the script over to `command`. On Unix this returns only if `execve` fails.
/// On Windows it returns the child's exit code once the child has finished.
#[cfg(unix)]
pub(crate) fn hand_over(mut command: Command) -> Result<i32> {
    use std::os::unix::process::CommandExt;
    flush_output()?;
    // Signal dispositions and the mask survive exec; the replacement program
    // must start with the default mask and no inherited blocked signals.
    // SAFETY: the closure only calls async-signal-safe libc functions.
    unsafe {
        command.pre_exec(|| {
            let mut empty: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut empty);
            if libc::sigprocmask(libc::SIG_SETMASK, &empty, std::ptr::null_mut()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    // std opens every descriptor it creates with O_CLOEXEC, so the checkpoint
    // lock and other runtime files do not survive into the new program.
    let error = command.exec();
    Err(error).context("handing over to the native program")
}

/// The cancellation and deadline check for a Windows hand-over wait. The
/// deadline error carries the timeout marker so the run records it as a
/// timeout, and the cancellation error carries the cancelled kind so the run
/// reports it as a cancellation rather than a plain failure.
#[cfg(windows)]
fn check_handoff_budget(signals: &super::Signals) -> Result<()> {
    if signals
        .deadline
        .is_some_and(|deadline| std::time::Instant::now() >= deadline)
    {
        return Err(anyhow::anyhow!(
            "execution deadline exceeded; external effects may be incomplete"
        )
        .context(super::CommandTimedOut));
    }
    if signals.is_cancelled() {
        return Err(super::execution_result::ExecutionFailure::new(
            super::execution_result::ExecutionResult::runtime_failure(
                super::execution_result::ExecutionKind::Cancelled,
                "workflow cancelled by signal",
                super::execution_result::EffectCertainty::Uncertain,
            ),
        )
        .into());
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) fn hand_over(mut command: Command, signals: &super::Signals) -> Result<i32> {
    flush_output()?;
    // Refuse before spawning when the run is already over budget, instead of
    // starting a child that the wait loop would immediately have to kill.
    check_handoff_budget(signals)?;
    // The child joins a job that dies with this process: if the interpreter
    // is killed, the job handle closes and `KILL_ON_JOB_CLOSE` ends the child
    // instead of leaving it behind as an orphan. `Job::spawn` starts the
    // child suspended so no instruction runs before it belongs to the job.
    let (mut child, job) = crate::platform::windows::Job::spawn(&mut command)
        .context("starting the native program")?;
    let result = (|| -> Result<i32> {
        loop {
            check_handoff_budget(signals)?;
            if let Some(status) = child.try_wait().context("waiting for the native program")? {
                // Windows has no signal-terminated status; a missing code is reported as failure.
                return Ok(status.code().unwrap_or(1));
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    })();
    // Ending the job kills a still-running child on cancellation or deadline;
    // when the child already exited this is skipped. Waiting reaps the child
    // so a cancelled hand-over never leaves a zombie behind.
    if result.is_err() {
        job.terminate();
        let _ = child.wait();
    }
    result
}

/// Start `command` without waiting for it. Returns the child's process id.
#[cfg(unix)]
pub(crate) fn launch_detached(mut command: Command, output: Option<File>) -> Result<u32> {
    use std::os::unix::process::CommandExt;
    flush_output()?;
    let (stdin, stdout, stderr) = detached_stdio(output)?;
    command.stdin(stdin).stdout(stdout).stderr(stderr);
    // SAFETY: setsid is async-signal-safe. A new session means the child has no
    // controlling terminal and is not in this process's group, so a terminal
    // signal aimed at us does not reach it.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command
        .spawn()
        .context("launching the native program detached")?;
    let pid = child.id();
    // A waiter thread owns the child and reaps it when it exits, so finished detached
    // programs do not linger as zombies. The waiter never signals or cancels the child:
    // the script's exit does not reach it, and a waiter outliving the script just
    // reaps the child when it finishes.
    std::thread::Builder::new()
        .name("detached-child-reaper".into())
        .spawn(move || {
            let _ = child.wait();
        })
        .context("starting the detached child waiter")?;
    Ok(pid)
}

#[cfg(windows)]
pub(crate) fn launch_detached(mut command: Command, output: Option<File>) -> Result<u32> {
    use std::os::windows::process::CommandExt;
    // `CREATE_NO_WINDOW` (not `DETACHED_PROCESS`): a detached child has no
    // console of its own, and console-subsystem runtimes such as the Windows
    // PowerShell console host then cannot deliver stdout/stderr to the
    // redirected output file. A hidden console keeps the child off the
    // parent's console (with `CREATE_NEW_PROCESS_GROUP` for Ctrl-C isolation)
    // while leaving redirected stdio working. Ignored for non-console apps.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    flush_output()?;
    let base = CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP;
    // CREATE_BREAKAWAY_FROM_JOB escapes an outer job only when that job permits
    // breakaway (JOB_OBJECT_LIMIT_BREAKAWAY_OK). Where the job forbids it, spawn
    // refuses the flag and this retries without it, so the child stays in the outer
    // job and that job's close can end it. Output
    // files are reopened per attempt because a refused spawn may have consumed them.
    let mut spawn = |flags: u32| -> Result<std::process::Child> {
        let output = match &output {
            Some(file) => Some(file.try_clone().context("duplicating detached output")?),
            None => None,
        };
        let (stdin, stdout, stderr) = detached_stdio(output)?;
        command
            .stdin(stdin)
            .stdout(stdout)
            .stderr(stderr)
            .creation_flags(flags);
        Ok(command.spawn()?)
    };
    let child = match spawn(base | CREATE_BREAKAWAY_FROM_JOB) {
        Ok(child) => child,
        Err(_) => spawn(base).context("launching the native program detached")?,
    };
    Ok(child.id())
}

/// Longest unit name systemd accepts, counting the `.scope` suffix.
pub(crate) const MAX_UNIT_NAME_LEN: usize = 256;

/// Default slice for launched desktop applications.
pub(crate) const DEFAULT_APP_SLICE: &str = "app.slice";

/// Default unit glob pattern for `app.list`.
pub(crate) const DEFAULT_APP_LIST_PATTERN: &str = "app-*.scope";

/// Allow-listed systemd unit properties accepted for transient user scopes.
/// Properties that change identity, capabilities, filesystem root, or execute
/// arbitrary commands (`User`, `Group`, `ExecStart*`, `RootDirectory`,
/// `AmbientCapabilities`, etc.) are intentionally excluded so `--user` launches
/// with allow-listed properties never require privilege escalation.
pub(crate) const ALLOWED_UNIT_PROPERTIES: &[&str] = &[
    "CPUQuota",
    "CPUWeight",
    "CollectMode",
    "ExitType",
    "IOWeight",
    "KillMode",
    "ManagedOOMMemoryPressure",
    "ManagedOOMMemoryPressureLimit",
    "ManagedOOMSwap",
    "MemoryHigh",
    "MemoryMax",
    "MemorySwapMax",
    "OOMPolicy",
    "OOMScoreAdjust",
    "StandardError",
    "StandardOutput",
    "TasksMax",
    "TimeoutStopSec",
];

/// Output routing for a launched transient user scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AppOutputMode {
    Null,
    Journal,
}

impl AppOutputMode {
    pub(crate) fn parse(raw: &str) -> Result<Self> {
        match raw {
            "null" => Ok(Self::Null),
            "journal" => Ok(Self::Journal),
            _ => bail!("invalid app output mode `{raw}`: expected \"null\" or \"journal\""),
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Null => "null",
            Self::Journal => "journal",
        }
    }
}

/// Launch backend selection for transient user scopes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AppLaunchBackend {
    Auto,
    SystemdRun,
    Uwsm,
}

impl AppLaunchBackend {
    pub(crate) fn parse(raw: &str) -> Result<Self> {
        match raw {
            "auto" => Ok(Self::Auto),
            "systemd-run" => Ok(Self::SystemdRun),
            "uwsm" => Ok(Self::Uwsm),
            _ => bail!(
                "invalid app launch backend `{raw}`: expected \"auto\", \"systemd-run\", or \"uwsm\""
            ),
        }
    }
}

/// Validated specification for launching an application as a transient systemd
/// user unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AppLaunchSpec {
    pub(crate) unit: String,
    pub(crate) description: Option<String>,
    pub(crate) slice: String,
    pub(crate) scope: bool,
    pub(crate) quiet: bool,
    pub(crate) collect: bool,
    pub(crate) output: AppOutputMode,
    pub(crate) working_directory: Option<String>,
    pub(crate) environment: std::collections::BTreeMap<String, String>,
    pub(crate) properties: std::collections::BTreeMap<String, String>,
    pub(crate) argv: Vec<String>,
}

/// Captured result from executing an argv vector through a real or mocked runner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CommandOutput {
    pub(crate) status: i32,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

/// One parsed row from `systemctl --user list-units --plain --no-legend`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ListedUnit {
    pub(crate) unit: String,
    pub(crate) load: String,
    pub(crate) active: String,
    pub(crate) sub: String,
    pub(crate) description: String,
}

/// Validate a systemd unit name (`*.scope` optional; stem uses `[A-Za-z0-9:_-]+`).
pub(crate) fn validate_unit_name(unit: &str) -> Result<()> {
    let stem = unit.strip_suffix(".scope").unwrap_or(unit);
    let stem_ok = !stem.is_empty()
        && !stem.starts_with('-')
        && stem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'-'));
    if !stem_ok || unit.len() > MAX_UNIT_NAME_LEN {
        bail!(
            "invalid systemd unit name `{unit}`: use letters, digits, `:`, `_` and `-` \
             (optionally ending in `.scope`), at most {MAX_UNIT_NAME_LEN} characters"
        );
    }
    Ok(())
}

/// Validate a unit name and return it normalized with a trailing `.scope` suffix.
pub(crate) fn normalize_scope_unit(unit: &str) -> Result<String> {
    validate_unit_name(unit)?;
    let normalized = if unit.ends_with(".scope") {
        unit.to_owned()
    } else {
        format!("{unit}.scope")
    };
    if normalized.len() > MAX_UNIT_NAME_LEN {
        bail!(
            "invalid systemd unit name `{unit}`: normalized name exceeds {MAX_UNIT_NAME_LEN} characters"
        );
    }
    Ok(normalized)
}

/// Sanitize arbitrary text (executable basename, desktop id, or suffix) into a
/// safe lowercase systemd unit stem segment (`[a-z0-9_-]+`, capped to 64 bytes).
pub(crate) fn sanitize_unit_stem(raw: &str) -> Result<String> {
    const MAX_STEM_LEN: usize = 64;
    let mut out = String::new();
    let mut last_dash = false;
    for ch in raw.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() || lower == '_' {
            out.push(lower);
            last_dash = false;
        } else if !out.is_empty() && !last_dash {
            out.push('-');
            last_dash = true;
        }
        if out.len() >= MAX_STEM_LEN {
            break;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() || !out.bytes().any(|b| b.is_ascii_alphanumeric()) {
        bail!("cannot derive a valid systemd unit name from `{raw}`");
    }
    Ok(out)
}

/// Derive or validate a transient `.scope` unit name.
///
/// When `explicit` is supplied, it is validated and normalized to `*.scope`.
/// Otherwise the basename of `program` is sanitized as `app-<stem>.scope` (or
/// `app-<stem>-<suffix>.scope` when `suffix` is supplied).
pub(crate) fn derive_unit_name(
    explicit: Option<&str>,
    program: &str,
    suffix: Option<&str>,
) -> Result<String> {
    if let Some(name) = explicit {
        return normalize_scope_unit(name);
    }
    let basename = program
        .rsplit(['/', '\\'])
        .find(|part| !part.is_empty())
        .unwrap_or(program);
    let stem = sanitize_unit_stem(basename)?;
    let full = match suffix {
        Some(extra) if !extra.is_empty() => {
            let safe_extra = sanitize_unit_stem(extra)?;
            format!("app-{stem}-{safe_extra}.scope")
        }
        _ => format!("app-{stem}.scope"),
    };
    normalize_scope_unit(&full)
}

/// Validate a systemd slice name (must end in `.slice`, safe stem characters).
pub(crate) fn validate_slice_name(slice: &str) -> Result<()> {
    let Some(stem) = slice.strip_suffix(".slice") else {
        bail!("invalid systemd slice name `{slice}`: must end in `.slice`");
    };
    let stem_ok = !stem.is_empty()
        && !stem.starts_with('-')
        && !stem.contains("..")
        && stem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'-' | b'.'));
    if !stem_ok || slice.len() > MAX_UNIT_NAME_LEN {
        bail!(
            "invalid systemd slice name `{slice}`: use letters, digits, `:`, `_`, `-` \
             (ending in `.slice`), at most {MAX_UNIT_NAME_LEN} characters"
        );
    }
    Ok(())
}

/// Return true if `name` is in [`ALLOWED_UNIT_PROPERTIES`].
pub(crate) fn is_allowed_unit_property(name: &str) -> bool {
    ALLOWED_UNIT_PROPERTIES.contains(&name)
}

/// Validate a transient user-scope property key and value against the allow-list.
pub(crate) fn validate_unit_property(key: &str, value: &str) -> Result<()> {
    if !is_allowed_unit_property(key) {
        bail!(
            "disallowed systemd unit property `{key}`: only allow-listed user-scope properties are permitted"
        );
    }
    if value.is_empty() {
        bail!("systemd unit property `{key}` must not be empty");
    }
    if value.contains(['\0', '\r', '\n']) {
        bail!("systemd unit property `{key}` contains a control character");
    }
    if matches!(key, "StandardOutput" | "StandardError")
        && !matches!(value, "null" | "journal" | "inherit")
    {
        bail!(
            "invalid value `{value}` for systemd property `{key}`: expected \"null\", \"journal\", or \"inherit\""
        );
    }
    Ok(())
}

/// Validate an environment variable name for `--setenv=KEY=VALUE`.
pub(crate) fn validate_env_key(key: &str) -> Result<()> {
    let mut bytes = key.bytes();
    let Some(first) = bytes.next() else {
        bail!("environment variable name must not be empty");
    };
    if !(first.is_ascii_alphabetic() || first == b'_')
        || !bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        bail!("invalid environment variable name `{key}`");
    }
    Ok(())
}

/// Validate an environment variable value for `--setenv=KEY=VALUE`.
pub(crate) fn validate_env_value(key: &str, value: &str) -> Result<()> {
    if value.contains(['\0', '\r', '\n']) {
        bail!("environment variable `{key}` contains a control character");
    }
    Ok(())
}

/// Validate a working directory path passed to `--working-directory=...`.
pub(crate) fn validate_working_directory(dir: &str) -> Result<()> {
    if dir.is_empty() {
        bail!("working_directory must not be empty");
    }
    if !dir.starts_with('/') {
        bail!("working_directory `{dir}` must be an absolute path");
    }
    if dir.contains(['\0', '\r', '\n']) {
        bail!("working_directory contains a control character");
    }
    Ok(())
}

/// Validate a unit glob pattern passed to `systemctl --user list-units`.
pub(crate) fn validate_unit_pattern(pattern: &str) -> Result<()> {
    let ok = !pattern.is_empty()
        && !pattern.starts_with('-')
        && pattern.len() <= MAX_UNIT_NAME_LEN
        && pattern.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(b, b':' | b'_' | b'-' | b'.' | b'*' | b'?' | b'[' | b']')
        });
    if !ok {
        bail!("invalid unit pattern `{pattern}`");
    }
    Ok(())
}

fn validate_command_argv(argv: &[String]) -> Result<()> {
    match argv.first() {
        None => bail!("no command given for the systemd scope"),
        Some(program) if program.is_empty() => bail!("the systemd scope command is empty"),
        Some(_) => {}
    }
    if argv.iter().any(|arg| arg.contains('\0')) {
        bail!("a systemd scope argument contains a NUL byte");
    }
    Ok(())
}

/// Validate every field of an [`AppLaunchSpec`].
pub(crate) fn validate_app_launch_spec(spec: &AppLaunchSpec) -> Result<()> {
    validate_unit_name(&spec.unit)?;
    validate_slice_name(&spec.slice)?;
    if let Some(description) = &spec.description {
        if description.contains(['\0', '\r', '\n']) {
            bail!("the systemd scope description contains a control character");
        }
    }
    if let Some(dir) = &spec.working_directory {
        validate_working_directory(dir)?;
    }
    for (key, value) in &spec.properties {
        validate_unit_property(key, value)?;
    }
    for (key, value) in &spec.environment {
        validate_env_key(key)?;
        validate_env_value(key, value)?;
    }
    validate_command_argv(&spec.argv)?;
    Ok(())
}

/// Build the `uwsm-app -- <argv...>` wrapper argument vector.
pub(crate) fn uwsm_app_argv(argv: &[String]) -> Result<Vec<String>> {
    validate_command_argv(argv)?;
    let mut wrapped = vec!["uwsm-app".to_owned(), "--".to_owned()];
    wrapped.extend(argv.iter().cloned());
    Ok(wrapped)
}

/// Build the `systemd-run` argument vector that starts `argv` detached as a transient
/// user scope called `unit`. The arguments are kept apart from systemd-run's own
/// options by `--`, so a program argument that begins with a dash reaches the child
/// unchanged. Pure: it spawns nothing and is platform-neutral.
///
/// `unit` may carry a `.scope` suffix or omit it. Only letters, digits, `:`, `_`
/// and `-` are allowed in the stem, which avoids the names systemd refuses (empty
/// stems, dots, slashes, whitespace, control characters and over-long names).
#[allow(dead_code)] // Not wired into the launch path yet (issue #353).
pub(crate) fn systemd_run_scope_args(
    unit: &str,
    description: &str,
    argv: &[String],
) -> Result<Vec<String>> {
    validate_unit_name(unit)?;
    if description.contains('\0') {
        bail!("the systemd scope description contains a NUL byte");
    }
    validate_command_argv(argv)?;
    let mut args = vec![
        "--user".to_owned(),
        "--scope".to_owned(),
        format!("--unit={unit}"),
        format!("--description={description}"),
        "--".to_owned(),
    ];
    args.extend(argv.iter().cloned());
    Ok(args)
}

/// Build the full `systemd-run --user ...` argv for launching an application
/// according to `spec` and `backend` (`auto` selects `uwsm` when
/// `uwsm_available` is true, else `systemd-run`). Returns `(backend_name, argv)`.
pub(crate) fn app_launch_argv(
    spec: &AppLaunchSpec,
    backend: AppLaunchBackend,
    uwsm_available: bool,
) -> Result<(&'static str, Vec<String>)> {
    validate_app_launch_spec(spec)?;
    let use_uwsm = match backend {
        AppLaunchBackend::Uwsm => true,
        AppLaunchBackend::SystemdRun => false,
        AppLaunchBackend::Auto => uwsm_available,
    };

    let mut argv = vec!["systemd-run".to_owned(), "--user".to_owned()];
    if spec.scope {
        argv.push("--scope".to_owned());
    }
    if spec.quiet {
        argv.push("--quiet".to_owned());
    }
    if spec.collect {
        argv.push("--collect".to_owned());
    }
    argv.push(format!("--unit={}", spec.unit));
    argv.push(format!("--slice={}", spec.slice));
    if let Some(description) = spec.description.as_deref().filter(|d| !d.is_empty()) {
        argv.push(format!("--description={description}"));
    }
    if let Some(dir) = spec.working_directory.as_deref() {
        argv.push(format!("--working-directory={dir}"));
    }
    let output_mode = spec.output.as_str();
    if !spec.properties.contains_key("StandardOutput") {
        argv.push(format!("--property=StandardOutput={output_mode}"));
    }
    if !spec.properties.contains_key("StandardError") {
        argv.push(format!("--property=StandardError={output_mode}"));
    }
    for (key, value) in &spec.properties {
        argv.push(format!("--property={key}={value}"));
    }
    for (key, value) in &spec.environment {
        argv.push(format!("--setenv={key}={value}"));
    }
    argv.push("--".to_owned());

    let selected_backend = if use_uwsm {
        argv.extend(uwsm_app_argv(&spec.argv)?);
        "uwsm"
    } else {
        argv.extend(spec.argv.iter().cloned());
        "systemd-run"
    };
    Ok((selected_backend, argv))
}

/// Build the `systemctl --user stop -- <unit>` argv vector.
pub(crate) fn systemctl_stop_user_argv(unit: &str) -> Result<Vec<String>> {
    validate_unit_name(unit)?;
    Ok(vec![
        "systemctl".to_owned(),
        "--user".to_owned(),
        "stop".to_owned(),
        "--".to_owned(),
        unit.to_owned(),
    ])
}

/// Build the `systemctl --user list-units --type=scope ... -- <pattern>` argv vector.
pub(crate) fn systemctl_list_user_scopes_argv(pattern: Option<&str>) -> Result<Vec<String>> {
    let selected = pattern.unwrap_or(DEFAULT_APP_LIST_PATTERN);
    validate_unit_pattern(selected)?;
    Ok(vec![
        "systemctl".to_owned(),
        "--user".to_owned(),
        "list-units".to_owned(),
        "--type=scope".to_owned(),
        "--all".to_owned(),
        "--plain".to_owned(),
        "--no-legend".to_owned(),
        "--no-pager".to_owned(),
        "--".to_owned(),
        selected.to_owned(),
    ])
}

/// Build the `systemctl --user show -p MainPID --value -- <unit>` argv vector.
pub(crate) fn systemctl_show_main_pid_argv(unit: &str) -> Result<Vec<String>> {
    validate_unit_name(unit)?;
    Ok(vec![
        "systemctl".to_owned(),
        "--user".to_owned(),
        "show".to_owned(),
        "-p".to_owned(),
        "MainPID".to_owned(),
        "--value".to_owned(),
        "--".to_owned(),
        unit.to_owned(),
    ])
}

/// Validate an argv vector and execute it through a caller-provided runner closure.
pub(crate) fn run_argv_with<F>(argv: &[String], runner: F) -> Result<CommandOutput>
where
    F: FnOnce(&[String]) -> Result<CommandOutput>,
{
    let Some((program, _)) = argv.split_first() else {
        bail!("empty command argv");
    };
    if program.is_empty() {
        bail!("command program name must not be empty");
    }
    if argv.iter().any(|arg| arg.contains('\0')) {
        bail!("command argument contains a NUL byte");
    }
    runner(argv)
}

/// Parse `systemctl --user show -p MainPID --value` stdout into an optional PID.
pub(crate) fn parse_main_pid(raw: &str) -> Option<u64> {
    raw.trim().parse::<u64>().ok().filter(|pid| *pid > 0)
}

/// Parse `systemctl --user list-units --plain --no-legend` output into typed rows.
pub(crate) fn parse_list_units_output(raw: &str) -> Vec<ListedUnit> {
    let mut units = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim_end_matches('\r').trim();
        if trimmed.is_empty()
            || trimmed.starts_with("UNIT ")
            || trimmed.contains(" loaded units listed.")
            || trimmed.contains(" loaded unit listed.")
            || trimmed.starts_with("To show all installed unit files")
        {
            continue;
        }
        let cleaned = trimmed.trim_start_matches(['●', '*', '×']).trim_start();
        let mut parts = cleaned.split_whitespace();
        let (Some(unit), Some(load), Some(active), Some(sub)) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        units.push(ListedUnit {
            unit: unit.to_owned(),
            load: load.to_owned(),
            active: active.to_owned(),
            sub: sub.to_owned(),
            description: parts.collect::<Vec<_>>().join(" "),
        });
    }
    units
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::fs::File;
    use std::path::Path;
    use std::time::{Duration, Instant};

    fn shell(script_unix: &str, script_windows: &str, cwd: &Path) -> Command {
        let mut command = if cfg!(windows) {
            let mut command = Command::new("cmd");
            command.args(["/c", script_windows]);
            command
        } else {
            let mut command = Command::new("sh");
            command.args(["-c", script_unix]);
            command
        };
        command.current_dir(cwd);
        command
    }

    #[test]
    fn detached_launch_returns_before_the_child_finishes_and_keeps_its_output() {
        let temp = tempfile::tempdir().unwrap();
        let marker = temp.path().join("marker.txt");
        // The child waits briefly, so returning first is observable.
        let command = shell(
            "sleep 0.3; printf done > marker.txt",
            "ping -n 2 127.0.0.1 >nul & echo done> marker.txt",
            temp.path(),
        );
        let started = Instant::now();
        let log = File::create(temp.path().join("out.log")).unwrap();
        let pid = launch_detached(command, Some(log)).unwrap();
        assert!(pid > 0);
        assert!(
            !marker.exists(),
            "the launch must return before the child writes its marker"
        );
        assert!(started.elapsed() < Duration::from_secs(2));

        let deadline = Instant::now() + Duration::from_secs(20);
        while !marker.exists() {
            assert!(Instant::now() < deadline, "detached child never finished");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[cfg(windows)]
    #[test]
    fn hand_over_returns_the_child_exit_code() {
        use std::sync::{atomic::AtomicBool, Arc};
        let temp = tempfile::tempdir().unwrap();
        let signals = crate::runtime::Signals::with_cancellation_and_deadline(
            Arc::new(AtomicBool::new(false)),
            false,
            None,
        )
        .unwrap();
        let mut command = shell("exit 7", "exit /b 7", temp.path());
        command.env_clear();
        assert_eq!(hand_over(command, &signals).unwrap(), 7);
    }

    #[cfg(windows)]
    #[test]
    fn hand_over_refuses_to_start_when_already_cancelled() {
        use std::sync::{atomic::AtomicBool, Arc};
        let cancelled = Arc::new(AtomicBool::new(true));
        let signals =
            crate::runtime::Signals::with_cancellation_and_deadline(cancelled, false, None)
                .unwrap();
        // The command is never spawned: the pre-spawn budget check refuses it.
        let command = std::process::Command::new("execute-no-such-program-for-handoff");
        let error = hand_over(command, &signals).unwrap_err();
        let failure = error
            .downcast_ref::<crate::runtime::execution_result::ExecutionFailure>()
            .expect("cancellation must report the cancelled kind");
        assert_eq!(
            failure.result.kind,
            crate::runtime::execution_result::ExecutionKind::Cancelled
        );
    }

    /// Read a PID published by a fixture script. PowerShell `Out-File` appends a
    /// newline, so the first whitespace-separated token is parsed and zero is
    /// refused; anything else means the fixture has not published yet.
    #[cfg(windows)]
    fn read_pid_file(path: &Path) -> Option<u32> {
        std::fs::read_to_string(path)
            .ok()?
            .split_whitespace()
            .next()?
            .parse::<u32>()
            .ok()
            .filter(|pid| *pid != 0)
    }

    /// Fail-closed liveness probe: the `tasklist` invocation itself must run,
    /// otherwise the test fails instead of reading an empty listing as
    /// "gone". A PID counts as running only when a CSV field equals it
    /// exactly, so a PID that is a substring of another process's PID never
    /// matches. A non-zero `tasklist` exit that still reports "no tasks"
    /// (some SKUs/locales) counts as gone; any other failure retries twice
    /// and then fails the test.
    #[cfg(windows)]
    fn probe_pid(pid: u32) -> Option<String> {
        let want = pid.to_string();
        for attempt in 0..3 {
            let probe = std::process::Command::new("tasklist")
                .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
                .output()
                .expect("the tasklist liveness probe must run");
            let stdout = String::from_utf8_lossy(&probe.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&probe.stderr).into_owned();
            if probe.status.success() {
                for line in stdout.lines() {
                    let line = line.trim();
                    if line.is_empty() || line.starts_with("INFO:") {
                        continue;
                    }
                    let fields: Vec<&str> = line
                        .split(',')
                        .map(|field| field.trim().trim_matches('"'))
                        .collect();
                    if fields.iter().any(|field| *field == want) {
                        return fields.first().map(|image| image.to_string());
                    }
                }
                return None;
            }
            let combined = format!("{stdout}\n{stderr}");
            if combined.contains("INFO:") || combined.to_uppercase().contains("NO TASKS") {
                return None;
            }
            if attempt + 1 < 3 {
                std::thread::sleep(std::time::Duration::from_millis(100));
                continue;
            }
            panic!("the tasklist probe for PID {pid} failed: {}", stderr.trim());
        }
        unreachable!("the tasklist probe retry loop must return or panic");
    }

    /// Our fixture sleepers are `powershell.exe`: the image corroboration
    /// keeps a recycled PID from reading as "our process still running" and,
    /// more importantly, keeps cleanup from killing it.
    #[cfg(windows)]
    fn our_pid_is_running(pid: u32) -> bool {
        probe_pid(pid).is_some_and(|image| image.eq_ignore_ascii_case("powershell.exe"))
    }

    /// Conditional cleanup: only `taskkill` a PID that still probes as one of
    /// our `powershell.exe` sleepers. An already-gone PID (possibly recycled
    /// to an unrelated process) is left alone.
    #[cfg(windows)]
    fn kill_pid_if_running(pid: u32) {
        if our_pid_is_running(pid) {
            let _ = std::process::Command::new("taskkill")
                .args(["/PID", &pid.to_string(), "/F"])
                .output();
        }
    }

    /// Bounded gone-poll: descendant teardown after `job.terminate()` is
    /// asynchronous, so an immediate gone-assert flakes. Polls until every
    /// PID reads gone (or recycled away from our image) or the timeout
    /// expires. Returns true when all are gone.
    #[cfg(windows)]
    fn wait_until_gone(pids: &[u32], timeout: std::time::Duration) -> bool {
        let gone_by = std::time::Instant::now() + timeout;
        loop {
            if pids.iter().all(|pid| !our_pid_is_running(*pid)) {
                return true;
            }
            if std::time::Instant::now() >= gone_by {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }

    /// The PowerShell fixture behind a mid-wait budget test: the handed-over
    /// child records its PID, starts a descendant sleeper in the same job,
    /// records the descendant PID, and sleeps. Needs the system environment,
    /// so these tests never `env_clear` the command.
    #[cfg(windows)]
    fn budget_fixture_script(parent: &Path, descendant: &Path) -> String {
        budget_fixture_script_with_sleep(parent, descendant, 60)
    }

    #[cfg(windows)]
    fn budget_fixture_script_with_sleep(
        parent: &Path,
        descendant: &Path,
        sleep_secs: u64,
    ) -> String {
        let powershell = r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe";
        let parent_forward = parent.to_str().unwrap().replace('\\', "/");
        let descendant_forward = descendant.to_str().unwrap().replace('\\', "/");
        format!(
            "$PID | Out-File -FilePath '{parent_forward}' -Encoding ascii; \
             $desc = Start-Process -FilePath '{powershell}' \
             -ArgumentList '-NoProfile','-NonInteractive','-Command','Start-Sleep -Seconds {sleep_secs}' -PassThru; \
             $desc.Id | Out-File -FilePath '{descendant_forward}' -Encoding ascii; \
             Start-Sleep -Seconds {sleep_secs}"
        )
    }

    #[cfg(windows)]
    #[test]
    fn hand_over_cancels_mid_wait_and_reaps_the_child() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        let temp = tempfile::tempdir().unwrap();
        let parent_pid_file = temp.path().join("handoff-parent.pid");
        let descendant_pid_file = temp.path().join("handoff-descendant.pid");
        let script = budget_fixture_script(&parent_pid_file, &descendant_pid_file);
        let cancelled = Arc::new(AtomicBool::new(false));
        let ready = Arc::new(AtomicBool::new(false));
        {
            let stop = Arc::clone(&cancelled);
            let ready = Arc::clone(&ready);
            let parent_pid_file = parent_pid_file.clone();
            let descendant_pid_file = descendant_pid_file.clone();
            // Cancellation arms only after the child and its descendant are
            // observably running, so the gone-after probe proves the job kill
            // ended both instead of racing their startup. The flag always arms
            // so a slow fixture cannot hang the wait past its own sleep;
            // `ready` records whether both demonstrably existed first.
            std::thread::spawn(move || {
                let by = Instant::now() + Duration::from_secs(20);
                while Instant::now() < by {
                    if let (Some(parent), Some(descendant)) = (
                        read_pid_file(&parent_pid_file),
                        read_pid_file(&descendant_pid_file),
                    ) {
                        if our_pid_is_running(parent) && our_pid_is_running(descendant) {
                            ready.store(true, Ordering::Release);
                            break;
                        }
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                stop.store(true, Ordering::Release);
            });
        }
        let signals =
            crate::runtime::Signals::with_cancellation_and_deadline(cancelled, false, None)
                .unwrap();
        let mut command = std::process::Command::new(
            r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe",
        );
        command.args(["-NoProfile", "-NonInteractive", "-Command", script.as_str()]);
        let started = Instant::now();
        let error = hand_over(command, &signals).unwrap_err();
        assert!(
            ready.load(Ordering::Acquire),
            "the handed-over child and its descendant never started"
        );
        assert!(
            started.elapsed() < Duration::from_secs(50),
            "a cancelled hand-over must return promptly"
        );
        let failure = error
            .downcast_ref::<crate::runtime::execution_result::ExecutionFailure>()
            .expect("cancellation must report the cancelled kind");
        assert_eq!(
            failure.result.kind,
            crate::runtime::execution_result::ExecutionKind::Cancelled
        );
        // Returning from the wait proves the child handle was reaped
        // (`child.wait` ran before returning); the bounded gone-poll proves
        // the job kill left neither the child nor its descendant behind.
        // Descendant teardown is asynchronous, so an immediate assert would
        // flake on a still-dying process.
        let parent =
            read_pid_file(&parent_pid_file).expect("the child must have published its PID");
        let descendant = read_pid_file(&descendant_pid_file)
            .expect("the descendant must have published its PID");
        assert!(
            wait_until_gone(&[parent, descendant], Duration::from_secs(10)),
            "hand-over cancellation left PID {parent} or {descendant} running"
        );
        // Conditional sweep: a gone PID (possibly recycled) is left alone.
        kill_pid_if_running(parent);
        kill_pid_if_running(descendant);
    }

    #[cfg(windows)]
    #[test]
    fn hand_over_reports_an_expired_deadline_without_starting_the_child() {
        use std::sync::{atomic::AtomicBool, Arc};
        let past = std::time::Instant::now() - std::time::Duration::from_secs(1);
        let signals = crate::runtime::Signals::with_cancellation_and_deadline(
            Arc::new(AtomicBool::new(false)),
            false,
            Some(past),
        )
        .unwrap();
        // The command is never spawned: the pre-spawn budget check refuses it.
        let command = std::process::Command::new("execute-no-such-program-for-handoff");
        let error = hand_over(command, &signals).unwrap_err();
        assert!(
            error.is::<super::super::CommandTimedOut>(),
            "expired deadline must report the timeout marker: {error:#}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn hand_over_deadline_mid_wait_kills_child_and_descendant() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        let temp = tempfile::tempdir().unwrap();
        let parent_pid_file = temp.path().join("handoff-deadline-parent.pid");
        let descendant_pid_file = temp.path().join("handoff-deadline-descendant.pid");
        // A 30s deadline into a 120s sleep: the 30s startup window survives a
        // slow/emulated ARM runner, while the deadline still fires long
        // before the sleep would end, so an early return proves the deadline
        // path rather than natural exit.
        let script = budget_fixture_script_with_sleep(&parent_pid_file, &descendant_pid_file, 120);
        let ready = Arc::new(AtomicBool::new(false));
        {
            let ready = Arc::clone(&ready);
            let parent_pid_file = parent_pid_file.clone();
            let descendant_pid_file = descendant_pid_file.clone();
            // Observer only: records whether both sleepers were demonstrably
            // running before the deadline could fire, so a missing PID reads
            // as a slow starter rather than a missed kill.
            std::thread::spawn(move || {
                let by = Instant::now() + Duration::from_secs(25);
                while Instant::now() < by {
                    if let (Some(parent), Some(descendant)) = (
                        read_pid_file(&parent_pid_file),
                        read_pid_file(&descendant_pid_file),
                    ) {
                        if our_pid_is_running(parent) && our_pid_is_running(descendant) {
                            ready.store(true, Ordering::Release);
                            break;
                        }
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            });
        }
        let signals = crate::runtime::Signals::with_cancellation_and_deadline(
            Arc::new(AtomicBool::new(false)),
            false,
            Some(Instant::now() + Duration::from_secs(30)),
        )
        .unwrap();
        let mut command = std::process::Command::new(
            r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe",
        );
        command.args(["-NoProfile", "-NonInteractive", "-Command", script.as_str()]);
        let started = Instant::now();
        let error = hand_over(command, &signals).unwrap_err();
        assert!(
            error.is::<super::super::CommandTimedOut>(),
            "an expired mid-wait deadline must report the timeout marker: {error:#}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "a hand-over past its deadline must return promptly"
        );
        assert!(
            ready.load(Ordering::Acquire),
            "the handed-over child and its descendant never started before the deadline"
        );
        // Both PIDs were published before the deadline fired, so the bounded
        // gone-poll proves the job kill ended the child and its descendant;
        // the wait reaped the child handle before returning. Descendant
        // teardown is asynchronous, so an immediate assert would flake.
        let parent = read_pid_file(&parent_pid_file)
            .expect("the handed-over child must have started before the deadline");
        let descendant = read_pid_file(&descendant_pid_file)
            .expect("the descendant must have started before the deadline");
        assert!(
            wait_until_gone(&[parent, descendant], Duration::from_secs(10)),
            "hand-over deadline left PID {parent} or {descendant} running"
        );
        // Conditional sweep: a gone PID (possibly recycled) is left alone.
        kill_pid_if_running(parent);
        kill_pid_if_running(descendant);
    }

    #[cfg(feature = "live")]
    #[test]
    fn live_refusal_covers_markers_before_a_cursor() {
        let program =
            crate::parser::parse("launch detached \"x\"\nrun text.trim_final_lf with text \"a\"\n")
                .unwrap();
        assert!(reject_in_live(&program).is_err());
        let plain = crate::parser::parse("run text.trim_final_lf with text \"a\"\n").unwrap();
        assert!(reject_in_live(&plain).is_ok());
    }

    #[test]
    fn hand_over_reports_a_missing_program_without_running_anything() {
        #[cfg(unix)]
        {
            let command = Command::new(OsString::from("execute-no-such-program-for-handoff"));
            assert!(hand_over(command).is_err());
        }
        #[cfg(windows)]
        {
            use std::sync::{atomic::AtomicBool, Arc};
            let signals = crate::runtime::Signals::with_cancellation_and_deadline(
                Arc::new(AtomicBool::new(false)),
                false,
                None,
            )
            .unwrap();
            let command = Command::new(OsString::from("execute-no-such-program-for-handoff"));
            assert!(hand_over(command, &signals).is_err());
        }
    }

    fn owned(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| (*arg).to_owned()).collect()
    }

    #[test]
    fn systemd_scope_args_put_the_command_after_a_separator() {
        let argv = owned(&["spotify", "--no-zygote", "-", "--"]);
        let args = systemd_run_scope_args("app-spotify-1", "Spotify", &argv).unwrap();
        assert_eq!(
            args,
            owned(&[
                "--user",
                "--scope",
                "--unit=app-spotify-1",
                "--description=Spotify",
                "--",
                "spotify",
                "--no-zygote",
                "-",
                "--",
            ])
        );
    }

    #[test]
    fn systemd_scope_args_keep_a_dash_led_description_in_one_argument() {
        let argv = owned(&["true"]);
        let args = systemd_run_scope_args("app-x", "--help", &argv).unwrap();
        assert_eq!(args[3], "--description=--help");
    }

    #[test]
    fn systemd_scope_args_accept_a_scope_suffix_and_colons() {
        let argv = owned(&["true"]);
        assert!(systemd_run_scope_args("app-x.scope", "d", &argv).is_ok());
        assert!(systemd_run_scope_args("app:x_y-1", "d", &argv).is_ok());
        let longest = format!("{}.scope", "a".repeat(MAX_UNIT_NAME_LEN - ".scope".len()));
        assert!(systemd_run_scope_args(&longest, "d", &argv).is_ok());
    }

    #[test]
    fn systemd_scope_args_reject_names_systemd_would_refuse() {
        let argv = owned(&["true"]);
        let too_long = format!("{}.scope", "a".repeat(MAX_UNIT_NAME_LEN));
        for unit in [
            "",
            ".scope",
            ".hidden",
            "a.b",
            "app.scope.scope",
            "a/b",
            "a b",
            "a\nb",
            "a\0b",
            "ünit",
            too_long.as_str(),
        ] {
            assert!(
                systemd_run_scope_args(unit, "d", &argv).is_err(),
                "unit {unit:?} should be refused"
            );
        }
    }

    #[test]
    fn systemd_scope_args_reject_an_empty_or_nul_command() {
        assert!(systemd_run_scope_args("app-x", "d", &[]).is_err());
        assert!(systemd_run_scope_args("app-x", "d", &owned(&[""])).is_err());
        assert!(systemd_run_scope_args("app-x", "d", &owned(&["a\0b"])).is_err());
        assert!(systemd_run_scope_args("app-x", "d\0", &owned(&["true"])).is_err());
    }

    #[test]
    fn unit_naming_sanitization_and_slice_validation() {
        assert_eq!(
            derive_unit_name(None, "/usr/bin/Spotify Desktop", None).unwrap(),
            "app-spotify-desktop.scope"
        );
        assert_eq!(
            derive_unit_name(None, "/usr/bin/brave", Some("42")).unwrap(),
            "app-brave-42.scope"
        );
        assert_eq!(
            derive_unit_name(Some("app-custom"), "ignored", None).unwrap(),
            "app-custom.scope"
        );
        assert_eq!(
            derive_unit_name(Some("app-custom.scope"), "ignored", None).unwrap(),
            "app-custom.scope"
        );
        assert!(derive_unit_name(None, "///", None).is_err());
        assert!(validate_slice_name("app.slice").is_ok());
        assert!(validate_slice_name("app-graphical.slice").is_ok());
        assert!(validate_slice_name("app.scope").is_err());
        assert!(validate_slice_name("-bad.slice").is_err());
        assert!(validate_slice_name("a..b.slice").is_err());
    }

    #[test]
    fn unit_property_allow_list_rejects_privileged_or_unknown_properties() {
        assert!(validate_unit_property("MemoryMax", "2G").is_ok());
        assert!(validate_unit_property("StandardOutput", "journal").is_ok());
        assert!(validate_unit_property("StandardError", "null").is_ok());
        assert!(validate_unit_property("StandardOutput", "file:/tmp/x").is_err());
        for bad in [
            "User",
            "Group",
            "ExecStart",
            "ExecStartPre",
            "RootDirectory",
            "AmbientCapabilities",
            "EnvironmentFile",
            "UnknownProperty",
        ] {
            assert!(
                validate_unit_property(bad, "value").is_err(),
                "property {bad} must be rejected"
            );
        }
        assert!(validate_unit_property("MemoryMax", "1G\nExecStart=/bin/sh").is_err());
        assert!(validate_unit_property("MemoryMax", "").is_err());
    }

    #[test]
    fn app_launch_argv_supports_systemd_run_and_uwsm_backends() {
        let mut environment = std::collections::BTreeMap::new();
        environment.insert("MOZ_ENABLE_WAYLAND".to_owned(), "1".to_owned());
        let mut properties = std::collections::BTreeMap::new();
        properties.insert("MemoryMax".to_owned(), "4G".to_owned());
        let spec = AppLaunchSpec {
            unit: "app-firefox-1.scope".to_owned(),
            description: Some("Firefox".to_owned()),
            slice: "app.slice".to_owned(),
            scope: true,
            quiet: true,
            collect: true,
            output: AppOutputMode::Null,
            working_directory: Some("/home/user".to_owned()),
            environment,
            properties,
            argv: owned(&["firefox", "--new-window", "https://example.com"]),
        };

        let (backend, argv) = app_launch_argv(&spec, AppLaunchBackend::Auto, false).unwrap();
        assert_eq!(backend, "systemd-run");
        assert_eq!(
            argv,
            owned(&[
                "systemd-run",
                "--user",
                "--scope",
                "--quiet",
                "--collect",
                "--unit=app-firefox-1.scope",
                "--slice=app.slice",
                "--description=Firefox",
                "--working-directory=/home/user",
                "--property=StandardOutput=null",
                "--property=StandardError=null",
                "--property=MemoryMax=4G",
                "--setenv=MOZ_ENABLE_WAYLAND=1",
                "--",
                "firefox",
                "--new-window",
                "https://example.com",
            ])
        );

        let (uwsm_backend, uwsm_argv) =
            app_launch_argv(&spec, AppLaunchBackend::Auto, true).unwrap();
        assert_eq!(uwsm_backend, "uwsm");
        let tail = &uwsm_argv[uwsm_argv.len() - 5..];
        assert_eq!(
            tail,
            &owned(&[
                "uwsm-app",
                "--",
                "firefox",
                "--new-window",
                "https://example.com"
            ])
        );
    }

    #[test]
    fn stop_list_and_mockable_runner_helpers() {
        let stop = systemctl_stop_user_argv("app-spotify-1.scope").unwrap();
        assert_eq!(
            stop,
            owned(&["systemctl", "--user", "stop", "--", "app-spotify-1.scope"])
        );
        assert!(systemctl_stop_user_argv("--help").is_err());

        let list = systemctl_list_user_scopes_argv(None).unwrap();
        assert_eq!(
            list,
            owned(&[
                "systemctl",
                "--user",
                "list-units",
                "--type=scope",
                "--all",
                "--plain",
                "--no-legend",
                "--no-pager",
                "--",
                "app-*.scope",
            ])
        );
        assert!(systemctl_list_user_scopes_argv(Some("--all")).is_err());

        let captured = run_argv_with(&stop, |cmd| {
            assert_eq!(cmd, stop.as_slice());
            Ok(CommandOutput {
                status: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        })
        .unwrap();
        assert_eq!(captured.status, 0);
        assert!(run_argv_with(&[], |_| unreachable!()).is_err());
        assert!(run_argv_with(&owned(&["a\0b"]), |_| unreachable!()).is_err());

        let parsed = parse_list_units_output(
            "UNIT LOAD ACTIVE SUB DESCRIPTION\n\
             ● app-spotify-1.scope loaded active running Spotify\n\
             app-browser-2.scope loaded inactive dead Browser\n\
             2 loaded units listed.\n",
        );
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].unit, "app-spotify-1.scope");
        assert_eq!(parsed[0].description, "Spotify");
        assert_eq!(parsed[1].unit, "app-browser-2.scope");
        assert_eq!(parse_main_pid("1234\n"), Some(1234));
        assert_eq!(parse_main_pid("0\n"), None);
    }
}
