//! `execute daemon` (#77): a per-user zygote behind a Unix socket.
//!
//! The daemon parent is single-threaded. It accepts connections and answers `ping`,
//! `status` and `stop` itself. For a `run` request it forks: the child takes the client's
//! stdin, stdout and stderr (sent over the socket as descriptors), changes to the client's
//! working directory, replaces its environment, and calls the run callback that `main`
//! passes in. The child exits with the run's status. The parent keeps the client's
//! connection, reports the child's pid and exit status to the client, and kills the run
//! if the client disconnects. A program that takes the terminal is declined before it
//! produces output, and the client runs it itself.
//!
//! A forked run is tied to its daemon on every Unix platform (#820): the daemon catches
//! `SIGTERM`/`SIGINT` and shuts down active runs cleanly, and each forked run holds the
//! read end of a close-on-exec pipe whose write end is kept only by the daemon parent.
//! On Linux/Android `PR_SET_PDEATHSIG(SIGTERM)` delivers `SIGTERM` immediately on abrupt
//! daemon death; on other Unix platforms (including macOS) a watchdog thread sends
//! `SIGTERM` on pipe EOF. In both cases the watchdog escalates to `SIGKILL` after
//! `KILL_GRACE`. `SIGTERM` lets the runner cancel and tear down its owned child process
//! groups cleanly; deliberately escaped process groups and children orphaned if a runner
//! ignores `SIGTERM` until `SIGKILL` remain outside that guarantee.
//!
//! Every client path checks the socket directory and the socket before it connects, and
//! checks the peer's uid after it connects.
//!
//! The daemon splits connection handling from `fork()` (#564): the accepting process
//! hands every accepted socket immediately to a bounded worker pool so slow/silent clients
//! (`IO_TIMEOUT`) and manifest preparation never stall the accept loop. A dedicated
//! single-threaded zygote child process is forked before any worker threads spawn, so
//! every per-run `fork()` still executes in a strictly single-threaded process. Only
//! processes of the same user can connect.

use crate::manifest::Registry;
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// The wire protocol every request and reply names.
pub const PROTOCOL: &str = "execute.daemon/1";

/// The execute version of this process, sent with every run request and reported by
/// `ping`/`status` so a client never silently forwards to a daemon from another build.
pub const EXECUTE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Executable file metadata paired with the SHA-256 digest so a swapped binary is
/// detected even across same-version reinstalls (#447).
#[derive(Clone, Debug, PartialEq, Eq)]
struct BinaryMetadata {
    size: u64,
    modified_unix_ms: Option<u64>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

impl BinaryMetadata {
    fn from_fs(metadata: &std::fs::Metadata) -> Self {
        let modified_unix_ms = metadata.modified().ok().and_then(|time| {
            time.duration_since(std::time::UNIX_EPOCH)
                .ok()
                .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        });
        Self {
            size: metadata.len(),
            modified_unix_ms,
            #[cfg(unix)]
            dev: {
                use std::os::unix::fs::MetadataExt;
                metadata.dev()
            },
            #[cfg(unix)]
            ino: {
                use std::os::unix::fs::MetadataExt;
                metadata.ino()
            },
        }
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    fn to_json(&self) -> Value {
        #[cfg(unix)]
        {
            json!({
                "size": self.size,
                "modified_unix_ms": self.modified_unix_ms,
                "dev": self.dev,
                "ino": self.ino,
            })
        }
        #[cfg(not(unix))]
        {
            json!({
                "size": self.size,
                "modified_unix_ms": self.modified_unix_ms,
            })
        }
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    fn from_json(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        let size = object.get("size")?.as_u64()?;
        let modified_unix_ms = match object.get("modified_unix_ms") {
            Some(Value::Null) | None => None,
            Some(value) => Some(value.as_u64()?),
        };
        #[cfg(unix)]
        let (dev, ino) = (object.get("dev")?.as_u64()?, object.get("ino")?.as_u64()?);
        Some(Self {
            size,
            modified_unix_ms,
            #[cfg(unix)]
            dev,
            #[cfg(unix)]
            ino,
        })
    }
}

#[derive(Clone, Debug)]
struct BinaryIdentity {
    #[cfg_attr(not(unix), allow(dead_code))]
    exe_path: Option<PathBuf>,
    sha256: Option<String>,
    metadata: Option<BinaryMetadata>,
}

fn open_current_exe() -> Option<(std::fs::File, Option<PathBuf>)> {
    let exe_path = std::env::current_exe().ok();
    // On Linux, /proc/self/exe still opens the running binary's inode even after
    // an upgrade unlinks or replaces the path on disk (#447).
    #[cfg(any(target_os = "linux", target_os = "android"))]
    if let Ok(file) = std::fs::File::open("/proc/self/exe") {
        return Some((file, exe_path));
    }
    let path = exe_path?;
    let file = std::fs::File::open(&path).ok()?;
    Some((file, Some(path)))
}

fn binary_identity() -> &'static BinaryIdentity {
    static IDENTITY: std::sync::OnceLock<BinaryIdentity> = std::sync::OnceLock::new();
    IDENTITY.get_or_init(|| {
        let Some((mut file, exe_path)) = open_current_exe() else {
            return BinaryIdentity {
                exe_path: None,
                sha256: None,
                metadata: None,
            };
        };
        let metadata = file
            .metadata()
            .ok()
            .map(|meta| BinaryMetadata::from_fs(&meta));
        let sha256 = hash_reader(&mut file);
        BinaryIdentity {
            exe_path,
            sha256,
            metadata,
        }
    })
}

/// SHA-256 of the running executable, computed once per process. `None` when the
/// executable cannot be located or read; identity checks treat that as a mismatch.
pub fn binary_sha256() -> Option<String> {
    binary_identity().sha256.clone()
}

fn hash_reader(file: &mut std::fs::File) -> Option<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 8192];
    loop {
        let count = file.read(&mut buffer).ok()?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    Some(format!("{:x}", hasher.finalize()))
}

/// Whether the executable path recorded at startup no longer matches the running
/// binary's metadata on disk (for example, after an in-place upgrade).
#[cfg_attr(not(unix), allow(dead_code))]
fn binary_replaced(identity: &BinaryIdentity) -> bool {
    let (Some(path), Some(startup_meta)) = (&identity.exe_path, &identity.metadata) else {
        return false;
    };
    match std::fs::metadata(path) {
        Ok(current) => BinaryMetadata::from_fs(&current) != *startup_meta,
        Err(_) => true,
    }
}

/// Why a run from a client with this identity must not be served by a daemon with the
/// given identity, or `None` when they are the same build. A missing client version or
/// hash (an older client), an unhashable daemon binary, or mismatched executable
/// metadata is a mismatch: an upgraded client must never keep running on a daemon
/// started from the old binary.
#[cfg_attr(not(unix), allow(dead_code))]
fn identity_mismatch(
    client_version: Option<&str>,
    client_binary_sha256: Option<&str>,
    client_metadata: Option<&Value>,
    own_version: &str,
    own_binary_sha256: Option<&str>,
    own_metadata: Option<&BinaryMetadata>,
) -> Option<String> {
    match (client_version, client_binary_sha256, own_binary_sha256) {
        (Some(version), Some(hash), Some(own_hash))
            if version == own_version && hash == own_hash => {}
        _ => {
            return Some(format!(
                "daemon is running a different execute build (daemon execute_version={own_version}, \
                 client execute_version={}); restart the daemon with `execute daemon stop` \
                 and `execute daemon serve`",
                client_version.unwrap_or("missing")
            ));
        }
    }
    if let Some(raw_metadata) = client_metadata {
        let Some(parsed) = BinaryMetadata::from_json(raw_metadata) else {
            return Some(format!(
                "daemon is running a different execute build (daemon execute_version={own_version}, \
                 invalid client binary_metadata); restart the daemon with `execute daemon stop` \
                 and `execute daemon serve`"
            ));
        };
        if own_metadata != Some(&parsed) {
            return Some(format!(
                "daemon is running a different execute build (daemon execute_version={own_version}, \
                 executable metadata mismatch); restart the daemon with `execute daemon stop` \
                 and `execute daemon serve`"
            ));
        }
    }
    None
}

/// [`identity_mismatch`] against this process's own version, binary hash, and metadata.
#[cfg_attr(not(unix), allow(dead_code))]
fn current_identity_mismatch(
    client_version: Option<&str>,
    client_binary_sha256: Option<&str>,
    client_metadata: Option<&Value>,
) -> Option<String> {
    let identity = binary_identity();
    identity_mismatch(
        client_version,
        client_binary_sha256,
        client_metadata,
        EXECUTE_VERSION,
        identity.sha256.as_deref(),
        identity.metadata.as_ref(),
    )
}

/// Add this daemon's identity, executable metadata, and start time to a `ping`/`status` reply.
#[cfg_attr(not(unix), allow(dead_code))]
fn with_identity(mut value: Value, started_unix_ms: u64) -> Value {
    let identity = binary_identity();
    if let Some(object) = value.as_object_mut() {
        object.insert("execute_version".to_owned(), json!(EXECUTE_VERSION));
        object.insert("binary_sha256".to_owned(), json!(identity.sha256));
        if let Some(metadata) = &identity.metadata {
            object.insert("binary_metadata".to_owned(), metadata.to_json());
        }
        object.insert(
            "binary_replaced".to_owned(),
            json!(binary_replaced(identity)),
        );
        object.insert("started_unix_ms".to_owned(), json!(started_unix_ms));
    }
    value
}

/// Runs one forwarded request in a forked child and returns the program's status. The
/// callback runs the normal execute path; it may call `std::process::exit` itself.
pub type RunCallback = fn(&[String], &mut RunContext) -> i32;

/// The daemon's registry, loaded and parsed before it serves. Each forked run gets a copy
/// of it, so its applets are already parsed.
pub type RegistryPreload = fn() -> Result<Registry>;

/// Runs in the parent before a run is forked, with the run's arguments. Its work is inherited by
/// the forked run, which is how the parent builds state for a run that it should not build itself.
pub type PrepareHook = fn(&[String]);

/// The client's connection, held by a forked run.
pub struct RunContext {
    #[cfg(unix)]
    connection: std::os::unix::net::UnixStream,
    registry: Registry,
}

impl RunContext {
    /// The registry the daemon preloaded. A run that needs no other manifests can use it.
    pub fn registry(&self) -> &Registry {
        &self.registry
    }

    /// Tell the client this daemon will not run the program. Call it before any output;
    /// the client then runs the program itself.
    #[cfg(unix)]
    pub fn decline(&mut self, reason: &str) {
        let _ = imp::write_line(
            &mut self.connection,
            &json!({"event": "fallback", "reason": reason}),
        );
    }

    #[cfg(not(unix))]
    pub fn decline(&mut self, _reason: &str) {}
}

/// What a client does with a `run --daemon` request.
#[derive(Debug, PartialEq, Eq)]
pub enum Forwarding {
    /// The daemon ran the program, and this is its exit status.
    Ran(i32),
    /// Run the program here. The note, when present, is for stderr first.
    Cold { note: Option<String> },
}

/// Transport backing the daemon endpoint on the current platform.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportKind {
    UnixSocket,
    Unsupported,
}

/// Reports which daemon IPC transport this build provides.
pub const fn transport_kind() -> TransportKind {
    #[cfg(unix)]
    {
        TransportKind::UnixSocket
    }
    #[cfg(not(unix))]
    {
        TransportKind::Unsupported
    }
}

const USAGE: &str = "usage: execute daemon serve|status|stop [--socket PATH]";

/// `execute daemon ...`. `run` is the callback a forked child calls for each request, and
/// `preload` builds the registry the daemon serves from; only `serve` calls it.
pub fn cli(
    arguments: &[String],
    run: RunCallback,
    preload: RegistryPreload,
    prepare: PrepareHook,
) -> Result<i32> {
    let (command, rest) = arguments.split_first().ok_or_else(|| anyhow!(USAGE))?;
    let socket = socket_option(rest)?;
    match command.as_str() {
        "serve" => {
            imp::serve(&socket, run, preload()?, prepare)?;
            Ok(0)
        }
        "status" => {
            println!("{}", serde_json::to_string(&imp::status(&socket))?);
            Ok(0)
        }
        "stop" => {
            imp::stop(&socket)?;
            Ok(0)
        }
        other => bail!("unknown daemon command {other:?}; {USAGE}"),
    }
}

/// The socket a daemon listens on: `$XDG_RUNTIME_DIR` (or the temporary directory)
/// under a per-user directory named for the effective uid.
pub fn default_socket() -> PathBuf {
    let base = match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => std::env::temp_dir(),
    };
    base.join(format!("execute-{}", imp::euid()))
        .join("daemon.sock")
}

/// Forward only when the operator explicitly accepts the daemon confinement context.
/// The daemon additionally needs its own operator opt-in for every forward; without
/// both opt-ins the run stays local.
pub fn forward_run(arguments: &[String]) -> Forwarding {
    // This opt-in explicitly accepts the daemon context, including for older daemons.
    if std::env::var_os("EXECUTE_DAEMON_ACCEPT_CONTEXT").is_some_and(|value| value == "1") {
        return imp::forward(arguments, &default_socket());
    }
    Forwarding::Cold {
        note: Some("daemon forwarding is disabled because client confinement cannot be preserved; running here".to_owned()),
    }
}

fn socket_option(arguments: &[String]) -> Result<PathBuf> {
    let mut socket = None;
    let mut iter = arguments.iter();
    while let Some(argument) = iter.next() {
        match argument.as_str() {
            "--socket" => {
                let value = iter
                    .next()
                    .ok_or_else(|| anyhow!("--socket requires a path"))?;
                if socket.replace(PathBuf::from(value)).is_some() {
                    bail!("--socket may be specified only once");
                }
            }
            other => bail!("unknown daemon option {other:?}; {USAGE}"),
        }
    }
    Ok(socket.unwrap_or_else(default_socket))
}

/// The status reply for a daemon that is not running, or whose socket cannot be trusted.
fn not_running(socket: &Path, reason: Option<String>) -> Value {
    json!({
        "ok": true,
        "protocol": PROTOCOL,
        "running": false,
        "socket": socket.to_string_lossy(),
        "reason": reason,
    })
}

#[cfg(unix)]
mod imp {
    use super::{
        binary_identity, current_identity_mismatch, not_running, with_identity, BinaryMetadata,
        Forwarding, Path, PathBuf, PrepareHook, Registry, Result, RunCallback, RunContext, Value,
        EXECUTE_VERSION, PROTOCOL,
    };
    use crate::ipc::peer::peer_is_owner;

    /// Whether this daemon's operator accepted serving forwarded runs. This reads
    /// the daemon's own environment, which a sandboxed client cannot set for the
    /// daemon, so every forward needs the opt-in at both ends: the client accepts
    /// the daemon's context and the daemon accepts serving the client. No peer
    /// comparison can establish shared confinement, so a matching peer alone
    /// never suffices.
    fn daemon_accepts_foreign_context() -> bool {
        std::env::var_os("EXECUTE_DAEMON_ACCEPT_CONTEXT").is_some_and(|value| value == "1")
    }
    use crate::ipc::transport::{read_message, write_message};
    use anyhow::{anyhow, bail, Context};
    use serde_json::json;
    use std::collections::VecDeque;
    use std::ffi::OsString;
    use std::fmt;
    use std::fs::{self, DirBuilder, File, Permissions};
    use std::io::{self, ErrorKind, Read, Write};
    use std::mem;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    const IO_TIMEOUT: Duration = Duration::from_secs(2);
    const MAX_CONFIGURED_RUNS: usize = 4096;
    const MIN_IO_WORKERS: usize = 8;
    const MAX_IO_WORKERS: usize = 64;
    const MAX_PENDING_CONNECTIONS: usize = 256;

    fn io_worker_limit(max_runs: usize) -> usize {
        max_runs
            .saturating_add(4)
            .clamp(MIN_IO_WORKERS, MAX_IO_WORKERS)
    }

    fn concurrent_run_limit() -> Result<usize> {
        match std::env::var("EXECUTE_DAEMON_MAX_RUNS") {
            Ok(value) => {
                let limit = value.parse::<usize>().ok().filter(|n| (1..=MAX_CONFIGURED_RUNS).contains(n))
                    .ok_or_else(|| anyhow!("EXECUTE_DAEMON_MAX_RUNS must be an integer from 1 through {MAX_CONFIGURED_RUNS}"))?;
                Ok(limit)
            }
            Err(std::env::VarError::NotPresent) => Ok(std::thread::available_parallelism()
                .map_or(2, |count| count.get().saturating_mul(2))
                .clamp(1, 64)),
            Err(std::env::VarError::NotUnicode(_)) => {
                bail!("EXECUTE_DAEMON_MAX_RUNS must be a valid integer")
            }
        }
    }
    // A normal request can occupy the serial daemon for IO_TIMEOUT. Leave time for its
    // queued ping to be answered before treating a failed probe as inconclusive.
    const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
    const MAX_HEADER_BYTES: usize = 256 * 1024;
    /// Room in the control buffer for one descriptor-passing message.
    const CONTROL_WORDS: usize = 32;
    /// How often the parent checks the client connections and the run deadlines. A run's exit
    /// does not wait for this: the SIGCHLD wake pipe interrupts the poll as soon as a child
    /// exits, so the exit is reported at once.
    const POLL_MILLIS: i32 = 50;
    /// How long a run has after its client disconnects before it is killed.
    const KILL_GRACE: Duration = Duration::from_secs(15);

    /// Stage trace for `EXECUTE_DAEMON_TRACE=1`: one stderr line per stage, stamped with the
    /// monotonic clock. The client, the daemon and the forked run share that clock on one
    /// machine, so the stamps subtract across processes. Unset, this is one cached branch.
    fn trace_stage(stage: &str) {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let enabled = *ENABLED.get_or_init(|| {
            std::env::var_os("EXECUTE_DAEMON_TRACE").is_some_and(|value| value == "1")
        });
        if !enabled {
            return;
        }
        let mut now = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: now is a valid out-pointer for clock_gettime.
        unsafe {
            libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now);
        }
        let nanos = now.tv_sec as i128 * 1_000_000_000 + now.tv_nsec as i128;
        let _ = writeln!(
            io::stderr(),
            "daemon-trace pid={} {stage} ns={nanos}",
            std::process::id()
        );
    }

    /// Why a request to the daemon did not complete. Nothing is sent to a path that fails
    /// the trust checks, so `Untrusted` means the request never left this process.
    #[derive(Debug)]
    pub(super) enum DaemonError {
        /// The directory holding the socket, the socket itself, or the peer that answered
        /// is not this user's. Nothing was sent.
        Untrusted { path: PathBuf, reason: String },
        /// The path is trusted but nothing is listening on it.
        NotRunning { path: PathBuf },
        /// A trusted daemon was reached but the exchange failed.
        Protocol { path: PathBuf, detail: String },
    }

    impl fmt::Display for DaemonError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::Untrusted { path, reason } => write!(
                    formatter,
                    "refusing to use the daemon socket {}: {reason}",
                    path.display()
                ),
                Self::NotRunning { path } => {
                    write!(formatter, "no daemon is running at {}", path.display())
                }
                Self::Protocol { path, detail } => {
                    write!(
                        formatter,
                        "the daemon at {} failed: {detail}",
                        path.display()
                    )
                }
            }
        }
    }

    impl std::error::Error for DaemonError {}

    pub(super) fn euid() -> u32 {
        // SAFETY: geteuid has no preconditions and cannot fail.
        crate::platform::unix_ffi::effective_uid()
    }

    /// Create the per-user directory with mode 0700 when asked, then check that it is a
    /// real directory owned by this user and private to it.
    fn private_directory(path: &Path, create: bool) -> Result<()> {
        if create {
            match DirBuilder::new().mode(0o700).create(path) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                Err(error) => {
                    return Err(error).with_context(|| format!("creating {}", path.display()));
                }
            }
        }
        let metadata =
            fs::symlink_metadata(path).with_context(|| format!("reading {}", path.display()))?;
        if !metadata.is_dir() {
            bail!("{} is not a directory", path.display());
        }
        if metadata.uid() != euid() || metadata.mode() & 0o077 != 0 {
            bail!(
                "{} must be owned by you and private (mode 0700)",
                path.display()
            );
        }
        Ok(())
    }

    /// Whether `path` is a socket this user owns, the only kind a client connects to.
    fn owned_socket(path: &Path) -> bool {
        fs::symlink_metadata(path)
            .is_ok_and(|metadata| metadata.file_type().is_socket() && metadata.uid() == euid())
    }

    /// The checks a path must pass before anything is sent to it: its directory is
    /// private to this user, and the path is a socket this user owns.
    fn check_trusted(socket: &Path) -> std::result::Result<(), DaemonError> {
        let untrusted = |reason: String| DaemonError::Untrusted {
            path: socket.to_owned(),
            reason,
        };
        let directory = socket
            .parent()
            .ok_or_else(|| untrusted("the path has no directory".to_owned()))?;
        // A directory that does not exist means no daemon has ever run here: not running,
        // which is not an alarm. A directory that exists but is not private is untrusted.
        if matches!(fs::symlink_metadata(directory), Err(ref error) if error.kind() == ErrorKind::NotFound)
        {
            return Err(DaemonError::NotRunning {
                path: socket.to_owned(),
            });
        }
        private_directory(directory, false).map_err(|error| untrusted(format!("{error:#}")))?;
        if !owned_socket(socket) {
            return Err(untrusted(
                "it is not a socket owned by you (it may be absent)".to_owned(),
            ));
        }
        Ok(())
    }

    /// Connect to the daemon at `socket` after the path checks, and confirm that the
    /// process listening there belongs to this user.
    fn connect_trusted(socket: &Path) -> std::result::Result<UnixStream, DaemonError> {
        check_trusted(socket)?;
        let stream = UnixStream::connect(socket).map_err(|error| match error.kind() {
            ErrorKind::ConnectionRefused | ErrorKind::NotFound => DaemonError::NotRunning {
                path: socket.to_owned(),
            },
            _ => DaemonError::Protocol {
                path: socket.to_owned(),
                detail: format!("connecting failed: {error}"),
            },
        })?;
        if !peer_is_owner(&stream) {
            return Err(DaemonError::Untrusted {
                path: socket.to_owned(),
                reason: "the process listening there is not owned by you".to_owned(),
            });
        }
        Ok(stream)
    }

    /// Send one request line and read its one-line reply, each step within `timeout`.
    fn request(
        socket: &Path,
        operation: &str,
        timeout: Duration,
    ) -> std::result::Result<Value, DaemonError> {
        let mut stream = connect_trusted(socket)?;
        let protocol_error = |detail: String| DaemonError::Protocol {
            path: socket.to_owned(),
            detail,
        };
        let message = format!("{}\n", json!({"protocol": PROTOCOL, "op": operation}));
        write_message(&mut stream, message.as_bytes(), timeout)
            .map_err(|error| protocol_error(format!("sending failed: {error:#}")))?;
        let reply = read_message(&mut stream, MAX_HEADER_BYTES, timeout)
            .map_err(|error| protocol_error(format!("reading failed: {error:#}")))?;
        serde_json::from_slice(&reply).map_err(|_| protocol_error("reply is not JSON".to_owned()))
    }

    pub(super) fn status(socket: &Path) -> Value {
        match request(socket, "status", IO_TIMEOUT) {
            Ok(reply) => reply,
            Err(DaemonError::Untrusted { reason, .. }) => not_running(socket, Some(reason)),
            Err(_) => not_running(socket, None),
        }
    }

    pub(super) fn stop(socket: &Path) -> Result<()> {
        let reply = request(socket, "stop", IO_TIMEOUT)?;
        if reply["ok"] != true {
            bail!("the daemon refused to stop: {reply}");
        }
        Ok(())
    }

    /// Write one JSON value and a newline.
    pub(super) fn write_line(stream: &mut UnixStream, value: &Value) -> io::Result<()> {
        let mut bytes = value.to_string().into_bytes();
        bytes.push(b'\n');
        stream.write_all(&bytes)
    }

    /// Run the daemon in the foreground until a `stop` request arrives.
    pub(super) fn serve(
        socket: &Path,
        run: RunCallback,
        registry: Registry,
        prepare: PrepareHook,
    ) -> Result<()> {
        let max_runs = concurrent_run_limit()?;
        // Capture executable hash and metadata eagerly before any later upgrade can
        // unlink or replace the binary on disk (#447).
        let _ = binary_identity();
        let directory = socket
            .parent()
            .ok_or_else(|| anyhow!("socket path {} has no directory", socket.display()))?;
        private_directory(directory, true)?;
        // Use a probe to reject the ordinary case promptly, but never let its timeout decide
        // ownership: the daemon may be busy reading another request. The longer deadline
        // gives a queued ping time to be answered (request reads are bounded by IO_TIMEOUT).
        if request(socket, "ping", PROBE_TIMEOUT).is_ok() {
            bail!("a daemon is already running at {}", socket.display());
        }
        // Serialize every owner decision with a lock whose lifetime covers the listener and
        // its shutdown. A replacement waits until the old daemon has finished stopping its
        // children and released the lock before it can inspect or remove the socket path.
        let ownership = SocketOwnership::acquire(socket)?;
        // Recheck after acquiring: another starter may have won the lock and bound a socket
        // while this process waited.
        ensure_socket_recoverable(socket)?;
        if fs::symlink_metadata(socket).is_ok() {
            // Only a stale socket of ours is replaced; anything else is left alone.
            if !owned_socket(socket) {
                bail!("{} exists and is not a socket of yours", socket.display());
            }
            fs::remove_file(socket).with_context(|| format!("removing {}", socket.display()))?;
        }
        let listener =
            UnixListener::bind(socket).with_context(|| format!("binding {}", socket.display()))?;
        fs::set_permissions(socket, Permissions::from_mode(0o600))
            .with_context(|| format!("securing {}", socket.display()))?;
        listener
            .set_nonblocking(true)
            .context("making the listener nonblocking")?;
        let _guard = SocketGuard::new(socket.to_owned())?;
        // Create IPC channels and fork the single-threaded zygote BEFORE spawning any
        // worker threads, so every per-run fork() executes in a strictly single-threaded
        // process while the acceptor dispatches socket I/O to a bounded worker pool (#564).
        let (cmd_tx, cmd_rx) = UnixStream::pair().context("creating zygote command channel")?;
        crate::platform::unix_ffi::set_close_on_exec(cmd_tx.as_raw_fd())
            .context("marking zygote command writer close-on-exec")?;
        crate::platform::unix_ffi::set_close_on_exec(cmd_rx.as_raw_fd())
            .context("marking zygote command reader close-on-exec")?;
        cmd_tx
            .set_write_timeout(Some(IO_TIMEOUT))
            .context("setting zygote command write timeout")?;
        let (event_read, event_write) =
            create_parent_death_pipe().context("creating zygote event pipe")?;
        crate::platform::unix_ffi::set_nonblocking(event_write.as_raw_fd())
            .context("making zygote event writer nonblocking")?;
        let (zygote_death_read, zygote_death_write) =
            create_parent_death_pipe().context("creating zygote lifetime pipe")?;
        crate::platform::unix_ffi::set_nonblocking(zygote_death_read.as_raw_fd())
            .context("making zygote lifetime reader nonblocking")?;
        let acceptor_pid = std::process::id() as libc::pid_t;
        let ownership_fd = ownership.file.as_raw_fd();
        let listener_fd = listener.as_raw_fd();
        // SAFETY: no threads exist yet; the zygote closes inherited acceptor fds and never returns from run_zygote.
        let zygote_pid = unsafe { libc::fork() };
        if zygote_pid < 0 {
            bail!(
                "forking daemon zygote failed: {}",
                io::Error::last_os_error()
            );
        }
        if zygote_pid == 0 {
            drop(cmd_tx);
            drop(event_read);
            drop(zygote_death_write);
            // SAFETY: listener_fd and ownership_fd are parent-owned and closed in the zygote so it holds neither.
            unsafe {
                libc::close(listener_fd);
                libc::close(ownership_fd);
            }
            run_zygote(ZygoteSetup {
                cmd_rx,
                event_write: File::from(event_write),
                zygote_death_read: File::from(zygote_death_read),
                run,
                registry,
                prepare,
                max_runs,
                acceptor_pid,
            });
        }
        drop(cmd_rx);
        drop(event_write);
        drop(zygote_death_read);
        let accept_wake = WakePipe::install_acceptor().context("installing the acceptor wake")?;
        let stop_signals = StopSignals::install().context("installing daemon stop handlers")?;
        let shared = Arc::new(AcceptorState {
            cmd_tx: Mutex::new(cmd_tx),
            max_runs,
            started: Instant::now(),
            started_unix_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| {
                    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
                }),
            served: AtomicU64::new(0),
            active_runs: AtomicUsize::new(0),
        });
        let event_runs = Arc::clone(&shared);
        let event_reader = thread::Builder::new()
            .name("daemon-zygote-events".to_owned())
            .spawn(move || {
                let mut reader = File::from(event_read);
                let mut buf = [0u8; 4];
                while reader.read_exact(&mut buf).is_ok() {
                    let count = u32::from_le_bytes(buf) as usize;
                    event_runs.active_runs.store(count, Ordering::SeqCst);
                }
            })
            .context("spawning zygote event reader")?;
        let pool = WorkerPool::new(
            io_worker_limit(max_runs),
            MAX_PENDING_CONNECTIONS,
            Arc::clone(&shared),
        )
        .context("starting daemon connection worker pool")?;
        while !stop_requested() {
            accept_wake.wait_with_listener(listener.as_raw_fd());
            if stop_requested() {
                break;
            }
            loop {
                if stop_requested() {
                    break;
                }
                match listener.accept() {
                    Ok((stream, _)) => {
                        trace_stage("daemon-accept");
                        pool.submit(stream);
                    }
                    Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                    Err(_) => {
                        thread::sleep(Duration::from_millis(10));
                        break;
                    }
                }
            }
        }
        // Stop accepting and drain worker threads before closing the zygote command
        // channel so no in-flight request can race teardown.
        drop(pool);
        drop(shared);
        signal_child(zygote_pid, libc::SIGTERM);
        drop(zygote_death_write);
        let _ = wait_blocking(zygote_pid);
        let _ = event_reader.join();
        drop(stop_signals);
        drop(accept_wake);
        drop(_guard);
        drop(ownership);
        Ok(())
    }

    /// A failed ping alone cannot establish that a socket is stale. In particular, an older
    /// daemon does not participate in the ownership lock and can still be shutting down.
    /// Only connection-refused/not-found evidence permits replacement; a path that accepted
    /// a connection but did not answer is left untouched while its owner may still exist.
    fn ensure_socket_recoverable(socket: &Path) -> Result<()> {
        match request(socket, "ping", PROBE_TIMEOUT) {
            Ok(_) => bail!("a daemon is already running at {}", socket.display()),
            Err(DaemonError::NotRunning { .. }) => Ok(()),
            Err(DaemonError::Protocol { detail, .. }) => match fs::symlink_metadata(socket) {
                Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
                Ok(_) => bail!(
                    "{} exists but did not answer the daemon probe ({detail}); refusing to replace it",
                    socket.display()
                ),
                Err(error) => Err(error).with_context(|| format!("reading {}", socket.display())),
            },
            Err(DaemonError::Untrusted { reason, .. }) => match fs::symlink_metadata(socket) {
                // `check_trusted` reports an absent endpoint as untrusted. A genuinely
                // missing path is the normal first-start case, so allow it after checking
                // the directory and the path independently.
                Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
                Ok(_) => bail!(
                    "refusing to replace untrusted daemon socket {}: {reason}",
                    socket.display()
                ),
                Err(error) => Err(error).with_context(|| format!("reading {}", socket.display())),
            },
        }
    }

    /// An advisory lock serializing daemon ownership decisions for one socket path.
    /// The lock file remains in the private runtime directory so concurrent starters always
    /// lock the same inode, including while a previous daemon is shutting down.
    struct SocketOwnership {
        file: fs::File,
    }

    impl SocketOwnership {
        fn acquire(socket: &Path) -> Result<Self> {
            use std::os::unix::fs::OpenOptionsExt;

            let mut lock_path = socket.as_os_str().to_owned();
            lock_path.push(".lock");
            let lock_path = PathBuf::from(lock_path);
            let file = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .mode(0o600)
                .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
                .open(&lock_path)
                .with_context(|| {
                    format!("opening daemon ownership lock {}", lock_path.display())
                })?;
            let metadata = file.metadata().with_context(|| {
                format!("reading daemon ownership lock {}", lock_path.display())
            })?;
            if !metadata.is_file() || metadata.uid() != euid() || metadata.mode() & 0o077 != 0 {
                bail!(
                    "{} must be a private regular file owned by you",
                    lock_path.display()
                );
            }
            loop {
                // SAFETY: flock uses the live descriptor and does not retain any pointers.
                if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
                    break;
                }
                let error = io::Error::last_os_error();
                if error.kind() != ErrorKind::Interrupted {
                    return Err(error).with_context(|| {
                        format!("locking daemon ownership file {}", lock_path.display())
                    });
                }
            }
            Ok(Self { file })
        }
    }

    /// Removes only the socket inode this daemon bound when it exits.
    struct SocketGuard {
        path: PathBuf,
        device: u64,
        inode: u64,
    }

    impl SocketGuard {
        fn new(path: PathBuf) -> Result<Self> {
            let metadata = fs::symlink_metadata(&path)
                .with_context(|| format!("reading bound socket {}", path.display()))?;
            if !metadata.file_type().is_socket() || metadata.uid() != euid() {
                bail!("{} is not a socket owned by you", path.display());
            }
            Ok(Self {
                path,
                device: metadata.dev(),
                inode: metadata.ino(),
            })
        }
    }

    impl Drop for SocketGuard {
        fn drop(&mut self) {
            if fs::symlink_metadata(&self.path).is_ok_and(|metadata| {
                metadata.file_type().is_socket()
                    && metadata.uid() == euid()
                    && metadata.dev() == self.device
                    && metadata.ino() == self.inode
            }) {
                let _ = fs::remove_file(&self.path);
            }
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    enum Flow {
        Continue,
        Stop,
    }

    /// Write end of the SIGCHLD wake pipe, or -1. The handler only writes a byte to it.
    static CHILD_WAKE: AtomicI32 = AtomicI32::new(-1);

    /// The `errno` location of the calling thread, so the handler can restore it. `None`
    /// where this module does not know the accessor; the handler then leaves it alone.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn errno_slot() -> Option<*mut libc::c_int> {
        // SAFETY: the accessor returns this thread's errno location.
        Some(unsafe { libc::__errno_location() })
    }

    #[cfg(any(target_os = "macos", target_os = "ios"))]
    fn errno_slot() -> Option<*mut libc::c_int> {
        // SAFETY: the accessor returns this thread's errno location.
        Some(unsafe { libc::__error() })
    }

    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    )))]
    fn errno_slot() -> Option<*mut libc::c_int> {
        None
    }

    /// Set by the SIGTERM/SIGINT handler so the daemon shuts down cleanly.
    static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

    fn stop_requested() -> bool {
        STOP_REQUESTED.load(Ordering::SeqCst)
    }

    /// Wake the parent's poll via the shared wake pipe. Safe to call from a signal handler.
    fn wake_parent() {
        let fd = CHILD_WAKE.load(Ordering::SeqCst);
        if fd < 0 {
            return;
        }
        let slot = errno_slot();
        // SAFETY: the slot is this thread's errno location, read before the write.
        let saved = slot.map(|slot| unsafe { *slot });
        let byte = 1u8;
        // SAFETY: write is async-signal-safe, and the descriptor is non-blocking.
        unsafe {
            libc::write(fd, ptr::addr_of!(byte).cast(), 1);
        }
        if let (Some(slot), Some(saved)) = (slot, saved) {
            // SAFETY: restores the value read above.
            unsafe { *slot = saved };
        }
    }

    /// SIGCHLD handler: wakes the parent's poll. A full pipe drops the byte, which is harmless
    /// because a wake is already pending.
    extern "C" fn on_child_exit(_signal: libc::c_int) {
        wake_parent();
    }

    /// SIGTERM/SIGINT handler: requests graceful shutdown and wakes the parent's poll so
    /// active forwarded runners are terminated and reaped before the daemon exits.
    extern "C" fn on_stop_signal(_signal: libc::c_int) {
        STOP_REQUESTED.store(true, Ordering::SeqCst);
        wake_parent();
    }

    /// Installs SIGTERM and SIGINT handlers that request clean daemon teardown.
    /// Must be constructed after `ChildWake` and dropped before it.
    struct StopSignals;

    impl StopSignals {
        fn install() -> io::Result<Self> {
            STOP_REQUESTED.store(false, Ordering::SeqCst);
            let signals = [libc::SIGTERM, libc::SIGINT];
            for (index, &signal) in signals.iter().enumerate() {
                // SAFETY: action is initialized; handler uses only async-signal-safe atomic store and nonblocking write.
                let result = unsafe {
                    let mut action: libc::sigaction = mem::zeroed();
                    action.sa_sigaction =
                        on_stop_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
                    action.sa_flags = libc::SA_RESTART;
                    libc::sigemptyset(&mut action.sa_mask);
                    libc::sigaction(signal, &action, ptr::null_mut())
                };
                if result != 0 {
                    let error = io::Error::last_os_error();
                    for &prev in &signals[..index] {
                        // SAFETY: restoring the default disposition is always valid.
                        unsafe {
                            libc::signal(prev, libc::SIG_DFL);
                        }
                    }
                    STOP_REQUESTED.store(false, Ordering::SeqCst);
                    return Err(error);
                }
            }
            Ok(Self)
        }
    }

    impl Drop for StopSignals {
        fn drop(&mut self) {
            for signal in [libc::SIGTERM, libc::SIGINT] {
                // SAFETY: restoring the default disposition is always valid.
                unsafe {
                    libc::signal(signal, libc::SIG_DFL);
                }
            }
            STOP_REQUESTED.store(false, Ordering::SeqCst);
        }
    }

    /// The daemon's SIGCHLD wake pipe. The parent drains it in `wait_for_activity`, before it
    /// reaps, so an exit that lands after a drain leaves a new byte for the next poll.
    struct ChildWake {
        read: UnixStream,
        write: UnixStream,
    }

    impl ChildWake {
        fn install() -> io::Result<Self> {
            let (read, write) = UnixStream::pair()?;
            read.set_nonblocking(true)?;
            write.set_nonblocking(true)?;
            CHILD_WAKE.store(write.as_raw_fd(), Ordering::SeqCst);
            // SAFETY: action is initialized and its handler only performs async-signal-safe calls.
            let installed = unsafe {
                let mut action: libc::sigaction = mem::zeroed();
                action.sa_sigaction =
                    on_child_exit as extern "C" fn(libc::c_int) as libc::sighandler_t;
                action.sa_flags = libc::SA_RESTART | libc::SA_NOCLDSTOP;
                libc::sigemptyset(&mut action.sa_mask);
                libc::sigaction(libc::SIGCHLD, &action, ptr::null_mut())
            };
            if installed != 0 {
                let error = io::Error::last_os_error();
                CHILD_WAKE.store(-1, Ordering::SeqCst);
                return Err(error);
            }
            Ok(Self { read, write })
        }
    }

    impl Drop for ChildWake {
        fn drop(&mut self) {
            CHILD_WAKE.store(-1, Ordering::SeqCst);
            // SAFETY: restoring the default disposition is always valid.
            unsafe {
                libc::signal(libc::SIGCHLD, libc::SIG_DFL);
            }
        }
    }

    /// Request graceful daemon shutdown and wake the acceptor loop immediately.
    fn request_stop() {
        STOP_REQUESTED.store(true, Ordering::SeqCst);
        wake_parent();
    }

    /// Wake pipe used by the acceptor process for stop requests and signals.
    struct WakePipe {
        read: UnixStream,
        _write: UnixStream,
    }

    impl WakePipe {
        fn install_acceptor() -> io::Result<Self> {
            let (read, write) = UnixStream::pair()?;
            read.set_nonblocking(true)?;
            write.set_nonblocking(true)?;
            crate::platform::unix_ffi::set_close_on_exec(read.as_raw_fd())?;
            crate::platform::unix_ffi::set_close_on_exec(write.as_raw_fd())?;
            CHILD_WAKE.store(write.as_raw_fd(), Ordering::SeqCst);
            Ok(Self {
                read,
                _write: write,
            })
        }

        fn wait_with_listener(&self, listener_fd: RawFd) {
            let mut descriptors = [
                libc::pollfd {
                    fd: listener_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: self.read.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // SAFETY: descriptors is a valid array of two pollfd entries for the call.
            unsafe {
                libc::poll(descriptors.as_mut_ptr(), 2, POLL_MILLIS);
            }
            let mut sink = [0u8; 64];
            while matches!((&self.read).read(&mut sink), Ok(count) if count > 0) {}
        }
    }

    impl Drop for WakePipe {
        fn drop(&mut self) {
            CHILD_WAKE.store(-1, Ordering::SeqCst);
        }
    }

    struct AcceptorState {
        cmd_tx: Mutex<UnixStream>,
        max_runs: usize,
        started: Instant,
        started_unix_ms: u64,
        served: AtomicU64,
        active_runs: AtomicUsize,
    }

    impl AcceptorState {
        fn status_reply(&self) -> Value {
            with_identity(
                json!({
                    "ok": true,
                    "protocol": PROTOCOL,
                    "running": true,
                    "pid": std::process::id(),
                    "uptime_ms": u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    "requests_served": self.served.load(Ordering::SeqCst),
                    "runs": self.active_runs.load(Ordering::SeqCst),
                    "max_runs": self.max_runs,
                }),
                self.started_unix_ms,
            )
        }
    }

    struct PoolState {
        queue: VecDeque<UnixStream>,
        closed: bool,
        max_queue: usize,
    }

    /// Bounded worker pool decoupling client socket I/O from the accept loop (#564).
    struct WorkerPool {
        state: Arc<(Mutex<PoolState>, Condvar)>,
        handles: Vec<thread::JoinHandle<()>>,
    }

    impl WorkerPool {
        fn new(workers: usize, max_queue: usize, shared: Arc<AcceptorState>) -> io::Result<Self> {
            let state = Arc::new((
                Mutex::new(PoolState {
                    queue: VecDeque::with_capacity(max_queue.min(64)),
                    closed: false,
                    max_queue,
                }),
                Condvar::new(),
            ));
            let mut handles = Vec::with_capacity(workers);
            for index in 0..workers {
                let pool_state = Arc::clone(&state);
                let worker_shared = Arc::clone(&shared);
                let handle = thread::Builder::new()
                    .name(format!("daemon-io-{index}"))
                    .spawn(move || loop {
                        let stream = {
                            let (lock, cvar) = &*pool_state;
                            let mut guard = match lock.lock() {
                                Ok(guard) => guard,
                                Err(poisoned) => poisoned.into_inner(),
                            };
                            while guard.queue.is_empty() && !guard.closed {
                                guard = match cvar.wait(guard) {
                                    Ok(guard) => guard,
                                    Err(poisoned) => poisoned.into_inner(),
                                };
                            }
                            match guard.queue.pop_front() {
                                Some(stream) => stream,
                                None => break,
                            }
                        };
                        handle_client(stream, &worker_shared);
                    })?;
                handles.push(handle);
            }
            Ok(Self { state, handles })
        }

        fn submit(&self, mut stream: UnixStream) -> bool {
            let (lock, cvar) = &*self.state;
            let accepted = {
                let mut guard = match lock.lock() {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                };
                if !guard.closed && guard.queue.len() < guard.max_queue {
                    guard.queue.push_back(stream);
                    cvar.notify_one();
                    return true;
                }
                false
            };
            let _ = accepted;
            let _ = stream.set_nonblocking(true);
            let _ = write_line(
                &mut stream,
                &json!({"event": "fallback", "reason": "daemon connection pool is busy"}),
            );
            false
        }
    }

    impl Drop for WorkerPool {
        fn drop(&mut self) {
            let (lock, cvar) = &*self.state;
            {
                let mut guard = match lock.lock() {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                };
                guard.closed = true;
            }
            cvar.notify_all();
            for handle in self.handles.drain(..) {
                let _ = handle.join();
            }
        }
    }

    /// Answer one connection on a bounded worker thread so slow/silent clients cannot
    /// block the accept loop or unrelated `ping`/`status`/`stop` requests.
    fn handle_client(mut stream: UnixStream, shared: &AcceptorState) {
        if stream.set_nonblocking(false).is_err()
            || stream.set_read_timeout(Some(IO_TIMEOUT)).is_err()
            || stream.set_write_timeout(Some(IO_TIMEOUT)).is_err()
        {
            trace_stage("daemon-setup-failed");
            return;
        }
        if !peer_is_owner(&stream) {
            trace_stage("daemon-peer-refused");
            let _ = write_line(
                &mut stream,
                &json!({"ok": false, "error": "peer is not the daemon's owner"}),
            );
            return;
        }
        let (request, raw_line, descriptors) = match receive_request_raw(&stream) {
            Ok(received) => received,
            Err(RecvError::Closed) => {
                trace_stage("daemon-request-closed");
                let _ = write_line(
                    &mut stream,
                    &json!({"ok": false, "error": "the connection closed before the request ended"}),
                );
                return;
            }
            Err(RecvError::Other(detail)) => {
                trace_stage(&format!("daemon-request-error {detail}"));
                let _ = write_line(&mut stream, &json!({"ok": false, "error": detail}));
                return;
            }
        };
        trace_stage("daemon-request-read");
        if request["protocol"] != PROTOCOL {
            let _ = write_line(
                &mut stream,
                &json!({"ok": false, "error": "unsupported protocol"}),
            );
            return;
        }
        shared.served.fetch_add(1, Ordering::SeqCst);
        match request["op"].as_str() {
            Some("ping") => {
                let _ = write_line(
                    &mut stream,
                    &with_identity(
                        json!({"ok": true, "protocol": PROTOCOL, "pid": std::process::id()}),
                        shared.started_unix_ms,
                    ),
                );
            }
            Some("status") => {
                let _ = write_line(&mut stream, &shared.status_reply());
            }
            Some("stop") => {
                let _ = write_line(
                    &mut stream,
                    &json!({"ok": true, "protocol": PROTOCOL, "stopping": true}),
                );
                request_stop();
            }
            Some("run") => {
                if stop_requested() {
                    let _ = descriptors;
                    let _ = write_line(
                        &mut stream,
                        &json!({"event": "fallback", "reason": "daemon is stopping"}),
                    );
                    return;
                }
                // Same-UID peers can have stricter OS confinement than this process,
                // and no peer comparison can prove two processes share it: chroot
                // without new namespaces, Landlock and other unobservable
                // restrictions, per-thread credentials, and non-Linux platforms
                // leave no complete attestation. Without explicit acceptance at
                // both ends, refuse before preparing or forking. The client's
                // acceptance flag arrives from the client, so a sandboxed peer
                // could assert it; forwarding additionally needs this daemon's
                // operator to have opted in.
                let accepted = request["accept_daemon_context"] == true;
                if !(accepted && daemon_accepts_foreign_context()) {
                    let _ = descriptors;
                    let _ = write_line(
                        &mut stream,
                        &json!({"event": "fallback", "reason": "client confinement cannot be preserved"}),
                    );
                    return;
                }
                let run = match RunRequest::from_json(&request) {
                    Ok(run) => run,
                    Err(detail) => {
                        let _ = write_line(&mut stream, &json!({"ok": false, "error": detail}));
                        return;
                    }
                };
                // Never serve a client from a different build: after an upgrade this daemon
                // would otherwise keep running its old code and preloaded manifests. Decline
                // as a fallback so the client runs locally and shows the restart note.
                if let Some(reason) = current_identity_mismatch(
                    run.execute_version.as_deref(),
                    run.binary_sha256.as_deref(),
                    run.binary_metadata.as_ref(),
                ) {
                    let _ =
                        write_line(&mut stream, &json!({"event": "fallback", "reason": reason}));
                    return;
                }
                if descriptors.len() != 3 {
                    let _ = write_line(
                        &mut stream,
                        &json!({"ok": false, "error": "a run needs exactly three descriptors"}),
                    );
                    return;
                }
                let handoff_fds = [
                    stream.as_raw_fd(),
                    descriptors[0].as_raw_fd(),
                    descriptors[1].as_raw_fd(),
                    descriptors[2].as_raw_fd(),
                ];
                let send_result = {
                    let cmd_tx = match shared.cmd_tx.lock() {
                        Ok(guard) => guard,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    send_with_fds(&cmd_tx, &raw_line, &handoff_fds)
                };
                if let Err(error) = send_result {
                    let _ = write_line(
                        &mut stream,
                        &json!({
                            "event": "fallback",
                            "reason": format!("daemon zygote unavailable: {error}"),
                        }),
                    );
                }
                // Drop `stream` and `descriptors` immediately so the zygote owns the sole
                // server-side copy of the client connection and stdio descriptors.
            }
            _ => {
                let _ = write_line(
                    &mut stream,
                    &json!({"ok": false, "error": "unknown operation"}),
                );
            }
        }
    }

    struct ZygoteSetup {
        cmd_rx: UnixStream,
        event_write: File,
        zygote_death_read: File,
        run: RunCallback,
        registry: Registry,
        prepare: PrepareHook,
        max_runs: usize,
        acceptor_pid: libc::pid_t,
    }

    /// Entry point for the single-threaded zygote child process. Never returns.
    fn run_zygote(setup: ZygoteSetup) -> ! {
        if arm_parent_death_signal(setup.acceptor_pid).is_err() {
            std::process::exit(0);
        }
        let wake = match ChildWake::install() {
            Ok(wake) => wake,
            Err(error) => fail(&format!("installing child-exit wake in zygote: {error}")),
        };
        let stop_signals = match StopSignals::install() {
            Ok(signals) => signals,
            Err(error) => fail(&format!("installing stop signals in zygote: {error}")),
        };
        let mut server = ZygoteServer {
            cmd_rx: setup.cmd_rx,
            event_write: setup.event_write,
            zygote_death_read: setup.zygote_death_read,
            run: setup.run,
            registry: setup.registry,
            children: Vec::with_capacity(setup.max_runs.min(64)),
            max_runs: setup.max_runs,
            last_reported_runs: 0,
            wake,
            prepare: setup.prepare,
        };
        loop {
            let (cmd_ready, parent_dead) = server.wait_for_activity();
            server.reap();
            server.sync_active_runs();
            if stop_requested() || parent_dead {
                break;
            }
            if cmd_ready && server.receive_one_command() == Flow::Stop {
                break;
            }
            server.reap();
            server.sync_active_runs();
        }
        server.shutdown();
        server.sync_active_runs();
        drop(stop_signals);
        drop(server);
        std::process::exit(0);
    }

    /// A forked run, the client connection that receives its events, and the sole write
    /// end of the parent-death pipe watched by that run.
    struct Child {
        pid: libc::pid_t,
        connection: UnixStream,
        parent_death_write: OwnedFd,
        kill_at: Option<Instant>,
    }

    enum Waited {
        Running,
        Exited(i32),
        Gone,
    }

    struct ZygoteServer {
        cmd_rx: UnixStream,
        event_write: File,
        zygote_death_read: File,
        run: RunCallback,
        registry: Registry,
        children: Vec<Child>,
        max_runs: usize,
        last_reported_runs: usize,
        wake: ChildWake,
        prepare: PrepareHook,
    }

    impl ZygoteServer {
        /// Wait for a forwarded run command, acceptor exit, child exit, client disconnect,
        /// or pending event-pipe writability. Returns `(cmd_ready, parent_dead)`.
        fn wait_for_activity(&mut self) -> (bool, bool) {
            let mut descriptors = Vec::with_capacity(self.children.len() + 4);
            descriptors.push(libc::pollfd {
                fd: self.cmd_rx.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            descriptors.push(libc::pollfd {
                fd: self.zygote_death_read.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            descriptors.push(libc::pollfd {
                fd: self.wake.read.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            if self.last_reported_runs != self.children.len() {
                descriptors.push(libc::pollfd {
                    fd: self.event_write.as_raw_fd(),
                    events: libc::POLLOUT,
                    revents: 0,
                });
            }
            // A client that hung up stays readable at end of file, so it is left out of the
            // wait; its run is being terminated.
            for child in self.children.iter().filter(|child| child.kill_at.is_none()) {
                descriptors.push(libc::pollfd {
                    fd: child.connection.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
            // SAFETY: descriptors is a valid array of pollfd for the whole call.
            unsafe {
                libc::poll(
                    descriptors.as_mut_ptr(),
                    descriptors.len() as libc::nfds_t,
                    POLL_MILLIS,
                );
            }
            let cmd_ready = descriptors[0].revents != 0;
            let parent_dead = if descriptors[1].revents != 0 {
                let mut byte = [0u8; 1];
                match (&self.zygote_death_read).read(&mut byte) {
                    Ok(0) => true,
                    Err(error) if error.kind() == ErrorKind::WouldBlock => false,
                    Err(_) => true,
                    Ok(_) => false,
                }
            } else {
                false
            };
            // Drain every pending wake. Reaping happens after this, so an exit that set a byte
            // before the drain is seen by the reap that follows it.
            let mut sink = [0u8; 64];
            while matches!((&self.wake.read).read(&mut sink), Ok(count) if count > 0) {}
            (cmd_ready, parent_dead)
        }

        /// Publish the current active-run count to the acceptor over the atomic event pipe.
        fn sync_active_runs(&mut self) {
            let current = self.children.len();
            if current == self.last_reported_runs {
                return;
            }
            let bytes = (current.min(u32::MAX as usize) as u32).to_le_bytes();
            if matches!((&self.event_write).write(&bytes), Ok(4)) {
                self.last_reported_runs = current;
            }
        }

        fn receive_one_command(&mut self) -> Flow {
            let (request, mut descriptors) = match receive_request_raw(&self.cmd_rx) {
                Ok((request, _, descriptors)) => (request, descriptors),
                Err(RecvError::Closed) => return Flow::Stop,
                Err(RecvError::Other(_)) => return Flow::Continue,
            };
            if descriptors.len() != 4 {
                return Flow::Continue;
            }
            let stdio = descriptors.split_off(1);
            let Some(client_fd) = descriptors.pop() else {
                return Flow::Continue;
            };
            let stream = UnixStream::from(client_fd);
            self.start_run(stream, &request, stdio);
            Flow::Continue
        }

        /// Fork a child for a run request. The child takes over the client's stdio and
        /// environment and never returns. The zygote closes its copies of the descriptors,
        /// keeps the connection, and reports the child's pid.
        fn start_run(
            &mut self,
            mut stream: UnixStream,
            request: &Value,
            descriptors: Vec<OwnedFd>,
        ) {
            let run = match RunRequest::from_json(request) {
                Ok(run) => run,
                Err(detail) => {
                    let _ = write_line(&mut stream, &json!({"ok": false, "error": detail}));
                    return;
                }
            };
            if descriptors.len() != 3 {
                let _ = write_line(
                    &mut stream,
                    &json!({"ok": false, "error": "a run needs exactly three descriptors"}),
                );
                return;
            }
            // Drain exited children before admission, including when a burst of accepts
            // prevents the outer event loop from reaching its next reap.
            self.reap();
            if self.children.len() >= self.max_runs {
                let _ = write_line(
                    &mut stream,
                    &json!({
                        "event": "fallback",
                        "reason": format!("daemon concurrency limit ({}) reached", self.max_runs),
                    }),
                );
                return;
            }
            let (death_read, death_write) = match create_parent_death_pipe() {
                Ok(pair) => pair,
                Err(error) => {
                    let _ = write_line(
                        &mut stream,
                        &json!({"ok": false, "error": format!("cannot create parent-death pipe: {error}")}),
                    );
                    return;
                }
            };
            // Warm manifest caches in the single-threaded zygote right before fork so every
            // forked child inherits parsed registries via copy-on-write without stalling the
            // acceptor thread.
            (self.prepare)(&run.argv);
            // The child closes these: the other clients' connections, sibling parent-death
            // write ends (so no sibling keeps another run's pipe open), the wake pipe, and
            // zygote IPC descriptors.
            let held: Vec<RawFd> = self
                .children
                .iter()
                .flat_map(|child| {
                    [
                        child.connection.as_raw_fd(),
                        child.parent_death_write.as_raw_fd(),
                    ]
                })
                .chain([
                    self.wake.read.as_raw_fd(),
                    self.wake.write.as_raw_fd(),
                    self.cmd_rx.as_raw_fd(),
                    self.event_write.as_raw_fd(),
                    self.zygote_death_read.as_raw_fd(),
                ])
                .collect();
            let setup = ChildSetup {
                held,
                descriptors,
                connection: stream,
                death_read,
                death_write,
                run: self.run,
                registry: self.registry.clone(),
                request: run,
                daemon_pid: std::process::id() as libc::pid_t,
            };
            trace_stage("daemon-fork-begin");
            // SAFETY: the zygote is strictly single-threaded and the child never returns from run_child.
            let pid = unsafe { libc::fork() };
            if pid < 0 {
                let mut connection = setup.connection;
                let _ = write_line(
                    &mut connection,
                    &json!({"ok": false, "error": io::Error::last_os_error().to_string()}),
                );
                return;
            }
            if pid == 0 {
                run_child(setup);
            }
            trace_stage("daemon-fork-end");
            // Parent (zygote): the descriptors and pipe read end belong to the child now, so
            // close the parent's copies while retaining the sole write end for this run.
            drop(setup.descriptors);
            drop(setup.death_read);
            debug_assert!(self.children.len() < self.max_runs);
            self.children.push(Child {
                pid,
                connection: setup.connection,
                parent_death_write: setup.death_write,
                kill_at: None,
            });
            self.sync_active_runs();
            if let Some(child) = self.children.last_mut() {
                let _ = write_line(
                    &mut child.connection,
                    &json!({"event": "started", "pid": pid}),
                );
            }
        }

        /// Collect finished runs and report their status. A run whose client has hung up
        /// is terminated, and killed if it does not end within the grace period.
        fn reap(&mut self) {
            let now = Instant::now();
            let mut index = 0;
            while index < self.children.len() {
                let child = &mut self.children[index];
                if child.kill_at.is_none() && client_hung_up(&child.connection) {
                    signal_child(child.pid, libc::SIGTERM);
                    child.kill_at = Some(now + KILL_GRACE);
                }
                if child.kill_at.is_some_and(|deadline| now >= deadline) {
                    signal_child(child.pid, libc::SIGKILL);
                }
                match wait_nohang(child.pid) {
                    Waited::Running => index += 1,
                    Waited::Exited(status) => {
                        let mut finished = self.children.swap_remove(index);
                        trace_stage("daemon-exit-reaped");
                        let _ = write_line(
                            &mut finished.connection,
                            &json!({"event": "exit", "status": status}),
                        );
                    }
                    Waited::Gone => {
                        self.children.swap_remove(index);
                    }
                }
            }
            let shrink_threshold = self.max_runs.saturating_mul(2).max(64);
            if self.children.capacity() > shrink_threshold
                && self.children.len().saturating_mul(4) <= self.children.capacity()
            {
                self.children.shrink_to(self.children.len().max(16));
            }
        }

        /// Stop every run and wait for them: terminate, then kill what remains.
        fn shutdown(&mut self) {
            for child in &self.children {
                signal_child(child.pid, libc::SIGTERM);
            }
            let deadline = Instant::now() + KILL_GRACE;
            while !self.children.is_empty() && Instant::now() < deadline {
                self.reap();
                self.sync_active_runs();
                thread::sleep(Duration::from_millis(20));
            }
            for child in self.children.drain(..) {
                signal_child(child.pid, libc::SIGKILL);
                let _ = wait_blocking(child.pid);
            }
            self.sync_active_runs();
        }
    }

    /// The resource limits a run inherits from its client. A run must have all of them.
    const LIMIT_NAMES: [&str; 6] = ["nofile", "nproc", "as", "cpu", "fsize", "core"];

    /// The `setrlimit` resource for one of `LIMIT_NAMES`.
    fn limit_resource(name: &str) -> Option<libc::c_int> {
        Some(match name {
            "nofile" => libc::RLIMIT_NOFILE as _,
            "nproc" => libc::RLIMIT_NPROC as _,
            "as" => libc::RLIMIT_AS as _,
            "cpu" => libc::RLIMIT_CPU as _,
            "fsize" => libc::RLIMIT_FSIZE as _,
            "core" => libc::RLIMIT_CORE as _,
            _ => return None,
        })
    }

    /// One client limit: its soft and hard values, as `getrlimit` reports them.
    struct Limit {
        name: &'static str,
        soft: u64,
        hard: u64,
    }

    /// The run request, after validation.
    struct RunRequest {
        argv: Vec<String>,
        cwd: String,
        env: Vec<(String, String)>,
        umask: u32,
        limits: Vec<Limit>,
        /// The client's execute version, binary hash, and optional executable metadata.
        /// Missing version/hash on older clients is treated as a different build.
        execute_version: Option<String>,
        binary_sha256: Option<String>,
        binary_metadata: Option<Value>,
    }

    impl RunRequest {
        fn from_json(request: &Value) -> std::result::Result<Self, String> {
            let argv = strings(&request["argv"]).ok_or("argv must be an array of strings")?;
            if argv.first().map(String::as_str) != Some("run") {
                return Err("only run requests are forwarded".to_owned());
            }
            if argv.iter().any(|argument| argument.contains('\0')) {
                return Err("arguments may not contain NUL".to_owned());
            }
            let cwd = request["cwd"]
                .as_str()
                .filter(|cwd| !cwd.contains('\0'))
                .ok_or("cwd must be a string without NUL")?
                .to_owned();
            let mut env = Vec::new();
            for pair in request["env"].as_array().ok_or("env must be an array")? {
                match (
                    pair.get(0).and_then(Value::as_str),
                    pair.get(1).and_then(Value::as_str),
                ) {
                    (Some(name), Some(value))
                        if !name.is_empty()
                            && !name.contains(['=', '\0'])
                            && !value.contains('\0') =>
                    {
                        env.push((name.to_owned(), value.to_owned()));
                    }
                    _ => return Err("env entries must be name and value strings".to_owned()),
                }
            }
            let umask = request["umask"]
                .as_u64()
                .and_then(|mask| u32::try_from(mask).ok())
                .filter(|mask| *mask <= 0o777)
                .ok_or("umask must be a number from 0 to 0777")?;
            let object = request["limits"]
                .as_object()
                .ok_or("limits must be an object")?;
            let mut limits = Vec::with_capacity(LIMIT_NAMES.len());
            for name in LIMIT_NAMES {
                let pair = object
                    .get(name)
                    .and_then(Value::as_array)
                    .filter(|pair| pair.len() == 2)
                    .ok_or("each limit must be a [soft, hard] pair")?;
                let (Some(soft), Some(hard)) = (pair[0].as_u64(), pair[1].as_u64()) else {
                    return Err(format!("the {name} limit must hold two numbers"));
                };
                limits.push(Limit { name, soft, hard });
            }
            Ok(Self {
                argv,
                cwd,
                env,
                umask,
                limits,
                execute_version: request["execute_version"].as_str().map(str::to_owned),
                binary_sha256: request["binary_sha256"].as_str().map(str::to_owned),
                binary_metadata: request
                    .get("binary_metadata")
                    .filter(|value| !value.is_null())
                    .cloned(),
            })
        }
    }

    /// Apply the client's umask and limits in the child. Any failure is returned as the
    /// reason to decline, because a run under different limits is not the same run.
    fn apply_inherited_settings(request: &RunRequest) -> std::result::Result<(), String> {
        // SAFETY: umask has no failure mode, and the child is single-threaded.
        unsafe {
            libc::umask(request.umask as _);
        }
        for limit in &request.limits {
            let resource = limit_resource(limit.name)
                .ok_or_else(|| format!("unknown limit {}", limit.name))?;
            let value = libc::rlimit {
                rlim_cur: limit.soft as _,
                rlim_max: limit.hard as _,
            };
            // SAFETY: setrlimit reads value, which lives for the call.
            if unsafe { libc::setrlimit(resource as _, &value) } != 0 {
                return Err(format!(
                    "cannot apply the client's {} limit: {}",
                    limit.name,
                    io::Error::last_os_error()
                ));
            }
        }
        Ok(())
    }

    fn strings(value: &Value) -> Option<Vec<String>> {
        value
            .as_array()?
            .iter()
            .map(|item| item.as_str().map(str::to_owned))
            .collect()
    }

    /// Everything the child needs, moved into it by the fork.
    struct ChildSetup {
        held: Vec<RawFd>,
        descriptors: Vec<OwnedFd>,
        connection: UnixStream,
        death_read: OwnedFd,
        death_write: OwnedFd,
        run: RunCallback,
        registry: Registry,
        request: RunRequest,
        daemon_pid: libc::pid_t,
    }

    /// Create a close-on-exec pipe tying a forked run to its daemon parent (#820).
    /// Only the daemon retains the write end; siblings close it after fork so EOF
    /// fires as soon as the daemon exits or is killed on every Unix platform.
    fn create_parent_death_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: pipe writes two new descriptors into fds.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: both descriptors were just returned by pipe and are uniquely owned here.
        let read = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        // SAFETY: both descriptors were just returned by pipe and are uniquely owned here.
        let write = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        crate::platform::unix_ffi::set_close_on_exec(read.as_raw_fd())?;
        crate::platform::unix_ffi::set_close_on_exec(write.as_raw_fd())?;
        Ok((read, write))
    }

    /// Tie a forked run to the daemon that forked it (#820). On Linux/Android this arms
    /// `PR_SET_PDEATHSIG(SIGTERM)` so the runner cancels and tears down its child process
    /// groups even if the daemon is killed abruptly. Because the daemon can die between
    /// `fork` and this call, the parent pid is checked afterwards on every Unix platform;
    /// the pipe-EOF watchdog started right before execution covers abrupt daemon death on
    /// non-Linux Unix (including macOS) and `SIGKILL` escalation everywhere.
    fn arm_parent_death_signal(daemon_pid: libc::pid_t) -> io::Result<()> {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            // SAFETY: prctl with PR_SET_PDEATHSIG takes a signal number and no pointers.
            if unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM as libc::c_ulong) } != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        // SAFETY: getppid has no preconditions and cannot fail.
        if unsafe { libc::getppid() } != daemon_pid {
            return Err(io::Error::from_raw_os_error(libc::ESRCH));
        }
        Ok(())
    }

    /// Watch `death_read` for EOF, which happens only when the daemon parent exits or is
    /// killed. On non-Linux Unix (where `PR_SET_PDEATHSIG` is unavailable), send `SIGTERM`
    /// immediately so the runner cancels and tears down its owned child process groups.
    /// On all Unix platforms, escalate to `SIGKILL` after `KILL_GRACE` if the runner is
    /// still alive.
    fn spawn_parent_death_watchdog(death_read: OwnedFd) -> io::Result<()> {
        let self_pid = std::process::id() as libc::pid_t;
        std::thread::Builder::new()
            .name("daemon-parent-watch".to_owned())
            .spawn(move || {
                let mut byte = 0u8;
                loop {
                    // SAFETY: byte is a valid one-byte buffer and death_read is uniquely owned.
                    let count = unsafe {
                        libc::read(death_read.as_raw_fd(), ptr::addr_of_mut!(byte).cast(), 1)
                    };
                    if count == 0 {
                        break;
                    }
                    if count < 0 && io::Error::last_os_error().kind() != ErrorKind::Interrupted {
                        break;
                    }
                }
                drop(death_read);
                // On Linux/Android, PR_SET_PDEATHSIG(SIGTERM) already delivered the polite
                // signal immediately; avoid sending a second SIGTERM that would force-abort
                // active cleanup scopes.
                #[cfg(not(any(target_os = "linux", target_os = "android")))]
                signal_child(self_pid, libc::SIGTERM);
                std::thread::sleep(KILL_GRACE);
                signal_child(self_pid, libc::SIGKILL);
            })?;
        Ok(())
    }

    /// The child of a fork. It becomes the run and exits with the run's status.
    fn run_child(setup: ChildSetup) -> ! {
        trace_stage("child-start");
        let ChildSetup {
            held,
            descriptors,
            connection: inherited,
            death_read,
            death_write,
            run,
            registry,
            request,
            daemon_pid,
        } = setup;
        if let Err(error) = arm_parent_death_signal(daemon_pid) {
            fail(&format!("cannot tie the run to its daemon: {error}"));
        }
        // Move every descriptor the child keeps above 2 first, so that dup2 onto 0, 1 and 2
        // cannot overwrite one of them.
        let connection = match duplicate_high(inherited.as_raw_fd()) {
            Ok(fd) => UnixStream::from(fd),
            Err(error) => fail(&format!("could not keep the client connection: {error}")),
        };
        drop(inherited);
        let parent_death_read = match duplicate_high(death_read.as_raw_fd()) {
            Ok(fd) => fd,
            Err(error) => fail(&format!("could not keep the daemon-death pipe: {error}")),
        };
        drop(death_read);
        // The child must not retain the write end, or it would prevent its own EOF.
        drop(death_write);
        let mut stdio = Vec::with_capacity(3);
        for descriptor in &descriptors {
            match duplicate_high(descriptor.as_raw_fd()) {
                Ok(fd) => stdio.push(fd),
                Err(error) => fail(&format!("could not take the client's stdio: {error}")),
            }
        }
        drop(descriptors);
        // SAFETY: these descriptors were inherited from the zygote and are unused by this child.
        unsafe {
            for fd in held {
                libc::close(fd);
            }
        }
        for (target, source) in stdio.iter().enumerate() {
            // SAFETY: dup2 replaces descriptor 0, 1 or 2 with a copy of one we own.
            if unsafe { libc::dup2(source.as_raw_fd(), target as RawFd) } < 0 {
                fail(&format!(
                    "could not take the client's stdio: {}",
                    io::Error::last_os_error()
                ));
            }
        }
        drop(stdio);
        reset_signals();
        if let Err(error) = std::env::set_current_dir(&request.cwd) {
            fail(&format!("cannot enter {}: {error}", request.cwd));
        }
        let names: Vec<OsString> = std::env::vars_os().map(|(name, _)| name).collect();
        for name in names {
            std::env::remove_var(name);
        }
        for (name, value) in &request.env {
            std::env::set_var(name, value);
        }
        let mut context = RunContext {
            connection,
            registry,
        };
        if let Err(reason) = apply_inherited_settings(&request) {
            // Declined before any output: the client runs the program under its own settings.
            context.decline(&reason);
            std::process::exit(0);
        }
        // Started after single-threaded fd, signal, cwd, env, and limit setup completes.
        if let Err(error) = spawn_parent_death_watchdog(parent_death_read) {
            #[cfg(not(any(target_os = "linux", target_os = "android")))]
            {
                context.decline(&format!("cannot watch daemon lifetime: {error}"));
                std::process::exit(0);
            }
            #[cfg(any(target_os = "linux", target_os = "android"))]
            {
                let _ = error;
            }
        }
        trace_stage("child-run-begin");
        let status = (run)(&request.argv, &mut context);
        trace_stage("child-run-end");
        let _ = io::stdout().flush();
        let _ = io::stderr().flush();
        std::process::exit(status)
    }

    /// Report a child-side failure on stderr and exit as a failed run.
    fn fail(message: &str) -> ! {
        let _ = writeln!(io::stderr(), "execute: {message}");
        std::process::exit(1)
    }

    /// Default dispositions for the signals a daemon may have changed, and an empty mask.
    fn reset_signals() {
        for signal in [
            libc::SIGINT,
            libc::SIGTERM,
            libc::SIGHUP,
            libc::SIGQUIT,
            libc::SIGCHLD,
        ] {
            // SAFETY: restoring SIG_DFL is always valid in a single-threaded child.
            unsafe {
                libc::signal(signal, libc::SIG_DFL);
            }
        }
        // SAFETY: the set is initialized by sigemptyset before use.
        unsafe {
            let mut set: libc::sigset_t = mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigprocmask(libc::SIG_SETMASK, &set, ptr::null_mut());
        }
    }

    /// A new descriptor, at least 3, that refers to the same file as `fd`.
    fn duplicate_high(fd: RawFd) -> io::Result<OwnedFd> {
        crate::platform::unix_ffi::duplicate_cloexec(fd, 3)
    }

    /// Whether the client has closed its end. Data it left unread is not a hangup.
    fn client_hung_up(connection: &UnixStream) -> bool {
        let mut byte = 0u8;
        // SAFETY: byte is a valid one-byte buffer; MSG_PEEK leaves queued data in place.
        let read = unsafe {
            libc::recv(
                connection.as_raw_fd(),
                ptr::addr_of_mut!(byte).cast(),
                1,
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        read == 0
    }

    fn signal_child(pid: libc::pid_t, signal: libc::c_int) {
        // SAFETY: kill is safe to call with any pid; a stale pid fails harmlessly.
        unsafe {
            libc::kill(pid, signal);
        }
    }

    fn wait_nohang(pid: libc::pid_t) -> Waited {
        let mut raw: libc::c_int = 0;
        // SAFETY: raw is a valid out-pointer for waitpid.
        let result = unsafe { libc::waitpid(pid, &mut raw, libc::WNOHANG) };
        if result == 0 {
            Waited::Running
        } else if result == pid {
            Waited::Exited(exit_status(raw))
        } else {
            Waited::Gone
        }
    }

    fn wait_blocking(pid: libc::pid_t) -> Option<i32> {
        let mut raw: libc::c_int = 0;
        loop {
            // SAFETY: raw is a valid out-pointer for waitpid.
            let result = unsafe { libc::waitpid(pid, &mut raw, 0) };
            if result == pid {
                return Some(exit_status(raw));
            }
            if result < 0 && io::Error::last_os_error().kind() == ErrorKind::Interrupted {
                continue;
            }
            return None;
        }
    }

    /// The shell convention for a wait status: the exit code, or 128 plus the signal.
    fn exit_status(raw: libc::c_int) -> i32 {
        let signal = raw & 0x7f;
        if signal == 0 {
            (raw >> 8) & 0xff
        } else {
            128 + signal
        }
    }

    enum RecvError {
        Closed,
        Other(String),
    }

    /// Receive one request line and any descriptors sent with it. The descriptors are
    /// owned from the moment they arrive, so an error here closes them.
    #[cfg_attr(not(test), allow(dead_code))]
    fn receive_request(stream: &UnixStream) -> std::result::Result<(Value, Vec<OwnedFd>), String> {
        receive_request_raw(stream)
            .map(|(request, _, descriptors)| (request, descriptors))
            .map_err(|error| match error {
                RecvError::Closed => "the connection closed before the request ended".to_owned(),
                RecvError::Other(detail) => detail,
            })
    }

    /// Receive one request line (preserving the raw framed JSON line including `\n`) and any
    /// descriptors sent with it. Distinguishes clean EOF (`RecvError::Closed`) from errors.
    fn receive_request_raw(
        stream: &UnixStream,
    ) -> std::result::Result<(Value, Vec<u8>, Vec<OwnedFd>), RecvError> {
        let deadline = Instant::now() + IO_TIMEOUT;
        let mut buffer = Vec::new();
        let mut descriptors = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(RecvError::Other("reading the request timed out".to_owned()));
            }
            let mut descriptor = libc::pollfd {
                fd: stream.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let timeout_ms = remaining
                .as_nanos()
                .div_ceil(1_000_000)
                .min(i32::MAX as u128) as libc::c_int;
            // SAFETY: descriptor points to one initialized pollfd and remains live for the call.
            let ready = unsafe { libc::poll(&mut descriptor, 1, timeout_ms) };
            if ready == 0 {
                return Err(RecvError::Other("reading the request timed out".to_owned()));
            }
            if ready < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == ErrorKind::Interrupted {
                    continue;
                }
                return Err(RecvError::Other(format!(
                    "waiting for the request failed: {error}"
                )));
            }
            let mut control = [0u64; CONTROL_WORDS];
            let mut iov = libc::iovec {
                iov_base: chunk.as_mut_ptr().cast(),
                iov_len: chunk.len(),
            };
            // SAFETY: msghdr is plain data, and all zero bytes are a valid starting value.
            let mut message: libc::msghdr = unsafe { mem::zeroed() };
            message.msg_iov = &mut iov as *mut libc::iovec;
            message.msg_iovlen = 1 as _;
            message.msg_control = control.as_mut_ptr().cast();
            message.msg_controllen = mem::size_of_val(&control) as _;
            // SAFETY: every pointer in message refers to a live local buffer for the call.
            let received = unsafe { libc::recvmsg(stream.as_raw_fd(), &mut message, 0) };
            if received < 0 {
                return Err(RecvError::Other(format!(
                    "reading the request failed: {}",
                    io::Error::last_os_error()
                )));
            }
            if received == 0 {
                if buffer.is_empty() {
                    return Err(RecvError::Closed);
                }
                return Err(RecvError::Other(
                    "the connection closed before the request ended".to_owned(),
                ));
            }
            collect_descriptors(&message, &mut descriptors);
            buffer.extend_from_slice(&chunk[..received as usize]);
            if buffer.contains(&b'\n') {
                break;
            }
            if buffer.len() > MAX_HEADER_BYTES {
                return Err(RecvError::Other("the request is too large".to_owned()));
            }
        }
        let end = buffer
            .iter()
            .position(|byte| *byte == b'\n')
            .unwrap_or(buffer.len());
        let request = serde_json::from_slice(&buffer[..end])
            .map_err(|_| RecvError::Other("the request is not JSON".to_owned()))?;
        buffer.truncate(end + 1);
        Ok((request, buffer, descriptors))
    }

    /// Take the descriptors from the first control message, which is the only kind a
    /// client sends with a request.
    fn collect_descriptors(message: &libc::msghdr, out: &mut Vec<OwnedFd>) {
        // SAFETY: CMSG_FIRSTHDR reads only `message` and returns null or a pointer into its control buffer.
        let header = unsafe { libc::CMSG_FIRSTHDR(message) };
        if header.is_null() {
            return;
        }
        // SAFETY: header points at a complete control message inside the buffer.
        let (level, kind, length): (libc::c_int, libc::c_int, usize) = unsafe {
            (
                (*header).cmsg_level,
                (*header).cmsg_type,
                (*header).cmsg_len as _,
            )
        };
        if level != libc::SOL_SOCKET || kind != libc::SCM_RIGHTS {
            return;
        }
        // SAFETY: CMSG_LEN(0) is arithmetic on its argument only.
        let header_length = unsafe { libc::CMSG_LEN(0) } as usize;
        let count = length.saturating_sub(header_length) / mem::size_of::<RawFd>();
        // SAFETY: the kernel placed `count` descriptors at the data offset of this header.
        let data = unsafe { libc::CMSG_DATA(header) } as *const RawFd;
        for index in 0..count {
            // SAFETY: index is within the descriptors the kernel delivered.
            let fd = unsafe { data.add(index).read_unaligned() };
            // SAFETY: each delivered descriptor is uniquely owned here and wrapped immediately so errors close it.
            out.push(unsafe { OwnedFd::from_raw_fd(fd) });
            // The descriptor was just received and is owned above; a failed flag change only
            // leaves it inheritable, as the call did before the wrapper.
            let _ = crate::platform::unix_ffi::set_close_on_exec(fd);
        }
    }

    /// Write a message and pass `descriptors` alongside its first bytes via `SCM_RIGHTS`.
    fn send_with_fds(stream: &UnixStream, bytes: &[u8], descriptors: &[RawFd]) -> io::Result<()> {
        if descriptors.is_empty() {
            let mut writer: &UnixStream = stream;
            return writer.write_all(bytes);
        }
        let payload_bytes = descriptors
            .len()
            .checked_mul(mem::size_of::<RawFd>())
            .ok_or_else(|| io::Error::other("control message too large"))?;
        let payload = libc::c_uint::try_from(payload_bytes)
            .map_err(|_| io::Error::other("control message too large"))?;
        // SAFETY: CMSG_SPACE and CMSG_LEN are arithmetic on their argument.
        let space = unsafe { libc::CMSG_SPACE(payload) } as usize;
        if space > mem::size_of::<[u64; CONTROL_WORDS]>() {
            return Err(io::Error::other("control message too large"));
        }
        let mut control = [0u64; CONTROL_WORDS];
        let mut iov = libc::iovec {
            iov_base: bytes.as_ptr().cast_mut().cast(),
            iov_len: bytes.len(),
        };
        // SAFETY: msghdr is plain data, and all zero bytes are a valid starting value.
        let mut message: libc::msghdr = unsafe { mem::zeroed() };
        message.msg_iov = &mut iov as *mut libc::iovec;
        message.msg_iovlen = 1 as _;
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = space as _;
        // SAFETY: the control buffer holds `space` bytes: one header and `descriptors.len()` fds.
        unsafe {
            let header = libc::CMSG_FIRSTHDR(&message);
            if header.is_null() {
                return Err(io::Error::other("no control header"));
            }
            (*header).cmsg_level = libc::SOL_SOCKET;
            (*header).cmsg_type = libc::SCM_RIGHTS;
            (*header).cmsg_len = libc::CMSG_LEN(payload) as _;
            let data = libc::CMSG_DATA(header) as *mut RawFd;
            for (index, fd) in descriptors.iter().enumerate() {
                data.add(index).write_unaligned(*fd);
            }
        }
        // SAFETY: message and the buffers it names are live for the call.
        let sent = unsafe { libc::sendmsg(stream.as_raw_fd(), &message, 0) };
        if sent < 0 {
            return Err(io::Error::last_os_error());
        }
        let sent = sent as usize;
        if sent < bytes.len() {
            // The descriptors went with the first bytes; the rest is plain data.
            let mut writer: &UnixStream = stream;
            writer.write_all(&bytes[sent..])?;
        }
        Ok(())
    }

    /// Write a request and send this process's stdin, stdout and stderr with it.
    fn send_with_stdio(stream: &UnixStream, bytes: &[u8]) -> io::Result<()> {
        let descriptors: [RawFd; 3] =
            [libc::STDIN_FILENO, libc::STDOUT_FILENO, libc::STDERR_FILENO];
        send_with_fds(stream, bytes, &descriptors)
    }

    /// The environment to send, without the daemon selector and context acceptance. A
    /// variable that is not UTF-8 cannot be sent, so the run stays here.
    fn environment_for_daemon() -> std::result::Result<Vec<(String, String)>, String> {
        let mut pairs = Vec::new();
        for (name, value) in std::env::vars_os() {
            if matches!(
                name.to_str(),
                Some("EXECUTE_DAEMON" | "EXECUTE_DAEMON_ACCEPT_CONTEXT")
            ) {
                continue;
            }
            match (name.into_string(), value.into_string()) {
                (Ok(name), Ok(value)) => pairs.push((name, value)),
                _ => return Err("the environment is not valid UTF-8; running here".to_owned()),
            }
        }
        Ok(pairs)
    }

    /// The signals a client forwards to its run.
    struct Forwarded {
        signal: libc::c_int,
        flag: Arc<AtomicBool>,
        id: signal_hook::SigId,
    }

    fn register_forwarded_signals() -> io::Result<Vec<Forwarded>> {
        let mut forwarded: Vec<Forwarded> = Vec::new();
        for signal in [
            signal_hook::consts::SIGINT,
            signal_hook::consts::SIGTERM,
            signal_hook::consts::SIGHUP,
        ] {
            let flag = Arc::new(AtomicBool::new(false));
            match signal_hook::flag::register(signal, Arc::clone(&flag)) {
                Ok(id) => forwarded.push(Forwarded { signal, flag, id }),
                Err(error) => {
                    unregister_forwarded(&forwarded);
                    return Err(error);
                }
            }
        }
        Ok(forwarded)
    }

    fn unregister_forwarded(forwarded: &[Forwarded]) {
        for item in forwarded {
            let _ = signal_hook::low_level::unregister(item.id);
        }
    }

    /// This process's umask. Reading it sets a temporary mask and restores the old one, which
    /// is safe because the client is single-threaded here.
    fn client_umask() -> u32 {
        // SAFETY: umask has no failure mode; the client is single-threaded.
        unsafe {
            let previous = libc::umask(0);
            libc::umask(previous);
            previous as _
        }
    }

    /// This process's soft and hard limits for each of `LIMIT_NAMES`.
    fn client_limits() -> std::result::Result<serde_json::Map<String, Value>, String> {
        let mut limits = serde_json::Map::new();
        for name in LIMIT_NAMES {
            let resource = limit_resource(name).ok_or_else(|| format!("unknown limit {name}"))?;
            let mut value = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            // SAFETY: getrlimit writes into value, which lives for the call.
            if unsafe { libc::getrlimit(resource as _, &mut value) } != 0 {
                return Err(format!(
                    "could not read the {name} limit ({}); running here",
                    io::Error::last_os_error()
                ));
            }
            limits.insert(name.to_owned(), json!([value.rlim_cur, value.rlim_max]));
        }
        Ok(limits)
    }

    /// Send a `run` request and relay the daemon's events until the run ends.
    pub(super) fn forward(arguments: &[String], socket: &Path) -> Forwarding {
        trace_stage("client-begin");
        let environment = match environment_for_daemon() {
            Ok(environment) => environment,
            Err(note) => return Forwarding::Cold { note: Some(note) },
        };
        let cwd = match std::env::current_dir()
            .ok()
            .and_then(|dir| dir.into_os_string().into_string().ok())
        {
            Some(cwd) => cwd,
            None => {
                return Forwarding::Cold {
                    note: Some("the working directory is not valid UTF-8; running here".to_owned()),
                }
            }
        };
        let umask = client_umask();
        let limits = match client_limits() {
            Ok(limits) => limits,
            Err(note) => return Forwarding::Cold { note: Some(note) },
        };
        let mut stream = match connect_trusted(socket) {
            Ok(stream) => stream,
            Err(DaemonError::NotRunning { .. }) => return Forwarding::Cold { note: None },
            Err(error) => {
                return Forwarding::Cold {
                    note: Some(format!("{error}; running here")),
                }
            }
        };
        trace_stage("client-connected");
        let forwarded = match register_forwarded_signals() {
            Ok(forwarded) => forwarded,
            Err(error) => {
                return Forwarding::Cold {
                    note: Some(format!("could not forward signals ({error}); running here")),
                }
            }
        };
        if stream
            .set_read_timeout(Some(Duration::from_millis(50)))
            .is_err()
        {
            unregister_forwarded(&forwarded);
            return Forwarding::Cold {
                note: Some("could not set up the daemon connection; running here".to_owned()),
            };
        }
        let identity = binary_identity();
        let header = json!({
            "protocol": PROTOCOL,
            "op": "run",
            "accept_daemon_context": true,
            "execute_version": EXECUTE_VERSION,
            "binary_sha256": identity.sha256,
            "binary_metadata": identity.metadata.as_ref().map(BinaryMetadata::to_json),
            "argv": arguments,
            "cwd": cwd,
            "env": environment,
            "umask": umask,
            "limits": limits,
        });
        let mut line = header.to_string().into_bytes();
        line.push(b'\n');
        if let Err(error) = send_with_stdio(&stream, &line) {
            unregister_forwarded(&forwarded);
            return Forwarding::Cold {
                note: Some(format!(
                    "could not send the run to the daemon ({error}); running here"
                )),
            };
        }
        trace_stage("client-sent");
        let outcome = relay(&mut stream, &forwarded);
        unregister_forwarded(&forwarded);
        trace_stage("client-done");
        outcome
    }

    enum Event {
        Started(libc::pid_t),
        Declined(String),
        Exited(i32),
    }

    fn parse_event(line: &[u8]) -> Option<Event> {
        let value: Value = serde_json::from_slice(line).ok()?;
        match value["event"].as_str()? {
            "started" => Some(Event::Started(
                libc::pid_t::try_from(value["pid"].as_i64()?).ok()?,
            )),
            "fallback" => Some(Event::Declined(
                value["reason"].as_str().unwrap_or("unspecified").to_owned(),
            )),
            "exit" => Some(Event::Exited(
                i32::try_from(value["status"].as_i64()?).ok()?,
            )),
            _ => None,
        }
    }

    fn take_line(pending: &mut Vec<u8>) -> Option<Vec<u8>> {
        let end = pending.iter().position(|byte| *byte == b'\n')?;
        let mut line: Vec<u8> = pending.drain(..=end).collect();
        line.pop();
        Some(line)
    }

    /// Read events until the run ends. Signals are forwarded to the child's pid once the
    /// daemon has reported it.
    fn relay(stream: &mut UnixStream, forwarded: &[Forwarded]) -> Forwarding {
        let mut child: Option<libc::pid_t> = None;
        let mut pending = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            if let Some(pid) = child {
                for item in forwarded {
                    if item.flag.swap(false, Ordering::SeqCst) {
                        signal_child(pid, item.signal);
                    }
                }
            }
            match stream.read(&mut chunk) {
                Ok(0) => return ended_early(child),
                Ok(count) => pending.extend_from_slice(&chunk[..count]),
                Err(error)
                    if matches!(
                        error.kind(),
                        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                    ) => {}
                Err(_) => return ended_early(child),
            }
            while let Some(line) = take_line(&mut pending) {
                match parse_event(&line) {
                    Some(Event::Started(pid)) => {
                        trace_stage("client-started");
                        child = Some(pid);
                    }
                    Some(Event::Declined(reason)) => {
                        return Forwarding::Cold {
                            note: Some(format!(
                                "the daemon will not run this program ({reason}); running it here"
                            )),
                        }
                    }
                    Some(Event::Exited(status)) => {
                        trace_stage("client-exit-received");
                        return Forwarding::Ran(status);
                    }
                    None => {}
                }
            }
        }
    }

    /// The connection ended. Before the run started the program can still run here; after
    /// it started, running it again could repeat its effects, so the run is reported failed.
    fn ended_early(child: Option<libc::pid_t>) -> Forwarding {
        match child {
            None => Forwarding::Cold {
                note: Some(
                    "the daemon closed the connection before it started the run; running here"
                        .to_owned(),
                ),
            },
            Some(_) => {
                let _ = writeln!(
                    io::stderr(),
                    "execute: the daemon connection ended before the run finished"
                );
                Forwarding::Ran(1)
            }
        }
    }

    #[cfg(test)]
    mod parent_death_pipe_tests {
        use super::create_parent_death_pipe;
        use std::os::fd::AsRawFd;

        #[test]
        fn parent_death_pipe_sets_cloexec_and_reports_eof() {
            let (read, write) = create_parent_death_pipe().unwrap();
            for fd in [read.as_raw_fd(), write.as_raw_fd()] {
                // SAFETY: F_GETFD reads only this descriptor's flags.
                let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
                assert!(flags >= 0);
                assert_ne!(flags & libc::FD_CLOEXEC, 0, "pipe fd must be close-on-exec");
            }
            drop(write);
            let mut byte = 0u8;
            let count = {
                // SAFETY: byte is a valid one-byte buffer and read is uniquely owned here.
                unsafe { libc::read(read.as_raw_fd(), std::ptr::addr_of_mut!(byte).cast(), 1) }
            };
            assert_eq!(count, 0, "closing the write end must yield EOF");
        }
    }

    #[cfg(all(test, any(target_os = "linux", target_os = "android")))]
    mod parent_death_tests {
        use super::arm_parent_death_signal;
        use std::io;
        use std::process::Command;
        use std::time::{Duration, Instant};

        /// Whether `pid` is still running. A zombie that has not been reaped counts as gone.
        fn alive(pid: libc::pid_t) -> bool {
            std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
                stat.rsplit(')')
                    .next()
                    .is_some_and(|rest| !rest.trim_start().starts_with('Z'))
            })
        }

        /// Stand-in for the daemon: forks a run that arms the parent-death signal and reports
        /// its pid through `write_fd`, then the daemon exits at once without waiting for it.
        /// Only raw system calls run after fork, because the test process has other threads.
        fn spawn_daemon_with_run(write_fd: libc::c_int, read_fd: libc::c_int) -> libc::pid_t {
            // SAFETY: fork; the child uses only async-signal-safe calls before _exit.
            let daemon = unsafe { libc::fork() };
            assert!(daemon >= 0, "fork failed");
            if daemon == 0 {
                // SAFETY: getpid has no preconditions.
                let daemon_pid = unsafe { libc::getpid() };
                // SAFETY: fork; the run child below uses only raw calls before pause.
                let run = unsafe { libc::fork() };
                if run == 0 {
                    // SAFETY: closing and writing the test's own descriptors.
                    unsafe { libc::close(read_fd) };
                    if arm_parent_death_signal(daemon_pid).is_err() {
                        // SAFETY: _exit ends the child without running test harness code.
                        unsafe { libc::_exit(2) };
                    }
                    // SAFETY: getpid has no preconditions.
                    let pid = unsafe { libc::getpid() };
                    // SAFETY: write reads pid, which lives for the call.
                    unsafe {
                        libc::write(
                            write_fd,
                            (&pid as *const libc::pid_t).cast(),
                            std::mem::size_of::<libc::pid_t>(),
                        );
                        libc::pause();
                        libc::_exit(0);
                    }
                }
                // SAFETY: _exit ends the stand-in daemon at once, as an abrupt death would.
                unsafe { libc::_exit(0) };
            }
            daemon
        }

        #[test]
        fn a_run_is_killed_when_its_daemon_dies_and_bystanders_are_not() {
            let mut fds = [0 as libc::c_int; 2];
            // SAFETY: pipe writes two descriptors into fds.
            assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
            let (read_fd, write_fd) = (fds[0], fds[1]);
            let mut bystander = Command::new("sleep").arg("60").spawn().unwrap();
            let daemon = spawn_daemon_with_run(write_fd, read_fd);
            // SAFETY: the test keeps only the read end; the run holds the write end.
            unsafe { libc::close(write_fd) };

            let mut bytes = [0u8; std::mem::size_of::<libc::pid_t>()];
            let mut filled = 0;
            while filled < bytes.len() {
                // SAFETY: the read targets the unfilled tail of bytes, which lives for the call.
                let count = unsafe {
                    libc::read(
                        read_fd,
                        bytes[filled..].as_mut_ptr().cast(),
                        bytes.len() - filled,
                    )
                };
                assert!(
                    count > 0,
                    "the run never reported its pid: {}",
                    io::Error::last_os_error()
                );
                filled += count as usize;
            }
            // SAFETY: the test is done with the read end.
            unsafe { libc::close(read_fd) };
            let run_pid = libc::pid_t::from_ne_bytes(bytes);
            let mut status = 0;
            // SAFETY: reaps the stand-in daemon, which has exited.
            unsafe { libc::waitpid(daemon, &mut status, 0) };

            let started = Instant::now();
            while alive(run_pid) && started.elapsed() < Duration::from_secs(10) {
                std::thread::sleep(Duration::from_millis(10));
            }
            let run_dead = !alive(run_pid);
            if !run_dead {
                // SAFETY: cleanup of the test's own child on failure, so it does not linger.
                unsafe { libc::kill(run_pid, libc::SIGKILL) };
            }
            let bystander_alive = bystander.try_wait().unwrap().is_none();
            let _ = bystander.kill();
            let _ = bystander.wait();
            assert!(run_dead, "the run outlived its daemon");
            assert!(bystander_alive, "an unrelated process was signaled");
        }
    }

    #[cfg(test)]
    mod request_deadline_tests {
        use super::receive_request;
        use std::io::Write;
        use std::os::unix::net::UnixStream;
        use std::thread;
        use std::time::{Duration, Instant};

        #[test]
        fn trickling_request_hits_one_total_deadline() {
            let (server, mut client) = UnixStream::pair().unwrap();
            let writer = thread::spawn(move || {
                for _ in 0..6 {
                    thread::sleep(Duration::from_millis(500));
                    let _ = client.write_all(b" ");
                }
            });
            let started = Instant::now();
            assert!(receive_request(&server).is_err());
            assert!(started.elapsed() < Duration::from_millis(2_500));
            writer.join().unwrap();
        }
    }

    #[cfg(test)]
    mod run_request_identity_tests {
        use super::RunRequest;
        use serde_json::json;

        fn request(identity: serde_json::Value) -> serde_json::Value {
            let mut value = json!({
                "argv": ["run", "workflow.program"],
                "cwd": "/tmp",
                "env": [],
                "umask": 0o022,
                "limits": {
                    "nofile": [1, 2], "nproc": [1, 2], "as": [1, 2],
                    "cpu": [1, 2], "fsize": [1, 2], "core": [1, 2],
                },
            });
            value
                .as_object_mut()
                .unwrap()
                .extend(identity.as_object().unwrap().clone());
            value
        }

        #[test]
        fn run_requests_carry_client_identity_when_sent() {
            let parsed = RunRequest::from_json(&request(
                json!({"execute_version": "9.9", "binary_sha256": "abc"}),
            ))
            .unwrap();
            assert_eq!(parsed.execute_version.as_deref(), Some("9.9"));
            assert_eq!(parsed.binary_sha256.as_deref(), Some("abc"));
        }

        #[test]
        fn run_requests_without_identity_parse_as_missing() {
            let parsed = RunRequest::from_json(&request(json!({}))).unwrap();
            assert_eq!(parsed.execute_version, None);
            assert_eq!(parsed.binary_sha256, None);
        }
    }

    #[cfg(test)]
    mod socket_ownership_tests {
        use super::{ensure_socket_recoverable, SocketGuard, SocketOwnership};
        use std::io::Read;
        use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
        use std::os::unix::net::{UnixListener, UnixStream};
        use std::sync::mpsc;
        use std::thread;
        use std::time::Duration;

        #[test]
        fn a_second_owner_waits_until_the_first_releases_its_lock() {
            let directory = tempfile::tempdir().unwrap();
            let socket = directory.path().join("daemon.sock");
            let first = SocketOwnership::acquire(&socket).unwrap();
            let second_socket = socket.clone();
            let (started, wait_started) = mpsc::channel();
            let (acquired, wait_acquired) = mpsc::channel();
            let second = thread::spawn(move || {
                started.send(()).unwrap();
                let _owner = SocketOwnership::acquire(&second_socket).unwrap();
                acquired.send(()).unwrap();
            });

            wait_started.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(
                wait_acquired
                    .recv_timeout(Duration::from_millis(100))
                    .is_err(),
                "a replacement owner acquired the lock while shutdown still held it"
            );
            drop(first);
            wait_acquired.recv_timeout(Duration::from_secs(2)).unwrap();
            second.join().unwrap();
        }

        #[test]
        fn an_exiting_guard_does_not_unlink_a_replacement_socket_inode() {
            let directory = tempfile::tempdir().unwrap();
            let socket = directory.path().join("daemon.sock");
            let old_listener = UnixListener::bind(&socket).unwrap();
            let old_guard = SocketGuard::new(socket.clone()).unwrap();

            // Unix permits rebinding a pathname after unlink even while the old listener is
            // still open. This is the exact pathname-reuse sequence from the restart race.
            std::fs::remove_file(&socket).unwrap();
            let replacement = UnixListener::bind(&socket).unwrap();
            let replacement_metadata = std::fs::symlink_metadata(&socket).unwrap();
            drop(old_guard);

            let current = std::fs::symlink_metadata(&socket).unwrap();
            assert_eq!(
                (replacement_metadata.dev(), replacement_metadata.ino()),
                (current.dev(), current.ino()),
                "old daemon cleanup removed the replacement's endpoint"
            );
            UnixStream::connect(&socket).expect("replacement endpoint stays reachable");
            drop((old_listener, replacement));
        }

        #[test]
        fn an_unresponsive_listener_is_not_reclaimed_as_a_stale_socket() {
            let directory = tempfile::tempdir().unwrap();
            std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))
                .unwrap();
            let socket = directory.path().join("daemon.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            let legacy = thread::spawn(move || {
                let (mut connection, _) = listener.accept().unwrap();
                let mut request = [0; 256];
                let _ = connection.read(&mut request);
                // An older or shutting-down daemon can accept without answering its probe.
            });

            let result = ensure_socket_recoverable(&socket);
            assert!(
                result.is_err(),
                "an unresponsive listener must be preserved"
            );
            assert!(
                std::fs::symlink_metadata(&socket)
                    .unwrap()
                    .file_type()
                    .is_socket(),
                "the live listener's socket path was removed"
            );
            legacy.join().unwrap();
        }

        #[test]
        fn a_missing_socket_is_recoverable_but_an_existing_untrusted_path_is_not() {
            let directory = tempfile::tempdir().unwrap();
            std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))
                .unwrap();
            let socket = directory.path().join("daemon.sock");
            ensure_socket_recoverable(&socket).expect("an absent socket is a fresh start");

            std::fs::write(&socket, b"foreign sentinel").unwrap();
            assert!(ensure_socket_recoverable(&socket).is_err());
            assert_eq!(std::fs::read(&socket).unwrap(), b"foreign sentinel");
        }
    }
}

#[cfg(not(unix))]
mod imp {
    use super::{not_running, Forwarding, Path, PrepareHook, Registry, Result, RunCallback, Value};
    use anyhow::bail;

    pub(super) fn euid() -> u32 {
        0
    }

    pub(super) fn status(socket: &Path) -> Value {
        not_running(socket, None)
    }

    pub(super) fn stop(_socket: &Path) -> Result<()> {
        bail!("the daemon needs Unix sockets; this build has none")
    }

    pub(super) fn serve(
        _socket: &Path,
        _run: RunCallback,
        _registry: Registry,
        _prepare: PrepareHook,
    ) -> Result<()> {
        bail!("the daemon needs Unix sockets; this build has none")
    }

    pub(super) fn forward(_arguments: &[String], _socket: &Path) -> Forwarding {
        Forwarding::Cold { note: None }
    }
}

#[cfg(test)]
mod identity_tests {
    use super::{binary_sha256, identity_mismatch, with_identity, BinaryMetadata, EXECUTE_VERSION};
    use serde_json::json;

    fn sample_metadata() -> BinaryMetadata {
        BinaryMetadata {
            size: 1234,
            modified_unix_ms: Some(1_700_000_000_000),
            #[cfg(unix)]
            dev: 10,
            #[cfg(unix)]
            ino: 20,
        }
    }

    #[test]
    fn a_matching_client_is_served_and_any_difference_is_declined() {
        let own = Some("a".repeat(64));
        let own_meta = sample_metadata();
        let meta_json = own_meta.to_json();
        assert_eq!(
            identity_mismatch(
                Some("1.0"),
                own.as_deref(),
                Some(&meta_json),
                "1.0",
                own.as_deref(),
                Some(&own_meta),
            ),
            None
        );
        // Raw requests without binary_metadata remain compatible when version and hash match.
        assert_eq!(
            identity_mismatch(
                Some("1.0"),
                own.as_deref(),
                None,
                "1.0",
                own.as_deref(),
                Some(&own_meta),
            ),
            None
        );
        for (version, hash, own_hash) in [
            (Some("2.0"), own.as_deref(), own.as_deref()),
            (Some("1.0"), Some("b"), own.as_deref()),
            (None, own.as_deref(), own.as_deref()),
            (Some("1.0"), None, own.as_deref()),
            (Some("1.0"), own.as_deref(), None),
        ] {
            let reason = identity_mismatch(version, hash, None, "1.0", own_hash, Some(&own_meta))
                .expect("a different or missing identity must be declined");
            assert!(reason.contains("restart the daemon"), "{reason}");
        }
    }

    #[test]
    fn executable_metadata_mismatch_is_declined() {
        let own = Some("a".repeat(64));
        let own_meta = sample_metadata();
        let mut wrong_size = own_meta.clone();
        wrong_size.size += 1;
        let mut wrong_mtime = own_meta.clone();
        wrong_mtime.modified_unix_ms = Some(1_700_000_000_001);
        #[cfg(unix)]
        let wrong_ino = {
            let mut m = own_meta.clone();
            m.ino += 1;
            m
        };
        let mut cases = vec![
            wrong_size.to_json(),
            wrong_mtime.to_json(),
            json!({"size": "bad"}),
        ];
        #[cfg(unix)]
        cases.push(wrong_ino.to_json());
        for client_meta in cases {
            let reason = identity_mismatch(
                Some("1.0"),
                own.as_deref(),
                Some(&client_meta),
                "1.0",
                own.as_deref(),
                Some(&own_meta),
            )
            .expect("mismatched or malformed executable metadata must be declined");
            assert!(reason.contains("restart the daemon"), "{reason}");
        }
    }

    #[test]
    fn binary_hash_is_a_stable_sha256_hex_digest() {
        let hash = binary_sha256().expect("the running test binary is readable");
        assert_eq!(hash.len(), 64);
        assert!(hash.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_eq!(binary_sha256().as_deref(), Some(hash.as_str()));
    }

    #[test]
    fn ping_and_status_replies_carry_the_daemon_identity() {
        let reply = with_identity(json!({"ok": true}), 1_700_000_000_000);
        assert_eq!(reply["execute_version"], EXECUTE_VERSION);
        assert_eq!(reply["execute_version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(reply["started_unix_ms"], 1_700_000_000_000_u64);
        let hash = reply["binary_sha256"].as_str().expect("hash reported");
        assert_eq!(hash.len(), 64);
        assert!(reply["binary_metadata"]["size"].as_u64().unwrap() > 0);
        assert_eq!(reply["binary_replaced"], false);
    }
}
