use super::{invalid, optional_u64, required_string, AppletError, ExecutionContext};
use serde_json::{Map, Value};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_WAIT_MS: u64 = 86_400_000;
pub(super) fn run(
    operation: &str,
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    match operation {
        "time.sleep" => sleep(args, context),
        "wait.until" => wait(args, cwd, context),
        _ => Err(invalid("unsupported wait operation")),
    }
}
/// Reads an optional absolute `deadline_ms` argument (epoch milliseconds) and
/// returns the milliseconds left until it on the applet clock. A deadline that
/// has already passed yields zero, so a repeated wait after a resume ends at the
/// original time instead of starting its full duration again.
fn remaining_to_deadline(
    args: &Map<String, Value>,
    now_ms: impl FnOnce() -> Result<i64, AppletError>,
) -> Result<Option<u64>, AppletError> {
    let Some(value) = args.get("deadline_ms") else {
        return Ok(None);
    };
    let deadline_ms = value.as_i64().ok_or_else(|| {
        invalid("args.deadline_ms must be an integer epoch millisecond timestamp")
    })?;
    Ok(Some(remaining_until(deadline_ms, now_ms()?)))
}

/// The delay `time.sleep` waits for, read from `now_ms` when an absolute deadline is given.
fn sleep_delay_ms(
    args: &Map<String, Value>,
    now_ms: impl FnOnce() -> Result<i64, AppletError>,
) -> Result<u64, AppletError> {
    match remaining_to_deadline(args, now_ms)? {
        Some(remaining) => {
            if args.contains_key("milliseconds") || args.contains_key("seconds") {
                return Err(invalid(
                    "provide either deadline_ms or a milliseconds/seconds delay, not both",
                ));
            }
            Ok(remaining)
        }
        None => duration_ms(args),
    }
}

/// The timeout `wait.until` waits for, read from `now_ms` when an absolute deadline is given.
fn wait_timeout_ms(
    args: &Map<String, Value>,
    now_ms: impl FnOnce() -> Result<i64, AppletError>,
) -> Result<u64, AppletError> {
    match remaining_to_deadline(args, now_ms)? {
        Some(remaining) => {
            if args.contains_key("timeout_ms") {
                return Err(invalid(
                    "provide either deadline_ms or timeout_ms, not both",
                ));
            }
            Ok(remaining)
        }
        None => args
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid("args.timeout_ms must be an integer")),
    }
}

/// Milliseconds from `now_ms` until `deadline_ms`, or zero when it has passed.
fn remaining_until(deadline_ms: i64, now_ms: i64) -> u64 {
    u64::try_from(deadline_ms.saturating_sub(now_ms)).unwrap_or(0)
}

/// Current epoch milliseconds from the same clock that `time.now` reads.
fn wall_clock_ms() -> Result<i64, AppletError> {
    let (secs, nanos) = super::time::now(&Map::new())?;
    secs.checked_mul(1_000)
        .and_then(|ms| ms.checked_add(i64::from(nanos / 1_000_000)))
        .ok_or_else(|| invalid("clock is outside supported range"))
}

/// The relative delay from `milliseconds` or `seconds`, in milliseconds.
fn duration_ms(args: &Map<String, Value>) -> Result<u64, AppletError> {
    // Validate supplied JSON types without changing the existing precedence or
    // the fallback from a negative milliseconds value to valid seconds.
    if args
        .get("milliseconds")
        .is_some_and(|value| !value.is_i64() && !value.is_u64())
    {
        return Err(invalid("args.milliseconds must be an integer"));
    }
    if args.get("seconds").is_some_and(|value| !value.is_number()) {
        return Err(invalid("args.seconds must be a number"));
    }
    args.get("milliseconds")
        .and_then(Value::as_u64)
        .or_else(|| {
            args.get("seconds").and_then(Value::as_f64).and_then(|s| {
                if s.is_finite() && s >= 0.0 && (s * 1000.0) <= MAX_WAIT_MS as f64 {
                    Some((s * 1000.0).ceil() as u64)
                } else {
                    None
                }
            })
        })
        .ok_or_else(|| invalid("provide a bounded non-negative milliseconds or seconds value"))
}

fn sleep(args: &Map<String, Value>, context: &ExecutionContext<'_>) -> Result<Value, AppletError> {
    let ms = sleep_delay_ms(args, wall_clock_ms)?;
    if ms > MAX_WAIT_MS {
        return Err(invalid("sleep exceeds the 24-hour bound"));
    }
    let deadline = Instant::now() + Duration::from_millis(ms);
    loop {
        context.checkpoint()?;
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        thread::sleep(
            deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(10)),
        );
    }
    Ok(Value::Bool(true))
}
fn wait(
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let timeout = wait_timeout_ms(args, wall_clock_ms)?;
    let interval = optional_u64(args, "interval_ms", 50)?;
    if timeout > MAX_WAIT_MS || interval == 0 || interval > 10_000 {
        return Err(invalid(
            "timeout_ms must be at most 24 hours and interval_ms must be 1..10000",
        ));
    }
    let kind = required_string(args, "probe")?;
    let probe_state = prepare_probe(kind, args, cwd)?;
    let started = Instant::now();
    let deadline = started + Duration::from_millis(timeout);
    let mut next_probe = started;
    loop {
        context.checkpoint()?;
        let now = Instant::now();
        if now >= next_probe {
            let remaining = deadline.saturating_duration_since(now);
            if poll_probe(&probe_state, remaining.min(Duration::from_millis(40)))? {
                return Ok(
                    serde_json::json!({"ready":true,"waited_ms":started.elapsed().as_millis()}),
                );
            }
            next_probe = now + Duration::from_millis(interval);
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(
                serde_json::json!({"ready":false,"waited_ms":started.elapsed().as_millis()}),
            );
        }
        thread::sleep(
            deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(10)),
        );
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileSignature {
    exists: bool,
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

enum ProbeState {
    FileExists {
        path: PathBuf,
    },
    FileReadable {
        path: PathBuf,
    },
    FileChanged {
        path: PathBuf,
        since_mtime_ms: Option<i64>,
        baseline: Option<FileSignature>,
    },
    TcpPortOpen {
        addr: SocketAddr,
    },
    #[cfg(unix)]
    SocketExists {
        path: PathBuf,
    },
    ProcessExited {
        pid: u32,
    },
}

fn prepare_probe(
    kind: &str,
    args: &Map<String, Value>,
    cwd: &Path,
) -> Result<ProbeState, AppletError> {
    match kind {
        "file_exists" => Ok(ProbeState::FileExists {
            path: cwd.join(required_string(args, "path")?),
        }),
        "file_readable" => Ok(ProbeState::FileReadable {
            path: cwd.join(required_string(args, "path")?),
        }),
        "file_changed" => {
            let path = cwd.join(required_string(args, "path")?);
            let since_mtime_ms = optional_i64(args, "since_mtime_ms")?;
            let baseline = if since_mtime_ms.is_none() {
                Some(file_signature(&path))
            } else {
                None
            };
            Ok(ProbeState::FileChanged {
                path,
                since_mtime_ms,
                baseline,
            })
        }
        "tcp_port_open" => {
            let host = required_string(args, "host")?;
            let port = args
                .get("port")
                .and_then(Value::as_u64)
                .filter(|p| *p <= 65535)
                .ok_or_else(|| invalid("args.port must be an integer from 0 through 65535"))?;
            let ip = host
                .parse::<IpAddr>()
                .map_err(|_| invalid("tcp_port_open host must be an IP address"))?
                .to_canonical();
            // The manifest grants network.loopback only, so other hosts are refused.
            if !ip.is_loopback() {
                return Err(invalid(
                    "tcp_port_open host must be a loopback address (127.0.0.0/8 or ::1)",
                ));
            }
            Ok(ProbeState::TcpPortOpen {
                addr: SocketAddr::new(ip, port as u16),
            })
        }
        "socket_exists" => {
            #[cfg(not(unix))]
            {
                Err(invalid(
                    "probe \"socket_exists\" is only supported on Unix platforms",
                ))
            }
            #[cfg(unix)]
            {
                Ok(ProbeState::SocketExists {
                    path: cwd.join(required_string(args, "path")?),
                })
            }
        }
        "process_exited" => Ok(ProbeState::ProcessExited {
            pid: required_pid(args)?,
        }),
        "command_succeeds" => Err(invalid(format!(
            "probe {kind:?} is not supported by this in-process wait applet"
        ))),
        _ => Err(invalid(
            "probe must be file_exists, file_readable, file_changed, socket_exists, tcp_port_open, or process_exited",
        )),
    }
}

fn poll_probe(state: &ProbeState, max_duration: Duration) -> Result<bool, AppletError> {
    match state {
        ProbeState::FileExists { path } => Ok(path.exists()),
        ProbeState::FileReadable { path } => Ok(std::fs::File::open(path).is_ok()),
        ProbeState::FileChanged {
            path,
            since_mtime_ms,
            baseline,
        } => match since_mtime_ms {
            Some(since) => Ok(file_mtime_ms(path).is_some_and(|mtime| mtime > *since)),
            None => Ok(baseline
                .as_ref()
                .is_some_and(|base| &file_signature(path) != base)),
        },
        ProbeState::TcpPortOpen { addr } => {
            if max_duration.is_zero() {
                return Ok(false);
            }
            Ok(TcpStream::connect_timeout(addr, max_duration).is_ok())
        }
        #[cfg(unix)]
        ProbeState::SocketExists { path } => socket_file_exists(path),
        ProbeState::ProcessExited { pid } => process_has_exited(*pid),
    }
}

fn optional_i64(args: &Map<String, Value>, name: &str) -> Result<Option<i64>, AppletError> {
    match args.get(name) {
        None => Ok(None),
        Some(value) => value
            .as_i64()
            .map(Some)
            .ok_or_else(|| invalid(format!("args.{name} must be an integer"))),
    }
}

fn required_pid(args: &Map<String, Value>) -> Result<u32, AppletError> {
    let value = args
        .get("pid")
        .and_then(Value::as_u64)
        .filter(|pid| *pid > 0)
        .ok_or_else(|| invalid("args.pid must be a positive integer"))?;
    #[cfg(unix)]
    {
        if i32::try_from(value).is_err() {
            return Err(invalid("args.pid must fit in a signed 32-bit integer"));
        }
    }
    u32::try_from(value).map_err(|_| invalid("args.pid must fit in a 32-bit unsigned integer"))
}

fn file_signature(path: &Path) -> FileSignature {
    match std::fs::metadata(path) {
        Ok(meta) => FileSignature {
            exists: true,
            len: meta.len(),
            modified: meta.modified().ok(),
            #[cfg(unix)]
            dev: {
                use std::os::unix::fs::MetadataExt;
                meta.dev()
            },
            #[cfg(unix)]
            ino: {
                use std::os::unix::fs::MetadataExt;
                meta.ino()
            },
        },
        Err(_) => FileSignature {
            exists: false,
            len: 0,
            modified: None,
            #[cfg(unix)]
            dev: 0,
            #[cfg(unix)]
            ino: 0,
        },
    }
}

fn file_mtime_ms(path: &Path) -> Option<i64> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    system_time_to_epoch_ms(modified)
}

fn system_time_to_epoch_ms(time: SystemTime) -> Option<i64> {
    match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_millis()).ok(),
        Err(err) => i64::try_from(err.duration().as_millis())
            .ok()?
            .checked_neg(),
    }
}

#[cfg(unix)]
fn process_has_exited(pid: u32) -> Result<bool, AppletError> {
    let raw_pid =
        i32::try_from(pid).map_err(|_| invalid("args.pid must fit in a signed 32-bit integer"))?;
    // SAFETY: signal 0 only checks whether the target process exists and may be signalled.
    if unsafe { libc::kill(raw_pid, 0) } == 0 {
        #[cfg(target_os = "linux")]
        if linux_process_is_zombie(pid) {
            return Ok(true);
        }
        return Ok(false);
    }
    match std::io::Error::last_os_error().raw_os_error() {
        Some(libc::ESRCH) => Ok(true),
        Some(libc::EPERM) => Ok(false),
        Some(errno) => Err(AppletError::failed(
            "io_error",
            format!(
                "checking process {pid}: {}",
                std::io::Error::from_raw_os_error(errno)
            ),
        )),
        None => Ok(false),
    }
}

#[cfg(target_os = "linux")]
fn linux_process_is_zombie(pid: u32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    // The comm field in parentheses may contain spaces or nested ')' characters,
    // so locate the last ')' and read the state character that follows it.
    let Some(pos) = stat.rfind(')') else {
        return false;
    };
    stat[pos + 1..].trim_start().starts_with('Z')
}

#[cfg(windows)]
fn process_has_exited(pid: u32) -> Result<bool, AppletError> {
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER,
    };
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    // Win32 STILL_ACTIVE / STATUS_PENDING exit code (0x0000_0103).
    const STILL_ACTIVE_EXIT_CODE: u32 = 259;
    // SAFETY: OpenProcess with a numeric pid takes no pointers; any non-null handle is closed below.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        // SAFETY: GetLastError reads the error set by the immediately preceding failed OpenProcess call.
        let err = unsafe { GetLastError() };
        return match err {
            ERROR_ACCESS_DENIED => Ok(false),
            ERROR_INVALID_PARAMETER => Ok(true),
            _ => Err(AppletError::failed(
                "io_error",
                format!(
                    "checking process {pid}: {}",
                    std::io::Error::from_raw_os_error(err as i32)
                ),
            )),
        };
    }
    let mut exit_code: u32 = 0;
    // SAFETY: handle is valid and owned by this function, and exit_code points to live stack memory.
    let queried = unsafe { GetExitCodeProcess(handle, &mut exit_code) };
    let last_err = if queried == 0 {
        // SAFETY: GetLastError reads the error set by GetExitCodeProcess when it returned 0.
        unsafe { GetLastError() }
    } else {
        0
    };
    // SAFETY: handle is non-null, owned by this function, and closed once without further use.
    unsafe { CloseHandle(handle) };
    if queried == 0 {
        return Err(AppletError::failed(
            "io_error",
            format!(
                "querying exit code for process {pid}: {}",
                std::io::Error::from_raw_os_error(last_err as i32)
            ),
        ));
    }
    Ok(exit_code != STILL_ACTIVE_EXIT_CODE)
}

#[cfg(not(any(unix, windows)))]
fn process_has_exited(_pid: u32) -> Result<bool, AppletError> {
    Err(invalid(
        "probe \"process_exited\" is only supported on Unix and Windows platforms",
    ))
}

#[cfg(unix)]
fn socket_file_exists(path: &Path) -> Result<bool, AppletError> {
    use std::os::unix::fs::FileTypeExt;
    // Follows symlinks, like `test -S`.
    Ok(std::fs::metadata(path).is_ok_and(|meta| meta.file_type().is_socket()))
}

#[cfg(test)]
mod tests {
    use super::super::AppletErrorKind;
    use super::*;
    #[test]
    fn sleep_is_bounded_and_cooperatively_cancelled() {
        let args = Map::from_iter([("milliseconds".into(), Value::from(20))]);
        assert_eq!(
            sleep(&args, &ExecutionContext::unrestricted()).unwrap(),
            Value::Bool(true)
        );
        let cancel = || Err(super::super::ExecutionBudgetExceeded::Cancelled);
        assert_eq!(
            sleep(&args, &ExecutionContext::new(&cancel))
                .unwrap_err()
                .kind,
            AppletErrorKind::Cancelled
        );
    }
    #[test]
    fn wait_returns_false_at_its_deadline() {
        let args = Map::from_iter([
            ("probe".into(), Value::String("file_exists".into())),
            (
                "path".into(),
                Value::String("lane-v7-definitely-absent".into()),
            ),
            ("timeout_ms".into(), Value::from(0)),
        ]);
        let got = wait(&args, Path::new("."), &ExecutionContext::unrestricted()).unwrap();
        assert_eq!(got["ready"], false);
    }
    #[test]
    fn deadline_wait_resumes_with_the_remaining_time() {
        // A 1 h wait begun at t=0 is killed at 10 min. On resume the same
        // absolute deadline is used, so the remaining wait is what is left.
        let deadline_ms = 3_600_000;
        assert_eq!(remaining_until(deadline_ms, 0), 3_600_000);
        // Resumed at 30 min: waits the remaining 30 min.
        assert_eq!(remaining_until(deadline_ms, 1_800_000), 1_800_000);
        // Resumed at 70 min: the deadline has passed, so it proceeds at once.
        assert_eq!(remaining_until(deadline_ms, 4_200_000), 0);
        // Extreme values neither overflow nor panic.
        assert_eq!(remaining_until(i64::MIN, i64::MAX), 0);
        assert_eq!(remaining_until(i64::MAX, i64::MIN), i64::MAX as u64);
    }
    #[test]
    fn resumed_waits_take_their_delay_from_the_absolute_deadline() {
        // A 1 h wait with deadline 3_600_000 ms. It is killed at 10 min and resumed
        // at 70 min, when the deadline has passed, so it proceeds at once.
        let sleep_args = Map::from_iter([("deadline_ms".into(), Value::from(3_600_000))]);
        assert_eq!(sleep_delay_ms(&sleep_args, || Ok(4_200_000)).unwrap(), 0);
        // Resumed at 30 min, it waits the remaining 30 min.
        assert_eq!(
            sleep_delay_ms(&sleep_args, || Ok(1_800_000)).unwrap(),
            1_800_000
        );
        let wait_args = Map::from_iter([
            ("probe".into(), Value::String("file_exists".into())),
            (
                "path".into(),
                Value::String("lane-v7-definitely-absent".into()),
            ),
            ("deadline_ms".into(), Value::from(3_600_000)),
        ]);
        assert_eq!(wait_timeout_ms(&wait_args, || Ok(4_200_000)).unwrap(), 0);
        assert_eq!(
            wait_timeout_ms(&wait_args, || Ok(1_800_000)).unwrap(),
            1_800_000
        );
    }
    #[test]
    fn sleep_to_a_past_deadline_returns_at_once() {
        let args = Map::from_iter([("deadline_ms".into(), Value::from(0))]);
        let started = Instant::now();
        assert_eq!(
            sleep(&args, &ExecutionContext::unrestricted()).unwrap(),
            Value::Bool(true)
        );
        assert!(started.elapsed() < Duration::from_secs(5));
    }
    #[test]
    fn sleep_accepts_a_future_absolute_deadline() {
        let now = wall_clock_ms().unwrap();
        let args = Map::from_iter([("deadline_ms".into(), Value::from(now + 20))]);
        assert_eq!(
            sleep(&args, &ExecutionContext::unrestricted()).unwrap(),
            Value::Bool(true)
        );
    }
    #[test]
    fn deadline_and_duration_arguments_are_exclusive() {
        let sleep_args = Map::from_iter([
            ("deadline_ms".into(), Value::from(0)),
            ("milliseconds".into(), Value::from(1)),
        ]);
        assert!(sleep(&sleep_args, &ExecutionContext::unrestricted()).is_err());
        let wait_args = Map::from_iter([
            ("probe".into(), Value::String("file_exists".into())),
            (
                "path".into(),
                Value::String("lane-v7-definitely-absent".into()),
            ),
            ("deadline_ms".into(), Value::from(0)),
            ("timeout_ms".into(), Value::from(10)),
        ]);
        assert!(wait(
            &wait_args,
            Path::new("."),
            &ExecutionContext::unrestricted()
        )
        .is_err());
    }
    #[test]
    fn wait_until_past_deadline_returns_not_ready_at_once() {
        let args = Map::from_iter([
            ("probe".into(), Value::String("file_exists".into())),
            (
                "path".into(),
                Value::String("lane-v7-definitely-absent".into()),
            ),
            ("deadline_ms".into(), Value::from(0)),
        ]);
        let got = wait(&args, Path::new("."), &ExecutionContext::unrestricted()).unwrap();
        assert_eq!(got["ready"], false);
    }
    #[test]
    fn deadline_must_be_an_integer() {
        let args = Map::from_iter([("deadline_ms".into(), Value::String("soon".into()))]);
        assert!(sleep(&args, &ExecutionContext::unrestricted()).is_err());
    }
    #[test]
    fn unsupported_probe_fails_closed() {
        let args = Map::from_iter([
            ("probe".into(), Value::String("command_succeeds".into())),
            ("timeout_ms".into(), Value::from(10)),
        ]);
        assert!(wait(&args, Path::new("."), &ExecutionContext::unrestricted()).is_err());
    }
    #[test]
    fn tcp_probe_refuses_non_loopback_hosts() {
        for host in [
            "10.0.0.1",
            "169.254.169.254",
            "::ffff:10.0.0.1",
            "2001:db8::1",
        ] {
            let args = Map::from_iter([
                ("probe".into(), Value::String("tcp_port_open".into())),
                ("host".into(), Value::String(host.into())),
                ("port".into(), Value::from(80)),
                ("timeout_ms".into(), Value::from(10)),
            ]);
            let error = wait(&args, Path::new("."), &ExecutionContext::unrestricted()).unwrap_err();
            assert!(
                error.message.contains("loopback"),
                "{host}: {}",
                error.message
            );
        }
        let mapped = Map::from_iter([
            ("probe".into(), Value::String("tcp_port_open".into())),
            ("host".into(), Value::String("::ffff:127.0.0.1".into())),
            ("port".into(), Value::from(1)),
            ("timeout_ms".into(), Value::from(0)),
        ]);
        assert!(wait(&mapped, Path::new("."), &ExecutionContext::unrestricted()).is_ok());
    }
    #[cfg(unix)]
    #[test]
    fn socket_exists_matches_only_unix_sockets() {
        use std::os::unix::net::UnixListener;
        let temp = tempfile::tempdir().unwrap();
        let socket_path = temp.path().join("ready.sock");
        let file_path = temp.path().join("plain.txt");
        std::fs::write(&file_path, b"not a socket").unwrap();
        let probe_args = |path: &Path| {
            Map::from_iter([
                ("probe".into(), Value::String("socket_exists".into())),
                ("path".into(), Value::String(path.to_string_lossy().into())),
                ("timeout_ms".into(), Value::from(0)),
            ])
        };
        let context = ExecutionContext::unrestricted();
        // Absent path: not ready.
        let got = wait(&probe_args(&socket_path), temp.path(), &context).unwrap();
        assert_eq!(got["ready"], false);
        // Regular file at the path: not a socket, not ready.
        let got = wait(&probe_args(&file_path), temp.path(), &context).unwrap();
        assert_eq!(got["ready"], false);
        // Bound Unix socket: ready.
        let _listener = UnixListener::bind(&socket_path).unwrap();
        let got = wait(&probe_args(&socket_path), temp.path(), &context).unwrap();
        assert_eq!(got["ready"], true);
    }
    #[cfg(not(unix))]
    #[test]
    fn socket_exists_fails_closed_off_unix() {
        let args = Map::from_iter([
            ("probe".into(), Value::String("socket_exists".into())),
            ("path".into(), Value::String("any.sock".into())),
            ("timeout_ms".into(), Value::from(0)),
        ]);
        let error = wait(&args, Path::new("."), &ExecutionContext::unrestricted()).unwrap_err();
        assert!(error.message.contains("Unix"), "{}", error.message);
    }
}
