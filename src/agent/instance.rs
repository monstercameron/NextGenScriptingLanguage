//! `execute run FILE --single-instance LOCK`: refuse to run while another run holds
//! the same lock file. The lock is an exclusive OS file lock taken without
//! waiting, and it is released when the returned handle is dropped. The lock file
//! itself is created if absent and is never written.
//!
//! The named locks below serve programs rather than whole runs. A program names a
//! lock; the lock file is `<name>.lock` in the per-user lock directory, so a name
//! cannot point outside it. A held lock is released when its handle drops, and the
//! OS releases it when the process exits however it exits. The handles are not
//! inherited by spawned children, because the files are opened close-on-exec.

use anyhow::{bail, Context, Result};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

/// Take the lock, or fail at once if another instance holds it. Keep the returned
/// handle alive for the whole run.
pub fn acquire(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)
        .with_context(|| format!("opening single-instance lock {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => {
            bail!(
                "another instance holds the single-instance lock {}",
                path.display()
            )
        }
        Err(TryLockError::Error(error)) => {
            Err(error).with_context(|| format!("locking single-instance file {}", path.display()))
        }
    }
}

/// Suffix every lock file carries.
const LOCK_SUFFIX: &str = ".lock";

/// Longest accepted lock name in bytes: the file-name limit most filesystems impose, less
/// the suffix, so the lock file name itself fits.
const MAX_LOCK_NAME_BYTES: usize = 255 - LOCK_SUFFIX.len();

/// How often a waiting acquire retries the lock.
const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Names Windows reserves as devices, with or without an extension.
const WINDOWS_DEVICE_NAMES: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Whether a named lock is exclusive or shared with other shared holders.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockMode {
    Exclusive,
    Shared,
}

impl LockMode {
    /// The name the language uses for this mode.
    pub fn as_str(self) -> &'static str {
        match self {
            LockMode::Exclusive => "exclusive",
            LockMode::Shared => "shared",
        }
    }
}

/// A named lock this process holds. Dropping the handle releases the lock, so a
/// caller that scopes the handle releases the lock on every exit path.
#[derive(Debug)]
pub struct NamedLock {
    // Held only for its descriptor: closing it releases the lock.
    _file: File,
    name: String,
    mode: LockMode,
}

impl NamedLock {
    /// The name the lock was taken under.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The mode the lock is held in.
    pub fn mode(&self) -> LockMode {
        self.mode
    }
}

/// The outcome of a waiting acquire.
#[derive(Debug)]
pub enum NamedLockWait {
    /// The lock is held; `waited` is how long the caller waited for it.
    Acquired { lock: NamedLock, waited: Duration },
    /// The lock stayed busy for the whole wait.
    TimedOut { waited: Duration },
}

/// The per-user directory named locks live in: `$XDG_RUNTIME_DIR` when it is an absolute
/// path, otherwise the temporary directory, under `execute-locks`. On Unix the effective
/// uid is appended, so users who share a temporary directory do not share lock files.
pub fn named_lock_directory() -> PathBuf {
    let base = match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(dir) if Path::new(&dir).is_absolute() => PathBuf::from(dir),
        _ => std::env::temp_dir(),
    };
    #[cfg(unix)]
    {
        base.join(format!(
            "execute-locks-{}",
            crate::platform::unix_ffi::effective_uid()
        ))
    }
    #[cfg(not(unix))]
    {
        base.join("execute-locks")
    }
}

/// Check a lock name. A name is 1 to 250 bytes of ASCII letters, digits, `-`, `_` and
/// `.`; it starts with a letter or digit, does not end with `.`, and is not a Windows
/// device name. Such a name is a single file-name component, so it cannot leave the
/// lock directory.
pub fn validate_lock_name(name: &str) -> Result<()> {
    if name.is_empty() {
        bail!("a lock name must not be empty");
    }
    if name.len() > MAX_LOCK_NAME_BYTES {
        bail!("a lock name must be at most {MAX_LOCK_NAME_BYTES} bytes");
    }
    if !name.starts_with(|c: char| c.is_ascii_alphanumeric()) {
        bail!("lock name {name:?} must start with a letter or digit");
    }
    if name.ends_with('.') {
        bail!("lock name {name:?} must not end with '.'");
    }
    if !name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        bail!("lock name {name:?} may contain only letters, digits, '-', '_' and '.'");
    }
    let stem = name.split('.').next().unwrap_or_default();
    if WINDOWS_DEVICE_NAMES
        .iter()
        .any(|device| stem.eq_ignore_ascii_case(device))
    {
        bail!("lock name {name:?} is a reserved device name");
    }
    Ok(())
}

/// The lock file for `name` inside `dir`, after the name is checked.
fn lock_file_path(dir: &Path, name: &str) -> Result<PathBuf> {
    validate_lock_name(name)?;
    Ok(dir.join(format!("{name}{LOCK_SUFFIX}")))
}

/// Create the lock directory if it is missing. On Unix an existing directory must be
/// owned by this user and not writable by others, since the lock files in it are
/// trusted to be ours.
fn ensure_lock_directory(dir: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(dir)
        .with_context(|| format!("creating lock directory {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = fs::metadata(dir)
            .with_context(|| format!("inspecting lock directory {}", dir.display()))?;
        if metadata.uid() != crate::platform::unix_ffi::effective_uid()
            || metadata.mode() & 0o022 != 0
        {
            bail!(
                "lock directory {} must be owned by this user and not writable by others",
                dir.display()
            );
        }
    }
    Ok(())
}

/// Refuse a lock path that exists but is not a regular file, such as a symbolic link.
fn check_lock_path(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(true),
        Ok(_) => bail!("lock file {} is not a regular file", path.display()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => {
            Err(error).with_context(|| format!("inspecting lock file {}", path.display()))
        }
    }
}

/// Open the lock file for a lock that may be taken, creating it if absent.
fn create_lock_file(path: &Path) -> Result<File> {
    check_lock_path(path)?;
    let mut options = OpenOptions::new();
    options.create(true).read(true).write(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW);
    }
    options
        .open(path)
        .with_context(|| format!("opening lock file {}", path.display()))
}

/// Open the lock file if it exists. A probe never creates a lock file.
fn existing_lock_file(path: &Path) -> Result<Option<File>> {
    if !check_lock_path(path)? {
        return Ok(None);
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW);
    }
    options
        .open(path)
        .map(Some)
        .with_context(|| format!("opening lock file {}", path.display()))
}

/// One non-waiting attempt at `mode` on the file.
fn try_lock_mode(file: &File, mode: LockMode) -> Result<(), TryLockError> {
    match mode {
        LockMode::Exclusive => file.try_lock(),
        LockMode::Shared => file.try_lock_shared(),
    }
}

/// Try the named lock once. `Ok(None)` means another holder has it; the caller decides
/// whether to skip the work or wait. The lock file is created if absent.
pub fn try_named_lock(dir: &Path, name: &str, mode: LockMode) -> Result<Option<NamedLock>> {
    let path = lock_file_path(dir, name)?;
    ensure_lock_directory(dir)?;
    let file = create_lock_file(&path)?;
    match try_lock_mode(&file, mode) {
        Ok(()) => Ok(Some(NamedLock {
            _file: file,
            name: name.to_owned(),
            mode,
        })),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => {
            Err(error).with_context(|| format!("locking lock file {}", path.display()))
        }
    }
}

/// Take the named lock, retrying until it is free or `wait` has passed. A zero `wait`
/// makes exactly one attempt.
pub fn acquire_named_lock(
    dir: &Path,
    name: &str,
    mode: LockMode,
    wait: Duration,
) -> Result<NamedLockWait> {
    let path = lock_file_path(dir, name)?;
    ensure_lock_directory(dir)?;
    let file = create_lock_file(&path)?;
    let started = Instant::now();
    // A wait too long to represent never times out.
    let deadline = started.checked_add(wait);
    loop {
        match try_lock_mode(&file, mode) {
            Ok(()) => {
                return Ok(NamedLockWait::Acquired {
                    lock: NamedLock {
                        _file: file,
                        name: name.to_owned(),
                        mode,
                    },
                    waited: started.elapsed(),
                });
            }
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(error)) => {
                return Err(error).with_context(|| format!("locking lock file {}", path.display()));
            }
        }
        let pause = match deadline {
            Some(deadline) => {
                let now = Instant::now();
                if now >= deadline {
                    return Ok(NamedLockWait::TimedOut {
                        waited: started.elapsed(),
                    });
                }
                (deadline - now).min(WAIT_POLL_INTERVAL)
            }
            None => WAIT_POLL_INTERVAL,
        };
        thread::sleep(pause);
    }
}

/// Whether any process or handle holds the named lock. The probe takes the lock for an
/// instant to test it and releases it at once, so a try made in that instant sees the
/// lock busy. A missing lock file is not held, and the probe does not create one.
pub fn named_lock_held(dir: &Path, name: &str) -> Result<bool> {
    let path = lock_file_path(dir, name)?;
    let Some(file) = existing_lock_file(&path)? else {
        return Ok(false);
    };
    match file.try_lock() {
        Ok(()) => {
            file.unlock()
                .with_context(|| format!("releasing probe of lock file {}", path.display()))?;
            Ok(false)
        }
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(error)) => {
            Err(error).with_context(|| format!("probing lock file {}", path.display()))
        }
    }
}

/// Outcome metadata for `hold_try` and `hold_acquire`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamedLockAttempt {
    pub acquired: bool,
    pub name: String,
    pub mode: LockMode,
    pub path: PathBuf,
    pub wait_ms: u64,
}

impl NamedLockAttempt {
    /// Serialize the attempt outcome for applet responses.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "acquired": self.acquired,
            "name": self.name,
            "mode": self.mode.as_str(),
            "path": self.path.to_string_lossy(),
            "wait_ms": self.wait_ms,
        })
    }
}

/// Outcome metadata for `release_held`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamedLockRelease {
    pub released: bool,
    pub name: String,
}

impl NamedLockRelease {
    /// Serialize the release outcome for applet responses.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "released": self.released,
            "name": self.name,
        })
    }
}

/// Failure from a checkpointed waiting acquire: either a lock/IO error or a caller checkpoint stop.
#[derive(Debug)]
pub enum NamedLockAcquireError<E> {
    Lock(anyhow::Error),
    Checkpoint(E),
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Normalize the registry key directory so symlinks and relative forms match the same entry.
fn lock_key(dir: &Path, name: &str) -> (PathBuf, String) {
    let canonical = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    (canonical, name.to_owned())
}

/// Process-local registry of named locks acquired through the `lock.*` applets.
/// Each `(dir, name)` entry stays held until explicitly released via `release_held`
/// or until the process exits (when the OS releases the file lock).
#[derive(Debug, Default)]
pub struct NamedLockRegistry {
    held: Mutex<BTreeMap<(PathBuf, String), NamedLock>>,
}

impl NamedLockRegistry {
    /// Create an empty registry.
    pub fn new() -> Self {
        Self {
            held: Mutex::new(BTreeMap::new()),
        }
    }

    fn lock_held(&self) -> MutexGuard<'_, BTreeMap<(PathBuf, String), NamedLock>> {
        self.held
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Try to acquire `(dir, name)` without blocking and store it in the registry.
    /// If this registry already holds `(dir, name)`, returns `acquired: false` without
    /// replacing or dropping the existing handle.
    pub fn hold_try(&self, dir: &Path, name: &str, mode: LockMode) -> Result<NamedLockAttempt> {
        let path = lock_file_path(dir, name)?;
        ensure_lock_directory(dir)?;
        let key = lock_key(dir, name);
        let mut held = self.lock_held();
        if held.contains_key(&key) {
            return Ok(NamedLockAttempt {
                acquired: false,
                name: name.to_owned(),
                mode,
                path,
                wait_ms: 0,
            });
        }
        let file = create_lock_file(&path)?;
        match try_lock_mode(&file, mode) {
            Ok(()) => {
                held.insert(
                    key,
                    NamedLock {
                        _file: file,
                        name: name.to_owned(),
                        mode,
                    },
                );
                Ok(NamedLockAttempt {
                    acquired: true,
                    name: name.to_owned(),
                    mode,
                    path,
                    wait_ms: 0,
                })
            }
            Err(TryLockError::WouldBlock) => Ok(NamedLockAttempt {
                acquired: false,
                name: name.to_owned(),
                mode,
                path,
                wait_ms: 0,
            }),
            Err(TryLockError::Error(error)) => {
                Err(error).with_context(|| format!("locking lock file {}", path.display()))
            }
        }
    }

    /// Acquire `(dir, name)`, retrying until it is free or `timeout` has passed, and
    /// store the handle in the registry on success.
    pub fn hold_acquire(
        &self,
        dir: &Path,
        name: &str,
        mode: LockMode,
        timeout: Duration,
    ) -> Result<NamedLockAttempt> {
        match self.hold_acquire_with_checkpoint(dir, name, mode, timeout, || {
            Ok::<(), std::convert::Infallible>(())
        }) {
            Ok(attempt) => Ok(attempt),
            Err(NamedLockAcquireError::Lock(error)) => Err(error),
            Err(NamedLockAcquireError::Checkpoint(never)) => match never {},
        }
    }

    /// Acquire `(dir, name)`, checking `checkpoint` before opening the lock file,
    /// before each retry, and immediately after acquiring. The registry mutex is never
    /// held across sleep intervals, so another thread can call `release_held` cleanly.
    pub fn hold_acquire_with_checkpoint<F, E>(
        &self,
        dir: &Path,
        name: &str,
        mode: LockMode,
        timeout: Duration,
        mut checkpoint: F,
    ) -> std::result::Result<NamedLockAttempt, NamedLockAcquireError<E>>
    where
        F: FnMut() -> std::result::Result<(), E>,
    {
        let path = lock_file_path(dir, name).map_err(NamedLockAcquireError::Lock)?;
        checkpoint().map_err(NamedLockAcquireError::Checkpoint)?;
        ensure_lock_directory(dir).map_err(NamedLockAcquireError::Lock)?;
        let file = create_lock_file(&path).map_err(NamedLockAcquireError::Lock)?;
        let key = lock_key(dir, name);
        let started = Instant::now();
        // A timeout too long to represent never times out.
        let deadline = started.checked_add(timeout);
        loop {
            checkpoint().map_err(NamedLockAcquireError::Checkpoint)?;
            let attempt_outcome = {
                let mut held = self.lock_held();
                if held.contains_key(&key) {
                    Ok(false)
                } else {
                    match try_lock_mode(&file, mode) {
                        Ok(()) => {
                            held.insert(
                                key.clone(),
                                NamedLock {
                                    _file: file,
                                    name: name.to_owned(),
                                    mode,
                                },
                            );
                            return Ok(NamedLockAttempt {
                                acquired: true,
                                name: name.to_owned(),
                                mode,
                                path,
                                wait_ms: elapsed_ms(started),
                            });
                        }
                        Err(TryLockError::WouldBlock) => Ok(false),
                        Err(TryLockError::Error(error)) => Err(anyhow::Error::new(error)
                            .context(format!("locking lock file {}", path.display()))),
                    }
                }
            };
            attempt_outcome.map_err(NamedLockAcquireError::Lock)?;
            let pause = match deadline {
                Some(deadline) => {
                    let now = Instant::now();
                    if now >= deadline {
                        return Ok(NamedLockAttempt {
                            acquired: false,
                            name: name.to_owned(),
                            mode,
                            path,
                            wait_ms: elapsed_ms(started),
                        });
                    }
                    (deadline - now).min(WAIT_POLL_INTERVAL)
                }
                None => WAIT_POLL_INTERVAL,
            };
            thread::sleep(pause);
        }
    }

    /// Whether this registry or another process/handle holds `(dir, name)`.
    /// Never creates the lock file.
    pub fn is_held(&self, dir: &Path, name: &str) -> Result<bool> {
        validate_lock_name(name)?;
        let key = lock_key(dir, name);
        if self.lock_held().contains_key(&key) {
            return Ok(true);
        }
        named_lock_held(dir, name)
    }

    /// Release `(dir, name)` if held by this registry. Releasing an unheld lock is
    /// idempotent and returns `released: false`.
    pub fn release_held(&self, dir: &Path, name: &str) -> Result<NamedLockRelease> {
        validate_lock_name(name)?;
        let key = lock_key(dir, name);
        let removed = {
            let mut held = self.lock_held();
            held.remove(&key)
        };
        let released = removed.is_some();
        drop(removed);
        Ok(NamedLockRelease {
            released,
            name: name.to_owned(),
        })
    }
}

/// The process-wide registry backing the `lock.*` applets.
pub fn global_named_locks() -> &'static NamedLockRegistry {
    static REGISTRY: OnceLock<NamedLockRegistry> = OnceLock::new();
    REGISTRY.get_or_init(NamedLockRegistry::new)
}

#[cfg(all(test, unix))]
mod unix_cloexec_tests {
    use super::*;
    use std::os::unix::io::AsRawFd;

    fn assert_fd_cloexec(file: &File, label: &str) {
        let fd = file.as_raw_fd();
        // SAFETY: F_GETFD reads only this open descriptor's flags.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        assert_ne!(flags, -1, "fcntl(F_GETFD) failed for {label}");
        assert_ne!(
            flags & libc::FD_CLOEXEC,
            0,
            "{label} descriptor must have FD_CLOEXEC set"
        );
    }

    #[test]
    fn named_lock_descriptors_are_close_on_exec() {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = root.path().join("locks");

        let direct = try_named_lock(&dir, "direct", LockMode::Exclusive)
            .expect("try")
            .expect("acquired");
        assert_fd_cloexec(&direct._file, "try_named_lock");
        drop(direct);

        match acquire_named_lock(&dir, "waited", LockMode::Shared, Duration::from_millis(50))
            .expect("acquire")
        {
            NamedLockWait::Acquired { lock, .. } => {
                assert_fd_cloexec(&lock._file, "acquire_named_lock");
            }
            NamedLockWait::TimedOut { .. } => panic!("free lock timed out"),
        }

        let registry = NamedLockRegistry::new();
        let attempt = registry
            .hold_try(&dir, "reg-try", LockMode::Exclusive)
            .expect("hold_try");
        assert!(attempt.acquired);
        {
            let held = registry.lock_held();
            let key = lock_key(&dir, "reg-try");
            assert_fd_cloexec(&held[&key]._file, "hold_try");
        }
        assert!(
            registry
                .release_held(&dir, "reg-try")
                .expect("release")
                .released
        );

        let waited = registry
            .hold_acquire(
                &dir,
                "reg-acquire",
                LockMode::Shared,
                Duration::from_millis(50),
            )
            .expect("hold_acquire");
        assert!(waited.acquired);
        {
            let held = registry.lock_held();
            let key = lock_key(&dir, "reg-acquire");
            assert_fd_cloexec(&held[&key]._file, "hold_acquire");
        }
        assert!(
            registry
                .release_held(&dir, "reg-acquire")
                .expect("release")
                .released
        );
    }
}
