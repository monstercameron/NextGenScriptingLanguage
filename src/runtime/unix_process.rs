// Unix child-process management, parent-death containment, and terminal handoff.
// (This file is pulled into `src/runtime.rs` via `include!`, so keep plain comments.)
//
// `posix_spawn` vs `pre_exec` (issues #272 and #573):
//
// `std::process::Command` uses `posix_spawn` (glibc's `CLONE_VM | CLONE_VFORK | SIGCHLD`
// helper on Linux) only when no `pre_exec` hook is attached. When eligible, `posix_spawn`
// handles all of the following without falling back to `fork+exec`:
//
// - Process-group isolation (`Command::process_group(0)` -> `POSIX_SPAWN_SETPGROUP`).
// - Standard descriptor wiring (`Stdio::null`, `piped`, `inherit`, `OwnedFd`/`File` ->
//   `posix_spawn_file_actions_adddup2` / `addopen` / `addclose`).
// - Environment inheritance (no `env`/`env_clear`, zero-copy `environ`) and environment
//   overlays (`env`/`env_clear`/`envs`, including `EXECUTE_IDEMPOTENCY_KEY`, issue #535).
// - Custom `argv[0]` (`Command::arg0`).
// - Working directory (`src/working_dir.rs`): `WorkingDirectory::plain` passes a path and
//   `WorkingDirectory::open` on Linux passes `/proc/self/fd/{fd}` to `Command::current_dir`
//   when `/proc/self/fd` is available, preserving inode pinning across renames and symlink
//   swaps via `posix_spawn_file_actions_addchdir_np`. It falls back to `pre_exec(fchdir)`
//   only when `/proc/self/fd` is absent or on non-Linux Unix targets.
//
// Remaining `pre_exec` hooks that force `fork+exec`:
//
// - Parent-death signal (`bind_parent_death_signal_with` below): Linux-only `pre_exec`
//   calling `prctl(PR_SET_PDEATHSIG, signal)` and verifying `getppid() != parent`
//   (issue #523). `std::process::Command` and `posix_spawn` expose no parent-death
//   attribute, so this intentionally forces `fork+exec` on Linux where attached
//   (`src/runtime/unix_listener.rs` and native stages in `src/runtime/spawn.rs`).
// - Interactive terminal handoff (`TerminalForeground::begin` below): installs `pre_exec`
//   only when `interactively` is requested AND `isatty(STDIN_FILENO) == 1`. Non-terminal
//   launches return `None` with no `pre_exec`. For real terminals, `pre_exec` atomically
//   runs `setpgid(0, 0)`, `tcsetpgrp(STDIN_FILENO, getpid())`, and resets `SIGTTOU` to
//   `SIG_DFL` (the parent holds `SIGTTOU` ignored across the handoff). Removing it would
//   require a raw `posix_spawn` path with Linux/glibc 2.35+ `posix_spawnattr_tcsetpgrp_np`
//   plus `POSIX_SPAWN_SETPGROUP`/`POSIX_SPAWN_SETSIGDEF`; interactive commands run at human
//   speed and are off the spawn hot path.
// - Confirmed executable pinning (`src/capabilities.rs`) and policy resource limits
//   (`setrlimit` in `src/capabilities.rs`).

/// The Unix launch mechanism selected for a `std::process::Command` (issues #272 and #573).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchBackend {
    /// No `pre_exec` hook is attached; `std::process::Command` uses `posix_spawn`.
    PosixSpawn,
    /// At least one `pre_exec` hook is attached, forcing `fork+exec`.
    ForkExec,
}

impl LaunchBackend {
    /// Stable lowercase identifier for diagnostics, traces, and benchmarks.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PosixSpawn => "posix_spawn",
            Self::ForkExec => "fork_exec",
        }
    }
}

/// Caller-supplied launch requirements that `std::process::Command` cannot introspect.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LaunchFlags {
    pub process_group_zero: bool,
    pub interactive_tty: bool,
    pub fchdir_fallback: bool,
    pub pinned_executable: bool,
    pub resource_limits: bool,
    pub parent_death_signal: bool,
    pub fd_actions: bool,
}

impl LaunchFlags {
    /// Flags for an ordinary non-interactive command with no `pre_exec` hooks.
    pub const fn ordinary() -> Self {
        Self {
            process_group_zero: false,
            interactive_tty: false,
            fchdir_fallback: false,
            pinned_executable: false,
            resource_limits: false,
            parent_death_signal: false,
            fd_actions: false,
        }
    }
}

/// Audited `posix_spawn` eligibility summary for a configured Unix command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LaunchEligibility {
    pub process_group_zero: bool,
    pub descriptor_cwd: bool,
    pub env_overlay: bool,
    pub fd_actions: bool,
    pub interactive_tty: bool,
    pub fchdir_fallback: bool,
    pub pinned_executable: bool,
    pub resource_limits: bool,
    pub parent_death_signal: bool,
}

impl LaunchEligibility {
    /// Whether any containment or runtime requirement forces a `pre_exec` hook.
    pub const fn requires_pre_exec(&self) -> bool {
        self.interactive_tty
            || self.fchdir_fallback
            || self.pinned_executable
            || self.resource_limits
            || self.parent_death_signal
    }

    /// The launch backend expected for a command with these properties.
    pub const fn backend(&self) -> LaunchBackend {
        if self.requires_pre_exec() {
            LaunchBackend::ForkExec
        } else {
            LaunchBackend::PosixSpawn
        }
    }

    /// Deterministic reason tags explaining why `fork+exec` is required, if it is.
    pub fn fallback_reasons(&self) -> Vec<&'static str> {
        let mut reasons = Vec::new();
        if self.interactive_tty {
            reasons.push("interactive_tty");
        }
        if self.fchdir_fallback {
            reasons.push("fchdir_fallback");
        }
        if self.pinned_executable {
            reasons.push("pinned_executable");
        }
        if self.resource_limits {
            reasons.push("resource_limits");
        }
        if self.parent_death_signal {
            reasons.push("parent_death_signal");
        }
        reasons
    }
}

/// Whether `command` sets a Linux `/proc/self/fd/<fd>` working directory path, keeping
/// inode pinning eligible for `posix_spawn_file_actions_addchdir_np` (issue #573).
pub fn command_uses_descriptor_cwd(command: &std::process::Command) -> bool {
    #[cfg(target_os = "linux")]
    {
        command.get_current_dir().is_some_and(|dir| {
            dir.strip_prefix("/proc/self/fd")
                .ok()
                .and_then(|rest| rest.to_str())
                .is_some_and(|fd| !fd.is_empty() && fd.bytes().all(|byte| byte.is_ascii_digit()))
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = command;
        false
    }
}

/// Whether a command configured by `WorkingDirectory::apply` fell back to `pre_exec(fchdir)`.
///
/// Only meaningful after `WorkingDirectory::apply` has been called, because an unconfigured
/// `std::process::Command` also reports `get_current_dir() == None` when inheriting cwd.
pub fn command_uses_fchdir_fallback(command: &std::process::Command) -> bool {
    command.get_current_dir().is_none()
}

/// Whether `command` applies explicit environment mutations (`env`, `env_remove`, `env_clear`)
/// rather than inheriting `environ` directly. Environment mutations remain `posix_spawn`-eligible.
pub fn command_has_env_changes(command: &std::process::Command) -> bool {
    command.get_envs().next().is_some()
}

/// Classify a configured Unix `std::process::Command` as `posix_spawn` or `fork+exec`.
pub fn classify_command_launch(
    command: &std::process::Command,
    flags: LaunchFlags,
) -> LaunchEligibility {
    LaunchEligibility {
        process_group_zero: flags.process_group_zero,
        descriptor_cwd: command_uses_descriptor_cwd(command),
        env_overlay: command_has_env_changes(command),
        fd_actions: flags.fd_actions,
        interactive_tty: flags.interactive_tty,
        fchdir_fallback: flags.fchdir_fallback,
        pinned_executable: flags.pinned_executable,
        resource_limits: flags.resource_limits,
        parent_death_signal: flags.parent_death_signal,
    }
}

/// Ask the kernel to SIGKILL a long-lived child when this interpreter dies, so a SIGKILLed
/// or aborted `execute` cannot leave a listener producer running (issue #523). Linux only;
/// other Unix targets keep the Drop-time group kill (see the macOS `kqueue` and pipe-EOF
/// helpers below).
///
/// This needs a `pre_exec` hook, which makes the standard library fork instead of using
/// posix_spawn, so callers must weigh the per-spawn cost (#573). PR_SET_PDEATHSIG fires when
/// the spawning thread exits, so the caller must spawn from a thread that outlives the child.
/// Only the direct child is covered; a grandchild that leaves its group or session is not.
fn bind_parent_death_signal(command: &mut std::process::Command) {
    bind_parent_death_signal_with(command, libc::SIGKILL);
}

/// Like [`bind_parent_death_signal`], but delivers `signal` instead of `SIGKILL` when the
/// spawning thread dies (for example `SIGTERM` for native stages so cooperative commands can
/// clean up before exit). Linux only; no-op on other Unix targets.
///
/// Because `PR_SET_PDEATHSIG` tracks the *spawning OS thread* (not the whole process), callers
/// must ensure the spawning thread outlives the child — either by waiting synchronously on the
/// same thread (as `execute_group_from` does) or by spawning from a process-lifetime owner
/// thread (as `worker_backend` does).
#[cfg(target_os = "linux")]
fn bind_parent_death_signal_with(command: &mut std::process::Command, signal: libc::c_int) {
    use std::os::unix::process::CommandExt;
    let parent = std::process::id() as libc::pid_t;
    // SAFETY: runs in the forked child before exec; calls only async-signal-safe prctl/getppid.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, signal as libc::c_ulong) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            // The parent may have died between fork and prctl. In that case the signal was
            // never armed, so refuse to start the applet.
            if libc::getppid() != parent {
                return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
fn bind_parent_death_signal_with(_command: &mut std::process::Command, _signal: libc::c_int) {}

/// Mark this process as a Linux child subreaper so orphaned descendants are reparented here
/// instead of escaping directly to PID 1 (issue #523).
///
/// Returns `Ok(true)` when enabled, `Ok(false)` when unsupported (non-Linux or kernels older
/// than 3.4 returning `EINVAL`), or the underlying OS error otherwise.
///
/// Only enable this in dedicated supervisor processes (such as `run --init`) that reap
/// arbitrary orphaned children with `waitpid(-1)`. Enabling it inside an embedding host or
/// normal runtime without a global reaper loop would leave exited reparented grandchildren
/// as zombies until the host exits.
#[cfg(target_os = "linux")]
#[allow(dead_code)]
fn enable_child_subreaper() -> std::io::Result<bool> {
    // SAFETY: prctl with PR_SET_CHILD_SUBREAPER takes integer flags and no pointers.
    if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } == 0 {
        return Ok(true);
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::EINVAL) {
        return Ok(false);
    }
    Err(error)
}

#[cfg(all(unix, not(target_os = "linux")))]
#[allow(dead_code)]
fn enable_child_subreaper() -> std::io::Result<bool> {
    Ok(false)
}

/// Query whether this process is currently marked as a Linux child subreaper.
#[cfg(target_os = "linux")]
#[allow(dead_code)]
fn is_child_subreaper() -> std::io::Result<bool> {
    let mut flag: libc::c_int = 0;
    // SAFETY: PR_GET_CHILD_SUBREAPER writes a single c_int into `flag`, a live local.
    let status = unsafe {
        libc::prctl(
            libc::PR_GET_CHILD_SUBREAPER,
            std::ptr::addr_of_mut!(flag),
            0,
            0,
            0,
        )
    };
    if status == -1 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(flag != 0)
}

/// Create a close-on-exec pipe for macOS parent-death containment watchdogs (issue #523).
/// The parent keeps the write end; a child or watchdog reading the read end observes EOF
/// immediately when the parent exits or is `SIGKILL`ed.
#[cfg(target_os = "macos")]
#[allow(dead_code)]
fn create_parent_death_pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: pipe writes two new descriptors into `fds`, a live two-element local array.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fds[0]` was just returned by pipe and has no other owner.
    let read = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    // SAFETY: `fds[1]` was just returned by pipe and has no other owner.
    let write = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    crate::platform::unix_ffi::set_close_on_exec(read.as_raw_fd())?;
    crate::platform::unix_ffi::set_close_on_exec(write.as_raw_fd())?;
    Ok((read, write))
}

/// Block until `death_read` hits EOF (or a non-`EINTR` error), signalling that the parent
/// holding the sole write end has exited or been killed.
#[cfg(target_os = "macos")]
#[allow(dead_code)]
fn wait_for_parent_death_pipe_eof(death_read: OwnedFd) {
    let mut byte = 0u8;
    loop {
        // SAFETY: `byte` is a valid one-byte writable buffer and `death_read` is uniquely owned.
        let count = unsafe {
            libc::read(
                death_read.as_raw_fd(),
                std::ptr::addr_of_mut!(byte).cast(),
                1,
            )
        };
        if count == 0 {
            break;
        }
        if count < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            break;
        }
    }
    drop(death_read);
}

/// Block until `parent_pid` exits using Darwin's `kqueue` `EVFILT_PROC`/`NOTE_EXIT` filter
/// (issue #523). Checks `getppid()` first so a parent that exited before registration returns
/// immediately instead of blocking forever.
#[cfg(target_os = "macos")]
#[allow(dead_code)]
fn wait_for_parent_exit_kqueue(parent_pid: libc::pid_t) -> std::io::Result<()> {
    // SAFETY: getppid takes no arguments and cannot fail.
    if unsafe { libc::getppid() } != parent_pid {
        return Ok(());
    }
    // SAFETY: kqueue takes no arguments and no pointers; -1 is checked immediately below.
    let fd = unsafe { libc::kqueue() };
    if fd == -1 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fd` is a fresh kqueue descriptor checked against -1 just above.
    let queue = unsafe { OwnedFd::from_raw_fd(fd) };
    let change = libc::kevent {
        ident: parent_pid as _,
        filter: libc::EVFILT_PROC,
        flags: libc::EV_ADD | libc::EV_ENABLE | libc::EV_ONESHOT,
        fflags: libc::NOTE_EXIT,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    let no_wait = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `change` and `no_wait` are live locals; `queue` is the open kqueue descriptor.
    let registered = unsafe {
        libc::kevent(
            queue.as_raw_fd(),
            &change,
            1,
            std::ptr::null_mut(),
            0,
            &no_wait,
        )
    };
    if registered == -1 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            return Ok(());
        }
        return Err(error);
    }
    // SAFETY: kevent is a plain C struct of integers and pointers; zero is a valid value.
    let mut events: [libc::kevent; 1] = unsafe { std::mem::zeroed() };
    loop {
        // SAFETY: no changes; `events` holds 1 writable slot, `queue` is open, null timeout waits.
        let ready = unsafe {
            libc::kevent(
                queue.as_raw_fd(),
                std::ptr::null(),
                0,
                events.as_mut_ptr(),
                events.len() as _,
                std::ptr::null(),
            )
        };
        if ready == -1 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if ready > 0 {
            return Ok(());
        }
    }
}

/// Own all children from spawn until wait. Errors kill and reap the whole group.
struct ManagedChild {
    child: Child,
    reaped: bool,
    stderr: Option<std::process::ChildStderr>,
    diagnostic: Vec<u8>,
    diagnostic_truncated: bool,
}
#[derive(Default)]
struct Children(Vec<ManagedChild>, Option<Arc<Mutex<Vec<bool>>>>);
/// Kill the process group that `pid` leads. Callers use this only while the leader is still
/// unreaped (see `reap_exited`), so `pid` still names the group that was spawned.
fn kill_group(pid: u32) {
    signal_group(pid, libc::SIGKILL);
}

/// Send `signal` to the process group that `pid` leads. See `kill_group` for
/// the pid-lifetime contract.
fn signal_group(pid: u32, signal: libc::c_int) {
    // Each applet starts its own group. A negative PID addresses descendants
    // that retain that group, without touching the runner or its terminal.
    // SAFETY: kill(2) takes no pointers. Applets are spawned with process_group(0), so `pid`
    // is their process group id and -pid names that group. The pid is reserved while the
    // leader is running or an unreaped zombie, so it cannot have been recycled for another
    // process group.
    unsafe {
        libc::kill(-(pid as libc::pid_t), signal);
    }
}

/// Polite signal for escalation: SIGINT when the run was interrupted by SIGINT
/// so a Ctrl-C reaches the child's own group (the terminal never delivers it
/// there), otherwise SIGTERM. Timeouts always use SIGTERM.
///
/// Takes the interrupting run's own exit code, never the process-global
/// fallback, so overlapping runs cannot cross-poison each other's choice: one
/// run's SIGINT never turns another run's timeout into SIGINT, and a stale
/// global SIGINT never leaks into a fresh run's timeout (issue #525).
fn escalation_signal_for(cancel: Option<i32>) -> libc::c_int {
    match cancel {
        Some(130) => libc::SIGINT,
        _ => libc::SIGTERM,
    }
}

/// Whether the group leader `pid` has exited without being reaped. `waitid`
/// with WNOWAIT leaves the zombie in place, which keeps its pid reserved, so
/// a live-or-zombie leader still names the group that was spawned.
fn group_exited(pid: u32) -> bool {
    // A stale id only yields ESRCH from the group signal; never touch the
    // runner's own group.
    matches!(exited_unreaped(pid), Ok(true) | Err(_))
}

/// Escalate every still-unreaped group before the abort error unwinds. All
/// live groups get the polite signal up front, then one grace wait shared by
/// every group, then SIGKILL only for groups that are still running — so the
/// abort cost is one `grace`, not N times it. Pids are only signalled while
/// their leader is an unreaped zombie or running (see `signal_group`), and
/// nothing here reaps; the `Children` drop owns the final wait. Bounded by
/// `grace` plus a poll slice plus the drop's own bound.
///
/// The polite signal comes from this run's own `Signals` slot (SIGINT only
/// when this run recorded SIGINT), never from the process-global fallback, so
/// simultaneous runs keep their own escalation choice. Cleanup scopes share
/// the run's slot, so a double interrupt during cleanup keeps the SIGINT
/// escalation.
fn escalate_unreaped_for_abort(children: &Children, signals: &Signals) {
    let first = escalation_signal_for(signals.cancel_exit_code());
    let grace = signals.kill_grace;
    // Snapshot the groups that are still owned: signalling the whole set first
    // keeps one slow ignorer from delaying the polite signal to the rest.
    let live: Vec<u32> = children
        .0
        .iter()
        .filter(|child| !child.reaped)
        .map(|child| child.child.id())
        .filter(|pid| !group_exited(*pid))
        .collect();
    for pid in &live {
        signal_group(*pid, first);
    }
    // Checked addition: an unrepresentable grace is refused at run entry
    // (issue #752), but abort cleanup must never panic — skip the wait and
    // SIGKILL at once, exactly like a zero grace.
    let deadline = if grace.is_zero() {
        None
    } else {
        std::time::Instant::now().checked_add(grace)
    };
    let Some(deadline) = deadline else {
        for pid in &live {
            // Re-check: a child that exited on the polite signal since the
            // snapshot must keep its status instead of taking a SIGKILL.
            if !group_exited(*pid) {
                signal_group(*pid, libc::SIGKILL);
            }
        }
        return;
    };
    loop {
        if live.iter().all(|pid| group_exited(*pid)) {
            return;
        }
        if std::time::Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    // Re-check before SIGKILL so a child that trapped the polite signal and
    // exited during the last slice keeps its cleanup status.
    for pid in &live {
        if !group_exited(*pid) {
            signal_group(*pid, libc::SIGKILL);
        }
    }
}

/// Whether the child has exited without being reaped. `waitid` with WNOWAIT leaves the
/// zombie in place, which keeps its pid reserved.
fn exited_unreaped(pid: u32) -> std::io::Result<bool> {
    // SAFETY: siginfo_t is plain data, and all-zero is a valid bit pattern for it.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: waitid writes only into `info`, a live siginfo_t. WNOWAIT leaves the child
    // unreaped, and WNOHANG makes the call return at once. While the child runs, si_signo
    // stays 0; once it has exited, si_signo is SIGCHLD.
    if unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error());
    }
    Ok(info.si_signo == libc::SIGCHLD)
}

/// The terminal signal (SIGTTIN or SIGTTOU) that stopped the unreaped child `pid`, if any
/// (issue #524). A background process group that reads or writes its controlling terminal
/// is stopped by the kernel and never exits, and a stop produces no pipe or pidfd event.
/// `waitid` with WSTOPPED and WNOWAIT reports the stop without consuming it, then `waitpid`
/// reads its signal. The child stays stopped until it is signalled, so the stop cannot
/// turn into an exit between the two calls. A stop by any other signal is consumed here
/// and reported as `None`.
fn terminal_stop_signal(pid: u32) -> Option<libc::c_int> {
    // SAFETY: siginfo_t is plain data, and all-zero is a valid bit pattern for it.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    loop {
        // SAFETY: `info` is a live siginfo_t; WNOWAIT leaves child unreaped and WNOHANG never blocks.
        let waited = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WSTOPPED | libc::WNOWAIT | libc::WNOHANG,
            )
        };
        if waited == 0 {
            break;
        }
        if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return None;
        }
    }
    if info.si_signo != libc::SIGCHLD || info.si_code != libc::CLD_STOPPED {
        return None;
    }
    let mut status: libc::c_int = 0;
    let reported = loop {
        // SAFETY: `status` is live; child is stopped and unreaped, and WNOHANG never blocks.
        let pid_or_err = unsafe {
            libc::waitpid(
                pid as libc::pid_t,
                &mut status,
                libc::WUNTRACED | libc::WNOHANG,
            )
        };
        if pid_or_err == -1
            && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
        {
            continue;
        }
        break pid_or_err;
    };
    if reported != pid as libc::pid_t || !libc::WIFSTOPPED(status) {
        return None;
    }
    let signal = libc::WSTOPSIG(status);
    matches!(signal, libc::SIGTTIN | libc::SIGTTOU).then_some(signal)
}

/// Reap a child that has exited, signalling its process group first. The group signal
/// happens while the leader is still a zombie, so its pid cannot be recycled in between.
/// Returns Ok(None) while the child is still running.
fn reap_exited(child: &mut Child) -> std::io::Result<Option<std::process::ExitStatus>> {
    if !exited_unreaped(child.id())? {
        return Ok(None);
    }
    kill_group(child.id());
    child.wait().map(Some)
}
impl Drop for Children {
    fn drop(&mut self) {
        if let Some(target) = &self.1 {
            if let Ok(mut target) = target.lock() {
                for (target, child) in target.iter_mut().zip(&self.0) {
                    *target = child.diagnostic_truncated;
                }
            }
        }
        for child in &mut self.0 {
            if !child.reaped {
                kill_group(child.child.id());
            }
        }
        // Never hang teardown forever: a child that outlives its SIGKILL
        // (stopped, traced, wedged uninterruptibly, or a platform reaping
        // quirk) must not wedge the run's abort path — the double-interrupt
        // abort depends on this returning promptly. Poll briefly, re-escalate
        // once per round, then leave any straggler to init instead of blocking
        // the run.
        let deadline = Instant::now() + Duration::from_secs(5);
        for child in &mut self.0 {
            if child.reaped {
                continue;
            }
            loop {
                match child.child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) => {
                        if Instant::now() >= deadline {
                            break;
                        }
                        kill_group(child.child.id());
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        }
    }
}

#[derive(Default)]
struct InputWriter {
    handle: Option<std::thread::JoinHandle<Result<()>>>,
    stop: Option<Arc<AtomicBool>>,
}

impl InputWriter {
    fn spawn<W>(
        &mut self,
        mut sink: W,
        data: Vec<u8>,
        offset: usize,
        cancelled: Arc<AtomicBool>,
        deadline: Option<Instant>,
    ) where
        W: Write + AsRawFd + Send + 'static,
    {
        debug_assert!(offset <= data.len());
        let stop = Arc::new(AtomicBool::new(false));
        self.stop = Some(stop.clone());
        self.handle = Some(std::thread::spawn(move || {
            write_input(&mut sink, &data[offset..], &cancelled, &stop, deadline)
        }));
    }

    fn join(&mut self) -> Result<()> {
        if let Some(writer) = self.handle.take() {
            writer
                .join()
                .map_err(|_| anyhow!("input writer panicked"))??;
        }
        Ok(())
    }
}

impl Drop for InputWriter {
    fn drop(&mut self) {
        // Never join during error propagation. Stop the private writer even if
        // an escaped descendant retains a reader outside our process groups.
        if let Some(stop) = &self.stop {
            stop.store(true, Ordering::Relaxed);
        }
    }
}

fn write_input(
    sink: &mut (impl Write + AsRawFd),
    data: &[u8],
    cancelled: &AtomicBool,
    stop: &AtomicBool,
    deadline: Option<Instant>,
) -> Result<()> {
    // This is the newly created pipe's private write end, owned by this worker.
    // It must not hold the global stdout/trace lock while feeding native stdin.
    let fd = sink.as_raw_fd();
    // `fd` is the write end of the pipe owned by `sink`, which is borrowed for the whole call
    // and so stays open.
    crate::platform::unix_ffi::set_nonblocking(fd).context("setting applet input nonblocking")?;
    let mut offset = 0;
    loop {
        check_deadline(deadline)?;
        if cancelled.load(Ordering::Relaxed) || stop.load(Ordering::Relaxed) {
            bail!("workflow cancelled while feeding applet input");
        }
        if offset == data.len() {
            return Ok(());
        }
        match sink.write(&data[offset..]) {
            Ok(0) => bail!("writing applet input made no progress"),
            Ok(count) => offset += count,
            Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                // Wait for `sink`'s open pipe to become writable. EINTR just retries the loop.
                match crate::platform::unix_ffi::poll_one(
                    fd,
                    libc::POLLOUT,
                    deadline_poll_timeout(deadline, 100),
                ) {
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(error) => return Err(error).context("waiting for applet input"),
                }
            }
            Err(error) => return Err(error).context("writing applet input"),
        }
    }
}

type StdinRemainder = (std::io::PipeWriter, Vec<u8>, usize);

fn prefill_stdin_pipe(data: Vec<u8>) -> Result<(std::io::PipeReader, Option<StdinRemainder>)> {
    let (reader, mut pipe_writer) = std::io::pipe().context("creating applet stdin pipe")?;
    let fd = pipe_writer.as_raw_fd();
    // `fd` is the write end of the pipe created above, owned by `pipe_writer`, which is still
    // alive here.
    let flags =
        crate::platform::unix_ffi::status_flags(fd).context("getting applet stdin pipe flags")?;
    crate::platform::unix_ffi::set_status_flags(fd, flags | libc::O_NONBLOCK)
        .context("setting applet stdin pipe nonblocking")?;

    // Exactly one nonblocking write is attempted. EINTR and WouldBlock leave
    // the unaccepted suffix for the post-spawn writer thread.
    let write_result = pipe_writer.write(&data);
    // `flags` is the word read above, and `fd` is still the open pipe writer. This restores the
    // blocking mode saved before the write.
    crate::platform::unix_ffi::set_status_flags(fd, flags)
        .context("restoring applet stdin pipe flags")?;
    let written = match write_result {
        Ok(written) => written,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock
            ) =>
        {
            0
        }
        Err(error) => return Err(error).context("prefilling applet stdin pipe"),
    };

    if written == data.len() {
        drop(pipe_writer);
        Ok((reader, None))
    } else {
        Ok((reader, Some((pipe_writer, data, written))))
    }
}

struct ChildObserver {
    #[cfg(target_os = "macos")]
    queue: OwnedFd,
    #[cfg(target_os = "linux")]
    epoll: OwnedFd,
    // Linux pidfds stay open while registered: closing one removes it from the set.
    #[cfg(target_os = "linux")]
    pidfds: Mutex<Vec<(u32, OwnedFd)>>,
}
impl ChildObserver {
    #[cfg(target_os = "macos")]
    fn new() -> Option<Self> {
        // SAFETY: kqueue takes no arguments and no pointers. A -1 result returns None just
        // below, so a non-negative `fd` is a new descriptor with no other owner.
        let fd = unsafe { libc::kqueue() };
        if fd == -1 {
            return None;
        }
        // Darwin installs close-on-exec and close-on-fork before publishing
        // kqueue descriptors (XNU kqueue creation); no fcntl race or extra
        // descriptor configuration is needed here.
        // SAFETY: `fd` is a new kqueue descriptor, checked against -1 just above and not
        // shared, so OwnedFd becomes its only owner and closes it exactly once.
        let queue = unsafe { OwnedFd::from_raw_fd(fd) };
        Some(Self { queue })
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    fn new() -> Option<Self> {
        None
    }

    #[cfg(target_os = "macos")]
    fn raw_fd(&self) -> libc::c_int {
        self.queue.as_raw_fd()
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    fn raw_fd(&self) -> libc::c_int {
        -1
    }

    #[cfg(not(target_os = "linux"))]
    fn observe(&self, pid: u32) -> std::io::Result<()> {
        #[cfg(target_os = "macos")]
        {
            let change = libc::kevent {
                ident: pid as _,
                filter: libc::EVFILT_PROC,
                flags: libc::EV_ADD | libc::EV_ENABLE | libc::EV_ONESHOT,
                fflags: libc::NOTE_EXIT,
                data: 0,
                udata: std::ptr::null_mut(),
            };
            let no_wait = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            // SAFETY: `change` and `no_wait` are live locals passed by pointer, with a change
            // count of 1 and no event buffer (null, 0). `self.queue` is the open kqueue.
            let result = unsafe {
                libc::kevent(
                    self.queue.as_raw_fd(),
                    &change,
                    1,
                    std::ptr::null_mut(),
                    0,
                    &no_wait,
                )
            };
            if result == -1 {
                return Err(std::io::Error::last_os_error());
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = pid;
        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    fn drain(&self) -> std::io::Result<()> {
        #[cfg(target_os = "macos")]
        {
            // SAFETY: kevent is a C struct of integers and pointers, so the all-zero bit
            // pattern is a valid value.
            let mut events: [libc::kevent; 16] = unsafe { std::mem::zeroed() };
            let no_wait = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            loop {
                // SAFETY: no changes are submitted (null, 0). `events` has 16 entries and
                // `events.len()` is 16, so the kernel writes only inside the array. `no_wait`
                // is a live zero timeout, so the call does not block.
                let ready = unsafe {
                    libc::kevent(
                        self.queue.as_raw_fd(),
                        std::ptr::null(),
                        0,
                        events.as_mut_ptr(),
                        events.len() as _,
                        &no_wait,
                    )
                };
                if ready == -1 {
                    let error = std::io::Error::last_os_error();
                    if error.kind() == std::io::ErrorKind::Interrupted {
                        return Ok(());
                    }
                    return Err(error);
                }
                if ready == 0 {
                    return Ok(());
                }
                // Only direct-child NOTE_EXIT registrations can enter this
                // queue, so draining until empty is bounded by this group.
            }
        }
        #[cfg(not(target_os = "macos"))]
        Ok(())
    }
}

#[cfg(target_os = "linux")]
impl ChildObserver {
    // An epoll set of pidfds: the set becomes readable as soon as any observed
    // child exits, so the wait loop wakes on the exit itself, not on a timer.
    fn new() -> Option<Self> {
        // Readiness replaces WNOWAIT only when the host retains child zombies.
        // Preserve an embedding host's SIGCHLD disposition and use the existing
        // waitid fallback if it requests automatic reaping instead.
        let mut action = std::mem::MaybeUninit::<libc::sigaction>::uninit();
        // SAFETY: this only queries SIGCHLD into live writable storage. No new
        // action is installed and a successful query initializes the structure.
        if unsafe { libc::sigaction(libc::SIGCHLD, std::ptr::null(), action.as_mut_ptr()) } != 0 {
            return None;
        }
        // SAFETY: the successful sigaction query above initialized action.
        let action = unsafe { action.assume_init() };
        if action.sa_sigaction == libc::SIG_IGN || action.sa_flags & libc::SA_NOCLDWAIT != 0 {
            return None;
        }
        // SAFETY: epoll_create1 takes only flags, and EPOLL_CLOEXEC keeps the descriptor out
        // of child processes. A -1 result returns None just below, so `fd` is a new one.
        let fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        if fd == -1 {
            return None;
        }
        Some(Self {
            // SAFETY: `fd` is a new epoll descriptor, checked against -1 just above and not
            // shared, so OwnedFd becomes its only owner and closes it exactly once.
            epoll: unsafe { OwnedFd::from_raw_fd(fd) },
            pidfds: Mutex::new(Vec::new()),
        })
    }

    fn raw_fd(&self) -> libc::c_int {
        self.epoll.as_raw_fd()
    }

    fn observe(&self, pid: u32) -> std::io::Result<()> {
        // pidfd_open needs Linux 5.3. Older kernels fail with ENOSYS and the
        // caller falls back to timed polling; ESRCH means the child is gone.
        let raw =
            // SAFETY: pidfd_open takes a pid and a flags word, and no pointers. Flags is 0,
            // the default blocking mode. A -1 result is returned as an error just below.
            unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0 as libc::c_uint) };
        if raw == -1 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `raw` is a descriptor number returned by pidfd_open and checked against -1
        // earlier in this function. Nothing else holds it, so OwnedFd becomes its only owner.
        let pidfd = unsafe { OwnedFd::from_raw_fd(raw as libc::c_int) };
        let mut event = libc::epoll_event {
            events: libc::EPOLLIN as u32,
            u64: u64::from(pid),
        };
        // SAFETY: `self.epoll` is the open epoll set, and `pidfd` is a live descriptor that
        // this frame owns until it is stored in `pidfds`. `event` is a live local that the
        // kernel only reads for EPOLL_CTL_ADD. On failure, dropping `pidfd` unregisters it.
        let added = unsafe {
            libc::epoll_ctl(
                self.epoll.as_raw_fd(),
                libc::EPOLL_CTL_ADD,
                pidfd.as_raw_fd(),
                &mut event,
            )
        };
        if added == -1 {
            return Err(std::io::Error::last_os_error());
        }
        self.pidfds
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push((pid, pidfd));
        Ok(())
    }

    fn drain(&self) -> std::io::Result<Vec<u32>> {
        let mut exited = Vec::new();
        // SAFETY: epoll_event is a C struct of integers, so the all-zero bit pattern is valid.
        let mut events: [libc::epoll_event; 16] = unsafe { std::mem::zeroed() };
        loop {
            // SAFETY: `self.epoll` is the open epoll set. `events` has 16 entries and 16 is
            // passed as maxevents, so the kernel writes only inside the array. A zero timeout
            // means the call does not block.
            let ready = unsafe {
                libc::epoll_wait(
                    self.epoll.as_raw_fd(),
                    events.as_mut_ptr(),
                    events.len() as libc::c_int,
                    0,
                )
            };
            if ready == -1 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    return Ok(exited);
                }
                return Err(error);
            }
            if ready == 0 {
                return Ok(exited);
            }
            let mut pidfds = self
                .pidfds
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for event in &events[..ready as usize] {
                // A pidfd reports leader exit without reaping it. Closing our
                // descriptor automatically removes its epoll registration; the
                // Child owner still reserves the PID until group cleanup/reap.
                let pid = event.u64 as u32;
                // Error/hangup notifications do not authorize skipping the
                // identity-preserving waitid check (for example, an auto-reaped
                // child). Keep the ordinary status probe for those events.
                if event.events & libc::EPOLLIN as u32 != 0
                    && event.events & (libc::EPOLLERR | libc::EPOLLHUP) as u32 == 0
                {
                    exited.push(pid);
                }
                pidfds.retain(|(registered_pid, _)| *registered_pid != pid);
            }
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod pidfd_observer_tests {
    use super::*;

    #[test]
    #[ignore = "isolated process-wide SIGCHLD disposition check"]
    fn lane_v2_pidfd_fast_reap_refuses_automatic_reaping() {
        let mut original = std::mem::MaybeUninit::<libc::sigaction>::uninit();
        let queried =
            // SAFETY: this queries the current action into valid writable storage.
            unsafe { libc::sigaction(libc::SIGCHLD, std::ptr::null(), original.as_mut_ptr()) };
        assert_eq!(queried, 0);
        // SAFETY: the query succeeded and initialized the structure.
        let original = unsafe { original.assume_init() };
        struct Restore(libc::sigaction);
        impl Drop for Restore {
            fn drop(&mut self) {
                // SAFETY: the saved action was initialized by sigaction above.
                unsafe {
                    libc::sigaction(libc::SIGCHLD, &self.0, std::ptr::null_mut());
                }
            }
        }
        let _restore = Restore(original);
        for ignore in [false, true] {
            let mut action = original;
            if ignore {
                action.sa_sigaction = libc::SIG_IGN;
            } else {
                action.sa_flags |= libc::SA_NOCLDWAIT;
            }
            let installed =
                // SAFETY: action is initialized and this isolated test restores the
                // process-wide disposition before returning, including on panic.
                unsafe { libc::sigaction(libc::SIGCHLD, &action, std::ptr::null_mut()) };
            assert_eq!(installed, 0);
            assert!(ChildObserver::new().is_none());
        }
    }

    #[test]
    fn lane_v2_pidfd_ready_identities_survive_exit_before_registration() {
        let observer = ChildObserver::new().expect("creating epoll set");
        let mut child = std::process::Command::new("sh")
            .args(["-c", "exit 7"])
            .process_group(0)
            .spawn()
            .expect("spawning child");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !exited_unreaped(child.id()).expect("probing child without reaping") {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
        if let Err(error) = observer.observe(child.id()) {
            child.wait().expect("reaping child on unsupported kernel");
            assert_eq!(error.raw_os_error(), Some(libc::ENOSYS));
            return;
        }
        assert_eq!(
            observer.drain().expect("draining ready pidfd"),
            [child.id()]
        );
        assert!(observer.drain().expect("no duplicate exit").is_empty());
        // The observer did not reap the zombie. Killing its group is still safe;
        // Child::wait, rather than readiness, remains the exit-status authority.
        kill_group(child.id());
        assert_eq!(child.wait().expect("reaping child").code(), Some(7));
    }

    #[test]
    fn exited_child_wakes_observer_before_it_is_reaped() {
        let observer = ChildObserver::new().expect("creating epoll set");
        let mut child = std::process::Command::new("sh")
            .args(["-c", "exit 0"])
            .spawn()
            .expect("spawning child");
        match observer.observe(child.id()) {
            Ok(()) => {}
            Err(error) if error.raw_os_error() == Some(libc::ENOSYS) => {
                // Kernels before 5.3 have no pidfd_open; timed polling covers them.
                child.wait().expect("waiting for child");
                return;
            }
            Err(error) => panic!("observing child: {error}"),
        }
        // The child is a zombie until waited on, so its pidfd is already readable.
        let mut descriptor = libc::pollfd {
            fd: observer.raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `descriptor` is a live pollfd and the count is 1. Its fd is the epoll set
        // owned by `observer`, which lives until the end of this test.
        assert_eq!(unsafe { libc::poll(&mut descriptor, 1, 10_000) }, 1);
        assert_eq!(
            observer.drain().expect("draining exit notification"),
            vec![child.id()]
        );
        assert!(observer
            .drain()
            .expect("draining empty observer")
            .is_empty());
        let mut quiet = libc::pollfd {
            fd: observer.raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(
            // SAFETY: `quiet` is a live pollfd on the epoll set owned by `observer`, with a
            // count of 1 and a zero timeout, so the call returns without blocking.
            unsafe { libc::poll(&mut quiet, 1, 0) },
            0,
            "a drained observer must not stay readable"
        );
        assert!(child.wait().expect("waiting for child").success());
    }
}

/// PID 1 mode for `run --init`. The supervisor starts the workflow as a worker
/// process and never runs runtime children itself, so reaping unrelated exits
/// with `waitpid(-1)` here cannot consume a status the runtime is waiting for.
/// It forwards SIGINT, SIGTERM and SIGHUP to the worker, reaps orphans, and
/// returns the worker's status: its exit code, or 128 plus the signal number.
pub fn supervise_init(worker_arguments: &[String]) -> Result<i32> {
    let executable = std::env::current_exe().context("locating the running interpreter")?;
    // Orphans of the worker re-parent to this process even when it is not PID 1.
    // Kernels older than 3.4 refuse the request (Ok(false)); orphans then go to PID 1.
    let _ = enable_child_subreaper();
    // Flags record delivery; the wake-up pipe interrupts the wait loop. Both are
    // needed because the pipe carries no signal number.
    let forwarded = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP]
        .into_iter()
        .map(|signal| {
            let flag = Arc::new(AtomicBool::new(false));
            signal_hook::flag::register(signal, Arc::clone(&flag))
                .context("registering supervisor signal forwarding")?;
            Ok((signal, flag))
        })
        .collect::<Result<Vec<_>>>()?;
    let (wake_read, wake_write) =
        std::os::unix::net::UnixStream::pair().context("creating supervisor wake-up pipe")?;
    wake_read
        .set_nonblocking(true)
        .context("configuring supervisor wake-up pipe")?;
    wake_write
        .set_nonblocking(true)
        .context("configuring supervisor wake-up pipe")?;
    for signal in [libc::SIGCHLD, libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        let writer = wake_write
            .try_clone()
            .context("configuring supervisor wake-up pipe")?;
        signal_hook::low_level::pipe::register(signal, writer)
            .context("registering supervisor wake-up")?;
    }

    let worker = std::process::Command::new(&executable)
        .args(worker_arguments)
        .spawn()
        .context("starting the workflow worker")?;
    let worker_pid = worker.id() as libc::pid_t;
    let mut worker_status = None;
    loop {
        drain_wake_pipe(&wake_read);
        if worker_status.is_none() {
            for (signal, flag) in &forwarded {
                if flag.swap(false, Ordering::SeqCst) {
                    // SAFETY: the worker is not reaped yet, so its pid still names it.
                    unsafe { libc::kill(worker_pid, *signal) };
                }
            }
        }
        loop {
            let mut status: libc::c_int = 0;
            // SAFETY: the status pointer refers to a valid local.
            let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
            if pid == 0 {
                break;
            }
            if pid < 0 {
                if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            if pid == worker_pid {
                worker_status = Some(status);
            }
        }
        if let Some(status) = worker_status {
            return Ok(supervised_exit_code(status));
        }
        wait_for_supervisor_wakeup(&wake_read)?;
    }
}

fn drain_wake_pipe(pipe: &std::os::unix::net::UnixStream) {
    let mut buffer = [0u8; 64];
    let mut reader = pipe;
    loop {
        match reader.read(&mut buffer) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
    }
}

fn wait_for_supervisor_wakeup(pipe: &std::os::unix::net::UnixStream) -> Result<()> {
    // A signal wakes the wait; the caller re-checks its flags.
    match crate::platform::unix_ffi::poll_one(pipe.as_raw_fd(), libc::POLLIN, -1) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
        Err(error) => return Err(error).context("waiting for the supervised workflow"),
    }
    Ok(())
}

fn supervised_exit_code(status: libc::c_int) -> i32 {
    if libc::WIFEXITED(status) {
        libc::WEXITSTATUS(status)
    } else if libc::WIFSIGNALED(status) {
        128 + libc::WTERMSIG(status)
    } else {
        1
    }
}

#[cfg(all(test, target_os = "linux"))]
mod supervisor_tests {
    use super::*;

    #[test]
    fn signal_and_exit_statuses_map_to_shell_codes() {
        // Status words for exit 5 and for death by SIGTERM (15).
        assert_eq!(supervised_exit_code(5 << 8), 5);
        assert_eq!(supervised_exit_code(15), 128 + 15);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod parent_death_tests {
    use super::*;
    use std::time::{Duration, Instant};

    const SPAWNER_ENV: &str = "EXECUTE_ISSUE_523_SPAWNER";
    const SUBREAPER_ENV: &str = "EXECUTE_ISSUE_523_SUBREAPER";

    #[test]
    fn parent_death_spawner_child() {
        let Some(pid_file) = std::env::var_os(SPAWNER_ENV) else {
            return;
        };
        let mut command = std::process::Command::new("sleep");
        command.arg("300");
        bind_parent_death_signal_with(&mut command, libc::SIGTERM);
        let child = command.spawn().expect("spawning sleep stage");
        std::fs::write(&pid_file, child.id().to_string()).expect("recording stage pid");
        std::thread::sleep(Duration::from_secs(300));
    }

    #[test]
    fn enable_child_subreaper_helper() {
        if std::env::var_os(SUBREAPER_ENV).is_none() {
            return;
        }
        let enabled = enable_child_subreaper().expect("enabling child subreaper");
        if enabled {
            assert!(is_child_subreaper().expect("querying child subreaper"));
        }
    }

    fn process_is_gone(pid: libc::pid_t) -> bool {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Err(_) => true,
            Ok(stat) => stat
                .rsplit(')')
                .next()
                .and_then(|rest| rest.trim_start().chars().next())
                .is_none_or(|state| state == 'Z' || state == 'X'),
        }
    }

    #[test]
    fn sigterm_bound_child_dies_when_spawner_is_sigkilled() {
        let dir = tempfile::tempdir().expect("creating temp dir");
        let pid_file = dir.path().join("stage.pid");
        let exe = std::env::current_exe().expect("locating test binary");
        let mut spawner = std::process::Command::new(exe)
            .args([
                "--exact",
                "runtime::parent_death_tests::parent_death_spawner_child",
                "--nocapture",
            ])
            .env(SPAWNER_ENV, &pid_file)
            .spawn()
            .expect("starting spawner");
        let deadline = Instant::now() + Duration::from_secs(20);
        let stage = loop {
            if let Some(pid) = std::fs::read_to_string(&pid_file)
                .ok()
                .and_then(|text| text.trim().parse::<libc::pid_t>().ok())
            {
                break pid;
            }
            assert!(Instant::now() < deadline, "spawner never started its stage");
            std::thread::sleep(Duration::from_millis(10));
        };
        // SAFETY: kill(2) takes no pointers; `spawner` is an unreaped child owned by this test.
        unsafe { libc::kill(spawner.id() as libc::pid_t, libc::SIGKILL) };
        spawner.wait().expect("reaping spawner");
        let deadline = Instant::now() + Duration::from_secs(2);
        while !process_is_gone(stage) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let gone = process_is_gone(stage);
        if !gone {
            // SAFETY: kill(2) takes no pointers; cleanup for a failed run on our sleep child.
            unsafe { libc::kill(stage, libc::SIGKILL) };
        }
        assert!(gone, "stage {stage} outlived its SIGKILLed spawner");
    }

    #[test]
    fn enable_child_subreaper_sets_flag_in_isolated_child() {
        let exe = std::env::current_exe().expect("locating test binary");
        let status = std::process::Command::new(exe)
            .args([
                "--exact",
                "runtime::parent_death_tests::enable_child_subreaper_helper",
                "--nocapture",
            ])
            .env(SUBREAPER_ENV, "1")
            .status()
            .expect("running isolated subreaper helper");
        assert!(status.success(), "subreaper helper failed: {status}");
    }
}

#[cfg(all(test, unix))]
mod launch_backend_tests {
    use super::*;

    #[test]
    fn ordinary_features_remain_posix_spawn_eligible() {
        let mut command = std::process::Command::new("/bin/true");
        command
            .arg0("probe")
            .process_group(0)
            .env("EXECUTE_IDEMPOTENCY_KEY", "test-key")
            .current_dir("/tmp");
        let eligibility = classify_command_launch(
            &command,
            LaunchFlags {
                process_group_zero: true,
                fd_actions: true,
                ..LaunchFlags::ordinary()
            },
        );
        assert_eq!(eligibility.backend(), LaunchBackend::PosixSpawn);
        assert!(!eligibility.requires_pre_exec());
        assert!(eligibility.fallback_reasons().is_empty());
        assert!(eligibility.process_group_zero);
        assert!(eligibility.env_overlay);
        assert!(eligibility.fd_actions);
        assert!(!eligibility.descriptor_cwd);
        assert!(!command_uses_fchdir_fallback(&command));
    }

    #[test]
    fn descriptor_cwd_detection_matches_proc_fd_numbers_only() {
        let mut descriptor = std::process::Command::new("/bin/true");
        descriptor.current_dir("/proc/self/fd/7");
        assert_eq!(
            command_uses_descriptor_cwd(&descriptor),
            cfg!(target_os = "linux")
        );
        for non_descriptor in [
            "/proc/self/fd",
            "/proc/self/fd/7/sub",
            "/proc/self/fd_other/7",
            "/tmp",
        ] {
            let mut command = std::process::Command::new("/bin/true");
            command.current_dir(non_descriptor);
            assert!(
                !command_uses_descriptor_cwd(&command),
                "unexpected descriptor match for {non_descriptor}"
            );
        }
        let unconfigured = std::process::Command::new("/bin/true");
        assert!(command_uses_fchdir_fallback(&unconfigured));
    }

    #[test]
    fn each_pre_exec_blocker_reports_fork_exec_and_reason() {
        let command = std::process::Command::new("/bin/true");
        let cases = [
            (
                LaunchFlags {
                    interactive_tty: true,
                    ..LaunchFlags::ordinary()
                },
                "interactive_tty",
            ),
            (
                LaunchFlags {
                    fchdir_fallback: true,
                    ..LaunchFlags::ordinary()
                },
                "fchdir_fallback",
            ),
            (
                LaunchFlags {
                    pinned_executable: true,
                    ..LaunchFlags::ordinary()
                },
                "pinned_executable",
            ),
            (
                LaunchFlags {
                    resource_limits: true,
                    ..LaunchFlags::ordinary()
                },
                "resource_limits",
            ),
            (
                LaunchFlags {
                    parent_death_signal: true,
                    ..LaunchFlags::ordinary()
                },
                "parent_death_signal",
            ),
        ];
        for (flags, expected) in cases {
            let eligibility = classify_command_launch(&command, flags);
            assert_eq!(eligibility.backend(), LaunchBackend::ForkExec);
            assert!(eligibility.requires_pre_exec());
            assert_eq!(eligibility.fallback_reasons(), vec![expected]);
        }
        let combined = classify_command_launch(
            &command,
            LaunchFlags {
                process_group_zero: true,
                interactive_tty: true,
                fchdir_fallback: true,
                pinned_executable: true,
                resource_limits: true,
                parent_death_signal: true,
                fd_actions: true,
            },
        );
        assert_eq!(
            combined.fallback_reasons(),
            vec![
                "interactive_tty",
                "fchdir_fallback",
                "pinned_executable",
                "resource_limits",
                "parent_death_signal",
            ]
        );
    }
}

#[cfg(all(test, unix))]
mod escalation_tests {
    use super::*;

    #[test]
    fn polite_signal_follows_sigint_only() {
        // No interrupt (including after a clear): the polite signal is
        // SIGTERM, so timeouts never inherit an older run's SIGINT.
        assert_eq!(escalation_signal_for(None), libc::SIGTERM);
        assert_eq!(
            escalation_signal_for(Some(crate::platform::exit_code_for_signal(libc::SIGTERM))),
            libc::SIGTERM
        );
        assert_eq!(
            escalation_signal_for(Some(crate::platform::exit_code_for_signal(libc::SIGINT))),
            libc::SIGINT
        );
        // Only SIGINT (exit 130) escalates as SIGINT; other interrupts and
        // timeouts stay SIGTERM.
        assert_eq!(escalation_signal_for(Some(143)), libc::SIGTERM);
        assert_eq!(escalation_signal_for(Some(129)), libc::SIGTERM);
    }

    #[test]
    fn simultaneous_runs_keep_their_own_escalation_choice() {
        // Cross-run poisoning regression (issue #525): escalation reads the
        // interrupting run's own slot, never the process-global fallback, so
        // two simultaneous slots keep distinct choices while the fallback says
        // the opposite. Uses synthetic per-slot records (no real delivery),
        // serialized through the global-fallback lock.
        let _serial = crate::platform::CANCEL_SIGNAL_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::platform::clear_cancel_signal();
        let interrupted = Signals::with_cancellation_and_deadline(
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            false,
            None,
        )
        .unwrap();
        let timed_out = Signals::with_cancellation_and_deadline(
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            false,
            None,
        )
        .unwrap();
        interrupted.record_cancel_signal(libc::SIGINT);
        // The global fallback disagrees with both slots here: it must not
        // move either run's escalation.
        crate::platform::record_cancel_signal(libc::SIGTERM);
        assert_eq!(
            escalation_signal_for(interrupted.cancel_exit_code()),
            libc::SIGINT
        );
        assert_eq!(
            escalation_signal_for(timed_out.cancel_exit_code()),
            libc::SIGTERM
        );
        // Reverse poisoning: a stale global SIGINT must not turn the other
        // run's timeout into SIGINT.
        crate::platform::record_cancel_signal(libc::SIGINT);
        assert_eq!(
            escalation_signal_for(interrupted.cancel_exit_code()),
            libc::SIGINT
        );
        assert_eq!(
            escalation_signal_for(timed_out.cancel_exit_code()),
            libc::SIGTERM
        );
        crate::platform::clear_cancel_signal();
    }

    #[test]
    fn termios_save_restore_round_trips_on_a_pty() {
        let mut master: libc::c_int = -1;
        let mut slave: libc::c_int = -1;
        // SAFETY: plain out-fds; defaults for name, termios and window size.
        assert_eq!(
            // SAFETY: plain out-fds; null name, termios, and window size.
            unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            },
            0
        );
        let saved = save_termios(slave).expect("pty slave has termios");
        // Simulate a raw-mode child: clear canonical mode and echo.
        // SAFETY: the termios comes from the live slave descriptor.
        let mut altered = saved;
        altered.c_lflag &= !(libc::ICANON | libc::ECHO);
        assert_eq!(
            // SAFETY: the termios comes from the live slave descriptor.
            unsafe { libc::tcsetattr(slave, libc::TCSANOW, &altered) },
            0
        );
        let current = save_termios(slave).expect("pty slave still has termios");
        assert_eq!(current.c_lflag & libc::ICANON, 0);
        restore_termios(slave, &saved);
        let restored = save_termios(slave).expect("pty slave still has termios");
        assert_eq!(
            termios_bytes(&restored),
            termios_bytes(&saved),
            "restore must bring back every saved setting"
        );
        // SAFETY: both ends came from the openpty above and are still open.
        unsafe {
            libc::close(master);
            libc::close(slave);
        }
    }

    fn termios_bytes(settings: &libc::termios) -> Vec<u8> {
        // SAFETY: termios is plain data; the slice only reads it.
        unsafe {
            std::slice::from_raw_parts(
                settings as *const libc::termios as *const u8,
                std::mem::size_of::<libc::termios>(),
            )
            .to_vec()
        }
    }
}

/// Exit status for a run ended by an interrupt (128 plus the signal number).
pub fn interrupt_exit_code() -> Option<i32> {
    crate::platform::cancel_exit_code()
}

/// Record the signal that interrupted a run, so `main` can exit with 128 plus it.
/// Intended for handlers that only perform atomic stores.
pub fn record_interrupt(signal: i32) {
    crate::platform::record_cancel_signal(signal);
}

/// Read the current terminal settings for `fd`. A failure (not a terminal,
/// `tcgetattr` error) yields `None`, which disables restore.
fn save_termios(fd: libc::c_int) -> Option<libc::termios> {
    // SAFETY: termios is plain data; tcgetattr writes only through the pointer.
    let mut raw: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: tcgetattr writes only through the pointer to plain data.
    if unsafe { libc::tcgetattr(fd, &mut raw) } == 0 {
        Some(raw)
    } else {
        None
    }
}

/// Restore terminal settings saved by `save_termios`. Runs before the
/// SIGTTOU disposition is restored so the settings land while the parent
/// still owns the terminal.
fn restore_termios(fd: libc::c_int, saved: &libc::termios) {
    // SAFETY: tcsetattr reads only through the pointer for TCSANOW.
    unsafe {
        libc::tcsetattr(fd, libc::TCSANOW, saved);
    }
}

/// Foreground ownership for one `interactively` command. The child leads its own
/// process group and is the terminal's foreground group while this value lives.
/// Dropping it returns the foreground to the parent's group, restores the
/// saved termios settings (issue #525: killing vim/less must not leave raw
/// mode), and restores the parent's SIGTTOU disposition, on success and on
/// error.
struct TerminalForeground {
    parent_group: libc::pid_t,
    previous_ttou: libc::sighandler_t,
    saved_termios: Option<libc::termios>,
}

impl TerminalForeground {
    /// Prepare `command` for the handoff. Returns `None` when stdin is not a
    /// terminal; the command then runs like any other native command without
    /// installing a `pre_exec` hook (staying `posix_spawn`-eligible, issue #573).
    /// When stdin is a terminal, `pre_exec` is intentionally retained so group
    /// creation, foreground handoff, and `SIGTTOU` reset happen atomically before
    /// `exec`; interactive launches run at human speed rather than in spawn loops.
    fn begin(command: &mut std::process::Command) -> Option<Self> {
        // SAFETY: isatty only inspects descriptor 0.
        if unsafe { libc::isatty(libc::STDIN_FILENO) } != 1 {
            return None;
        }
        // SAFETY: getpgrp has no preconditions.
        let parent_group = unsafe { libc::getpgrp() };
        // Save termios before the handoff so a killed interactive child
        // (vim, less, or a raw-mode probe) cannot leave the terminal altered.
        // Descriptor 0 is open here because isatty just succeeded.
        let saved_termios = save_termios(libc::STDIN_FILENO);
        // A background process group may change the foreground only while
        // SIGTTOU is ignored. The child inherits this until its pre-exec hook
        // restores the default disposition.
        // SAFETY: installing SIG_IGN has no memory safety preconditions.
        let previous_ttou = unsafe { libc::signal(libc::SIGTTOU, libc::SIG_IGN) };
        // SAFETY: the hook calls only async-signal-safe functions.
        unsafe {
            command.pre_exec(|| {
                if libc::setpgid(0, 0) == -1
                    || libc::tcsetpgrp(libc::STDIN_FILENO, libc::getpid()) == -1
                {
                    return Err(std::io::Error::last_os_error());
                }
                libc::signal(libc::SIGTTOU, libc::SIG_DFL);
                Ok(())
            });
        }
        Some(Self {
            parent_group,
            previous_ttou,
            saved_termios,
        })
    }

    /// Make the spawned child the terminal's foreground process group.
    fn give(&self, child: u32) -> std::io::Result<()> {
        // SAFETY: tcsetpgrp reads descriptor 0 and the given group id only.
        if unsafe { libc::tcsetpgrp(libc::STDIN_FILENO, child as libc::pid_t) } == -1 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for TerminalForeground {
    fn drop(&mut self) {
        // SAFETY: as in `begin`. SIGTTOU stays ignored until after the parent
        // has reclaimed the foreground, which a background process needs.
        // The termios restore uses the settings saved in `begin`; a `None`
        // save means stdin was not a terminal or tcgetattr failed, so there
        // is nothing to restore.
        unsafe {
            libc::tcsetpgrp(libc::STDIN_FILENO, self.parent_group);
            if let Some(saved) = &self.saved_termios {
                restore_termios(libc::STDIN_FILENO, saved);
            }
            libc::signal(libc::SIGTTOU, self.previous_ttou);
        }
    }
}
