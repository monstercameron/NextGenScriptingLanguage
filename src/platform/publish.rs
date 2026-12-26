//! The Windows atomic-publish contract (one rename plus a parent-directory
//! flush) and the Unix checkpoint durable-sync contract (macOS `F_FULLFSYNC`,
//! standard `fsync`/`fdatasync` elsewhere), shared verbatim by
//! `crate::platform`, `crate::runtime::checkpoint`, and the standalone test
//! harnesses (which include this file by path, so it must stay free of
//! crate-internal references: all doc links resolve within this file).
//!
//! On Windows, both the POSIX-semantics fast path and the write-through
//! fallback end with a flush of the published target's parent directory. A
//! flush failure after a successful rename returns [`ReplaceError`] with
//! `published == true`; the target is published and the caller must take the
//! published-but-unsynced path instead of reporting a failed publish. Volumes
//! without flush support fail closed as errors; there is no silent degraded
//! mode. Recording the flush path is not proof the entry survives power loss:
//! that is only shown by the hard-reset lab.
//!
//! On macOS, ordinary `fsync` / `fdatasync` can leave writes in volatile drive
//! caches and permit reordering across power loss (Apple's `fsync(2)` manual).
//! [`sync_unix_file`] therefore requires `fcntl(fd, F_FULLFSYNC, 0)` for
//! checkpoint files, logs, and directories, and fails closed with
//! [`DurableSyncError::FullFsyncUnsupported`] when the filesystem or device
//! reports `ENOTSUP`, `EOPNOTSUPP`, `EINVAL`, or `ENOTTY` instead of silently
//! degrading to weaker `fsync`.
#[cfg(any(windows, test))]
use std::path::Path;

/// Failure of `replace_file`, classified by whether the target was replaced.
///
/// A post-rename durability flush can fail after the rename succeeded. That
/// must not be reported as "could not publish": the new bytes are published
/// and resume or retry may observe them, so callers map `published == true`
/// to the existing published-but-unsynced / `uncertain_effect` path instead
/// of unlinking the (now-gone) temporary and re-running the publish.
///
/// A flush failure on a volume without directory-flush support (FAT/exFAT,
/// some network redirectors) is still `published == true`: previously working
/// publishes on such volumes now surface as errors on purpose (fail-closed),
/// directing the operator to a local NTFS directory, rather than degrading
/// silently to an unflushed entry.
#[derive(Debug)]
pub(crate) struct ReplaceError {
    /// The rename succeeded; only the follow-up durability flush failed.
    pub(crate) published: bool,
    /// The underlying OS error.
    pub(crate) error: std::io::Error,
}

impl ReplaceError {
    pub(crate) fn not_published(error: std::io::Error) -> Self {
        Self {
            published: false,
            error,
        }
    }

    #[cfg(any(windows, test))]
    pub(crate) fn published_unsynced(error: std::io::Error) -> Self {
        Self {
            published: true,
            error,
        }
    }
}

impl std::fmt::Display for ReplaceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.published {
            write!(
                f,
                "published but its directory entry may not be on disk: {}",
                self.error
            )
        } else {
            write!(f, "{}", self.error)
        }
    }
}

impl std::error::Error for ReplaceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

/// How a Windows atomic publish reached stable storage. Tests record this to
/// assert the requested path was taken without calling Win32. Recording the
/// path is not proof the entry survives power loss: that is only shown by the
/// hard-reset lab.
#[cfg(any(windows, test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WindowsPublishDurability {
    /// POSIX-semantics rename followed by a flush of the published target's
    /// parent directory.
    PosixRenameFlushed,
    /// `MoveFileExW` with `MOVEFILE_WRITE_THROUGH`, followed by a flush of the
    /// published target's parent directory. Write-through is documented for
    /// copy-and-delete moves; for a same-volume rename the persistence is
    /// filesystem dependent and unproven without the hard-reset lab.
    MoveFileWriteThrough,
}

/// The Win32 operations behind [`windows_publish_with`]. Production code uses
/// the native backend in `platform::windows`; tests substitute a recorder so
/// the ordering contract is checked on every platform.
#[cfg(any(windows, test))]
pub(crate) trait WindowsPublishBackend {
    /// Rename `source` over `target` with POSIX semantics. `Ok(false)` means
    /// the volume or OS version lacks support and the caller must fall back.
    /// An `Err` also falls through so the fallback reports the final error.
    fn posix_rename(&self, source: &Path, target: &Path) -> std::io::Result<bool>;
    /// Replace `target` with `source` and ask the OS not to return until the
    /// move is on disk.
    fn write_through_move(&self, source: &Path, target: &Path) -> std::io::Result<()>;
    /// Flush the parent directory of the published `target` so the OS is asked
    /// to persist the rename entry. Success means the flush call succeeded,
    /// not that the entry provably survives power loss.
    fn flush_published(&self, target: &Path) -> std::io::Result<()>;
}

/// Replace `target` with `source` and ask the OS to persist the move: both the
/// POSIX fast path and the write-through fallback end with a parent-directory
/// flush. A flush failure after a successful rename returns
/// [`ReplaceError`] with `published == true`; the target is published and the
/// caller must take the published-but-unsynced path instead of reporting a
/// failed publish.
#[cfg(any(windows, test))]
pub(crate) fn windows_publish_with<B: WindowsPublishBackend>(
    backend: &B,
    source: &Path,
    target: &Path,
) -> std::result::Result<WindowsPublishDurability, ReplaceError> {
    if matches!(backend.posix_rename(source, target), Ok(true)) {
        backend
            .flush_published(target)
            .map_err(ReplaceError::published_unsynced)?;
        return Ok(WindowsPublishDurability::PosixRenameFlushed);
    }
    backend
        .write_through_move(source, target)
        .map_err(ReplaceError::not_published)?;
    backend
        .flush_published(target)
        .map_err(ReplaceError::published_unsynced)?;
    Ok(WindowsPublishDurability::MoveFileWriteThrough)
}

/// What a durable Unix checkpoint sync is asked to flush to stable storage.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SyncTarget {
    /// Regular file contents where non-macOS targets use `sync_data`
    /// (`completed.jsonl`, `elements.jsonl`). On macOS this still uses
    /// `F_FULLFSYNC` because ordinary `fsync`/`fdatasync` can leave writes in
    /// volatile drive caches.
    FileData,
    /// Regular file contents and metadata (`journal.json`, blobs, migrated
    /// logs).
    File,
    /// Directory entries (checkpoint root, `blobs/`, parent directories after
    /// creation or atomic rename).
    Directory,
}

impl SyncTarget {
    #[allow(dead_code)]
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::FileData => "file data",
            Self::File => "file",
            Self::Directory => "directory",
        }
    }
}

/// Which durable sync mechanism succeeded for a checkpoint flush.
///
/// Recording this outcome shows which OS barrier call was invoked and returned
/// `0`; it does not prove that a specific drive honors the flush across power
/// loss. Only a hard-reset test on the target hardware proves that.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DurableSyncOutcome {
    /// macOS `fcntl(fd, F_FULLFSYNC, 0)` returned `0`.
    FullFsync,
    /// Standard `fsync` (`sync_all`) or `fdatasync` (`sync_data`) returned `0`.
    Fsync,
}

/// Failure of [`sync_with_policy`], distinguishing `F_FULLFSYNC` lack of
/// support from other `F_FULLFSYNC` failures and from non-macOS `fsync`
/// failures.
#[allow(dead_code)]
#[derive(Debug)]
pub(crate) enum DurableSyncError {
    /// `F_FULLFSYNC` is unsupported on this filesystem or device (`ENOTSUP`,
    /// `EOPNOTSUPP`, `EINVAL`, or `ENOTTY`). The caller fails closed rather
    /// than silently degrading to weaker `fsync`.
    FullFsyncUnsupported {
        target: SyncTarget,
        error: std::io::Error,
    },
    /// `F_FULLFSYNC` failed with an OS error other than unsupported-operation
    /// (for example `EIO`, `EBADF`, or `ENOSPC`).
    FullFsyncFailed {
        target: SyncTarget,
        error: std::io::Error,
    },
    /// Standard `sync_all` / `sync_data` failed.
    FsyncFailed {
        target: SyncTarget,
        error: std::io::Error,
    },
}

impl DurableSyncError {
    #[allow(dead_code)]
    pub(crate) fn is_fullfsync_unsupported(&self) -> bool {
        matches!(self, Self::FullFsyncUnsupported { .. })
    }

    #[allow(dead_code)]
    pub(crate) fn target(&self) -> SyncTarget {
        match self {
            Self::FullFsyncUnsupported { target, .. }
            | Self::FullFsyncFailed { target, .. }
            | Self::FsyncFailed { target, .. } => *target,
        }
    }

    #[allow(dead_code)]
    pub(crate) fn io_kind(&self) -> std::io::ErrorKind {
        match self {
            Self::FullFsyncUnsupported { error, .. }
            | Self::FullFsyncFailed { error, .. }
            | Self::FsyncFailed { error, .. } => error.kind(),
        }
    }
}

impl std::fmt::Display for DurableSyncError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::FullFsyncUnsupported { target, error } => write!(
                f,
                "F_FULLFSYNC is not supported for this {} ({}); macOS power-loss \
                 durability fails closed without degrading to fsync — use a local \
                 APFS or HFS+ volume that supports F_FULLFSYNC",
                target.label(),
                error
            ),
            Self::FullFsyncFailed { target, error } => {
                write!(f, "F_FULLFSYNC failed for {}: {}", target.label(), error)
            }
            Self::FsyncFailed { target, error } => {
                write!(f, "fsync failed for {}: {}", target.label(), error)
            }
        }
    }
}

impl std::error::Error for DurableSyncError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::FullFsyncUnsupported { error, .. }
            | Self::FullFsyncFailed { error, .. }
            | Self::FsyncFailed { error, .. } => Some(error),
        }
    }
}

impl From<DurableSyncError> for std::io::Error {
    fn from(error: DurableSyncError) -> Self {
        Self::new(error.io_kind(), error)
    }
}

/// Whether a raw OS errno from `fcntl(fd, F_FULLFSYNC, 0)` indicates the
/// filesystem or device does not implement `F_FULLFSYNC` rather than a transient
/// or media failure.
///
/// Checked against Apple's macOS `errno(2)` / `fsync(2)` values: `ENOTSUP`,
/// `EOPNOTSUPP` (distinct from `ENOTSUP` on Darwin), `EINVAL`, and `ENOTTY`.
/// Errors such as `EIO`, `EBADF`, `ENOSPC`, and `EROFS` are never classified as
/// unsupported.
#[cfg(unix)]
#[allow(dead_code)]
pub(crate) fn is_fullfsync_unsupported_errno(errno: i32) -> bool {
    [libc::ENOTSUP, libc::EOPNOTSUPP, libc::EINVAL, libc::ENOTTY].contains(&errno)
}

/// Backend operations for [`sync_with_policy`]. Production code calls native
/// `fcntl(fd, F_FULLFSYNC, 0)` on macOS and `File::sync_all` / `File::sync_data`
/// on other Unix targets; tests substitute a recorder to verify ordering and
/// error classification on every platform.
#[allow(dead_code)]
pub(crate) trait DurableSyncBackend {
    /// Call macOS `fcntl(fd, F_FULLFSYNC, 0)`.
    fn full_fsync(&self) -> std::io::Result<()>;
    /// Call standard `sync_all` (for [`SyncTarget::File`] and
    /// [`SyncTarget::Directory`]) or `sync_data` (for [`SyncTarget::FileData`]).
    fn fsync(&self, target: SyncTarget) -> std::io::Result<()>;
}

/// Execute a durable sync according to whether `F_FULLFSYNC` is required.
///
/// When `require_full_fsync` is `true` (macOS), only `full_fsync` is accepted:
/// - `Ok(())` returns [`DurableSyncOutcome::FullFsync`].
/// - `Err` with an unsupported errno (`ENOTSUP`, `EOPNOTSUPP`, `EINVAL`,
///   `ENOTTY`) returns [`DurableSyncError::FullFsyncUnsupported`] without
///   falling back to weaker `fsync`.
/// - Any other `Err` returns [`DurableSyncError::FullFsyncFailed`].
///
/// When `require_full_fsync` is `false` (non-macOS Unix), `fsync` is called:
/// - `Ok(())` returns [`DurableSyncOutcome::Fsync`].
/// - `Err` returns [`DurableSyncError::FsyncFailed`].
#[allow(dead_code)]
pub(crate) fn sync_with_policy<B: DurableSyncBackend>(
    backend: &B,
    target: SyncTarget,
    require_full_fsync: bool,
    is_unsupported: impl FnOnce(i32) -> bool,
) -> std::result::Result<DurableSyncOutcome, DurableSyncError> {
    if require_full_fsync {
        return match backend.full_fsync() {
            Ok(()) => Ok(DurableSyncOutcome::FullFsync),
            Err(error) => {
                if error.raw_os_error().is_some_and(is_unsupported) {
                    Err(DurableSyncError::FullFsyncUnsupported { target, error })
                } else {
                    Err(DurableSyncError::FullFsyncFailed { target, error })
                }
            }
        };
    }
    backend
        .fsync(target)
        .map(|()| DurableSyncOutcome::Fsync)
        .map_err(|error| DurableSyncError::FsyncFailed { target, error })
}

#[cfg(unix)]
struct NativeUnixSync<'a>(&'a std::fs::File);

#[cfg(unix)]
impl DurableSyncBackend for NativeUnixSync<'_> {
    fn full_fsync(&self) -> std::io::Result<()> {
        #[cfg(target_os = "macos")]
        {
            use std::os::fd::AsRawFd;
            let fd = self.0.as_raw_fd();
            loop {
                // SAFETY: `fd` is borrowed from the live `std::fs::File` for
                // the duration of this call; `F_FULLFSYNC` takes no pointer
                // argument and passing `0` matches Apple/SQLite convention.
                let rc = unsafe { libc::fcntl(fd, libc::F_FULLFSYNC, 0 as libc::c_int) };
                if rc == 0 {
                    return Ok(());
                }
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "F_FULLFSYNC is only defined on macOS",
            ))
        }
    }

    fn fsync(&self, target: SyncTarget) -> std::io::Result<()> {
        match target {
            SyncTarget::FileData => self.0.sync_data(),
            SyncTarget::File | SyncTarget::Directory => self.0.sync_all(),
        }
    }
}

/// Sync a Unix file or directory descriptor using the platform durability
/// contract: `F_FULLFSYNC` (fail-closed) on macOS, `sync_data`/`sync_all` on
/// other Unix targets.
#[cfg(unix)]
#[allow(dead_code)]
pub(crate) fn sync_unix_file(
    file: &std::fs::File,
    target: SyncTarget,
) -> std::result::Result<DurableSyncOutcome, DurableSyncError> {
    sync_with_policy(
        &NativeUnixSync(file),
        target,
        cfg!(target_os = "macos"),
        is_fullfsync_unsupported_errno,
    )
}
