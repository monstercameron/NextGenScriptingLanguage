//! Process lookup by exact name and uid under a proc root (#346).
//!
//! Everything here is read-only. The root is `/proc` in production and a
//! temporary fixture tree in tests, so the parsing runs on any platform.
//!
//! Matching rules, for `find`:
//! - A name of at most 15 bytes matches the kernel command name (`comm`) exactly.
//!   `comm` is the program name truncated by the kernel to 15 bytes, so a longer
//!   program name never equals its `comm`.
//! - A name longer than 15 bytes matches the basename of the first argument in
//!   `cmdline` (bounded read). A process that rewrites its own argv can change
//!   what this reports; that is a property of the process, not of this module.
//! - The uid must equal the real uid (first number of the `Uid:` line).

use serde::Serialize;
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Kernel command names are truncated to this many bytes (TASK_COMM_LEN - 1).
pub const COMM_MAX_BYTES: usize = 15;

/// Upper bound on a `stat` read. A stat line is a few hundred bytes.
const STAT_READ_MAX: u64 = 4096;
/// Upper bound on a `status` read. The `Uid:` line sits near the top.
const STATUS_READ_MAX: u64 = 8192;
/// Upper bound on a `cmdline` read. Only the first argument is needed.
const CMDLINE_READ_MAX: u64 = 4096;
/// Maximum `poll` slice for `pidfd` waiting so cancellation stays responsive.
const PIDFD_POLL_SLICE: Duration = Duration::from_millis(50);
/// Maximum sleep slice for fallback polling loops.
const FALLBACK_POLL_SLICE: Duration = Duration::from_millis(25);

/// A process reference that stays meaningful across pid reuse: the pid plus the
/// kernel start time (clock ticks since boot). Re-check it with
/// [`identity_matches`] immediately before signalling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcessIdentity {
    pub pid: u32,
    pub start_time: u64,
}

/// Full identity snapshot of a process read from `/proc/<pid>`.
/// Pairs `pid` and `start_time` (clock ticks since boot) with `ppid`, `uid`,
/// `comm`, optional `exe`, and `cmdline` so callers can pin a process against
/// PID reuse before signalling or waiting.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ProcessSnapshot {
    pub pid: u32,
    pub ppid: u32,
    pub start_time: u64,
    pub uid: u32,
    pub comm: String,
    pub exe: Option<PathBuf>,
    pub cmdline: Vec<String>,
}

impl ProcessSnapshot {
    pub fn identity(&self) -> ProcessIdentity {
        ProcessIdentity {
            pid: self.pid,
            start_time: self.start_time,
        }
    }
}

/// Errors returned by process identity, signalling, and exit-wait operations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProcessError {
    /// Refused to target PID 0 (process group) or PID 1 (init).
    ProtectedPid { pid: u32 },
    /// Unrecognized signal name.
    InvalidSignal { name: String },
    /// Process exists at `pid`, but its `start_time` does not match the pin.
    IdentityMismatch {
        pid: u32,
        expected_start_time: u64,
        actual_start_time: u64,
    },
    /// Invalid argument or unsupported fixture configuration.
    InvalidInput { message: String },
    /// Operation is not supported on this platform.
    Unsupported { message: String },
    /// Cooperative checkpoint stopped waiting due to a deadline timeout.
    Timeout { message: String },
    /// Cooperative checkpoint stopped waiting due to cancellation.
    Cancelled { message: String },
    /// Operating-system error while inspecting, signalling, or waiting.
    Io { message: String },
}

impl fmt::Display for ProcessError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ProtectedPid { pid } => {
                write!(f, "refusing to signal protected pid {pid}")
            }
            Self::InvalidSignal { name } => {
                write!(
                    f,
                    "unsupported signal {name:?}; expected TERM, KILL, INT, HUP, USR1, USR2, STOP, or CONT"
                )
            }
            Self::IdentityMismatch {
                pid,
                expected_start_time,
                actual_start_time,
            } => write!(
                f,
                "pid {pid} start_time mismatch: expected {expected_start_time}, found {actual_start_time} (pid was reused)"
            ),
            Self::InvalidInput { message }
            | Self::Unsupported { message }
            | Self::Timeout { message }
            | Self::Cancelled { message }
            | Self::Io { message } => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for ProcessError {}

/// Supported signals for [`send_signal`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignalKind {
    Term,
    Kill,
    Int,
    Hup,
    Usr1,
    Usr2,
    Stop,
    Cont,
}

impl SignalKind {
    /// Parses a signal name such as `"TERM"`, `"SIGTERM"`, `"HUP"`, or `"SIGHUP"`
    /// (case-insensitive).
    pub fn from_name(name: &str) -> Result<Self, ProcessError> {
        let upper = name.trim().to_ascii_uppercase();
        let short = upper.strip_prefix("SIG").unwrap_or(&upper);
        match short {
            "TERM" => Ok(Self::Term),
            "KILL" => Ok(Self::Kill),
            "INT" => Ok(Self::Int),
            "HUP" => Ok(Self::Hup),
            "USR1" => Ok(Self::Usr1),
            "USR2" => Ok(Self::Usr2),
            "STOP" => Ok(Self::Stop),
            "CONT" => Ok(Self::Cont),
            _ => Err(ProcessError::InvalidSignal {
                name: name.to_string(),
            }),
        }
    }

    /// Canonical signal name including the `SIG` prefix.
    pub fn as_name(self) -> &'static str {
        match self {
            Self::Term => "SIGTERM",
            Self::Kill => "SIGKILL",
            Self::Int => "SIGINT",
            Self::Hup => "SIGHUP",
            Self::Usr1 => "SIGUSR1",
            Self::Usr2 => "SIGUSR2",
            Self::Stop => "SIGSTOP",
            Self::Cont => "SIGCONT",
        }
    }

    /// Platform signal number on Unix.
    #[cfg(unix)]
    pub fn to_raw(self) -> libc::c_int {
        match self {
            Self::Term => libc::SIGTERM,
            Self::Kill => libc::SIGKILL,
            Self::Int => libc::SIGINT,
            Self::Hup => libc::SIGHUP,
            Self::Usr1 => libc::SIGUSR1,
            Self::Usr2 => libc::SIGUSR2,
            Self::Stop => libc::SIGSTOP,
            Self::Cont => libc::SIGCONT,
        }
    }
}

/// Outcome of attempting to deliver a signal via [`send_signal`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignalOutcome {
    Signalled,
    AlreadyExited,
    PermissionDenied,
}

/// Outcome of waiting for a process to exit via [`wait_exit`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitExitOutcome {
    Exited {
        elapsed_ms: u64,
    },
    TimedOut {
        elapsed_ms: u64,
    },
    IdentityMismatch {
        expected_start_time: u64,
        actual_start_time: u64,
    },
}

/// Result of checking a `start_time` pin against a proc root before signalling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignalPinStatus {
    Verified,
    Missing,
}

/// One process as read from the proc root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessEntry {
    pub pid: u32,
    pub ppid: u32,
    /// Real uid from the `Uid:` line of `status`.
    pub uid: u32,
    /// Kernel command name from `stat`, at most 15 bytes (lossy UTF-8).
    pub comm: String,
    /// Start time in clock ticks since boot (field 22 of `stat`).
    pub start_time: u64,
    /// Target of `exe`, when readable (it is not for other users' processes
    /// without privilege, or for kernel threads).
    pub exe: Option<PathBuf>,
}

impl ProcessEntry {
    pub fn identity(&self) -> ProcessIdentity {
        ProcessIdentity {
            pid: self.pid,
            start_time: self.start_time,
        }
    }
}

/// Every process under `proc_root`. A process that vanishes while it is read is
/// skipped. A missing or unreadable root gives an empty list.
pub fn list(proc_root: &Path) -> Vec<ProcessEntry> {
    pid_dirs(proc_root)
        .into_iter()
        .filter_map(|pid| read_core(proc_root, pid))
        .map(|entry| with_exe(proc_root, entry))
        .collect()
}

/// Processes whose matching name equals `exact_name` and whose real uid is `uid`.
/// Matching rules are in the module comment. An empty name matches nothing.
pub fn find(proc_root: &Path, exact_name: &str, uid: u32) -> Vec<ProcessEntry> {
    if exact_name.is_empty() {
        return Vec::new();
    }
    let long_name = exact_name.len() > COMM_MAX_BYTES;
    pid_dirs(proc_root)
        .into_iter()
        .filter_map(|pid| {
            let entry = read_core(proc_root, pid)?;
            if entry.uid != uid {
                return None;
            }
            let matched = if long_name {
                argv0_basename(proc_root, pid).is_some_and(|base| base == exact_name.as_bytes())
            } else {
                entry.comm == exact_name
            };
            matched.then(|| with_exe(proc_root, entry))
        })
        .collect()
}

/// Reads a full identity snapshot for `pid` under `root` (`stat`, `status`,
/// `cmdline`, and optional `exe` symlink). Returns `Ok(None)` for pid 0 or when
/// the process is absent/vanished or its `stat`/`status` cannot be parsed.
pub fn identity(root: &Path, pid: u32) -> Result<Option<ProcessSnapshot>, ProcessError> {
    if pid == 0 {
        return Ok(None);
    }
    let Some(entry) = read_core(root, pid) else {
        return Ok(None);
    };
    let entry = with_exe(root, entry);
    let cmdline = read_cmdline(root, pid);
    Ok(Some(ProcessSnapshot {
        pid: entry.pid,
        ppid: entry.ppid,
        start_time: entry.start_time,
        uid: entry.uid,
        comm: entry.comm,
        exe: entry.exe,
        cmdline,
    }))
}

/// Reads and parses `/proc/<pid>/cmdline` (bounded) into UTF-8 lossy argv
/// strings. Trailing empty segments caused by the terminating NUL are dropped.
pub fn read_cmdline(proc_root: &Path, pid: u32) -> Vec<String> {
    let Some(bytes) = read_bounded(
        &proc_root.join(pid.to_string()).join("cmdline"),
        CMDLINE_READ_MAX,
    ) else {
        return Vec::new();
    };
    let mut args: Vec<String> = bytes
        .split(|&b| b == 0)
        .map(|arg| String::from_utf8_lossy(arg).into_owned())
        .collect();
    while args.last().is_some_and(String::is_empty) {
        args.pop();
    }
    args
}

/// Validates that `pid` is safe to signal (never PID 0 or PID 1, and fits in `i32`).
fn validate_signal_pid(pid: u32) -> Result<i32, ProcessError> {
    if pid == 0 || pid == 1 {
        return Err(ProcessError::ProtectedPid { pid });
    }
    i32::try_from(pid).map_err(|_| ProcessError::InvalidInput {
        message: format!("pid {pid} exceeds platform maximum"),
    })
}

/// Verifies an optional `start_time` pin against `<proc_root>/<pid>/stat`.
/// Returns `Ok(SignalPinStatus::Missing)` if the stat file is absent, or
/// `Err(ProcessError::IdentityMismatch)` when `start_time` differs.
pub fn verify_signal_pin(
    proc_root: &Path,
    pid: u32,
    start_time: Option<u64>,
) -> Result<SignalPinStatus, ProcessError> {
    let Some(expected) = start_time else {
        return Ok(SignalPinStatus::Verified);
    };
    match read_stat(proc_root, pid) {
        None => Ok(SignalPinStatus::Missing),
        Some(stat) if stat.start_time != expected => Err(ProcessError::IdentityMismatch {
            pid,
            expected_start_time: expected,
            actual_start_time: stat.start_time,
        }),
        Some(_) => Ok(SignalPinStatus::Verified),
    }
}

/// Sends `signal` to `pid`, refusing PID 0 and PID 1. When `start_time` is
/// supplied, verifies `/proc/<pid>/stat` before signalling (returning
/// [`ProcessError::IdentityMismatch`] if the PID was reused).
///
/// On Linux, uses `pidfd_open` + `pidfd_send_signal` (falling back to
/// `libc::kill` on `ENOSYS`). On Windows, `Kill`/`Term` call
/// `TerminateProcess` and other signals return [`ProcessError::Unsupported`].
pub fn send_signal(
    pid: u32,
    start_time: Option<u64>,
    signal: SignalKind,
) -> Result<SignalOutcome, ProcessError> {
    send_signal_with_root(Path::new("/proc"), pid, start_time, signal)
}

/// Like [`send_signal`], checking any `start_time` pin under `proc_root`.
/// Non-`/proc` roots are refused because real OS signals cannot target fixture PIDs.
pub fn send_signal_with_root(
    proc_root: &Path,
    pid: u32,
    start_time: Option<u64>,
    signal: SignalKind,
) -> Result<SignalOutcome, ProcessError> {
    let raw_pid = validate_signal_pid(pid)?;
    if proc_root != Path::new("/proc") {
        return Err(ProcessError::InvalidInput {
            message: "real signalling requires proc_root to be /proc".to_string(),
        });
    }
    send_signal_impl(proc_root, pid, raw_pid, start_time, signal)
}

#[cfg(unix)]
fn send_signal_impl(
    proc_root: &Path,
    pid: u32,
    raw_pid: i32,
    start_time: Option<u64>,
    signal: SignalKind,
) -> Result<SignalOutcome, ProcessError> {
    if matches!(
        verify_signal_pin(proc_root, pid, start_time)?,
        SignalPinStatus::Missing
    ) {
        return Ok(SignalOutcome::AlreadyExited);
    }

    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        match pidfd_open(raw_pid) {
            Ok(pidfd) => {
                // Re-verify start_time after acquiring the pidfd so a PID reuse
                // racing between the first stat read and pidfd_open is caught
                // before any signal is sent.
                if matches!(
                    verify_signal_pin(proc_root, pid, start_time)?,
                    SignalPinStatus::Missing
                ) {
                    return Ok(SignalOutcome::AlreadyExited);
                }
                match pidfd_send_signal_raw(pidfd.as_raw_fd(), signal.to_raw()) {
                    Ok(()) => return Ok(SignalOutcome::Signalled),
                    Err(err) => match err.raw_os_error() {
                        Some(libc::ESRCH) => return Ok(SignalOutcome::AlreadyExited),
                        Some(libc::EPERM) => return Ok(SignalOutcome::PermissionDenied),
                        Some(libc::ENOSYS) => {}
                        _ => {
                            return Err(ProcessError::Io {
                                message: format!(
                                    "pidfd_send_signal({pid}, {}): {err}",
                                    signal.as_name()
                                ),
                            });
                        }
                    },
                }
            }
            Err(err) => match err.raw_os_error() {
                Some(libc::ESRCH) => return Ok(SignalOutcome::AlreadyExited),
                Some(libc::EPERM) => return Ok(SignalOutcome::PermissionDenied),
                Some(libc::ENOSYS) => {}
                _ => {
                    return Err(ProcessError::Io {
                        message: format!("pidfd_open({pid}): {err}"),
                    });
                }
            },
        }
    }

    // SAFETY: `raw_pid` is verified to be in 2..=i32::MAX, so kill targets one non-init process.
    if unsafe { libc::kill(raw_pid, signal.to_raw()) } == 0 {
        return Ok(SignalOutcome::Signalled);
    }
    let err = std::io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::ESRCH) => Ok(SignalOutcome::AlreadyExited),
        Some(libc::EPERM) => Ok(SignalOutcome::PermissionDenied),
        _ => Err(ProcessError::Io {
            message: format!("kill({pid}, {}): {err}", signal.as_name()),
        }),
    }
}

#[cfg(windows)]
fn send_signal_impl(
    _proc_root: &Path,
    pid: u32,
    _raw_pid: i32,
    start_time: Option<u64>,
    signal: SignalKind,
) -> Result<SignalOutcome, ProcessError> {
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER,
    };
    use windows_sys::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};

    if start_time.is_some() {
        return Err(ProcessError::Unsupported {
            message: "start_time verification is not supported on Windows".to_string(),
        });
    }
    if !matches!(signal, SignalKind::Term | SignalKind::Kill) {
        return Err(ProcessError::Unsupported {
            message: format!("signal {} is not supported on Windows", signal.as_name()),
        });
    }

    // SAFETY: OpenProcess takes numeric arguments only; any non-null handle is closed below.
    let handle = unsafe { OpenProcess(PROCESS_TERMINATE, 0, pid) };
    if handle.is_null() {
        // SAFETY: GetLastError reads the error set by the immediately preceding OpenProcess call.
        let err = unsafe { GetLastError() };
        return match err {
            ERROR_INVALID_PARAMETER => Ok(SignalOutcome::AlreadyExited),
            ERROR_ACCESS_DENIED => Ok(SignalOutcome::PermissionDenied),
            _ => Err(ProcessError::Io {
                message: format!(
                    "OpenProcess({pid}): {}",
                    std::io::Error::from_raw_os_error(err as i32)
                ),
            }),
        };
    }

    // SAFETY: `handle` is non-null and owned by this function with PROCESS_TERMINATE access.
    let ok = unsafe { TerminateProcess(handle, 1) };
    let last_err = if ok == 0 {
        // SAFETY: GetLastError reads the error set by the immediately preceding TerminateProcess call.
        unsafe { GetLastError() }
    } else {
        0
    };
    // SAFETY: `handle` is non-null, owned by this function, and closed once without further use.
    unsafe { CloseHandle(handle) };
    if ok != 0 {
        Ok(SignalOutcome::Signalled)
    } else {
        match last_err {
            ERROR_INVALID_PARAMETER => Ok(SignalOutcome::AlreadyExited),
            ERROR_ACCESS_DENIED => Ok(SignalOutcome::PermissionDenied),
            _ => Err(ProcessError::Io {
                message: format!(
                    "TerminateProcess({pid}): {}",
                    std::io::Error::from_raw_os_error(last_err as i32)
                ),
            }),
        }
    }
}

#[cfg(not(any(unix, windows)))]
fn send_signal_impl(
    _proc_root: &Path,
    _pid: u32,
    _raw_pid: i32,
    _start_time: Option<u64>,
    signal: SignalKind,
) -> Result<SignalOutcome, ProcessError> {
    Err(ProcessError::Unsupported {
        message: format!(
            "signalling ({}) is not supported on this platform",
            signal.as_name()
        ),
    })
}

/// Waits up to `timeout` for `pid` to exit, calling `checkpoint` between
/// bounded wait slices (<= 50 ms). When `start_time` is provided, checks
/// `/proc/<pid>/stat` and returns [`WaitExitOutcome::IdentityMismatch`] if the
/// PID was reused.
pub fn wait_exit<F>(
    pid: u32,
    start_time: Option<u64>,
    timeout: Duration,
    checkpoint: F,
) -> Result<WaitExitOutcome, ProcessError>
where
    F: FnMut() -> Result<(), ProcessError>,
{
    wait_exit_with_root(Path::new("/proc"), pid, start_time, timeout, checkpoint)
}

/// Like [`wait_exit`], reading process state under `proc_root`. For non-`/proc`
/// fixture roots, polls `<proc_root>/<pid>/stat` directly without invoking
/// `pidfd_open` or `kill(pid, 0)`.
pub fn wait_exit_with_root<F>(
    proc_root: &Path,
    pid: u32,
    start_time: Option<u64>,
    timeout: Duration,
    mut checkpoint: F,
) -> Result<WaitExitOutcome, ProcessError>
where
    F: FnMut() -> Result<(), ProcessError>,
{
    if pid == 0 {
        return Err(ProcessError::ProtectedPid { pid: 0 });
    }
    let raw_pid = i32::try_from(pid).map_err(|_| ProcessError::InvalidInput {
        message: format!("pid {pid} exceeds platform maximum"),
    })?;
    let started = Instant::now();
    let deadline = started
        .checked_add(timeout)
        .unwrap_or_else(|| started + Duration::from_secs(86_400));
    checkpoint()?;

    if proc_root != Path::new("/proc") {
        return wait_exit_fixture(
            proc_root,
            pid,
            start_time,
            started,
            deadline,
            &mut checkpoint,
        );
    }

    wait_exit_live(
        proc_root,
        pid,
        raw_pid,
        start_time,
        started,
        deadline,
        &mut checkpoint,
    )
}

fn elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis().min(u64::MAX as u128) as u64
}

fn check_proc_stat_for_wait(
    proc_root: &Path,
    pid: u32,
    start_time: Option<u64>,
    started: Instant,
) -> Option<WaitExitOutcome> {
    match read_stat(proc_root, pid) {
        None => Some(WaitExitOutcome::Exited {
            elapsed_ms: elapsed_ms(started),
        }),
        Some(stat) => {
            if let Some(expected) = start_time {
                if stat.start_time != expected {
                    return Some(WaitExitOutcome::IdentityMismatch {
                        expected_start_time: expected,
                        actual_start_time: stat.start_time,
                    });
                }
            }
            if stat.state == 'Z' {
                return Some(WaitExitOutcome::Exited {
                    elapsed_ms: elapsed_ms(started),
                });
            }
            None
        }
    }
}

fn wait_exit_fixture<F>(
    proc_root: &Path,
    pid: u32,
    start_time: Option<u64>,
    started: Instant,
    deadline: Instant,
    checkpoint: &mut F,
) -> Result<WaitExitOutcome, ProcessError>
where
    F: FnMut() -> Result<(), ProcessError>,
{
    loop {
        checkpoint()?;
        if let Some(outcome) = check_proc_stat_for_wait(proc_root, pid, start_time, started) {
            return Ok(outcome);
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(WaitExitOutcome::TimedOut {
                elapsed_ms: elapsed_ms(started),
            });
        }
        std::thread::sleep(
            deadline
                .saturating_duration_since(now)
                .min(FALLBACK_POLL_SLICE),
        );
    }
}

#[cfg(unix)]
fn wait_exit_live<F>(
    proc_root: &Path,
    pid: u32,
    raw_pid: i32,
    start_time: Option<u64>,
    started: Instant,
    deadline: Instant,
    checkpoint: &mut F,
) -> Result<WaitExitOutcome, ProcessError>
where
    F: FnMut() -> Result<(), ProcessError>,
{
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        if let Some(outcome) = check_proc_stat_for_wait(proc_root, pid, start_time, started) {
            return Ok(outcome);
        }
        match pidfd_open(raw_pid) {
            Ok(pidfd) => {
                // Re-verify start_time and zombie state after acquiring pidfd so
                // a PID reuse racing with pidfd_open is detected cleanly.
                if let Some(outcome) = check_proc_stat_for_wait(proc_root, pid, start_time, started)
                {
                    return Ok(outcome);
                }
                let mut pfd = libc::pollfd {
                    fd: pidfd.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                loop {
                    checkpoint()?;
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    let slice = remaining.min(PIDFD_POLL_SLICE);
                    let slice_ms = slice.as_millis().min(libc::c_int::MAX as u128) as libc::c_int;
                    pfd.revents = 0;
                    // SAFETY: `pfd` points to one initialized pollfd referencing live `pidfd`.
                    let ret = unsafe { libc::poll(&mut pfd, 1, slice_ms) };
                    if ret > 0 {
                        if (pfd.revents & libc::POLLNVAL) != 0 {
                            return Err(ProcessError::Io {
                                message: format!("poll on pidfd for pid {pid} returned POLLNVAL"),
                            });
                        }
                        if (pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
                            return Ok(WaitExitOutcome::Exited {
                                elapsed_ms: elapsed_ms(started),
                            });
                        }
                    } else if ret < 0 {
                        let err = std::io::Error::last_os_error();
                        if err.raw_os_error() == Some(libc::EINTR) {
                            continue;
                        }
                        return Err(ProcessError::Io {
                            message: format!("poll on pidfd for pid {pid}: {err}"),
                        });
                    }
                    if Instant::now() >= deadline {
                        return Ok(WaitExitOutcome::TimedOut {
                            elapsed_ms: elapsed_ms(started),
                        });
                    }
                }
            }
            Err(err) => match err.raw_os_error() {
                Some(libc::ESRCH) => {
                    return Ok(WaitExitOutcome::Exited {
                        elapsed_ms: elapsed_ms(started),
                    });
                }
                Some(libc::ENOSYS) | Some(libc::EPERM) | Some(libc::EINVAL) => {}
                _ => {
                    return Err(ProcessError::Io {
                        message: format!("pidfd_open({pid}): {err}"),
                    });
                }
            },
        }
    }

    wait_exit_unix_poll(
        proc_root, pid, raw_pid, start_time, started, deadline, checkpoint,
    )
}

#[cfg(unix)]
fn wait_exit_unix_poll<F>(
    proc_root: &Path,
    pid: u32,
    raw_pid: i32,
    start_time: Option<u64>,
    started: Instant,
    deadline: Instant,
    checkpoint: &mut F,
) -> Result<WaitExitOutcome, ProcessError>
where
    F: FnMut() -> Result<(), ProcessError>,
{
    let has_proc = proc_root.exists();
    if start_time.is_some() && !has_proc {
        return Err(ProcessError::Unsupported {
            message: "start_time verification requires /proc".to_string(),
        });
    }
    loop {
        checkpoint()?;
        if has_proc {
            if let Some(outcome) = check_proc_stat_for_wait(proc_root, pid, start_time, started) {
                return Ok(outcome);
            }
        }
        // SAFETY: signal 0 only probes existence; `raw_pid` is verified positive (1..=i32::MAX).
        if unsafe { libc::kill(raw_pid, 0) } != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ESRCH) {
                return Ok(WaitExitOutcome::Exited {
                    elapsed_ms: elapsed_ms(started),
                });
            }
            if err.raw_os_error() != Some(libc::EPERM) {
                return Err(ProcessError::Io {
                    message: format!("kill({pid}, 0): {err}"),
                });
            }
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(WaitExitOutcome::TimedOut {
                elapsed_ms: elapsed_ms(started),
            });
        }
        std::thread::sleep(
            deadline
                .saturating_duration_since(now)
                .min(FALLBACK_POLL_SLICE),
        );
    }
}

#[cfg(windows)]
fn wait_exit_live<F>(
    _proc_root: &Path,
    pid: u32,
    _raw_pid: i32,
    start_time: Option<u64>,
    started: Instant,
    deadline: Instant,
    checkpoint: &mut F,
) -> Result<WaitExitOutcome, ProcessError>
where
    F: FnMut() -> Result<(), ProcessError>,
{
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER,
    };
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    const STILL_ACTIVE_EXIT_CODE: u32 = 259;

    if start_time.is_some() {
        return Err(ProcessError::Unsupported {
            message: "start_time verification is not supported on Windows".to_string(),
        });
    }

    loop {
        checkpoint()?;
        // SAFETY: OpenProcess takes numeric arguments only; any non-null handle is closed below.
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            // SAFETY: GetLastError reads the error set by the immediately preceding OpenProcess call.
            let err = unsafe { GetLastError() };
            match err {
                ERROR_INVALID_PARAMETER => {
                    return Ok(WaitExitOutcome::Exited {
                        elapsed_ms: elapsed_ms(started),
                    });
                }
                ERROR_ACCESS_DENIED => {}
                _ => {
                    return Err(ProcessError::Io {
                        message: format!(
                            "OpenProcess({pid}): {}",
                            std::io::Error::from_raw_os_error(err as i32)
                        ),
                    });
                }
            }
        } else {
            let mut exit_code: u32 = 0;
            // SAFETY: `handle` is valid and `exit_code` points to initialized stack memory.
            let ok = unsafe { GetExitCodeProcess(handle, &mut exit_code) };
            let last_err = if ok == 0 {
                // SAFETY: GetLastError reads the error set by the immediately preceding GetExitCodeProcess call.
                unsafe { GetLastError() }
            } else {
                0
            };
            // SAFETY: `handle` is non-null, owned by this function, and closed once without further use.
            unsafe { CloseHandle(handle) };
            if ok == 0 {
                return Err(ProcessError::Io {
                    message: format!(
                        "GetExitCodeProcess({pid}): {}",
                        std::io::Error::from_raw_os_error(last_err as i32)
                    ),
                });
            }
            if exit_code != STILL_ACTIVE_EXIT_CODE {
                return Ok(WaitExitOutcome::Exited {
                    elapsed_ms: elapsed_ms(started),
                });
            }
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(WaitExitOutcome::TimedOut {
                elapsed_ms: elapsed_ms(started),
            });
        }
        std::thread::sleep(
            deadline
                .saturating_duration_since(now)
                .min(FALLBACK_POLL_SLICE),
        );
    }
}

#[cfg(not(any(unix, windows)))]
fn wait_exit_live<F>(
    _proc_root: &Path,
    _pid: u32,
    _raw_pid: i32,
    _start_time: Option<u64>,
    _started: Instant,
    _deadline: Instant,
    _checkpoint: &mut F,
) -> Result<WaitExitOutcome, ProcessError>
where
    F: FnMut() -> Result<(), ProcessError>,
{
    Err(ProcessError::Unsupported {
        message: "waiting for process exit is not supported on this platform".to_string(),
    })
}

#[cfg(target_os = "linux")]
fn pidfd_open(pid: libc::pid_t) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd;
    // SAFETY: SYS_pidfd_open takes integer pid and flags (0) with no pointer arguments.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0 as libc::c_uint) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: SYS_pidfd_open succeeded and returned a fresh, uniquely owned fd.
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd as libc::c_int) })
}

#[cfg(target_os = "linux")]
fn pidfd_send_signal_raw(pidfd: std::os::fd::RawFd, sig: libc::c_int) -> std::io::Result<()> {
    // SAFETY: SYS_pidfd_send_signal sends `sig` to `pidfd` with a null siginfo_t* and flags 0.
    let res = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd,
            sig,
            std::ptr::null::<libc::siginfo_t>(),
            0 as libc::c_uint,
        )
    };
    if res < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// True when the process with this pid still has the recorded start time.
/// Use it right before a signal. Pid reuse changes the start time, so a false
/// result means the pid now names a different process. Prefer [`send_signal`]
/// with `start_time`, which uses a `pidfd` on Linux.
pub fn identity_matches(proc_root: &Path, identity: ProcessIdentity) -> bool {
    read_core(proc_root, identity.pid).is_some_and(|e| e.start_time == identity.start_time)
}

/// Numeric entries of the proc root, as pids. Non-numeric names such as `self`,
/// `sys` or `net` are not processes and are skipped. Pid 0 is not a process.
fn pid_dirs(proc_root: &Path) -> Vec<u32> {
    let Ok(read_dir) = fs::read_dir(proc_root) else {
        return Vec::new();
    };
    read_dir
        .filter_map(|dirent| dirent.ok())
        .filter_map(|dirent| parse_pid(&dirent.file_name()))
        .collect()
}

fn parse_pid(name: &OsStr) -> Option<u32> {
    let text = name.to_str()?;
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse::<u32>().ok().filter(|&pid| pid != 0)
}

/// Reads `stat` and `status`. Returns None when either is missing or unparsable,
/// which covers a process that exited during the read. `exe` is left empty.
fn read_core(proc_root: &Path, pid: u32) -> Option<ProcessEntry> {
    let dir = proc_root.join(pid.to_string());
    let stat = read_stat(proc_root, pid)?;
    let uid = parse_uid(&read_bounded(&dir.join("status"), STATUS_READ_MAX)?)?;
    Some(ProcessEntry {
        pid,
        ppid: stat.ppid,
        uid,
        comm: stat.comm,
        start_time: stat.start_time,
        exe: None,
    })
}

fn read_stat(proc_root: &Path, pid: u32) -> Option<Stat> {
    let path = proc_root.join(pid.to_string()).join("stat");
    parse_stat(&read_bounded(&path, STAT_READ_MAX)?)
}

fn with_exe(proc_root: &Path, mut entry: ProcessEntry) -> ProcessEntry {
    entry.exe = fs::read_link(proc_root.join(entry.pid.to_string()).join("exe")).ok();
    entry
}

struct Stat {
    comm: String,
    state: char,
    ppid: u32,
    start_time: u64,
}

/// `pid (comm) state ppid ...`. The command name may contain spaces and
/// parentheses, so everything after the LAST ')' is positional.
fn parse_stat(bytes: &[u8]) -> Option<Stat> {
    let open = bytes.iter().position(|&b| b == b'(')?;
    let close = bytes.iter().rposition(|&b| b == b')')?;
    if close <= open {
        return None;
    }
    let comm = String::from_utf8_lossy(&bytes[open + 1..close]).into_owned();
    let rest = std::str::from_utf8(bytes.get(close + 1..)?).ok()?;
    // rest begins at field 3 (state). Field k is index k - 3.
    let mut fields = rest.split_ascii_whitespace();
    let state = fields.next()?.chars().next()?; // field 3
    let ppid = fields.next()?.parse::<u32>().ok()?; // field 4
    let start_time = fields.nth(17)?.parse::<u64>().ok()?; // field 22
    Some(Stat {
        comm,
        state,
        ppid,
        start_time,
    })
}

/// First number on the `Uid:` line (real uid).
fn parse_uid(bytes: &[u8]) -> Option<u32> {
    for line in bytes.split(|&b| b == b'\n') {
        if let Some(rest) = line.strip_prefix(b"Uid:") {
            let first = rest
                .split(|b| b.is_ascii_whitespace())
                .find(|field| !field.is_empty())?;
            return std::str::from_utf8(first).ok()?.parse::<u32>().ok();
        }
    }
    None
}

/// Basename of the first NUL-terminated argument in `cmdline`, as raw bytes.
/// Kernel threads have an empty `cmdline` and give None.
fn argv0_basename(proc_root: &Path, pid: u32) -> Option<Vec<u8>> {
    let bytes = read_bounded(
        &proc_root.join(pid.to_string()).join("cmdline"),
        CMDLINE_READ_MAX,
    )?;
    let argv0 = bytes.split(|&b| b == 0).next()?;
    let base = argv0.rsplit(|&b| b == b'/').next()?;
    if base.is_empty() {
        return None;
    }
    Some(base.to_vec())
}

/// Reads at most `max` bytes. Any error, including a vanished process, is None.
fn read_bounded(path: &Path, max: u64) -> Option<Vec<u8>> {
    let file = File::open(path).ok()?;
    let mut buf = Vec::new();
    file.take(max).read_to_end(&mut buf).ok()?;
    Some(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stat_bytes(pid: u32, comm: &str, ppid: u32, start: u64) -> Vec<u8> {
        format!("{pid} ({comm}) S {ppid} 1 1 0 -1 4194560 0 0 0 0 0 0 0 0 20 0 1 0 {start} 0 0\n")
            .into_bytes()
    }

    fn status_bytes(uid: u32) -> Vec<u8> {
        format!(
            "Name:\tfake\nState:\tS (sleeping)\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\nGid:\t{uid}\n"
        )
        .into_bytes()
    }

    /// Writes one fake process. `cmdline` is written verbatim.
    fn add_proc(
        root: &Path,
        pid: u32,
        comm: &str,
        ppid: u32,
        uid: u32,
        start: u64,
        cmdline: &[u8],
    ) {
        let dir = root.join(pid.to_string());
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("stat"), stat_bytes(pid, comm, ppid, start)).unwrap();
        fs::write(dir.join("status"), status_bytes(uid)).unwrap();
        fs::write(dir.join("cmdline"), cmdline).unwrap();
    }

    fn pids(entries: &[ProcessEntry]) -> Vec<u32> {
        let mut out: Vec<u32> = entries.iter().map(|e| e.pid).collect();
        out.sort_unstable();
        out
    }

    #[test]
    fn ordinary_process_is_listed_and_found() {
        let dir = tempfile::tempdir().unwrap();
        add_proc(
            dir.path(),
            100,
            "sleeper",
            1,
            1000,
            555,
            b"/usr/bin/sleeper\0-n\0",
        );

        let all = list(dir.path());
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].pid, 100);
        assert_eq!(all[0].ppid, 1);
        assert_eq!(all[0].uid, 1000);
        assert_eq!(all[0].comm, "sleeper");
        assert_eq!(all[0].start_time, 555);
        assert_eq!(
            all[0].identity(),
            ProcessIdentity {
                pid: 100,
                start_time: 555
            }
        );

        let found = find(dir.path(), "sleeper", 1000);
        assert_eq!(pids(&found), vec![100]);
        assert!(
            find(dir.path(), "sleep", 1000).is_empty(),
            "prefix must not match"
        );
        assert!(find(dir.path(), "", 1000).is_empty());
    }

    #[test]
    fn comm_with_parentheses_and_spaces_is_split_at_last_paren() {
        let dir = tempfile::tempdir().unwrap();
        add_proc(dir.path(), 101, "a) (b c", 7, 1000, 9, b"");

        let all = list(dir.path());
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].comm, "a) (b c");
        assert_eq!(all[0].ppid, 7);
        assert_eq!(all[0].start_time, 9);
        assert_eq!(pids(&find(dir.path(), "a) (b c", 1000)), vec![101]);
    }

    #[test]
    fn truncated_comm_matches_long_name_through_cmdline() {
        let dir = tempfile::tempdir().unwrap();
        // The kernel stored only the first 15 bytes of the program name.
        add_proc(
            dir.path(),
            200,
            "abcdefghijklmno",
            1,
            1000,
            10,
            b"/opt/abcdefghijklmnopqrs\0--flag\0",
        );
        // Same comm, but argv0 is a different program: must not match the long name.
        add_proc(
            dir.path(),
            201,
            "abcdefghijklmno",
            1,
            1000,
            11,
            b"/usr/bin/other\0",
        );

        let long = find(dir.path(), "abcdefghijklmnopqrs", 1000);
        assert_eq!(pids(&long), vec![200]);

        // A 15-byte name is matched against comm, so both processes match it.
        let short = find(dir.path(), "abcdefghijklmno", 1000);
        assert_eq!(pids(&short), vec![200, 201]);
    }

    #[test]
    fn same_name_under_different_uids_is_split_by_uid() {
        let dir = tempfile::tempdir().unwrap();
        add_proc(dir.path(), 300, "worker", 1, 1000, 1, b"worker\0");
        add_proc(dir.path(), 301, "worker", 1, 0, 2, b"worker\0");

        assert_eq!(pids(&find(dir.path(), "worker", 1000)), vec![300]);
        assert_eq!(pids(&find(dir.path(), "worker", 0)), vec![301]);
        assert!(find(dir.path(), "worker", 4242).is_empty());
        assert_eq!(pids(&list(dir.path())), vec![300, 301]);
    }

    #[test]
    fn kernel_thread_with_empty_cmdline_matches_by_comm_only() {
        let dir = tempfile::tempdir().unwrap();
        add_proc(dir.path(), 2, "kthreadd", 0, 0, 3, b"");

        assert_eq!(pids(&find(dir.path(), "kthreadd", 0)), vec![2]);
        assert!(find(dir.path(), "kthreadd-with-a-long-name", 0).is_empty());
        let all = list(dir.path());
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].ppid, 0);
    }

    #[test]
    fn vanished_process_with_stat_but_no_status_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        add_proc(dir.path(), 400, "ghost", 1, 1000, 77, b"ghost\0");
        fs::remove_file(dir.path().join("400").join("status")).unwrap();
        add_proc(dir.path(), 401, "live", 1, 1000, 78, b"live\0");

        assert_eq!(pids(&list(dir.path())), vec![401]);
        assert!(find(dir.path(), "ghost", 1000).is_empty());
        assert_eq!(pids(&find(dir.path(), "live", 1000)), vec![401]);
    }

    #[test]
    fn non_numeric_directories_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        add_proc(dir.path(), 500, "real", 1, 1000, 5, b"real\0");
        // Non-numeric names that hold a complete fake process: must be ignored.
        for name in ["self", "sys", "net", "12a"] {
            let sub = dir.path().join(name);
            fs::create_dir_all(&sub).unwrap();
            fs::write(sub.join("stat"), stat_bytes(999, "fake", 1, 1)).unwrap();
            fs::write(sub.join("status"), status_bytes(1000)).unwrap();
        }

        assert_eq!(pids(&list(dir.path())), vec![500]);
        assert!(find(dir.path(), "fake", 1000).is_empty());
    }

    #[test]
    fn missing_root_gives_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let absent = dir.path().join("no-such-proc");
        assert!(list(&absent).is_empty());
        assert!(find(&absent, "anything", 0).is_empty());
    }

    #[test]
    fn identity_detects_pid_reuse() {
        let dir = tempfile::tempdir().unwrap();
        add_proc(dir.path(), 600, "svc", 1, 1000, 42, b"svc\0");
        let id = ProcessIdentity {
            pid: 600,
            start_time: 42,
        };

        assert!(identity_matches(dir.path(), id));
        assert!(!identity_matches(
            dir.path(),
            ProcessIdentity {
                pid: 600,
                start_time: 43
            }
        ));
        assert!(!identity_matches(
            dir.path(),
            ProcessIdentity {
                pid: 601,
                start_time: 42
            }
        ));

        // The pid is reused by a different process with a new start time.
        add_proc(dir.path(), 600, "other", 1, 1000, 99, b"other\0");
        assert!(!identity_matches(dir.path(), id));
    }

    #[test]
    fn parse_uid_takes_first_number_of_uid_line() {
        assert_eq!(parse_uid(b"Uid:\t1000\t0\t0\t0\n"), Some(1000));
        assert_eq!(parse_uid(b"Name:\tx\nUid:  7 7 7 7\n"), Some(7));
        assert_eq!(parse_uid(b"Name:\tx\n"), None);
    }

    #[test]
    fn identity_reads_stat_status_and_cmdline() {
        let dir = tempfile::tempdir().unwrap();
        add_proc(
            dir.path(),
            700,
            "worker",
            1,
            1000,
            12345,
            b"/usr/bin/worker\0--port\08080\0",
        );

        let snap = identity(dir.path(), 700).unwrap().unwrap();
        assert_eq!(snap.pid, 700);
        assert_eq!(snap.ppid, 1);
        assert_eq!(snap.uid, 1000);
        assert_eq!(snap.comm, "worker");
        assert_eq!(snap.start_time, 12345);
        assert_eq!(snap.cmdline, vec!["/usr/bin/worker", "--port", "8080"]);
        assert_eq!(
            snap.identity(),
            ProcessIdentity {
                pid: 700,
                start_time: 12345
            }
        );
        assert_eq!(identity(dir.path(), 0).unwrap(), None);
        assert_eq!(identity(dir.path(), 701).unwrap(), None);
    }

    #[test]
    fn signal_kind_parses_short_and_prefixed_names() {
        assert_eq!(SignalKind::from_name("TERM"), Ok(SignalKind::Term));
        assert_eq!(SignalKind::from_name("sigterm"), Ok(SignalKind::Term));
        assert_eq!(SignalKind::from_name("KILL"), Ok(SignalKind::Kill));
        assert_eq!(SignalKind::from_name("SIGKILL"), Ok(SignalKind::Kill));
        assert_eq!(SignalKind::from_name("INT"), Ok(SignalKind::Int));
        assert_eq!(SignalKind::from_name("HUP"), Ok(SignalKind::Hup));
        assert_eq!(SignalKind::from_name("sighup"), Ok(SignalKind::Hup));
        assert_eq!(SignalKind::from_name("USR1"), Ok(SignalKind::Usr1));
        assert_eq!(SignalKind::from_name("SIGUSR2"), Ok(SignalKind::Usr2));
        assert_eq!(SignalKind::from_name("STOP"), Ok(SignalKind::Stop));
        assert_eq!(SignalKind::from_name("SIGCONT"), Ok(SignalKind::Cont));
        assert!(matches!(
            SignalKind::from_name("NOPE"),
            Err(ProcessError::InvalidSignal { .. })
        ));
    }

    #[test]
    fn send_signal_refuses_pid_zero_and_one() {
        assert!(matches!(
            send_signal(0, None, SignalKind::Term),
            Err(ProcessError::ProtectedPid { pid: 0 })
        ));
        assert!(matches!(
            send_signal(1, None, SignalKind::Kill),
            Err(ProcessError::ProtectedPid { pid: 1 })
        ));
    }

    #[test]
    fn wait_exit_fixture_detects_zombie_and_identity_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let pid_dir = dir.path().join("800");
        fs::create_dir_all(&pid_dir).unwrap();
        let zombie_stat = b"800 (sleeper) Z 1 1 1 0 -1 4194560 0 0 0 0 0 0 0 0 20 0 1 0 555 0 0\n";
        fs::write(pid_dir.join("stat"), zombie_stat).unwrap();

        let exited = wait_exit_with_root(
            dir.path(),
            800,
            Some(555),
            Duration::from_millis(50),
            || Ok(()),
        )
        .unwrap();
        assert!(matches!(exited, WaitExitOutcome::Exited { .. }));

        let mismatch = wait_exit_with_root(
            dir.path(),
            800,
            Some(999),
            Duration::from_millis(50),
            || Ok(()),
        )
        .unwrap();
        assert_eq!(
            mismatch,
            WaitExitOutcome::IdentityMismatch {
                expected_start_time: 999,
                actual_start_time: 555,
            }
        );
    }
}
