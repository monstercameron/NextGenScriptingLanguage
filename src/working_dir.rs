//! The working directory of a run. A `UseFolder` step opens the directory once and keeps
//! that handle. The path the directory was authorized under is taken from the handle, and
//! launched children enter the directory through the handle.
//!
//! # `posix_spawn` vs `pre_exec` (issue #573)
//!
//! `std::process::Command` uses `posix_spawn` only when no `pre_exec` hook is attached:
//!
//! - [`WorkingDirectory::plain`]: calls `Command::current_dir(&self.path)`. No `pre_exec`;
//!   eligible for `posix_spawn`.
//! - [`WorkingDirectory::open`] on Linux with `/proc/self/fd`: calls
//!   `Command::current_dir("/proc/self/fd/{fd}")`. No `pre_exec`; glibc's
//!   `posix_spawn_file_actions_addchdir_np` runs in the spawn helper before `O_CLOEXEC`
//!   descriptors close at `execve`, so the child enters the pinned directory inode even if
//!   its original pathname is renamed, unlinked, or replaced after authorization. Opening
//!   duplicates any descriptor below fd 3 so stdio redirections never overwrite it.
//! - [`WorkingDirectory::open`] on Linux without `/proc/self/fd` (for example, a container
//!   without procfs) or on other Unix targets (macOS, BSDs): installs a `pre_exec` hook that
//!   calls `fchdir(fd)` because `std::process::Command` does not expose
//!   `posix_spawn_file_actions_addfchdir_np`.
//! - Non-Unix targets: calls `Command::current_dir(&self.path)`.
//!
//! ## Security invariant
//!
//! [`WorkingDirectory::open`] intentionally does **not** pass `O_NOFOLLOW`, because
//! `use folder` permits following a symlink whose resolved target is authorized. Instead,
//! [`enter_directory`] opens the directory once with `O_DIRECTORY | O_CLOEXEC`, resolves the
//! path from the open handle (`readlink("/proc/self/fd/{fd}")` on Linux, `fcntl(F_GETPATH)`
//! on macOS), authorizes that resolved path, and checks `(dev, ino)` equality via
//! [`WorkingDirectory::same_directory_as`] before returning.
//!
//! Related `pre_exec` hooks live in `src/runtime/unix_process.rs`:
//! `bind_parent_death_signal_with` (issue #523) and `TerminalForeground::begin`
//! (`interactively` when stdin is a terminal).
//!
//! The type dereferences to `Path`, so code that only reads the directory is unchanged.

use std::io;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(not(target_arch = "wasm32"))]
use crate::manifest::Registry;
#[cfg(not(target_arch = "wasm32"))]
use anyhow::{bail, Result};

#[derive(Debug)]
pub struct WorkingDirectory {
    path: PathBuf,
    #[cfg(unix)]
    handle: Option<std::os::fd::OwnedFd>,
}

impl WorkingDirectory {
    /// A directory named by path only. Children use `current_dir` with this path, which is
    /// the behaviour before handles existed. Used for fixed directories such as a listener's
    /// or a worker's.
    pub fn plain(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            #[cfg(unix)]
            handle: None,
        }
    }

    /// Open a directory and keep the handle. The path is recorded as given; callers that
    /// authorize the directory use `resolved_path` and check the identity.
    pub fn open(path: &Path) -> io::Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let file = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
                .open(path)?;
            use std::os::fd::AsRawFd;
            let handle = if file.as_raw_fd() < 3 {
                crate::platform::unix_ffi::duplicate_cloexec(file.as_raw_fd(), 3)?
            } else {
                file.into()
            };
            // Keep the handle out of stdin/stdout/stderr, which spawn file actions may replace
            // before resolving the descriptor path used for the working directory.
            Ok(Self {
                path: path.to_path_buf(),
                handle: Some(handle),
            })
        }
        #[cfg(not(unix))]
        {
            Ok(Self {
                path: path.to_path_buf(),
            })
        }
    }

    /// The path of the opened directory as the operating system reports it. Authorization
    /// must use this path, not the path that was opened, so that the check covers the
    /// directory the handle refers to.
    pub fn resolved_path(&self) -> io::Result<PathBuf> {
        #[cfg(unix)]
        {
            if let Some(handle) = &self.handle {
                use std::os::fd::AsRawFd;
                if let Ok(path) = path_of_descriptor(handle.as_raw_fd()) {
                    return Ok(path);
                }
            }
        }
        std::fs::canonicalize(&self.path)
    }

    /// Whether the handle and the given path name the same directory. Only Unix can check
    /// this; elsewhere the answer is `true` and the check is not performed.
    pub fn same_directory_as(&self, path: &Path) -> io::Result<bool> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if let Some(handle) = &self.handle {
                let opened = std::fs::File::from(handle.try_clone()?).metadata()?;
                let by_path = std::fs::metadata(path)?;
                return Ok(opened.dev() == by_path.dev() && opened.ino() == by_path.ino());
            }
        }
        let _ = path;
        Ok(true)
    }

    /// Record the path the directory was authorized under. Call it only after the
    /// resolved path has been authorized and the handle checked against it, so that
    /// relative paths joined onto `path()` name the authorized directory.
    pub fn authorized(mut self, resolved: PathBuf) -> Self {
        self.path = resolved;
        self
    }

    /// The directory's path, for diagnostics and for code that joins relative paths.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Make a launched child start in this directory. On Linux, the descriptor path is resolved
    /// by the spawn's chdir file action while the descriptor is still open. This keeps directory
    /// identity tied to the handle without installing a `pre_exec` closure. Other Unix platforms
    /// use `fchdir` before `exec`; directories without a handle use a path.
    pub fn apply(&self, command: &mut Command) {
        #[cfg(unix)]
        {
            if let Some(handle) = &self.handle {
                use std::os::fd::AsRawFd;
                let fd = handle.as_raw_fd();
                #[cfg(target_os = "linux")]
                {
                    // The spawn chdir action runs before close-on-exec descriptors are closed.
                    // Thus this path names the held directory itself, even if its original
                    // pathname is replaced after authorization. Fall back below on systems
                    // where the descriptor filesystem is unavailable.
                    if let Some(descriptor_path) = descriptor_path_if_available(fd) {
                        command.current_dir(descriptor_path);
                        return;
                    }
                }
                use std::os::unix::process::CommandExt;
                // SAFETY: fchdir is async-signal-safe and is the only call in the hook; `self` owns `fd` for the duration of the spawn.
                unsafe {
                    command.pre_exec(move || {
                        if libc::fchdir(fd) == -1 {
                            return Err(io::Error::last_os_error());
                        }
                        Ok(())
                    });
                }
                return;
            }
        }
        command.current_dir(&self.path);
    }

    /// A second handle to the same directory, for a child that outlives this value.
    pub fn duplicate(&self) -> io::Result<Self> {
        #[cfg(unix)]
        {
            let handle = match &self.handle {
                Some(handle) => Some(handle.try_clone()?),
                None => None,
            };
            Ok(Self {
                path: self.path.clone(),
                handle,
            })
        }
        #[cfg(not(unix))]
        {
            Ok(Self {
                path: self.path.clone(),
            })
        }
    }
}

impl Deref for WorkingDirectory {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.path
    }
}

#[cfg(target_os = "linux")]
fn descriptor_path_if_available(fd: std::os::fd::RawFd) -> Option<PathBuf> {
    let descriptor_path = PathBuf::from(format!("/proc/self/fd/{fd}"));
    // Use lstat (`symlink_metadata`) rather than stat (`exists`) so we verify `/proc/self/fd`
    // is mounted and exposes `fd` without traversing the target directory's filesystem.
    std::fs::symlink_metadata(&descriptor_path)
        .is_ok()
        .then_some(descriptor_path)
}

#[cfg(target_os = "linux")]
fn path_of_descriptor(fd: std::os::fd::RawFd) -> io::Result<PathBuf> {
    std::fs::read_link(format!("/proc/self/fd/{fd}"))
}

#[cfg(target_os = "macos")]
fn path_of_descriptor(fd: std::os::fd::RawFd) -> io::Result<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let mut buffer = [0u8; 1024];
    // SAFETY: F_GETPATH writes at most MAXPATHLEN (1024) bytes into the buffer.
    if unsafe { libc::fcntl(fd, libc::F_GETPATH, buffer.as_mut_ptr()) } == -1 {
        return Err(io::Error::last_os_error());
    }
    let end = buffer
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(buffer.len());
    Ok(PathBuf::from(std::ffi::OsStr::from_bytes(&buffer[..end])))
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn path_of_descriptor(_fd: std::os::fd::RawFd) -> io::Result<PathBuf> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "this platform cannot name an open directory",
    ))
}

/// Open a directory for the run and authorize the path it resolves to. The returned
/// handle records that resolved path, so relative paths joined onto it name the
/// authorized directory even if the requested path is swapped later.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn enter_directory(
    registry: &Registry,
    requested: &Path,
    cwd: &Path,
) -> Result<crate::working_dir::WorkingDirectory> {
    let opened = crate::working_dir::WorkingDirectory::open(requested)?;
    let resolved = opened.resolved_path()?;
    crate::capabilities::authorize_host_path(
        registry,
        &resolved,
        crate::capabilities::HostAccess::Read,
        cwd,
    )?;
    if !opened.same_directory_as(&resolved)? {
        bail!(
            "folder changed while it was being opened: {}",
            resolved.display()
        );
    }
    Ok(opened.authorized(resolved))
}
