//! Small OS boundary shared by the runtime, checkpoints and control transport.
use anyhow::Result;
use std::fs::{Metadata, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc,
};

pub(crate) mod sandbox;
#[cfg(unix)]
pub(crate) mod unix_ffi;
#[cfg(windows)]
pub(crate) mod windows;

/// Append native arguments without changing their argv boundaries. Windows' default
/// `Command::args` quoting only quotes spaces and tabs, but some Windows runtimes
/// (notably MSYS) also split on line breaks and other ASCII whitespace.
pub(crate) fn add_arguments<I, S>(command: &mut Command, arguments: I)
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    #[cfg(windows)]
    windows::add_arguments(command, arguments);
    #[cfg(not(windows))]
    command.args(arguments);
}

pub(crate) fn executable_path(path: PathBuf) -> Result<PathBuf> {
    #[cfg(unix)]
    {
        Ok(path)
    }
    #[cfg(windows)]
    {
        let extension = path.extension().and_then(|s| s.to_str()).unwrap_or("");
        if extension.eq_ignore_ascii_case("bat") || extension.eq_ignore_ascii_case("cmd") {
            anyhow::bail!("batch files require an explicit cmd.exe invocation; native calls never insert a shell");
        }
        if extension.is_empty() {
            Ok(path.with_extension("exe"))
        } else {
            Ok(path)
        }
    }
}
pub(crate) fn executable(metadata: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(windows)]
    {
        metadata.is_file()
    }
}
pub(crate) fn private_options() -> OpenOptions {
    #[allow(unused_mut)]
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
}
/// The Windows atomic-publish contract (rename plus parent-directory flush)
/// lives in [`publish`] so the standalone Windows test harness includes the
/// same source instead of duplicating it. Every platform's [`replace_file`]
/// reports failures through `publish::ReplaceError`.
mod publish;

pub(crate) fn replace_file(
    source: &Path,
    target: &Path,
) -> std::result::Result<(), publish::ReplaceError> {
    #[cfg(unix)]
    {
        std::fs::rename(source, target).map_err(publish::ReplaceError::not_published)
    }
    #[cfg(windows)]
    {
        windows::replace_file(source, target)
    }
    #[cfg(not(any(unix, windows)))]
    {
        // No durability flush exists on other targets: a plain rename with
        // failures reported as not-published (the temporary is still intact).
        std::fs::rename(source, target).map_err(publish::ReplaceError::not_published)
    }
}

/// Signal number of the latest interrupt this process saw; 0 when none. This is
/// only a fallback channel for entry points that own no run (the CLI's error
/// reporter and the graph cancellation handler). Per-run truth lives on each
/// `Signals`' own slot, so overlapping runs and runs without signal handlers
/// can neither inherit nor erase each other's exit codes.
static CANCEL_SIGNAL: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

pub(crate) fn record_cancel_signal(signal: i32) {
    CANCEL_SIGNAL.store(signal, std::sync::atomic::Ordering::SeqCst);
}

/// Clear the recorded interrupt at the start of a fresh run. The signal number
/// is process-global, so without this a SIGINT that cancelled one in-process
/// run (tests, daemon, library reuse) would still be visible to the next run's
/// CLI fallback report (see issue #525). Escalation never reads this fallback:
/// per-run truth lives on each `Signals`' own slot, and the process-wide
/// fallback only keeps the last signal so the CLI entry point can report it
/// after its run is gone. Tests use this too, serialized through
/// `CANCEL_SIGNAL_TEST_LOCK`.
pub(crate) fn clear_cancel_signal() {
    CANCEL_SIGNAL.store(0, std::sync::atomic::Ordering::SeqCst);
}

/// Live signal-owning runs in this process. A run becomes an owner when its
/// `platform::signals` handler set is installed and stops being one when its
/// `Signals` is dropped. Runs without handlers (nested, service, job, worker)
/// never own. Used only to guard the process-wide fallback: a second
/// overlapping register must not erase the first run's pending CLI report
/// (issue #525, B1), while a sequential run must still drop stale state.
static SIGNAL_OWNERS: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn live_signal_owners() -> usize {
    SIGNAL_OWNERS.load(Ordering::SeqCst)
}

pub(crate) fn note_signal_owner_installed() {
    SIGNAL_OWNERS.fetch_add(1, Ordering::SeqCst);
}

pub(crate) fn note_signal_owner_released() {
    // Defensive saturation: `Drop` pairs with a successful install, but a
    // duplicated or stray release must never underflow into a huge count that
    // would pin the fallback uncleared forever.
    let mut current = SIGNAL_OWNERS.load(Ordering::SeqCst);
    loop {
        if current == 0 {
            return;
        }
        match SIGNAL_OWNERS.compare_exchange_weak(
            current,
            current.saturating_sub(1),
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) => return,
            Err(observed) => current = observed,
        }
    }
}

/// Clear the fallback for a new signal-owning run, but only when no other
/// owner is live. Returns the cleared value when this call cleared, so a
/// failed install can restore it (B2). A live owner keeps its pending CLI
/// report; a sequential run drops the previous run's stale signal.
pub(crate) fn clear_for_new_owner() -> Option<i32> {
    let previous = CANCEL_SIGNAL.load(Ordering::SeqCst);
    if previous == 0 {
        return None;
    }
    if live_signal_owners() != 0 {
        return None;
    }
    clear_cancel_signal();
    Some(previous)
}

/// Restore the fallback after a failed handler install, and only then: when
/// the fallback is still cleared, so a concurrent handler's fresh record is
/// never overwritten with stale state (B2).
pub(crate) fn restore_after_failed_install(cleared: Option<i32>) {
    if let Some(previous) = cleared {
        let _ = CANCEL_SIGNAL.compare_exchange(0, previous, Ordering::SeqCst, Ordering::SeqCst);
    }
}

/// Exit status for one recorded interrupt signal: 128 plus the signal number
/// (130 for SIGINT, 143 for SIGTERM, 129 for SIGHUP, 131 for SIGQUIT).
pub(crate) fn exit_code_for_signal(signal: i32) -> i32 {
    128 + signal
}

/// Exit status for a run cancelled by an interrupt: 128 plus the signal number.
pub(crate) fn cancel_exit_code() -> Option<i32> {
    match CANCEL_SIGNAL.load(std::sync::atomic::Ordering::SeqCst) {
        0 => None,
        signal => Some(exit_code_for_signal(signal)),
    }
}

/// Serializes tests that touch the process-wide `CANCEL_SIGNAL` fallback so a
/// recorded probe signal cannot leak into a concurrent test's exit-status
/// assertion. Per-run slots need no serialization.
///
/// Invariant: a test that delivers a real OS signal (for example via
/// `libc::raise`) must run that delivery in a child test process re-invoked
/// through `current_exe` with `--exact`, never in the shared test process,
/// because real delivery is process-wide broadcast and would run every
/// concurrently installed handler. Tests that only write the fallback
/// synthetically hold this lock and clear the fallback through a `Drop` guard
/// so a panicking assertion cannot leak `Some(130)` past the lock.
#[cfg(test)]
pub(crate) static CANCEL_SIGNAL_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Interrupt drain states shared by a run and its signal handlers. The first
/// interrupt of a run with an `on interrupt` body requests a drain: no new work is
/// admitted and the program unwinds at the next statement boundary. A second
/// interrupt cancels as before.
pub(crate) const DRAIN_IDLE: u8 = 0;
pub(crate) const DRAIN_REQUESTED: u8 = 1;
pub(crate) const DRAIN_STARTED: u8 = 2;
pub(crate) const DRAIN_CANCELLED: u8 = 3;

/// Records an interrupt against a drain state. True when it requested the drain;
/// false when a drain was already under way and the interrupt must cancel.
pub(crate) fn request_drain(state: &std::sync::atomic::AtomicU8) -> bool {
    state
        .compare_exchange(
            DRAIN_IDLE,
            DRAIN_REQUESTED,
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::SeqCst,
        )
        .is_ok()
}

/// Install one signal-handler set for a single run: each handler records into
/// that run's own `signal_code` slot (plus the process-wide CLI fallback).
/// OS delivery is process-wide broadcast -- a signal addressed to this process
/// runs every installed owner's handler set, so overlapping owners each record
/// that same signal while runs without handlers stay clean.
pub(crate) fn signals(
    cancel: Arc<AtomicBool>,
    drain: Option<Arc<std::sync::atomic::AtomicU8>>,
    wake: Option<Arc<crate::tasks::CancellationWake>>,
    cleanup: Arc<AtomicBool>,
    signal_code: Arc<std::sync::atomic::AtomicI32>,
) -> Result<Vec<signal_hook::SigId>> {
    #[cfg(unix)]
    {
        let mut ids = Vec::new();
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGQUIT, libc::SIGHUP] {
            let flag = cancel.clone();
            let drain = drain.clone();
            let wake = wake.clone();
            let cleanup = cleanup.clone();
            let signal_code = signal_code.clone();
            // SAFETY: the action performs atomic operations and a nonblocking
            // one-byte write through the cancellation wake, all signal-safe.
            // A repeat interrupt also marks the shared cleanup flag so a
            // `finally`, `on exit` or `on interrupt` body aborts at once
            // instead of running out its cleanup budget.
            let registered = unsafe {
                signal_hook::low_level::register(signal, move || {
                    // The run's own slot is per-run truth; the process-wide
                    // fallback keeps the CLI entry point reporting after the
                    // run (and its slot) is gone.
                    signal_code.store(signal, std::sync::atomic::Ordering::SeqCst);
                    record_cancel_signal(signal);
                    if let Some(drain) = &drain {
                        if request_drain(drain) {
                            return;
                        }
                        drain.store(DRAIN_CANCELLED, std::sync::atomic::Ordering::SeqCst);
                        flag.store(true, std::sync::atomic::Ordering::Relaxed);
                        cleanup.store(true, std::sync::atomic::Ordering::Relaxed);
                        if let Some(wake) = &wake {
                            wake.notify_signal();
                        }
                        return;
                    }
                    if flag.swap(true, std::sync::atomic::Ordering::Relaxed) {
                        cleanup.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    if let Some(wake) = &wake {
                        wake.notify_signal();
                    }
                })
            };
            match registered {
                Ok(id) => ids.push(id),
                Err(error) => {
                    for id in ids {
                        signal_hook::low_level::unregister(id);
                    }
                    return Err(error.into());
                }
            }
        }
        Ok(ids)
    }
    #[cfg(windows)]
    {
        let _ = wake;
        windows::signals(cancel, drain, cleanup, signal_code)?;
        Ok(Vec::new())
    }
}

/// Initialization states for [`LazySignalState`].
const LAZY_SIGNAL_UNINITIALIZED: u8 = 0;
const LAZY_SIGNAL_INSTALLED: u8 = 1;

/// Lazy, retry-safe state tracking whether process-wide signal handlers have
/// been initialized (issue #299).
///
/// Pure, short-lived invocations (such as `--version` and `--help`) can skip
/// handler registration on the fast path without acquiring the install lock or
/// issuing signal syscalls. Concurrent callers that do require signals
/// serialize behind `install_lock`, and a failed install leaves the state
/// uninitialized so later calls can retry instead of permanently wedging the
/// process.
#[allow(dead_code)]
pub(crate) struct LazySignalState {
    state: std::sync::atomic::AtomicU8,
    install_lock: std::sync::Mutex<()>,
    install_count: AtomicUsize,
    skipped_fast_path_count: AtomicUsize,
}

#[allow(dead_code)]
impl LazySignalState {
    pub(crate) const fn new() -> Self {
        Self {
            state: std::sync::atomic::AtomicU8::new(LAZY_SIGNAL_UNINITIALIZED),
            install_lock: std::sync::Mutex::new(()),
            install_count: AtomicUsize::new(0),
            skipped_fast_path_count: AtomicUsize::new(0),
        }
    }

    /// True once an install closure has succeeded.
    pub(crate) fn is_installed(&self) -> bool {
        self.state.load(Ordering::Acquire) == LAZY_SIGNAL_INSTALLED
    }

    /// Number of successful installations completed through this state.
    pub(crate) fn install_count(&self) -> usize {
        self.install_count.load(Ordering::Acquire)
    }

    /// Number of fast-path probes that skipped handler installation.
    pub(crate) fn skipped_fast_paths(&self) -> usize {
        self.skipped_fast_path_count.load(Ordering::Acquire)
    }

    /// Ensure handlers are installed once. Returns `Ok(true)` if this call
    /// performed the installation, `Ok(false)` if they were already installed,
    /// or `Err(e)` without latching failure so a later caller may retry.
    pub(crate) fn ensure_installed<E, F>(&self, install: F) -> std::result::Result<bool, E>
    where
        F: FnOnce() -> std::result::Result<(), E>,
    {
        if self.state.load(Ordering::Acquire) == LAZY_SIGNAL_INSTALLED {
            return Ok(false);
        }
        let _guard = self.install_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.state.load(Ordering::Acquire) == LAZY_SIGNAL_INSTALLED {
            return Ok(false);
        }
        install()?;
        self.install_count.fetch_add(1, Ordering::AcqRel);
        self.state.store(LAZY_SIGNAL_INSTALLED, Ordering::Release);
        Ok(true)
    }

    /// Fast-path guard: when `needs_signals` is false, record the skipped
    /// probe and return `Ok(false)` without locking or invoking `install`.
    pub(crate) fn ensure_installed_if<E, F>(
        &self,
        needs_signals: bool,
        install: F,
    ) -> std::result::Result<bool, E>
    where
        F: FnOnce() -> std::result::Result<(), E>,
    {
        if !needs_signals {
            self.skipped_fast_path_count.fetch_add(1, Ordering::AcqRel);
            return Ok(false);
        }
        self.ensure_installed(install)
    }
}

static LAZY_SIGNAL_STATE: LazySignalState = LazySignalState::new();

#[cfg(unix)]
static SIGPIPE_IGNORED_KNOWN: AtomicBool = AtomicBool::new(false);

/// Access the process-wide lazy signal initialization state.
#[allow(dead_code)]
pub(crate) fn lazy_signal_state() -> &'static LazySignalState {
    &LAZY_SIGNAL_STATE
}

/// Whether process-wide lazy signal handlers have been installed.
#[allow(dead_code)]
pub(crate) fn signal_handlers_installed() -> bool {
    LAZY_SIGNAL_STATE.is_installed()
}

/// Lazily install process-wide signal handlers once, retrying after errors.
#[allow(dead_code)]
pub(crate) fn ensure_signal_handlers_installed<E>(
    install: impl FnOnce() -> std::result::Result<(), E>,
) -> std::result::Result<bool, E> {
    LAZY_SIGNAL_STATE.ensure_installed(install)
}

/// Install process-wide signal handlers only when `args` require full runtime
/// execution; pure short-lived invocations skip installation cleanly.
#[allow(dead_code)]
pub(crate) fn ensure_signal_handlers_for_args<S, E>(
    args: &[S],
    install: impl FnOnce() -> std::result::Result<(), E>,
) -> std::result::Result<bool, E>
where
    S: AsRef<str>,
{
    let needs_signals = classify_startup_invocation(args) == StartupProfile::FullRuntime;
    LAZY_SIGNAL_STATE.ensure_installed_if(needs_signals, install)
}

/// Whether a CLI invocation can take the lean, short-lived startup fast path
/// (skipping lazy signal-handler installation and optional `std` setup).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum StartupProfile {
    /// Pure immediate-exit query (`--version`, `-V`, `--help`, `-h`, empty args,
    /// or `<subcommand> --help|-h` for known help subcommands).
    FastPath,
    /// Any invocation that executes workflows, loads state, spawns children,
    /// carries a `--` separator, or uses unrecognized arguments.
    FullRuntime,
}

impl StartupProfile {
    #[allow(dead_code)]
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            StartupProfile::FastPath => "fast_path",
            StartupProfile::FullRuntime => "full_runtime",
        }
    }
}

/// Subcommands whose `<name> --help|-h` form exits immediately after printing
/// a static synopsis without touching workflow state or child processes.
#[allow(dead_code)]
pub(crate) fn is_help_flag_subcommand(name: &str) -> bool {
    matches!(
        name,
        "test"
            | "run-parts"
            | "show-run"
            | "replay"
            | "repl"
            | "repair"
            | "lsp"
            | "help"
            | "attach"
            | "applets"
            | "compile"
            | "modules"
            | "service"
    )
}

/// Conservatively classify CLI arguments (excluding `argv[0]`). Any invocation
/// carrying `--` or unexpected flags falls back to [`StartupProfile::FullRuntime`]
/// so required signal handlers are never skipped.
#[allow(dead_code)]
pub(crate) fn classify_startup_invocation<S: AsRef<str>>(args: &[S]) -> StartupProfile {
    if args.iter().any(|arg| arg.as_ref() == "--") {
        return StartupProfile::FullRuntime;
    }
    match args {
        [] => StartupProfile::FastPath,
        [single] if matches!(single.as_ref(), "--version" | "-V" | "--help" | "-h") => {
            StartupProfile::FastPath
        }
        [subcommand, flag]
            if is_help_flag_subcommand(subcommand.as_ref())
                && matches!(flag.as_ref(), "--help" | "-h") =>
        {
            StartupProfile::FastPath
        }
        _ => StartupProfile::FullRuntime,
    }
}

/// True on Linux when the invocation is eligible for the lean entry fast path.
#[allow(dead_code)]
pub(crate) fn lean_linux_entry_eligible<S: AsRef<str>>(args: &[S]) -> bool {
    cfg!(target_os = "linux") && classify_startup_invocation(args) == StartupProfile::FastPath
}

/// Exit status matching POSIX SIGPIPE termination (`128 + 13 = 141`), used
/// when a closed stdout reader returns `EPIPE` on lean or normal entry paths.
#[allow(dead_code)]
pub(crate) fn sigpipe_exit_code() -> i32 {
    exit_code_for_signal(13)
}

/// Ignore `SIGPIPE` so writes to a closed stdout/stderr pipe return `EPIPE`
/// (`ErrorKind::BrokenPipe`) instead of terminating before exit status `141`
/// can be reported. Lean Linux entry points that bypass `std` runtime init must
/// uphold this same invariant.
#[cfg(unix)]
#[allow(dead_code)]
pub(crate) fn ensure_sigpipe_ignored() -> std::io::Result<()> {
    // SAFETY: `libc::sigaction` is a plain C struct where zero bytes are a valid initial
    // representation; `sa_sigaction`, `sa_mask`, and `sa_flags` are set before passing it.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = libc::SIG_IGN;
    action.sa_flags = 0;
    // SAFETY: `&mut action.sa_mask` points to a valid local `sigset_t` to initialize empty.
    if unsafe { libc::sigemptyset(&mut action.sa_mask) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `&action` is initialized with `SIG_IGN` and an empty mask; a null `oldact`
    // requests no write of the previous disposition.
    if unsafe { libc::sigaction(libc::SIGPIPE, &action, std::ptr::null_mut()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    SIGPIPE_IGNORED_KNOWN.store(true, Ordering::Release);
    Ok(())
}

/// Query whether the process currently ignores `SIGPIPE` (`SIG_IGN`).
#[cfg(unix)]
#[allow(dead_code)]
pub(crate) fn current_sigpipe_is_ignored() -> std::io::Result<bool> {
    // SAFETY: `libc::sigaction` is a plain C struct filled by the kernel when `sigaction`
    // succeeds below.
    let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
    // SAFETY: a null `act` pointer queries the current `SIGPIPE` disposition without
    // modifying it, and `&mut old` is a valid writable output struct.
    if unsafe { libc::sigaction(libc::SIGPIPE, std::ptr::null(), &mut old) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let ignored = old.sa_sigaction == libc::SIG_IGN;
    SIGPIPE_IGNORED_KNOWN.store(ignored, Ordering::Release);
    Ok(ignored)
}

/// Write all bytes directly to `fd`, retrying on `EINTR` and surfacing `EPIPE`
/// as `ErrorKind::BrokenPipe`, without initializing buffered `std::io` locks.
#[cfg(unix)]
#[allow(dead_code)]
pub(crate) fn lean_write_all_fd(fd: libc::c_int, mut bytes: &[u8]) -> std::io::Result<()> {
    while !bytes.is_empty() {
        let written = {
            // SAFETY: `bytes` is a live readable slice of length `bytes.len()`, so `write` only
            // reads initialized memory owned by `bytes`.
            unsafe { libc::write(fd, bytes.as_ptr().cast::<libc::c_void>(), bytes.len()) }
        };
        if written < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if written == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "failed to write whole buffer",
            ));
        }
        bytes = &bytes[written as usize..];
    }
    Ok(())
}

/// Write all bytes directly to stdout on Linux without initializing `std::io::stdout`.
#[cfg(target_os = "linux")]
#[allow(dead_code)]
pub(crate) fn lean_linux_write_stdout(bytes: &[u8]) -> std::io::Result<()> {
    lean_write_all_fd(libc::STDOUT_FILENO, bytes)
}

/// Diagnostic snapshot for lean Linux startup and lazy signal initialization.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) struct LeanStartupDiagnostics {
    pub(crate) profile: StartupProfile,
    pub(crate) is_linux: bool,
    pub(crate) lean_entry_eligible: bool,
    pub(crate) signal_handlers_installed: bool,
    pub(crate) sigpipe_ignored: Option<bool>,
    pub(crate) install_count: usize,
    pub(crate) skipped_fast_paths: usize,
    pub(crate) summary: String,
}

/// Collect a startup diagnostic snapshot without installing signal handlers or
/// triggering `std` runtime work.
#[allow(dead_code)]
pub(crate) fn startup_diagnostics<S: AsRef<str>>(args: &[S]) -> LeanStartupDiagnostics {
    let profile = classify_startup_invocation(args);
    let is_linux = cfg!(target_os = "linux");
    let lean_entry_eligible = is_linux && profile == StartupProfile::FastPath;
    let signal_handlers_installed = LAZY_SIGNAL_STATE.is_installed();
    let install_count = LAZY_SIGNAL_STATE.install_count();
    let skipped_fast_paths = LAZY_SIGNAL_STATE.skipped_fast_paths();
    #[cfg(unix)]
    let sigpipe_ignored = current_sigpipe_is_ignored()
        .ok()
        .or_else(|| Some(SIGPIPE_IGNORED_KNOWN.load(Ordering::Acquire)));
    #[cfg(not(unix))]
    let sigpipe_ignored = None;
    let summary = format!(
        "profile={} linux={} lean_eligible={} signals_installed={} sigpipe_ignored={:?} installs={} skipped_fast_paths={}",
        profile.as_str(),
        is_linux,
        lean_entry_eligible,
        signal_handlers_installed,
        sigpipe_ignored,
        install_count,
        skipped_fast_paths
    );
    LeanStartupDiagnostics {
        profile,
        is_linux,
        lean_entry_eligible,
        signal_handlers_installed,
        sigpipe_ignored,
        install_count,
        skipped_fast_paths,
        summary,
    }
}

#[cfg(test)]
mod tests {
    use super::publish::*;
    use super::*;
    use std::cell::RefCell;

    /// Records the backend calls behind one publish for ordering assertions.
    struct RecordingBackend {
        posix: std::io::Result<bool>,
        move_fails: bool,
        flush_fails: bool,
        calls: RefCell<Vec<&'static str>>,
    }

    impl RecordingBackend {
        fn with_posix(posix: std::io::Result<bool>) -> Self {
            Self {
                posix,
                move_fails: false,
                flush_fails: false,
                calls: RefCell::new(Vec::new()),
            }
        }
    }

    impl WindowsPublishBackend for RecordingBackend {
        fn posix_rename(&self, _source: &Path, _target: &Path) -> std::io::Result<bool> {
            self.calls.borrow_mut().push("posix_rename");
            match &self.posix {
                Ok(supported) => Ok(*supported),
                Err(_) => Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "injected rename failure",
                )),
            }
        }

        fn write_through_move(&self, _source: &Path, _target: &Path) -> std::io::Result<()> {
            self.calls.borrow_mut().push("write_through_move");
            if self.move_fails {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "injected move failure",
                ));
            }
            Ok(())
        }

        fn flush_published(&self, _target: &Path) -> std::io::Result<()> {
            self.calls.borrow_mut().push("flush_published");
            if self.flush_fails {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "injected flush failure",
                ));
            }
            Ok(())
        }
    }

    fn publish_with(
        backend: &RecordingBackend,
    ) -> (
        std::result::Result<WindowsPublishDurability, ReplaceError>,
        Vec<&'static str>,
    ) {
        let outcome =
            windows_publish_with(backend, Path::new("source.tmp"), Path::new("target.json"));
        (outcome, backend.calls.borrow().clone())
    }

    #[test]
    fn posix_rename_path_flushes_before_returning() {
        let backend = RecordingBackend::with_posix(Ok(true));
        let (outcome, calls) = publish_with(&backend);
        assert_eq!(
            outcome.unwrap(),
            WindowsPublishDurability::PosixRenameFlushed
        );
        assert_eq!(calls, vec!["posix_rename", "flush_published"]);
    }

    #[test]
    fn unsupported_volume_falls_back_to_write_through_move_then_flushes() {
        // The fallback cannot skip the parent flush: non-POSIX volumes need the
        // entry flush as much as the fast path does.
        let backend = RecordingBackend::with_posix(Ok(false));
        let (outcome, calls) = publish_with(&backend);
        assert_eq!(
            outcome.unwrap(),
            WindowsPublishDurability::MoveFileWriteThrough
        );
        assert_eq!(
            calls,
            vec!["posix_rename", "write_through_move", "flush_published"]
        );
    }

    #[test]
    fn posix_error_falls_through_to_write_through_move() {
        let denied = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied");
        let backend = RecordingBackend::with_posix(Err(denied));
        let (outcome, calls) = publish_with(&backend);
        assert_eq!(
            outcome.unwrap(),
            WindowsPublishDurability::MoveFileWriteThrough
        );
        assert_eq!(
            calls,
            vec!["posix_rename", "write_through_move", "flush_published"]
        );
    }

    #[test]
    fn failed_move_is_not_published() {
        let backend = RecordingBackend {
            posix: Ok(false),
            move_fails: true,
            flush_fails: false,
            calls: RefCell::new(Vec::new()),
        };
        let (outcome, calls) = publish_with(&backend);
        let error = outcome.unwrap_err();
        assert!(!error.published);
        assert_eq!(calls, vec!["posix_rename", "write_through_move"]);
    }

    #[test]
    fn flush_failure_after_posix_rename_is_published_but_unsynced() {
        // The bytes are published; only the entry flush failed. Callers must
        // take the published-but-unsynced path instead of reporting that the
        // publish failed and retrying it.
        let backend = RecordingBackend {
            posix: Ok(true),
            move_fails: false,
            flush_fails: true,
            calls: RefCell::new(Vec::new()),
        };
        let (outcome, calls) = publish_with(&backend);
        let error = outcome.unwrap_err();
        assert!(error.published);
        assert_eq!(calls, vec!["posix_rename", "flush_published"]);
    }

    #[test]
    fn flush_failure_after_fallback_move_is_published_but_unsynced() {
        let backend = RecordingBackend {
            posix: Ok(false),
            move_fails: false,
            flush_fails: true,
            calls: RefCell::new(Vec::new()),
        };
        let (outcome, calls) = publish_with(&backend);
        let error = outcome.unwrap_err();
        assert!(error.published);
        assert_eq!(
            calls,
            vec!["posix_rename", "write_through_move", "flush_published"]
        );
    }
}

#[cfg(test)]
mod cancel_signal_tests {
    use super::*;

    #[test]
    fn interrupt_signals_map_to_128_plus_signal() {
        assert_eq!(exit_code_for_signal(2), 130);
        assert_eq!(exit_code_for_signal(15), 143);
        assert_eq!(exit_code_for_signal(1), 129);
        assert_eq!(exit_code_for_signal(3), 131);
    }

    #[test]
    fn clearing_the_recorded_signal_removes_the_sticky_exit_code() {
        let _serial = CANCEL_SIGNAL_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let previous = CANCEL_SIGNAL.load(std::sync::atomic::Ordering::SeqCst);
        record_cancel_signal(15);
        assert_eq!(cancel_exit_code(), Some(143));
        clear_cancel_signal();
        assert_eq!(cancel_exit_code(), None);
        if previous == 0 {
            clear_cancel_signal();
        } else {
            record_cancel_signal(previous);
        }
    }

    #[test]
    fn new_owner_clear_skips_a_live_owner_and_clears_sequential_stale() {
        // B1: an overlapping register must not erase the live run's pending
        // CLI fallback report; a sequential run must still drop stale state.
        // Deterministic: no real signal delivery, only the fallback word and
        // the owner count, serialized through the fallback lock.
        let _serial = CANCEL_SIGNAL_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let previous_fallback = CANCEL_SIGNAL.load(std::sync::atomic::Ordering::SeqCst);
        let previous_owners = SIGNAL_OWNERS.load(Ordering::SeqCst);
        // Start from a known state: no live owners in this serialized test.
        SIGNAL_OWNERS.store(0, Ordering::SeqCst);
        CANCEL_SIGNAL.store(0, Ordering::SeqCst);
        // Sequential stale: a previous run's SIGTERM is dropped for the next run.
        record_cancel_signal(15);
        let cleared = clear_for_new_owner();
        assert_eq!(cleared, Some(15));
        assert_eq!(cancel_exit_code(), None);
        // Live owner: the first run records, the second register skips clearing.
        record_cancel_signal(2);
        note_signal_owner_installed();
        assert_eq!(live_signal_owners(), 1);
        let skipped = clear_for_new_owner();
        assert_eq!(skipped, None);
        assert_eq!(cancel_exit_code(), Some(130));
        note_signal_owner_released();
        assert_eq!(live_signal_owners(), 0);
        // After the owner drains, the next sequential run clears again.
        let cleared_again = clear_for_new_owner();
        assert_eq!(cleared_again, Some(2));
        assert_eq!(cancel_exit_code(), None);
        // A stray release never underflows into a huge pinned count.
        note_signal_owner_released();
        assert_eq!(live_signal_owners(), 0);
        // Restore entry state so a panicking assertion cannot leak fallback
        // or owner state past the lock.
        SIGNAL_OWNERS.store(previous_owners, Ordering::SeqCst);
        if previous_fallback == 0 {
            clear_cancel_signal();
        } else {
            record_cancel_signal(previous_fallback);
        }
    }

    #[test]
    fn failed_install_restores_only_a_cleared_fallback() {
        // B2: a failed handler install after a clear must not destroy the
        // fallback the run never started with; a fresh concurrent record must
        // never be overwritten with stale state. Deterministic helper-level
        // proof: no real `signal_hook` failure is injected.
        let _serial = CANCEL_SIGNAL_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let previous_fallback = CANCEL_SIGNAL.load(std::sync::atomic::Ordering::SeqCst);
        let previous_owners = SIGNAL_OWNERS.load(Ordering::SeqCst);
        SIGNAL_OWNERS.store(0, Ordering::SeqCst);
        CANCEL_SIGNAL.store(0, Ordering::SeqCst);
        // Cleared then failed: the stale value comes back.
        record_cancel_signal(15);
        let cleared = clear_for_new_owner();
        assert_eq!(cleared, Some(15));
        assert_eq!(cancel_exit_code(), None);
        restore_after_failed_install(cleared);
        assert_eq!(cancel_exit_code(), Some(143));
        // Cleared but a concurrent record landed first: keep the fresh one.
        let cleared_again = clear_for_new_owner();
        assert_eq!(cleared_again, Some(15));
        record_cancel_signal(2);
        restore_after_failed_install(cleared_again);
        assert_eq!(cancel_exit_code(), Some(130));
        // Skipped clear (live owner): restore is a no-op.
        note_signal_owner_installed();
        record_cancel_signal(15);
        restore_after_failed_install(None);
        assert_eq!(cancel_exit_code(), Some(143));
        note_signal_owner_released();
        SIGNAL_OWNERS.store(previous_owners, Ordering::SeqCst);
        if previous_fallback == 0 {
            clear_cancel_signal();
        } else {
            record_cancel_signal(previous_fallback);
        }
    }
}

#[cfg(test)]
mod lean_startup_tests {
    use super::*;

    #[test]
    fn classifies_pure_short_lived_invocations_as_fast_path() {
        let empty: [&str; 0] = [];
        assert_eq!(
            classify_startup_invocation(&empty),
            StartupProfile::FastPath
        );
        for args in [
            ["--version"].as_slice(),
            &["-V"],
            &["--help"],
            &["-h"],
            &["test", "--help"],
            &["lsp", "-h"],
            &["applets", "--help"],
            &["service", "-h"],
        ] {
            assert_eq!(
                classify_startup_invocation(args),
                StartupProfile::FastPath,
                "expected FastPath for {args:?}"
            );
        }
        assert_eq!(
            lean_linux_entry_eligible(&["--version"]),
            cfg!(target_os = "linux")
        );
    }

    #[test]
    fn classifies_runtime_and_ambiguous_invocations_as_full_runtime() {
        for args in [
            ["run", "workflow.program"].as_slice(),
            &["check", "workflow.program"],
            &["daemon", "start"],
            &["--", "--version"],
            &["run", "--version"],
            &["unknown", "--help"],
            &["--unknown"],
        ] {
            assert_eq!(
                classify_startup_invocation(args),
                StartupProfile::FullRuntime,
                "expected FullRuntime for {args:?}"
            );
        }
        assert!(!lean_linux_entry_eligible(&["run", "workflow.program"]));
    }

    #[test]
    fn lazy_signal_state_skips_fast_paths_and_installs_once() {
        let state = LazySignalState::new();
        assert!(!state.is_installed());
        assert_eq!(state.install_count(), 0);
        assert_eq!(state.skipped_fast_paths(), 0);

        let calls = AtomicUsize::new(0);
        let skipped = state
            .ensure_installed_if(false, || -> std::result::Result<(), &'static str> {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
            .unwrap();
        assert!(!skipped);
        assert!(!state.is_installed());
        assert_eq!(state.skipped_fast_paths(), 1);
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        let installed = state
            .ensure_installed_if(true, || -> std::result::Result<(), &'static str> {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
            .unwrap();
        assert!(installed);
        assert!(state.is_installed());
        assert_eq!(state.install_count(), 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let second = state
            .ensure_installed(|| -> std::result::Result<(), &'static str> {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
            .unwrap();
        assert!(!second);
        assert_eq!(state.install_count(), 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Subsequent fast-path probes keep counting without touching install.
        let skipped_after = state
            .ensure_installed_if(false, || -> std::result::Result<(), &'static str> {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
            .unwrap();
        assert!(!skipped_after);
        assert_eq!(state.skipped_fast_paths(), 2);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn lazy_signal_state_retries_after_install_failure() {
        let state = LazySignalState::new();
        let err = state
            .ensure_installed(|| -> std::result::Result<(), &'static str> { Err("transient") })
            .unwrap_err();
        assert_eq!(err, "transient");
        assert!(!state.is_installed());
        assert_eq!(state.install_count(), 0);

        let ok = state
            .ensure_installed(|| -> std::result::Result<(), &'static str> { Ok(()) })
            .unwrap();
        assert!(ok);
        assert!(state.is_installed());
        assert_eq!(state.install_count(), 1);
    }

    #[test]
    fn lazy_signal_state_serializes_concurrent_installers() {
        let state = Arc::new(LazySignalState::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let winners = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(std::sync::Barrier::new(4));

        let mut handles = Vec::new();
        for _ in 0..4 {
            let state = Arc::clone(&state);
            let calls = Arc::clone(&calls);
            let winners = Arc::clone(&winners);
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                let did_install = state
                    .ensure_installed(|| -> std::result::Result<(), &'static str> {
                        calls.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    })
                    .unwrap();
                if did_install {
                    winners.fetch_add(1, Ordering::SeqCst);
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(winners.load(Ordering::SeqCst), 1);
        assert_eq!(state.install_count(), 1);
    }

    #[test]
    fn sigpipe_exit_code_and_startup_diagnostics_are_consistent() {
        assert_eq!(sigpipe_exit_code(), 141);
        let fast = startup_diagnostics(&["--version"]);
        assert_eq!(fast.profile, StartupProfile::FastPath);
        assert_eq!(fast.is_linux, cfg!(target_os = "linux"));
        assert_eq!(fast.lean_entry_eligible, cfg!(target_os = "linux"));
        assert!(fast.summary.contains("profile=fast_path"));

        let full = startup_diagnostics(&["run", "app.program"]);
        assert_eq!(full.profile, StartupProfile::FullRuntime);
        assert!(!full.lean_entry_eligible);
        assert!(full.summary.contains("profile=full_runtime"));
    }

    #[cfg(unix)]
    #[test]
    fn lean_write_all_fd_writes_bytes_and_reports_broken_pipe() {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

        let mut fds = [-1; 2];
        // SAFETY: `fds` points to two writable integers initialized by `pipe`.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let (reader, writer) = {
            // SAFETY: `pipe` succeeded and transferred two unique descriptors.
            unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
        };

        let payload = b"lean-linux-entry\n";
        lean_write_all_fd(writer.as_raw_fd(), payload).unwrap();
        let mut received = [0u8; 32];
        // SAFETY: `received` is writable for `received.len()` bytes and `reader` is open.
        let count = unsafe {
            libc::read(
                reader.as_raw_fd(),
                received.as_mut_ptr().cast::<libc::c_void>(),
                received.len(),
            )
        };
        assert_eq!(count, payload.len() as isize);
        assert_eq!(&received[..count as usize], payload);

        drop(reader);
        // Under Rust's standard harness `SIGPIPE` is ignored so this yields EPIPE.
        if current_sigpipe_is_ignored().unwrap_or(false) {
            let error = lean_write_all_fd(writer.as_raw_fd(), b"x").unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
        }
    }

    #[cfg(unix)]
    #[test]
    fn ensure_sigpipe_ignored_sets_sig_ign_in_isolated_child() {
        const HELPER_ENV: &str = "EXECUTE_TEST_SIGPIPE_HELPER";
        const TEST_NAME: &str =
            "platform::lean_startup_tests::ensure_sigpipe_ignored_sets_sig_ign_in_isolated_child";

        if std::env::var_os(HELPER_ENV).is_some() {
            ensure_sigpipe_ignored().expect("ignore SIGPIPE");
            assert!(
                current_sigpipe_is_ignored().expect("query SIGPIPE"),
                "SIGPIPE disposition must be SIG_IGN after ensure_sigpipe_ignored"
            );
            return;
        }

        let output = Command::new(std::env::current_exe().expect("current test exe"))
            .args(["--exact", TEST_NAME, "--nocapture"])
            .env(HELPER_ENV, "1")
            .output()
            .expect("spawn isolated SIGPIPE helper");
        assert!(
            output.status.success(),
            "SIGPIPE helper failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
