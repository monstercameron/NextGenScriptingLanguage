//! Output targets of a run: redirect and append files, their authorization,
//! the hardened open, and the durable write.

use super::{write_with_deadline, Signals, FORCE_STDERR_CAPTURE};
use crate::manifest::Registry;
use anyhow::{bail, Context, Result};
use std::fs::File;
use std::path::{Path, PathBuf};

/// Scopes forced stderr capture to one redirected native command.
pub(super) struct ForceStderrCapture(bool);
impl ForceStderrCapture {
    pub(super) fn enter(on: bool) -> Self {
        Self(FORCE_STDERR_CAPTURE.with(|flag| flag.replace(on)))
    }
}
impl Drop for ForceStderrCapture {
    fn drop(&mut self) {
        FORCE_STDERR_CAPTURE.with(|flag| flag.set(self.0));
    }
}

/// A `Redirect` step waiting for the command that follows it.
pub(super) struct PendingRedirect {
    pub(super) target: crate::ast::RedirectTarget,
    pub(super) destination: Option<PathBuf>,
    /// Opened, authorized and re-checked when the redirect step runs, before the
    /// command starts. Writes go through this handle, not a later path lookup. A
    /// replaced (not appended) file is truncated only when its command starts.
    pub(super) file: Option<File>,
    /// The native command received the stream itself, so its bytes already reached
    /// their destination as they were written and nothing is replayed afterwards.
    pub(super) streamed: bool,
}

impl PendingRedirect {
    pub(super) fn new(
        target: crate::ast::RedirectTarget,
        destination: Option<PathBuf>,
        file: Option<File>,
    ) -> Self {
        Self {
            target,
            destination,
            file,
            streamed: false,
        }
    }

    /// Only a merged redirect captures stderr in memory. File targets and `stdout
    /// to stderr` are handed to a native command directly; the captured fallback
    /// serves backends that do not start a native process.
    pub(super) fn captures_stderr(&self) -> bool {
        matches!(self.target, crate::ast::RedirectTarget::StderrMerged)
    }

    /// The stream to hand to the one native command this redirect applies to: a
    /// duplicate of the opened stderr file, or this process's stderr as stdout.
    pub(super) fn stream(&self) -> Result<Option<RedirectedStream>> {
        use crate::ast::RedirectTarget;
        Ok(match (self.target, self.file.as_ref()) {
            (RedirectTarget::StderrFile | RedirectTarget::StderrAppend, Some(file)) => {
                Some(RedirectedStream::StderrFile {
                    file: file
                        .try_clone()
                        .context("could not share the redirected stderr file")?,
                    truncate: self.target == RedirectTarget::StderrFile,
                })
            }
            (RedirectTarget::StdoutToStderr, _) => Some(RedirectedStream::StdoutToStderr),
            _ => None,
        })
    }

    /// Make a streamed stderr file durable once its command has ended.
    pub(super) fn finish_stream(&mut self) -> Result<()> {
        match (self.streamed, self.file.as_mut()) {
            (true, Some(file)) => file
                .sync_all()
                .context("could not sync redirected stderr file"),
            _ => Ok(()),
        }
    }

    /// Write the command's captured stderr through the handle opened before it ran,
    /// when the command did not receive the file itself. A merged or stdout target
    /// leaves the file alone.
    pub(super) fn write_stderr(&mut self, stderr: &[u8]) -> Result<()> {
        use std::io::Write as _;
        if self.streamed {
            return self.finish_stream();
        }
        match (self.target, self.file.as_mut()) {
            (
                target @ (crate::ast::RedirectTarget::StderrFile
                | crate::ast::RedirectTarget::StderrAppend),
                Some(file),
            ) => {
                if target == crate::ast::RedirectTarget::StderrFile {
                    file.set_len(0)
                        .context("could not truncate redirected stderr file")?;
                }
                file.write_all(stderr)
                    .context("could not write redirected stderr")?;
                file.sync_all()
                    .context("could not sync redirected stderr file")
            }
            _ => Ok(()),
        }
    }

    /// Route a completed command's output and return the stdout that remains in
    /// the pipeline. Stdout to stderr leaves nothing for the pipeline to read.
    pub(super) fn route(
        &mut self,
        stdout: Vec<u8>,
        stderr: &[u8],
        signals: &Signals,
    ) -> Result<Vec<u8>> {
        match self.target {
            crate::ast::RedirectTarget::StderrMerged => {
                let mut merged = stdout;
                merged.extend_from_slice(stderr);
                Ok(merged)
            }
            crate::ast::RedirectTarget::StdoutToStderr => {
                if !self.streamed {
                    write_with_deadline(2, &stdout, &signals.cancelled, signals.deadline)
                        .context("could not write redirected stdout to stderr")?;
                }
                Ok(Vec::new())
            }
            _ => {
                self.write_stderr(stderr)?;
                Ok(stdout)
            }
        }
    }
}

/// A stream redirect handed to a native command, so its bytes reach the target as
/// they are written: on a timeout, a cancellation or a failure nothing is lost, and
/// `stdout to stderr` keeps its order with the command's own stderr.
pub(super) enum RedirectedStream {
    /// The command's stderr is the redirect file; `truncate` replaces its contents
    /// when the command starts.
    StderrFile { file: File, truncate: bool },
    /// The command's stdout is a duplicate of this process's stderr.
    StdoutToStderr,
}

struct ActiveStream {
    stream: Option<RedirectedStream>,
    stdout: bool,
    used: bool,
}

thread_local! {
    /// The stream redirect of the one native command running on this thread.
    static ACTIVE_STREAM: std::cell::RefCell<Option<ActiveStream>> =
        const { std::cell::RefCell::new(None) };
}

/// Offers a stream redirect to the native command started on this thread while it
/// is alive. Dropping it withdraws an unused offer.
pub(super) struct StreamScope(Option<ActiveStream>);

impl StreamScope {
    pub(super) fn enter(stream: Option<RedirectedStream>) -> Self {
        let active = stream.map(|stream| ActiveStream {
            stdout: matches!(stream, RedirectedStream::StdoutToStderr),
            stream: Some(stream),
            used: false,
        });
        Self(ACTIVE_STREAM.with(|cell| cell.replace(active)))
    }

    /// Whether a native command took the stream.
    pub(super) fn used(&self) -> bool {
        ACTIVE_STREAM.with(|cell| cell.borrow().as_ref().is_some_and(|active| active.used))
    }
}

impl Drop for StreamScope {
    fn drop(&mut self) {
        let previous = self.0.take();
        ACTIVE_STREAM.with(|cell| *cell.borrow_mut() = previous);
    }
}

/// Which stream of the native command on this thread is redirected straight to its
/// target: `(stdout, stderr)`. Such a stream is not captured.
pub(super) fn streamed_redirect() -> (bool, bool) {
    ACTIVE_STREAM.with(|cell| {
        cell.borrow()
            .as_ref()
            .map_or((false, false), |active| (active.stdout, !active.stdout))
    })
}

/// Take the redirected stream for the native command about to start: its stdout
/// and stderr replacements. A replaced stderr file is truncated here, when the
/// command starts, so a command that never starts leaves the file as it was.
pub(super) fn take_redirected_stdio(
) -> Result<(Option<std::process::Stdio>, Option<std::process::Stdio>)> {
    let Some(stream) = ACTIVE_STREAM.with(|cell| {
        cell.borrow_mut().as_mut().and_then(|active| {
            let stream = active.stream.take();
            active.used |= stream.is_some();
            stream
        })
    }) else {
        return Ok((None, None));
    };
    // Under Actions hardening a `stdout to stderr` redirect must not attach
    // the terminal descriptor directly: the child would bypass sanitization.
    // Decline the direct wiring so the bytes flow through capture and the
    // sanitizing stderr writer instead. File targets stay direct.
    if crate::github_actions::enabled() && matches!(stream, RedirectedStream::StdoutToStderr) {
        ACTIVE_STREAM.with(|cell| {
            if let Some(active) = cell.borrow_mut().as_mut() {
                active.used = false;
            }
        });
        return Ok((None, None));
    }
    match stream {
        RedirectedStream::StderrFile { file, truncate } => {
            if truncate {
                file.set_len(0)
                    .context("could not truncate redirected stderr file")?;
            }
            Ok((None, Some(std::process::Stdio::from(file))))
        }
        RedirectedStream::StdoutToStderr => {
            #[cfg(unix)]
            let stderr = {
                use std::os::fd::AsFd as _;
                std::io::stderr().as_fd().try_clone_to_owned()
            };
            #[cfg(windows)]
            let stderr = {
                use std::os::windows::io::AsHandle as _;
                std::io::stderr().as_handle().try_clone_to_owned()
            };
            let stderr = stderr.context("could not attach the command's stdout to stderr")?;
            Ok((Some(std::process::Stdio::from(stderr)), None))
        }
    }
}

/// Volume, file index and link count of an open Windows file.
#[cfg(windows)]
pub(super) fn windows_file_info(
    file: &File,
) -> Result<windows_sys::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };
    // SAFETY: BY_HANDLE_FILE_INFORMATION is a plain C struct of integers and FILETIME values, for
    // which the all-zero bit pattern is valid. The call below fills it in on success.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: the handle belongs to `file`, which outlives this call, and
    // `info` is a valid, writable structure of the size the API expects.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, &mut info) } == 0 {
        return Err(std::io::Error::last_os_error()).context("reading file identity");
    }
    Ok(info)
}

/// Check that an opened file is the file the authorized, resolved path names. A link
/// swapped in between the authorization and the open must not change what the grant
/// covered. Unix compares device and inode; Windows has no equivalent check here yet
/// (see the threat model).
pub(super) fn verify_opened_identity(file: &File, resolved: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let opened = file.metadata()?;
        let by_path = std::fs::metadata(resolved)
            .with_context(|| format!("checking {}", resolved.display()))?;
        if opened.dev() != by_path.dev() || opened.ino() != by_path.ino() {
            bail!(
                "file changed while it was being opened: {}",
                resolved.display()
            );
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (file, resolved);
    }
    Ok(())
}

/// Authorize and open one output target of a redirect or a detached launch. Every
/// output file takes this path: the write grant and the persistence policy are
/// checked before the hardened open, so no output target has its own rules.
pub(super) fn open_redirect_target(
    destination: &Path,
    append: bool,
    registry: &Registry,
    signals: &Signals,
    cwd: &Path,
) -> Result<File> {
    crate::capabilities::authorize_host_path(
        registry,
        destination,
        crate::capabilities::HostAccess::Write,
        cwd,
    )?;
    crate::security::authorize_persistence_set(
        registry,
        "workflow.redirect",
        crate::security::PersistenceKind::Save,
        &signals.sensitivity_floor(),
    )?;
    open_output_file(destination, append, registry, cwd)
}

/// Open a redirect or append target before any command runs, and keep the handle
/// that later writes use. The final component must not be a link, and the file
/// the handle now refers to must lie inside the write grant. The file is never
/// truncated here: a caller that replaces it truncates through the handle after
/// these checks, so a refused path keeps its old contents.
pub(super) fn open_output_file(
    destination: &Path,
    append: bool,
    registry: &Registry,
    cwd: &Path,
) -> Result<File> {
    #[cfg(windows)]
    reject_reserved_device_name(destination)?;
    // New files are owner-only (0600 on Unix).
    let mut options = crate::platform::private_options();
    options.write(true).create(true);
    if append {
        options.append(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Refuse a symlink in the final component instead of following it.
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // Open a reparse point itself, then reject it from the handle below.
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options
        .open(destination)
        .with_context(|| format!("opening {} for output", destination.display()))?;
    if !file
        .metadata()
        .with_context(|| format!("checking {}", destination.display()))?
        .is_file()
    {
        bail!(
            "refusing to write to a non-regular file: {}",
            destination.display()
        );
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            bail!(
                "refusing to write through a link or reparse point: {}",
                destination.display()
            );
        }
    }
    // Re-check the resolved path, so a link in an intermediate directory cannot
    // move the write outside the grant.
    let canonical = std::fs::canonicalize(destination)
        .with_context(|| format!("resolving {}", destination.display()))?;
    crate::capabilities::authorize_host_path(
        registry,
        &canonical,
        crate::capabilities::HostAccess::Write,
        cwd,
    )?;
    // The grant applies to the file that was opened, not to a path looked up
    // again later: its identity must match the authorized path.
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let opened = file.metadata()?;
        let by_path = std::fs::metadata(&canonical)
            .with_context(|| format!("checking {}", canonical.display()))?;
        if opened.dev() != by_path.dev() || opened.ino() != by_path.ino() {
            bail!(
                "redirect target changed while it was being opened: {}",
                destination.display()
            );
        }
        if opened.nlink() > 1 {
            bail!(
                "refusing to write a hard-linked file: {}",
                destination.display()
            );
        }
    }
    #[cfg(windows)]
    {
        // Parity with the Unix identity check: the opened handle must be the same
        // file as a read-attributes-only open of the authorized path.
        let opened = windows_file_info(&file)?;
        if opened.nNumberOfLinks > 1 {
            bail!(
                "refusing to write a hard-linked file: {}",
                destination.display()
            );
        }
        let probe = {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_READ_ATTRIBUTES: u32 = 0x0080;
            const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
            std::fs::OpenOptions::new()
                .access_mode(FILE_READ_ATTRIBUTES)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                .open(&canonical)
                .with_context(|| format!("checking {}", canonical.display()))?
        };
        let authorized = windows_file_info(&probe)?;
        if (
            opened.dwVolumeSerialNumber,
            opened.nFileIndexHigh,
            opened.nFileIndexLow,
        ) != (
            authorized.dwVolumeSerialNumber,
            authorized.nFileIndexHigh,
            authorized.nFileIndexLow,
        ) {
            bail!(
                "redirect target changed while it was being opened: {}",
                destination.display()
            );
        }
    }
    Ok(file)
}

#[cfg(windows)]
fn reject_reserved_device_name(destination: &Path) -> Result<()> {
    let name = destination
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let stem = name
        .trim_end_matches([' ', '.'])
        .split('.')
        .next()
        .unwrap_or_default();
    let upper = stem.to_ascii_uppercase();
    if matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || upper
            .strip_prefix("COM")
            .or_else(|| upper.strip_prefix("LPT"))
            .is_some_and(|suffix| suffix.len() == 1 && matches!(suffix.as_bytes()[0], b'1'..=b'9'))
    {
        bail!(
            "refusing to write to reserved device name: {}",
            destination.display()
        );
    }
    Ok(())
}

#[cfg(all(test, windows))]
mod reserved_device_tests {
    use super::reject_reserved_device_name;
    use std::path::Path;

    #[test]
    fn redirect_targets_refuse_windows_device_names_case_insensitively() {
        for name in ["NUL", "con.txt", "PRN", "COM1", "LPT9"] {
            let error = reject_reserved_device_name(Path::new(name)).unwrap_err();
            assert!(format!("{error:#}").contains("reserved device name"));
        }
        reject_reserved_device_name(Path::new("nulled.txt")).unwrap();
    }
}

/// Append bytes through a handle opened by `open_output_file`, and make them durable.
pub(super) fn append_to_open_file(file: &mut File, destination: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write as _;
    file.write_all(bytes)
        .with_context(|| format!("appending to {}", destination.display()))?;
    file.sync_all()
        .with_context(|| format!("syncing {}", destination.display()))
}

/// Chunk size for bounded zero-copy transfers so cancellation, deadlines, and
/// byte limits are checked promptly without sacrificing kernel throughput.
#[allow(dead_code)]
pub(super) const ZERO_COPY_CHUNK_BYTES: usize = 256 * 1024;

/// Summary of a bounded file/pipe transfer.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct ZeroCopyStats {
    pub(super) bytes: u64,
    /// True when at least one byte was moved by `copy_file_range` or `splice`.
    pub(super) used_zero_copy: bool,
    /// True when a Linux zero-copy syscall returned a fallback errno and the
    /// transfer continued through `read`/`write`.
    pub(super) fell_back: bool,
}

#[cfg(target_os = "linux")]
fn is_append_fd(fd: std::os::fd::RawFd) -> bool {
    // SAFETY: `fd` is a valid open descriptor borrowed for this call, and
    // `F_GETFL` takes no additional arguments and writes no caller memory.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    flags >= 0 && (flags & libc::O_APPEND) != 0
}

#[cfg(target_os = "linux")]
pub(super) fn is_zero_copy_fallback_error(error: &std::io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::EINVAL | libc::EXDEV | libc::ENOSYS | libc::EOPNOTSUPP)
    )
}

#[allow(dead_code)]
pub(super) fn check_transfer_budget(
    cancelled: &std::sync::atomic::AtomicBool,
    deadline: Option<std::time::Instant>,
) -> Result<()> {
    super::check_deadline(deadline)?;
    if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
        bail!("workflow cancelled by signal");
    }
    Ok(())
}

#[allow(dead_code)]
pub(super) fn output_limit_error(limit: u64) -> anyhow::Error {
    std::io::Error::new(
        std::io::ErrorKind::QuotaExceeded,
        format!("output exceeds maximum of {limit} bytes"),
    )
    .into()
}

#[cfg(unix)]
fn poll_wait_ms(deadline: Option<std::time::Instant>) -> libc::c_int {
    const MAX_SLICE_MS: u128 = 20;
    let Some(end) = deadline else {
        return MAX_SLICE_MS as libc::c_int;
    };
    let remaining_ms = end
        .saturating_duration_since(std::time::Instant::now())
        .as_millis();
    remaining_ms.min(MAX_SLICE_MS) as libc::c_int
}

#[cfg(target_os = "linux")]
fn try_copy_file_range(
    src_fd: std::os::fd::RawFd,
    dst_fd: std::os::fd::RawFd,
    len: usize,
) -> std::io::Result<usize> {
    // Use libc::syscall so older glibc and musl targets compile cleanly and
    // surface ENOSYS on kernels without copy_file_range support.
    let copied = {
        // SAFETY: src_fd and dst_fd are valid open descriptors borrowed for this
        // call. Both offset pointers are null, so the kernel reads and updates
        // each descriptor's own file offset without touching caller memory.
        unsafe {
            libc::syscall(
                libc::SYS_copy_file_range,
                src_fd,
                std::ptr::null_mut::<libc::loff_t>(),
                dst_fd,
                std::ptr::null_mut::<libc::loff_t>(),
                len,
                0 as libc::c_uint,
            )
        }
    };
    if copied < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(copied as usize)
    }
}

#[cfg(target_os = "linux")]
pub(super) fn try_splice(
    src_fd: std::os::fd::RawFd,
    dst_fd: std::os::fd::RawFd,
    len: usize,
) -> std::io::Result<usize> {
    let flags = libc::SPLICE_F_MOVE | libc::SPLICE_F_NONBLOCK;
    let moved = {
        // SAFETY: src_fd and dst_fd are valid open descriptors borrowed for this
        // call. Both offset pointers are null, so pipes use stream position and
        // files use/update their current file offset with no caller pointer access.
        unsafe {
            libc::splice(
                src_fd,
                std::ptr::null_mut(),
                dst_fd,
                std::ptr::null_mut(),
                len,
                flags,
            )
        }
    };
    if moved < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(moved as usize)
    }
}

#[cfg(unix)]
fn write_all_fd(
    dst_fd: std::os::fd::RawFd,
    buf: &[u8],
    cancelled: &std::sync::atomic::AtomicBool,
    deadline: Option<std::time::Instant>,
) -> Result<()> {
    let mut offset = 0usize;
    while offset < buf.len() {
        check_transfer_budget(cancelled, deadline)?;
        let written = {
            // SAFETY: offset < buf.len(), so buf[offset..] is valid readable
            // storage of length buf.len() - offset. dst_fd is borrowed open.
            unsafe { libc::write(dst_fd, buf[offset..].as_ptr().cast(), buf.len() - offset) }
        };
        if written > 0 {
            offset += written as usize;
            continue;
        }
        if written == 0 {
            bail!("writing output made no progress");
        }
        let error = std::io::Error::last_os_error();
        if matches!(
            error.kind(),
            std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock
        ) {
            continue;
        }
        return Err(error).context("writing transferred bytes");
    }
    Ok(())
}

#[cfg(unix)]
fn probe_extra_byte_fd(
    src_fd: std::os::fd::RawFd,
    limit: u64,
    cancelled: &std::sync::atomic::AtomicBool,
    deadline: Option<std::time::Instant>,
    poll_readable: bool,
) -> Result<()> {
    let mut probe = [0u8; 1];
    loop {
        check_transfer_budget(cancelled, deadline)?;
        if poll_readable {
            let wait = poll_wait_ms(deadline);
            match crate::platform::unix_ffi::poll_one(src_fd, libc::POLLIN, wait) {
                Ok((0, _)) => continue,
                Ok((_, revents)) if revents & libc::POLLNVAL != 0 => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "source descriptor is not open for reading",
                    )
                    .into());
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error).context("waiting for source EOF"),
            }
            check_transfer_budget(cancelled, deadline)?;
        }
        let count = {
            // SAFETY: probe is a live 1-byte buffer and src_fd is borrowed open.
            unsafe { libc::read(src_fd, probe.as_mut_ptr().cast(), probe.len()) }
        };
        if count > 0 {
            return Err(output_limit_error(limit));
        }
        if count == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if matches!(
            error.kind(),
            std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock
        ) {
            continue;
        }
        return Err(error).context("probing source EOF");
    }
}

/// Copy bytes from `src` to `dst` up to `limit` bytes, failing with
/// `io::ErrorKind::QuotaExceeded` if `src` contains more than `limit` bytes.
/// On Linux this tries `copy_file_range` first and falls back automatically to
/// `read`/`write` on `EINVAL`, `EXDEV`, `ENOSYS`, or `EOPNOTSUPP`.
#[allow(dead_code)]
pub(super) fn zero_copy_file_to_file(
    src: &mut File,
    dst: &mut File,
    limit: u64,
    cancelled: &std::sync::atomic::AtomicBool,
    deadline: Option<std::time::Instant>,
) -> Result<ZeroCopyStats> {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let src_fd = src.as_raw_fd();
        let dst_fd = dst.as_raw_fd();
        let mut stats = ZeroCopyStats::default();
        #[cfg(target_os = "linux")]
        let mut use_zero_copy = true;
        let mut buffer = Vec::<u8>::new();

        loop {
            check_transfer_budget(cancelled, deadline)?;
            let remaining = limit.saturating_sub(stats.bytes);
            if remaining == 0 {
                probe_extra_byte_fd(src_fd, limit, cancelled, deadline, false)?;
                return Ok(stats);
            }
            let chunk = remaining.min(ZERO_COPY_CHUNK_BYTES as u64) as usize;

            #[cfg(target_os = "linux")]
            if use_zero_copy {
                match try_copy_file_range(src_fd, dst_fd, chunk) {
                    Ok(0) => return Ok(stats),
                    Ok(count) => {
                        stats.bytes = stats.bytes.saturating_add(count as u64);
                        stats.used_zero_copy = true;
                        continue;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error)
                        if is_zero_copy_fallback_error(&error)
                            || (error.raw_os_error() == Some(libc::EBADF)
                                && is_append_fd(dst_fd)) =>
                    {
                        stats.fell_back = true;
                        use_zero_copy = false;
                    }
                    Err(error) => return Err(error).context("copying file with copy_file_range"),
                }
            }

            if buffer.is_empty() {
                buffer.resize(64 * 1024, 0);
            }
            let to_read = chunk.min(buffer.len());
            let count = {
                // SAFETY: buffer is allocated and initialized for at least to_read
                // bytes; src_fd is borrowed open from `src`.
                unsafe { libc::read(src_fd, buffer.as_mut_ptr().cast(), to_read) }
            };
            if count == 0 {
                return Ok(stats);
            }
            if count < 0 {
                let error = std::io::Error::last_os_error();
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock
                ) {
                    continue;
                }
                return Err(error).context("reading source file");
            }
            let count = count as usize;
            write_all_fd(dst_fd, &buffer[..count], cancelled, deadline)?;
            stats.bytes = stats.bytes.saturating_add(count as u64);
        }
    }
    #[cfg(not(unix))]
    {
        use std::io::{Read as _, Write as _};
        let mut stats = ZeroCopyStats::default();
        let mut buffer = vec![0u8; 64 * 1024];
        loop {
            check_transfer_budget(cancelled, deadline)?;
            let remaining = limit.saturating_sub(stats.bytes);
            if remaining == 0 {
                let mut probe = [0u8; 1];
                loop {
                    check_transfer_budget(cancelled, deadline)?;
                    match src.read(&mut probe) {
                        Ok(0) => return Ok(stats),
                        Ok(_) => return Err(output_limit_error(limit)),
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(error) => return Err(error).context("probing source EOF"),
                    }
                }
            }
            let to_read = remaining.min(buffer.len() as u64) as usize;
            let count = match src.read(&mut buffer[..to_read]) {
                Ok(0) => return Ok(stats),
                Ok(count) => count,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error).context("reading source file"),
            };
            dst.write_all(&buffer[..count])
                .context("writing destination file")?;
            stats.bytes = stats.bytes.saturating_add(count as u64);
        }
    }
}

/// Copy bytes from a pipe descriptor to `dst` up to `limit` bytes, failing with
/// `io::ErrorKind::QuotaExceeded` if the pipe produces more than `limit` bytes.
/// On Linux this uses `splice` with `SPLICE_F_MOVE | SPLICE_F_NONBLOCK` after
/// polling for readability and falls back automatically to `read`/`write` on
/// `EINVAL`, `EXDEV`, `ENOSYS`, or `EOPNOTSUPP`.
#[allow(dead_code)]
#[cfg(unix)]
pub(super) fn zero_copy_pipe_to_file(
    pipe_fd: std::os::fd::RawFd,
    dst: &mut File,
    limit: u64,
    cancelled: &std::sync::atomic::AtomicBool,
    deadline: Option<std::time::Instant>,
) -> Result<ZeroCopyStats> {
    use std::os::fd::AsRawFd;
    let dst_fd = dst.as_raw_fd();
    let mut stats = ZeroCopyStats::default();
    #[cfg(target_os = "linux")]
    let mut use_zero_copy = true;
    let mut buffer = Vec::<u8>::new();

    loop {
        check_transfer_budget(cancelled, deadline)?;
        let remaining = limit.saturating_sub(stats.bytes);
        if remaining == 0 {
            probe_extra_byte_fd(pipe_fd, limit, cancelled, deadline, true)?;
            return Ok(stats);
        }

        let wait = poll_wait_ms(deadline);
        match crate::platform::unix_ffi::poll_one(pipe_fd, libc::POLLIN, wait) {
            Ok((0, _)) => continue,
            Ok((_, revents)) if revents & libc::POLLNVAL != 0 => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "source pipe descriptor is not open",
                )
                .into());
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error).context("waiting for source pipe"),
        }
        check_transfer_budget(cancelled, deadline)?;

        let chunk = remaining.min(ZERO_COPY_CHUNK_BYTES as u64) as usize;
        #[cfg(target_os = "linux")]
        if use_zero_copy {
            match try_splice(pipe_fd, dst_fd, chunk) {
                Ok(0) => return Ok(stats),
                Ok(count) => {
                    stats.bytes = stats.bytes.saturating_add(count as u64);
                    stats.used_zero_copy = true;
                    continue;
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock
                    ) =>
                {
                    continue;
                }
                Err(error) if is_zero_copy_fallback_error(&error) => {
                    stats.fell_back = true;
                    use_zero_copy = false;
                }
                Err(error) => return Err(error).context("splicing pipe to file"),
            }
        }

        if buffer.is_empty() {
            buffer.resize(64 * 1024, 0);
        }
        let to_read = chunk.min(buffer.len());
        let count = {
            // SAFETY: buffer is allocated and initialized for at least to_read
            // bytes; pipe_fd is borrowed open and poll just reported readiness.
            unsafe { libc::read(pipe_fd, buffer.as_mut_ptr().cast(), to_read) }
        };
        if count == 0 {
            return Ok(stats);
        }
        if count < 0 {
            let error = std::io::Error::last_os_error();
            if matches!(
                error.kind(),
                std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock
            ) {
                continue;
            }
            return Err(error).context("reading source pipe");
        }
        let count = count as usize;
        write_all_fd(dst_fd, &buffer[..count], cancelled, deadline)?;
        stats.bytes = stats.bytes.saturating_add(count as u64);
    }
}

struct TempSaveGuard {
    path: Option<PathBuf>,
}

impl Drop for TempSaveGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn create_atomic_temp_file(destination: &Path) -> Result<(File, PathBuf, PathBuf)> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let parent = match destination.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let name = destination
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("output");
    let pid = std::process::id();

    for _ in 0..64 {
        let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp_path = parent.join(format!(".{name}.{pid}.{sequence}.tmp"));
        let mut options = crate::platform::private_options();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        }
        match options.open(&temp_path) {
            Ok(file) => return Ok((file, temp_path, parent)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "creating temporary file for atomic save to {}",
                        destination.display()
                    )
                });
            }
        }
    }
    bail!(
        "could not create a unique temporary file for {}",
        destination.display()
    )
}

fn commit_atomic_temp_file(
    temp_file: File,
    temp_path: &Path,
    parent: &Path,
    destination: &Path,
    guard: &mut TempSaveGuard,
    cancelled: &std::sync::atomic::AtomicBool,
    deadline: Option<std::time::Instant>,
) -> Result<()> {
    temp_file
        .sync_all()
        .with_context(|| format!("syncing temporary file {}", temp_path.display()))?;
    drop(temp_file);
    check_transfer_budget(cancelled, deadline)?;
    std::fs::rename(temp_path, destination).with_context(|| {
        format!(
            "renaming temporary file {} to {}",
            temp_path.display(),
            destination.display()
        )
    })?;
    guard.path = None;
    #[cfg(unix)]
    if let Ok(directory) = File::open(parent) {
        let _ = directory.sync_all();
    }
    #[cfg(not(unix))]
    let _ = parent;
    Ok(())
}

/// Atomically save up to `limit` bytes from `src` into `destination` by writing
/// into a sibling owner-only temporary file, syncing it, and renaming it into
/// place. On error, byte-limit overflow, or cancellation the temporary file is
/// removed and `destination` stays untouched.
#[allow(dead_code)]
pub(super) fn atomic_save_file_to_path(
    src: &mut File,
    destination: &Path,
    limit: u64,
    cancelled: &std::sync::atomic::AtomicBool,
    deadline: Option<std::time::Instant>,
) -> Result<ZeroCopyStats> {
    check_transfer_budget(cancelled, deadline)?;
    let (mut temp_file, temp_path, parent) = create_atomic_temp_file(destination)?;
    let mut guard = TempSaveGuard {
        path: Some(temp_path.clone()),
    };
    let stats = zero_copy_file_to_file(src, &mut temp_file, limit, cancelled, deadline)?;
    commit_atomic_temp_file(
        temp_file,
        &temp_path,
        &parent,
        destination,
        &mut guard,
        cancelled,
        deadline,
    )?;
    Ok(stats)
}

/// Atomically save up to `limit` bytes from a pipe descriptor into `destination`
/// by splicing (or falling back to `read`/`write`) into a sibling owner-only
/// temporary file, syncing it, and renaming it into place. On error, byte-limit
/// overflow, or cancellation the temporary file is removed and `destination`
/// stays untouched.
#[allow(dead_code)]
#[cfg(unix)]
pub(super) fn atomic_save_pipe_to_path(
    pipe_fd: std::os::fd::RawFd,
    destination: &Path,
    limit: u64,
    cancelled: &std::sync::atomic::AtomicBool,
    deadline: Option<std::time::Instant>,
) -> Result<ZeroCopyStats> {
    check_transfer_budget(cancelled, deadline)?;
    let (mut temp_file, temp_path, parent) = create_atomic_temp_file(destination)?;
    let mut guard = TempSaveGuard {
        path: Some(temp_path.clone()),
    };
    let stats = zero_copy_pipe_to_file(pipe_fd, &mut temp_file, limit, cancelled, deadline)?;
    commit_atomic_temp_file(
        temp_file,
        &temp_path,
        &parent,
        destination,
        &mut guard,
        cancelled,
        deadline,
    )?;
    Ok(stats)
}

#[cfg(test)]
mod zero_copy_tests {
    use super::*;
    use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
    use std::sync::atomic::AtomicBool;
    use std::time::Instant;

    #[cfg(target_os = "linux")]
    #[test]
    fn fallback_error_classification_matches_spec() {
        for code in [libc::EINVAL, libc::EXDEV, libc::ENOSYS, libc::EOPNOTSUPP] {
            let error = std::io::Error::from_raw_os_error(code);
            assert!(
                is_zero_copy_fallback_error(&error),
                "expected fallback for {code}"
            );
        }
        for code in [libc::EBADF, libc::EIO, libc::EPIPE, libc::ENOSPC] {
            let error = std::io::Error::from_raw_os_error(code);
            assert!(
                !is_zero_copy_fallback_error(&error),
                "unexpected fallback for {code}"
            );
        }
    }

    #[test]
    fn file_to_file_transfers_empty_small_and_multi_mib_exactly() {
        for size in [0usize, 1, 4096, 4 * 1024 * 1024 + 123] {
            let expected: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
            let mut src = tempfile::tempfile().unwrap();
            src.write_all(&expected).unwrap();
            src.seek(SeekFrom::Start(0)).unwrap();

            let mut dst = tempfile::tempfile().unwrap();
            let stats = zero_copy_file_to_file(
                &mut src,
                &mut dst,
                expected.len() as u64,
                &AtomicBool::new(false),
                None,
            )
            .unwrap();
            assert_eq!(stats.bytes, expected.len() as u64);
            #[cfg(target_os = "linux")]
            if !expected.is_empty() {
                assert!(stats.used_zero_copy || stats.fell_back);
            }
            dst.seek(SeekFrom::Start(0)).unwrap();
            let mut actual = Vec::new();
            dst.read_to_end(&mut actual).unwrap();
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn file_to_file_enforces_exact_byte_limit_and_cancellation() {
        let payload = vec![b'a'; 100];
        let mut src = tempfile::tempfile().unwrap();
        src.write_all(&payload).unwrap();
        src.seek(SeekFrom::Start(0)).unwrap();
        let mut dst = tempfile::tempfile().unwrap();

        let err = zero_copy_file_to_file(&mut src, &mut dst, 99, &AtomicBool::new(false), None)
            .unwrap_err();
        let io_err = err
            .downcast_ref::<std::io::Error>()
            .expect("QuotaExceeded io error");
        assert_eq!(io_err.kind(), std::io::ErrorKind::QuotaExceeded);
        assert_eq!(dst.metadata().unwrap().len(), 99);

        src.seek(SeekFrom::Start(0)).unwrap();
        let mut dst2 = tempfile::tempfile().unwrap();
        let cancel_err =
            zero_copy_file_to_file(&mut src, &mut dst2, 1024, &AtomicBool::new(true), None)
                .unwrap_err();
        assert!(cancel_err.to_string().contains("cancelled"));
        assert_eq!(dst2.metadata().unwrap().len(), 0);

        src.seek(SeekFrom::Start(0)).unwrap();
        let deadline_err = zero_copy_file_to_file(
            &mut src,
            &mut dst2,
            1024,
            &AtomicBool::new(false),
            Some(Instant::now()),
        )
        .unwrap_err();
        assert!(deadline_err.is::<super::super::CommandTimedOut>());
    }

    #[cfg(unix)]
    #[test]
    fn file_to_file_falls_back_cleanly_for_o_append_destination() {
        use std::os::unix::fs::OpenOptionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let src_path = dir.path().join("src.bin");
        let dst_path = dir.path().join("dst.bin");
        let payload: Vec<u8> = (0..128 * 1024).map(|i| (i % 241) as u8).collect();
        std::fs::write(&src_path, &payload).unwrap();
        std::fs::write(&dst_path, b"prefix:").unwrap();

        let mut src = File::open(&src_path).unwrap();
        let mut dst = std::fs::OpenOptions::new()
            .write(true)
            .append(true)
            .custom_flags(libc::O_APPEND)
            .open(&dst_path)
            .unwrap();
        let stats = zero_copy_file_to_file(
            &mut src,
            &mut dst,
            payload.len() as u64,
            &AtomicBool::new(false),
            None,
        )
        .unwrap();
        assert_eq!(stats.bytes, payload.len() as u64);
        #[cfg(target_os = "linux")]
        assert!(stats.fell_back);
        let actual = std::fs::read(&dst_path).unwrap();
        let mut expected = b"prefix:".to_vec();
        expected.extend_from_slice(&payload);
        assert_eq!(actual, expected);
    }

    #[cfg(unix)]
    #[test]
    fn pipe_to_file_transfers_multi_mib_with_limit_cancel_and_fallback() {
        use std::os::fd::AsRawFd as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        use std::time::Duration;

        let expected: Vec<u8> = (0..(4 * 1024 * 1024 + 37))
            .map(|i| (i % 239) as u8)
            .collect();
        let (reader, mut writer) = std::io::pipe().unwrap();
        let expected_clone = expected.clone();
        let producer = std::thread::spawn(move || {
            writer.write_all(&expected_clone).unwrap();
        });
        let mut dst = tempfile::tempfile().unwrap();
        let stats = zero_copy_pipe_to_file(
            reader.as_raw_fd(),
            &mut dst,
            expected.len() as u64,
            &AtomicBool::new(false),
            Some(Instant::now() + Duration::from_secs(10)),
        )
        .unwrap();
        producer.join().unwrap();
        assert_eq!(stats.bytes, expected.len() as u64);
        #[cfg(target_os = "linux")]
        assert!(stats.used_zero_copy);
        dst.seek(SeekFrom::Start(0)).unwrap();
        let mut actual = Vec::new();
        dst.read_to_end(&mut actual).unwrap();
        assert_eq!(actual, expected);

        // Byte limit exceeded on pipe.
        let (reader, mut writer) = std::io::pipe().unwrap();
        let producer = std::thread::spawn(move || {
            let _ = writer.write_all(b"0123456789X");
        });
        let mut limited_dst = tempfile::tempfile().unwrap();
        let err = zero_copy_pipe_to_file(
            reader.as_raw_fd(),
            &mut limited_dst,
            10,
            &AtomicBool::new(false),
            Some(Instant::now() + Duration::from_secs(5)),
        )
        .unwrap_err();
        drop(reader);
        producer.join().unwrap();
        assert_eq!(
            err.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::QuotaExceeded
        );
        assert_eq!(limited_dst.metadata().unwrap().len(), 10);

        // Cancellation while waiting on an idle pipe.
        let (reader, _writer) = std::io::pipe().unwrap();
        let cancelled = std::sync::Arc::new(AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&cancelled);
        let cancel_thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            flag.store(true, std::sync::atomic::Ordering::Release);
        });
        let mut cancel_dst = tempfile::tempfile().unwrap();
        let err = zero_copy_pipe_to_file(
            reader.as_raw_fd(),
            &mut cancel_dst,
            1024,
            &cancelled,
            Some(Instant::now() + Duration::from_secs(5)),
        )
        .unwrap_err();
        cancel_thread.join().unwrap();
        assert!(err.to_string().contains("cancelled"));

        // Fallback on O_APPEND file target.
        let dir = tempfile::tempdir().unwrap();
        let append_path = dir.path().join("append.bin");
        std::fs::write(&append_path, b"hdr:").unwrap();
        let mut append_dst = std::fs::OpenOptions::new()
            .write(true)
            .append(true)
            .custom_flags(libc::O_APPEND)
            .open(&append_path)
            .unwrap();
        let (reader, mut writer) = std::io::pipe().unwrap();
        let payload = vec![b'z'; 96 * 1024];
        let payload_clone = payload.clone();
        let producer = std::thread::spawn(move || {
            writer.write_all(&payload_clone).unwrap();
        });
        let stats = zero_copy_pipe_to_file(
            reader.as_raw_fd(),
            &mut append_dst,
            payload.len() as u64,
            &AtomicBool::new(false),
            Some(Instant::now() + Duration::from_secs(5)),
        )
        .unwrap();
        producer.join().unwrap();
        assert_eq!(stats.bytes, payload.len() as u64);
        #[cfg(target_os = "linux")]
        assert!(stats.fell_back);
        let actual = std::fs::read(&append_path).unwrap();
        let mut expected_append = b"hdr:".to_vec();
        expected_append.extend_from_slice(&payload);
        assert_eq!(actual, expected_append);
    }

    #[test]
    fn atomic_save_file_replaces_atomically_and_preserves_target_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("target.bin");
        std::fs::write(&dest, b"original").unwrap();

        // Exceeded limit must leave target intact and remove temp file.
        let mut big = tempfile::tempfile().unwrap();
        big.write_all(&vec![b'x'; 200]).unwrap();
        big.seek(SeekFrom::Start(0)).unwrap();
        let err = atomic_save_file_to_path(&mut big, &dest, 100, &AtomicBool::new(false), None)
            .unwrap_err();
        assert_eq!(
            err.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::QuotaExceeded
        );
        assert_eq!(std::fs::read(&dest).unwrap(), b"original");
        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries.len(), 1);

        // Cancelled save leaves target intact and cleans temp file.
        big.seek(SeekFrom::Start(0)).unwrap();
        let err = atomic_save_file_to_path(&mut big, &dest, 1024, &AtomicBool::new(true), None)
            .unwrap_err();
        assert!(err.to_string().contains("cancelled"));
        assert_eq!(std::fs::read(&dest).unwrap(), b"original");

        // Successful save replaces atomically with exact bytes.
        let expected: Vec<u8> = (0..(2 * 1024 * 1024 + 19))
            .map(|i| (i % 251) as u8)
            .collect();
        let mut src = tempfile::tempfile().unwrap();
        src.write_all(&expected).unwrap();
        src.seek(SeekFrom::Start(0)).unwrap();
        let stats = atomic_save_file_to_path(
            &mut src,
            &dest,
            expected.len() as u64,
            &AtomicBool::new(false),
            None,
        )
        .unwrap();
        assert_eq!(stats.bytes, expected.len() as u64);
        assert_eq!(std::fs::read(&dest).unwrap(), expected);
        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn atomic_save_pipe_replaces_atomically_and_preserves_target_on_failure() {
        use std::os::fd::AsRawFd as _;
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("pipe-target.bin");
        std::fs::write(&dest, b"keep-me").unwrap();

        let (reader, mut writer) = std::io::pipe().unwrap();
        let producer = std::thread::spawn(move || {
            let _ = writer.write_all(b"too-long-payload");
        });
        let err = atomic_save_pipe_to_path(
            reader.as_raw_fd(),
            &dest,
            4,
            &AtomicBool::new(false),
            Some(Instant::now() + Duration::from_secs(5)),
        )
        .unwrap_err();
        drop(reader);
        producer.join().unwrap();
        assert_eq!(
            err.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::QuotaExceeded
        );
        assert_eq!(std::fs::read(&dest).unwrap(), b"keep-me");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

        let expected: Vec<u8> = (0..(2 * 1024 * 1024 + 7))
            .map(|i| (i % 199) as u8)
            .collect();
        let (reader, mut writer) = std::io::pipe().unwrap();
        let expected_clone = expected.clone();
        let producer = std::thread::spawn(move || {
            writer.write_all(&expected_clone).unwrap();
        });
        let stats = atomic_save_pipe_to_path(
            reader.as_raw_fd(),
            &dest,
            expected.len() as u64,
            &AtomicBool::new(false),
            Some(Instant::now() + Duration::from_secs(10)),
        )
        .unwrap();
        producer.join().unwrap();
        assert_eq!(stats.bytes, expected.len() as u64);
        assert_eq!(std::fs::read(&dest).unwrap(), expected);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
