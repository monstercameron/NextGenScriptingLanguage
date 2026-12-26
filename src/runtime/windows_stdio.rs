//! Cancellable native Windows handle I/O, including redirected binary stdio.
use super::{check_deadline, Signals};
use anyhow::{bail, Context, Result};
use std::os::windows::io::AsRawHandle;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};

/// Initial slice when waiting on short lock/reservation contention.
const CONTENTION_WAIT_INITIAL: Duration = Duration::from_millis(1);
/// Cap for contention backoff so waiting on a wedged writer never spins at 1 kHz.
const CONTENTION_WAIT_MAX: Duration = Duration::from_millis(25);
/// Initial slice when waiting for a cooperative I/O worker completion.
const COOPERATIVE_WAIT_INITIAL: Duration = Duration::from_millis(5);
/// Cap for idle cooperative wait slices (keeps cancel detection inside 50 ms
/// while cutting idle `recv_timeout` wakeups 10x).
const COOPERATIVE_WAIT_MAX: Duration = Duration::from_millis(50);
/// Upper bound on parked reusable byte buffers returned from completed writes.
const MAX_REUSABLE_IO_BUFFERS: usize = 16;
/// Upper bound on capacity retained per reusable buffer to prevent unbounded growth.
const MAX_REUSABLE_IO_BUFFER_CAP: usize = 64 * 1024;

/// Bounded exponential backoff policy used by cooperative I/O waits and
/// merged-terminal reservation contention loops. Always clamps waits against
/// any caller `deadline` so cancellation and timeouts stay bounded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AdaptiveWaitPolicy {
    max: Duration,
    current: Duration,
}

impl AdaptiveWaitPolicy {
    const fn new(initial: Duration, max: Duration) -> Self {
        let bounded_max = if max.as_nanos() < initial.as_nanos() {
            initial
        } else {
            max
        };
        Self {
            max: bounded_max,
            current: initial,
        }
    }

    const fn for_contention() -> Self {
        Self::new(CONTENTION_WAIT_INITIAL, CONTENTION_WAIT_MAX)
    }

    const fn for_cooperative() -> Self {
        Self::new(COOPERATIVE_WAIT_INITIAL, COOPERATIVE_WAIT_MAX)
    }

    fn next_wait_capped(&mut self, deadline: Option<Instant>) -> Duration {
        let slice = self.current;
        let next = self.current.saturating_mul(2);
        self.current = if next > self.max { self.max } else { next };
        match deadline {
            Some(end) => end.saturating_duration_since(Instant::now()).min(slice),
            None => slice,
        }
    }
}

/// Bounded pool of reusable byte buffers for borrowed `write_with_deadline`
/// calls, avoiding repeated heap allocation/deallocation under heavy output.
static REUSABLE_IO_BUFFERS: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());

fn take_io_buffer(bytes: &[u8]) -> Vec<u8> {
    let mut buffer = REUSABLE_IO_BUFFERS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .pop()
        .unwrap_or_default();
    buffer.clear();
    buffer.extend_from_slice(bytes);
    buffer
}

fn return_io_buffer(mut buffer: Vec<u8>) {
    if buffer.capacity() == 0 || buffer.capacity() > MAX_REUSABLE_IO_BUFFER_CAP {
        return;
    }
    buffer.clear();
    let mut pool = REUSABLE_IO_BUFFERS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if pool.len() < MAX_REUSABLE_IO_BUFFERS {
        pool.push(buffer);
    }
}

/// Run-scoped output writer handle compatible with the shared runtime.
/// Windows pools long-lived I/O workers and bounded reusable byte buffers so
/// sequential output writes neither spawn threads nor reallocate per write.
pub(super) struct OutputWriterPool;

impl OutputWriterPool {
    pub(super) fn new() -> Self {
        Self
    }
}

/// Owned write fast path: when GitHub Actions terminal filtering is disabled
/// (or the target is not fd 1/2), `bytes` moves straight to the pooled I/O
/// worker with zero buffer copy. After the write completes, bounded buffers
/// are returned to the reusable pool for subsequent borrowed writes.
pub(super) fn write_with_deadline_owned_reusing(
    _pool: &OutputWriterPool,
    fd: i32,
    bytes: Vec<u8>,
    cancelled: &AtomicBool,
    deadline: Option<Instant>,
) -> Result<()> {
    let target = handle(fd)? as usize;
    let hardened_enabled = crate::github_actions::enabled();
    let hardened_terminal = hardened_enabled && (fd == 1 || fd == 2);
    let _sink = hardened_terminal.then(crate::github_actions::terminal_sink_lock);
    let _merged = hardened_terminal
        .then(|| reserve_merged_terminal(cancelled, deadline))
        .transpose()?;
    let data = if hardened_terminal {
        let filtered = if fd == 1 {
            crate::github_actions::filter_stdout(&bytes)
        } else {
            crate::github_actions::filter_stderr(&bytes)
        };
        return_io_buffer(bytes);
        filtered
    } else {
        bytes
    };
    write_bytes(target, data, cancelled, deadline)
}
use windows_sys::Win32::{
    Foundation::*,
    Storage::FileSystem::*,
    System::{Console::*, IO::CancelSynchronousIo},
};

fn handle(fd: i32) -> Result<HANDLE> {
    let kind = match fd {
        0 => STD_INPUT_HANDLE,
        1 => STD_OUTPUT_HANDLE,
        2 => STD_ERROR_HANDLE,
        _ => bail!("invalid standard handle"),
    };
    // SAFETY: kind is one of the three standard-handle constants chosen by the match above.
    // GetStdHandle takes no pointers. The handle it returns is not owned here, so it is never
    // closed; a null or INVALID_HANDLE_VALUE result is rejected on the next line.
    let handle = unsafe { GetStdHandle(kind) };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        bail!("standard handle is unavailable");
    }
    Ok(handle)
}
/// A unit of work run once on an I/O worker thread.
type IoJob = Box<dyn FnOnce() + Send + 'static>;

/// One long-lived thread that runs [`IoJob`]s in order. A worker is checked out
/// by exactly one [`cooperative`] call at a time, so `CancelSynchronousIo` on its
/// thread can only ever hit the job that call is waiting on.
struct IoWorker {
    jobs: std::sync::mpsc::Sender<IoJob>,
    thread: std::thread::JoinHandle<()>,
}

/// Idle workers. A sequential run of writes reuses one thread instead of
/// starting one per write; concurrent writers each take their own worker.
static IDLE_IO_WORKERS: Mutex<Vec<IoWorker>> = Mutex::new(Vec::new());

/// Upper bound on parked idle workers. Extra workers exit when dropped.
const MAX_IDLE_IO_WORKERS: usize = 64;

#[cfg(test)]
static IO_WORKERS_SPAWNED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn take_io_worker() -> IoWorker {
    let idle = IDLE_IO_WORKERS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .pop();
    idle.unwrap_or_else(|| {
        #[cfg(test)]
        IO_WORKERS_SPAWNED.fetch_add(1, Ordering::SeqCst);
        let (jobs, receiver) = std::sync::mpsc::channel::<IoJob>();
        let thread = std::thread::spawn(move || {
            while let Ok(job) = receiver.recv() {
                job();
            }
        });
        IoWorker { jobs, thread }
    })
}

fn return_io_worker(worker: IoWorker) {
    let mut idle = IDLE_IO_WORKERS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if idle.len() < MAX_IDLE_IO_WORKERS {
        idle.push(worker);
    }
}

fn cooperative<T: Send + 'static>(
    cancelled: &AtomicBool,
    deadline: Option<Instant>,
    operation: impl FnOnce(Arc<AtomicBool>) -> Result<T> + Send + 'static,
) -> Result<T> {
    check_deadline(deadline)?;
    if cancelled.load(Ordering::Relaxed) {
        bail!("workflow cancelled by signal");
    }
    let stop = Arc::new(AtomicBool::new(false));
    let worker_stop = stop.clone();
    // A panicking operation drops this sender without sending, which the loop
    // below reports as a panicked worker.
    let (result_sender, result_receiver) = std::sync::mpsc::sync_channel::<Result<T>>(1);
    let worker = take_io_worker();
    worker
        .jobs
        .send(Box::new(move || {
            let _ = result_sender.send(operation(worker_stop));
        }))
        .map_err(|_| anyhow::anyhow!("standard I/O worker unavailable"))?;
    let mut wait_policy = AdaptiveWaitPolicy::for_cooperative();
    let outcome = loop {
        let cancelling =
            cancelled.load(Ordering::Relaxed) || deadline.is_some_and(|d| Instant::now() >= d);
        if cancelling {
            stop.store(true, Ordering::Relaxed);
            // SAFETY: worker.thread is the JoinHandle of the worker this call checked out, so its
            // thread stays open here, and no other call receives this worker until it is
            // returned below. CancelSynchronousIo affects only synchronous I/O issued by that
            // thread. If the job already finished, the call fails harmlessly.
            // Repeated cancellation closes the narrow race between the owned
            // worker's stop check and its next synchronous kernel operation.
            unsafe {
                CancelSynchronousIo(worker.thread.as_raw_handle());
            }
        }
        let wait = if cancelling {
            COOPERATIVE_WAIT_INITIAL
        } else {
            wait_policy.next_wait_capped(deadline)
        };
        match result_receiver.recv_timeout(wait) {
            Ok(result) => break Some(result),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break None,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
    };
    let Some(result) = outcome else {
        // The worker panicked. Dropping it here (not returning it) lets its thread end.
        bail!("standard I/O worker panicked");
    };
    return_io_worker(worker);
    check_deadline(deadline)?;
    if cancelled.load(Ordering::Relaxed) {
        bail!("workflow cancelled by signal");
    }
    result
}
pub fn write_cancellable(fd: i32, bytes: &[u8], cancelled: &AtomicBool) -> Result<()> {
    write_with_deadline(fd, bytes, cancelled, None)
}
/// Claim the hardened merged-terminal single flight before filtering,
/// mirroring the Unix pooled path: later hardened filters (either
/// descriptor, pooled or direct) wait for these bytes to land, and the wait
/// keeps checking this call's own cancel flag and deadline so cancellation
/// stays bounded.
fn reserve_merged_terminal(
    cancelled: &AtomicBool,
    deadline: Option<Instant>,
) -> Result<crate::github_actions::MergedTerminalReservation> {
    let mut backoff = AdaptiveWaitPolicy::for_contention();
    loop {
        check_deadline(deadline)?;
        if cancelled.load(Ordering::Relaxed) {
            bail!("workflow cancelled by signal");
        }
        if let Some(reservation) = crate::github_actions::try_claim_merged_terminal() {
            return Ok(reservation);
        }
        let wait = backoff.next_wait_capped(deadline);
        if !wait.is_zero() {
            std::thread::sleep(wait);
        }
    }
}

pub fn write_with_deadline(
    fd: i32,
    bytes: &[u8],
    cancelled: &AtomicBool,
    deadline: Option<Instant>,
) -> Result<()> {
    let target = handle(fd)? as usize;
    // Same merged-sink discipline as the Unix pooled path: hardened fd 1/2
    // writes hold the sink lock across filter and write so the merged log
    // order matches classification. The merged-terminal claim additionally
    // orders direct writers (masks, finals) behind this write even if a
    // cancel arrives mid-write. File targets and raw mode stay lock-free.
    let hardened_terminal = crate::github_actions::enabled() && (fd == 1 || fd == 2);
    let _sink = hardened_terminal.then(crate::github_actions::terminal_sink_lock);
    let _merged = hardened_terminal
        .then(|| reserve_merged_terminal(cancelled, deadline))
        .transpose()?;
    let data = if hardened_terminal {
        if fd == 1 {
            crate::github_actions::filter_stdout(bytes)
        } else {
            crate::github_actions::filter_stderr(bytes)
        }
    } else {
        take_io_buffer(bytes)
    };
    write_bytes(target, data, cancelled, deadline)
}

/// Writes already-filtered `data` to the handle `target` through [`cooperative`],
/// honouring `cancelled` and `deadline` exactly as [`write_with_deadline`] does.
/// The buffer is returned to the bounded reusable pool after the write finishes.
fn write_bytes(
    target: usize,
    data: Vec<u8>,
    cancelled: &AtomicBool,
    deadline: Option<Instant>,
) -> Result<()> {
    if data.is_empty() {
        return_io_buffer(data);
        check_deadline(deadline)?;
        if cancelled.load(Ordering::Relaxed) {
            bail!("workflow cancelled by signal");
        }
        return Ok(());
    }
    cooperative(cancelled, deadline, move |stop| {
        let result = write_all(target as HANDLE, &data, &stop);
        return_io_buffer(data);
        result
    })
}

/// Maps arbitrary output bytes onto console text: valid UTF-8 passes through and
/// each invalid sequence becomes U+FFFD, so display never fails the run. Handles
/// that are not consoles keep the exact bytes in the branch below.
fn console_wide(data: &[u8]) -> Vec<u16> {
    String::from_utf8_lossy(data).encode_utf16().collect()
}

/// Whether this process's stdout is a Windows console. A native child that
/// inherits a console handle writes through its own runtime, which may reject
/// non-UTF-8 bytes before this process can replace them (Rust's stdio does);
/// callers must capture such a child's stdout instead and relay it through
/// `write_with_deadline`, whose console branch is lossy.
pub(super) fn stdout_is_console() -> bool {
    let Ok(target) = handle(1) else {
        return false;
    };
    let mut mode = 0;
    // SAFETY: target is the live standard-output handle from handle(), and
    // mode is a live local u32 for the out-parameter. A zero return means the
    // handle is redirected (pipe or file), which keeps exact bytes.
    unsafe { GetConsoleMode(target, &mut mode) != 0 }
}

/// Bytes from `bytes` (appended to `pending`) that are ready for a lossy
/// console write. A trailing UTF-8 sequence that is merely incomplete is held
/// in `pending` for the next chunk, so a character split across pipe reads is
/// not replaced; a complete invalid sequence is released at once, because the
/// console writer replaces it with U+FFFD.
pub(super) fn console_relay_ready(pending: &mut Vec<u8>, bytes: &[u8]) -> Vec<u8> {
    pending.extend_from_slice(bytes);
    match std::str::from_utf8(pending) {
        Ok(_) => std::mem::take(pending),
        Err(error) if error.error_len().is_none() => {
            let ready = pending[..error.valid_up_to()].to_vec();
            pending.drain(..error.valid_up_to());
            ready
        }
        Err(_) => std::mem::take(pending),
    }
}

/// Writes every byte to `target`, checking `stop` between chunks and retrying partial
/// writes until all bytes are out.
fn write_all(target: HANDLE, data: &[u8], stop: &AtomicBool) -> Result<()> {
    let mut mode = 0;
    // SAFETY: target is a standard handle from handle(), and mode is a live local u32 for
    // the out-parameter. GetConsoleMode returns 0 for a non-console handle, which selects the
    // byte-write branch below.
    if unsafe { GetConsoleMode(target, &mut mode) } != 0 {
        let wide = console_wide(data);
        let mut offset = 0;
        while offset < wide.len() {
            if stop.load(Ordering::Relaxed) {
                bail!("output cancelled");
            }
            let count = (wide.len() - offset).min(16384);
            let mut written = 0;
            // SAFETY: target is a console handle, since GetConsoleMode succeeded above. The buffer
            // is wide[offset..] with count at most wide.len() - offset, so count UTF-16 units are
            // in bounds. written is a live local out-parameter, and the reserved argument is null.
            if unsafe {
                WriteConsoleW(
                    target,
                    wide[offset..].as_ptr().cast(),
                    count as u32,
                    &mut written,
                    std::ptr::null(),
                )
            } == 0
            {
                return Err(std::io::Error::last_os_error()).context("writing terminal");
            }
            if written == 0 {
                bail!("writing terminal made no progress");
            }
            offset += written as usize;
        }
    } else {
        let mut offset = 0;
        while offset < data.len() {
            if stop.load(Ordering::Relaxed) {
                bail!("output cancelled");
            }
            let count = (data.len() - offset).min(32768);
            let mut written = 0;
            // SAFETY: count is at most data.len() - offset, so data[offset..] is in bounds and
            // the buffer is valid for the count bytes WriteFile may read. written is a live local
            // out-parameter. lpOverlapped is null, so target must be a synchronous handle. The
            // code assumes inherited handles are synchronous and cannot check that here.
            if unsafe {
                WriteFile(
                    target,
                    data[offset..].as_ptr(),
                    count as u32,
                    &mut written,
                    std::ptr::null_mut(),
                )
            } == 0
            {
                return Err(std::io::Error::last_os_error()).context("writing redirected output");
            }
            if written == 0 {
                bail!("writing output made no progress");
            }
            offset += written as usize;
        }
    }
    Ok(())
}

/// Maximum time a streaming diagnostic waits for stderr, matching the
/// Unix pooled bound in `super::stdio`: shutdown cannot wait forever for a
/// full or abandoned pipe, and the exit status is already non-zero, so a
/// failed or expired write leaves nothing else to report.
const DIAGNOSTIC_MAX_WAIT: Duration = Duration::from_secs(2);

/// Streaming diagnostics, bounded like the Unix equivalent: the write runs
/// through [`cooperative`] with a 2s deadline, so a wedged console cancels
/// the synchronous I/O on the worker and returns on a bound instead of
/// wedging the caller — and the global merged claim behind it — forever.
/// The stderr sanitizer keeps any held-back prefix for the next chunk.
/// True end-of-stream diagnostics must use [`write_exit_diagnostic`]
/// instead so a trailing held prefix is delivered rather than silently
/// truncated.
pub fn write_diagnostic(bytes: &[u8]) {
    let deadline = Instant::now() + DIAGNOSTIC_MAX_WAIT;
    write_diagnostic_with_cancel(bytes, &AtomicBool::new(false), Some(deadline));
}

/// Cancellable streaming diagnostic: the merged-terminal claim is taken
/// with `cancelled`/`deadline` (never the blocking claim), and the write
/// itself goes through the chunked stop-flag worker in [`cooperative`],
/// which checks the stop flag between chunks and calls
/// `CancelSynchronousIo` on cancel/deadline. A cancelled or expired
/// diagnostic is dropped silently: it is best-effort output on a run that
/// is already reporting its own cancellation.
pub fn write_diagnostic_with_cancel(
    bytes: &[u8],
    cancelled: &AtomicBool,
    deadline: Option<Instant>,
) {
    if bytes.is_empty() {
        return;
    }
    let Ok(target) = handle(2) else {
        return;
    };
    let target = target as usize;
    // Diagnostics share the merged log: serialize filter+write like any
    // other hardened stderr write, including the merged single-flight claim
    // so a streaming diagnostic cannot filter before uncertain in-flight
    // bytes land. The claim wait observes this call's cancel/deadline, so a
    // stopped run does not hang behind a wedged in-flight write either.
    let _sink = crate::github_actions::enabled().then(crate::github_actions::terminal_sink_lock);
    let _merged = if crate::github_actions::enabled() {
        match reserve_merged_terminal(cancelled, deadline) {
            Ok(reservation) => Some(reservation),
            Err(_) => return,
        }
    } else {
        None
    };
    let data = if crate::github_actions::enabled() {
        crate::github_actions::filter_stderr(bytes)
    } else {
        take_io_buffer(bytes)
    };
    if data.is_empty() {
        return_io_buffer(data);
        return;
    }
    let _ = cooperative(cancelled, deadline, move |stop| {
        // The merged claim stays with this caller while the worker writes;
        // `cooperative` only returns after the worker is cancelled or done,
        // so no later hardened filter can classify before these bytes land.
        let result = write_all(target as HANDLE, &data, &stop);
        return_io_buffer(data);
        result
    });
}

/// Write a true end-of-stream stderr diagnostic: sink-atomic filter+flush when
/// hardening is on (so a trailing held prefix is delivered, not truncated),
/// otherwise the plain [`write_diagnostic`] path. Only for diagnostics after
/// which this run or process writes no more stderr; see the Unix counterpart
/// in `super::stdio` for why mid-stream writes must not flush.
pub fn write_exit_diagnostic(bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    if crate::github_actions::enabled() {
        let _ = crate::github_actions::write_stderr_final(bytes);
    } else {
        write_diagnostic(bytes);
    }
}
pub(super) fn capture_stdin(
    limit: usize,
    signals: &Signals,
    timeout: Option<Duration>,
) -> Result<Vec<u8>> {
    let deadline = timeout
        .map(|d| {
            Instant::now()
                .checked_add(d)
                .context("stdin timeout too large")
        })
        .transpose()?;
    cooperative(&signals.cancelled, deadline, move |stop| {
        let mut output = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            if stop.load(Ordering::Relaxed) {
                bail!("stdin cancelled");
            }
            use std::io::Read;
            let read = match std::io::stdin().lock().read(&mut chunk) {
                Ok(read) => read,
                Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => return Ok(output),
                Err(error) => return Err(error).context("reading stdin"),
            };
            if read == 0 {
                return Ok(output);
            }
            if read as usize > limit.saturating_sub(output.len()) {
                bail!("stdin exceeds maximum of {limit} bytes");
            }
            output.extend_from_slice(&chunk[..read as usize]);
        }
    })
}

#[cfg(test)]
mod tests {
    use super::console_wide;
    use std::io::Read;
    use std::os::windows::io::AsRawHandle;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    };
    use std::time::{Duration, Instant};

    /// Serializes the tests that drive the shared I/O worker pool, so the spawn
    /// count below is exact and no test cancels another test's worker.
    static POOL_TESTS: Mutex<()> = Mutex::new(());

    fn pool_lock() -> std::sync::MutexGuard<'static, ()> {
        POOL_TESTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn displayed(data: &[u8]) -> String {
        String::from_utf16_lossy(&console_wide(data))
    }

    #[test]
    fn invalid_console_byte_becomes_replacement_char_and_keeps_exit_zero_path() {
        assert_eq!(displayed(&[0xFF, 0x41]), "�A");
    }

    #[test]
    fn valid_utf8_console_output_passes_through_unchanged() {
        assert_eq!(displayed("héllo 雪".as_bytes()), "héllo 雪");
    }

    #[test]
    fn empty_console_output_stays_empty() {
        assert!(console_wide(&[]).is_empty());
    }

    #[test]
    fn truncated_multibyte_sequence_becomes_one_replacement_char() {
        assert_eq!(displayed(&[0xE2, 0x82]), "�");
    }

    #[test]
    fn relay_releases_complete_invalid_sequence_for_replacement() {
        let mut pending = Vec::new();
        let ready = super::console_relay_ready(&mut pending, &[0xFF, 0x41]);
        assert!(pending.is_empty());
        assert_eq!(displayed(&ready), "�A");
    }

    #[test]
    fn relay_holds_a_multibyte_character_split_across_chunks() {
        let mut pending = Vec::new();
        assert!(super::console_relay_ready(&mut pending, &[0xE2, 0x82]).is_empty());
        let ready = super::console_relay_ready(&mut pending, &[0xAC, 0x41]);
        assert!(pending.is_empty());
        assert_eq!(displayed(&ready), "€A");
    }

    #[test]
    fn sequential_writes_reuse_one_io_worker_thread() {
        let _guard = pool_lock();
        let cancelled = AtomicBool::new(false);
        let before = super::IO_WORKERS_SPAWNED.load(Ordering::SeqCst);
        for _ in 0..1_000 {
            super::cooperative(&cancelled, None, |_stop| Ok(())).unwrap();
        }
        // One thread serves all 1,000 writes. The bound is loose only to tolerate
        // other test binaries in this process, not per-write thread creation.
        let spawned = super::IO_WORKERS_SPAWNED.load(Ordering::SeqCst) - before;
        assert!(spawned < 10, "spawned {spawned} threads for 1,000 writes");
    }

    #[test]
    fn panicking_io_job_reports_a_panicked_worker() {
        let _guard = pool_lock();
        let cancelled = AtomicBool::new(false);
        let error =
            super::cooperative::<()>(&cancelled, None, |_stop| panic!("job failed")).unwrap_err();
        assert_eq!(format!("{error:#}"), "standard I/O worker panicked");
        // The panicked worker is dropped, not parked; the next call still succeeds.
        super::cooperative(&cancelled, None, |_stop| Ok(7)).unwrap();
    }

    #[test]
    fn deadline_stops_a_write_blocked_on_a_full_pipe() {
        let _guard = pool_lock();
        let (reader, writer) = std::io::pipe().unwrap();
        let started = Instant::now();
        let deadline = Instant::now() + Duration::from_millis(200);
        let error = super::write_bytes(
            writer.as_raw_handle() as usize,
            vec![7; 8 << 20],
            &AtomicBool::new(false),
            Some(deadline),
        )
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("execution deadline exceeded"),
            "{error:#}"
        );
        assert!(started.elapsed() < Duration::from_secs(20));
        drop(reader);
    }

    #[test]
    fn cancel_flag_stops_a_write_blocked_on_a_full_pipe() {
        let _guard = pool_lock();
        let (reader, writer) = std::io::pipe().unwrap();
        let cancelled = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(100));
                cancelled.store(true, Ordering::Relaxed);
            });
            let error = super::write_bytes(
                writer.as_raw_handle() as usize,
                vec![7; 8 << 20],
                &cancelled,
                None,
            )
            .unwrap_err();
            assert_eq!(format!("{error:#}"), "workflow cancelled by signal");
        });
        drop(reader);
    }

    #[test]
    fn adaptive_wait_policy_backs_off_and_respects_bounds() {
        let mut contention = super::AdaptiveWaitPolicy::for_contention();
        assert_eq!(contention.next_wait_capped(None), Duration::from_millis(1));
        assert_eq!(contention.next_wait_capped(None), Duration::from_millis(2));
        assert_eq!(contention.next_wait_capped(None), Duration::from_millis(4));
        assert_eq!(contention.next_wait_capped(None), Duration::from_millis(8));
        assert_eq!(contention.next_wait_capped(None), Duration::from_millis(16));
        assert_eq!(contention.next_wait_capped(None), Duration::from_millis(25));
        assert_eq!(contention.next_wait_capped(None), Duration::from_millis(25));

        let mut coop = super::AdaptiveWaitPolicy::for_cooperative();
        assert_eq!(coop.next_wait_capped(None), Duration::from_millis(5));
        assert_eq!(coop.next_wait_capped(None), Duration::from_millis(10));
        assert_eq!(coop.next_wait_capped(None), Duration::from_millis(20));
        assert_eq!(coop.next_wait_capped(None), Duration::from_millis(40));
        assert_eq!(coop.next_wait_capped(None), Duration::from_millis(50));
        assert_eq!(coop.next_wait_capped(None), Duration::from_millis(50));
    }

    #[test]
    fn every_byte_reaches_the_reader_across_write_chunks() {
        let _guard = pool_lock();
        let (mut reader, writer) = std::io::pipe().unwrap();
        // Larger than the 32 KiB chunk that write_all issues per WriteFile call.
        let payload: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let expected = payload.clone();
        let reading = std::thread::spawn(move || {
            let mut received = Vec::new();
            reader.read_to_end(&mut received).map(|_| received)
        });
        super::write_bytes(
            writer.as_raw_handle() as usize,
            payload,
            &AtomicBool::new(false),
            None,
        )
        .unwrap();
        drop(writer);
        let received = reading.join().unwrap().unwrap();
        assert!(received == expected, "reader got {} bytes", received.len());
    }
}
