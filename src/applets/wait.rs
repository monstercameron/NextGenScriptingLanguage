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
/// Resolved timing plan for one sleep or wait invocation.
///
/// Captures both the remaining monotonic wait for this invocation and the
/// durable wall-clock deadline metadata needed when resuming after a restart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WaitPlan {
    remaining_ms: u64,
    deadline_epoch_ms: Option<i64>,
    resumed: bool,
    deadline_elapsed: bool,
    emit_durable_metadata: bool,
}

/// Computes an absolute deadline from `started_at_epoch_ms + duration_ms`,
/// failing closed if the sum overflows signed 64-bit epoch milliseconds.
fn deadline_epoch_ms_from_start(
    started_at_epoch_ms: i64,
    duration_ms: u64,
) -> Result<i64, AppletError> {
    let sum = i128::from(started_at_epoch_ms) + i128::from(duration_ms);
    i64::try_from(sum).map_err(|_| invalid("deadline epoch milliseconds overflow supported range"))
}

/// Builds a durable wait plan from an absolute `deadline_epoch_ms` and the
/// current epoch millisecond clock reading.
fn plan_deadline_wait(deadline_epoch_ms: i64, now_ms: i64, resumed: bool) -> WaitPlan {
    WaitPlan {
        remaining_ms: remaining_until(deadline_epoch_ms, now_ms),
        deadline_epoch_ms: Some(deadline_epoch_ms),
        resumed,
        deadline_elapsed: deadline_epoch_ms <= now_ms,
        emit_durable_metadata: true,
    }
}

/// Reads an optional integer epoch-millisecond argument.
fn optional_epoch_ms(args: &Map<String, Value>, name: &str) -> Result<Option<i64>, AppletError> {
    let Some(value) = args.get(name) else {
        return Ok(None);
    };
    value.as_i64().map(Some).ok_or_else(|| {
        invalid(format!(
            "args.{name} must be an integer epoch millisecond timestamp"
        ))
    })
}

/// Reads an optional absolute `deadline_ms` argument (epoch milliseconds) and
/// returns the milliseconds left until it on the applet clock. A deadline that
/// has already passed yields zero, so a repeated wait after a resume ends at the
/// original time instead of starting its full duration again.
#[cfg(test)]
fn remaining_to_deadline(
    args: &Map<String, Value>,
    now_ms: impl FnOnce() -> Result<i64, AppletError>,
) -> Result<Option<u64>, AppletError> {
    let Some(deadline_ms) = optional_epoch_ms(args, "deadline_ms")? else {
        return Ok(None);
    };
    Ok(Some(remaining_until(deadline_ms, now_ms()?)))
}

/// Resolves the timing plan for `time.sleep`, reading `now_ms` only when an
/// absolute deadline (`until_epoch_ms` or `deadline_ms`) is supplied.
fn sleep_plan(
    args: &Map<String, Value>,
    now_ms: impl FnOnce() -> Result<i64, AppletError>,
) -> Result<WaitPlan, AppletError> {
    let has_relative = args.contains_key("milliseconds") || args.contains_key("seconds");
    let until_epoch_ms = optional_epoch_ms(args, "until_epoch_ms")?;
    let deadline_ms = optional_epoch_ms(args, "deadline_ms")?;

    match (until_epoch_ms, deadline_ms) {
        (Some(_), Some(_)) => Err(invalid(
            "provide either until_epoch_ms or a deadline_ms/milliseconds/seconds delay, not both",
        )),
        (Some(target), None) => {
            if has_relative {
                return Err(invalid(
                    "provide either until_epoch_ms or a deadline_ms/milliseconds/seconds delay, not both",
                ));
            }
            Ok(plan_deadline_wait(target, now_ms()?, true))
        }
        (None, Some(target)) => {
            if has_relative {
                return Err(invalid(
                    "provide either deadline_ms or a milliseconds/seconds delay, not both",
                ));
            }
            let now = now_ms()?;
            Ok(WaitPlan {
                remaining_ms: remaining_until(target, now),
                deadline_epoch_ms: Some(target),
                resumed: true,
                deadline_elapsed: target <= now,
                emit_durable_metadata: false,
            })
        }
        (None, None) => Ok(WaitPlan {
            remaining_ms: duration_ms(args)?,
            deadline_epoch_ms: None,
            resumed: false,
            deadline_elapsed: false,
            emit_durable_metadata: false,
        }),
    }
}

/// The delay `time.sleep` waits for, read from `now_ms` when an absolute deadline is given.
#[cfg(test)]
fn sleep_delay_ms(
    args: &Map<String, Value>,
    now_ms: impl FnOnce() -> Result<i64, AppletError>,
) -> Result<u64, AppletError> {
    sleep_plan(args, now_ms).map(|plan| plan.remaining_ms)
}

/// Resolves the timing plan for `wait.until`, reading `now_ms` when a durable
/// deadline (`deadline_epoch_ms`), legacy `deadline_ms`, or `started_at_epoch_ms`
/// is supplied.
fn wait_plan(
    args: &Map<String, Value>,
    now_ms: impl FnOnce() -> Result<i64, AppletError>,
) -> Result<WaitPlan, AppletError> {
    let has_timeout = args.contains_key("timeout_ms");
    let deadline_epoch_ms = optional_epoch_ms(args, "deadline_epoch_ms")?;
    let deadline_ms = optional_epoch_ms(args, "deadline_ms")?;
    let started_at_epoch_ms = optional_epoch_ms(args, "started_at_epoch_ms")?;

    match (deadline_epoch_ms, deadline_ms, started_at_epoch_ms) {
        (Some(_), Some(_), _) | (Some(_), _, Some(_)) => Err(invalid(
            "provide either deadline_epoch_ms or timeout_ms/deadline_ms/started_at_epoch_ms, not both",
        )),
        (None, Some(_), Some(_)) => Err(invalid(
            "started_at_epoch_ms requires timeout_ms and is not allowed with deadline_ms or deadline_epoch_ms",
        )),
        (Some(target), None, None) => {
            if has_timeout {
                return Err(invalid(
                    "provide either deadline_epoch_ms or timeout_ms/deadline_ms/started_at_epoch_ms, not both",
                ));
            }
            Ok(plan_deadline_wait(target, now_ms()?, true))
        }
        (None, Some(target), None) => {
            if has_timeout {
                return Err(invalid(
                    "provide either deadline_ms or timeout_ms, not both",
                ));
            }
            let now = now_ms()?;
            Ok(WaitPlan {
                remaining_ms: remaining_until(target, now),
                deadline_epoch_ms: Some(target),
                resumed: true,
                deadline_elapsed: target <= now,
                emit_durable_metadata: false,
            })
        }
        (None, None, Some(started_at)) => {
            let timeout = args
                .get("timeout_ms")
                .and_then(Value::as_u64)
                .ok_or_else(|| {
                    invalid(
                        "started_at_epoch_ms requires timeout_ms and is not allowed with deadline_ms or deadline_epoch_ms",
                    )
                })?;
            if timeout > MAX_WAIT_MS {
                return Err(invalid(
                    "timeout_ms must be at most 24 hours and interval_ms must be 1..10000",
                ));
            }
            let target = deadline_epoch_ms_from_start(started_at, timeout)?;
            let now = now_ms()?;
            Ok(plan_deadline_wait(target, now, started_at < now))
        }
        (None, None, None) => {
            let timeout = args
                .get("timeout_ms")
                .and_then(Value::as_u64)
                .ok_or_else(|| invalid("args.timeout_ms must be an integer"))?;
            Ok(WaitPlan {
                remaining_ms: timeout,
                deadline_epoch_ms: None,
                resumed: false,
                deadline_elapsed: false,
                emit_durable_metadata: false,
            })
        }
    }
}

/// The timeout `wait.until` waits for, read from `now_ms` when an absolute deadline is given.
#[cfg(test)]
fn wait_timeout_ms(
    args: &Map<String, Value>,
    now_ms: impl FnOnce() -> Result<i64, AppletError>,
) -> Result<u64, AppletError> {
    wait_plan(args, now_ms).map(|plan| plan.remaining_ms)
}

/// Attaches durable wait metadata (`elapsed_ms`, `remaining_ms`,
/// `deadline_epoch_ms`, `resumed`) to a `wait.until` result object while
/// preserving existing `ready` and `waited_ms` fields.
fn attach_durable_metadata(output: &mut Value, plan: WaitPlan, elapsed_ms: u64, timed_out: bool) {
    if let Some(obj) = output.as_object_mut() {
        let reported_elapsed = if plan.deadline_elapsed { 0 } else { elapsed_ms };
        let reported_remaining = if timed_out || plan.deadline_elapsed {
            0
        } else {
            plan.remaining_ms.saturating_sub(reported_elapsed)
        };
        obj.insert("waited_ms".into(), Value::from(reported_elapsed));
        obj.insert("elapsed_ms".into(), Value::from(reported_elapsed));
        obj.insert("remaining_ms".into(), Value::from(reported_remaining));
        if let Some(deadline) = plan.deadline_epoch_ms {
            obj.insert("deadline_epoch_ms".into(), Value::from(deadline));
        }
        obj.insert("resumed".into(), Value::Bool(plan.resumed));
    }
}

/// Milliseconds from `now_ms` until `deadline_ms`, or zero when it has passed.
fn remaining_until(deadline_ms: i64, now_ms: i64) -> u64 {
    u64::try_from(deadline_ms.saturating_sub(now_ms)).unwrap_or(0)
}

/// Current epoch milliseconds from the same clock that `time.now` reads.
fn wall_clock_ms() -> Result<i64, AppletError> {
    super::time::now_epoch_ms()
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
    let plan = sleep_plan(args, wall_clock_ms)?;
    if plan.remaining_ms > MAX_WAIT_MS {
        return Err(invalid("sleep exceeds the 24-hour bound"));
    }
    if plan.deadline_elapsed {
        context.checkpoint()?;
        return Ok(Value::Bool(true));
    }
    let deadline = Instant::now() + Duration::from_millis(plan.remaining_ms);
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
    let plan = wait_plan(args, wall_clock_ms)?;
    let interval = optional_u64(args, "interval_ms", 50)?;
    if plan.remaining_ms > MAX_WAIT_MS || interval == 0 || interval > 10_000 {
        return Err(invalid(
            "timeout_ms must be at most 24 hours and interval_ms must be 1..10000",
        ));
    }
    let kind = required_string(args, "probe")?;
    let probe_state = prepare_probe(kind, args, cwd)?;
    if plan.deadline_elapsed {
        context.checkpoint()?;
        let ready = poll_probe(&probe_state, Duration::ZERO)?;
        let mut output = serde_json::json!({
            "ready": ready,
            "waited_ms": 0,
        });
        if plan.emit_durable_metadata {
            attach_durable_metadata(&mut output, plan, 0, !ready);
        }
        return Ok(output);
    }
    let started = Instant::now();
    let deadline = started + Duration::from_millis(plan.remaining_ms);
    let mut next_probe = started;
    loop {
        context.checkpoint()?;
        let now = Instant::now();
        if now >= next_probe {
            let remaining = deadline.saturating_duration_since(now);
            if poll_probe(&probe_state, remaining.min(Duration::from_millis(40)))? {
                let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                let mut output = serde_json::json!({
                    "ready": true,
                    "waited_ms": elapsed_ms,
                });
                if plan.emit_durable_metadata {
                    attach_durable_metadata(&mut output, plan, elapsed_ms, false);
                }
                return Ok(output);
            }
            next_probe = now + Duration::from_millis(interval);
        }
        let now = Instant::now();
        if now >= deadline {
            let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let mut output = serde_json::json!({
                "ready": false,
                "waited_ms": elapsed_ms,
            });
            if plan.emit_durable_metadata {
                attach_durable_metadata(&mut output, plan, elapsed_ms, true);
            }
            return Ok(output);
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
        let args = Map::from_iter([("until_epoch_ms".into(), Value::String("soon".into()))]);
        assert!(sleep(&args, &ExecutionContext::unrestricted()).is_err());
    }
    #[test]
    fn durable_wait_plans_compute_remaining_deadline_and_resumed_state() {
        // Fresh 1 h sleep persisted with until_epoch_ms = 3_600_000.
        let sleep_args = Map::from_iter([("until_epoch_ms".into(), Value::from(3_600_000))]);
        let before = sleep_plan(&sleep_args, || Ok(600_000)).unwrap();
        assert_eq!(before.remaining_ms, 3_000_000);
        assert_eq!(before.deadline_epoch_ms, Some(3_600_000));
        assert!(before.resumed);
        assert!(!before.deadline_elapsed);

        let exact = sleep_plan(&sleep_args, || Ok(3_600_000)).unwrap();
        assert_eq!(exact.remaining_ms, 0);
        assert!(exact.deadline_elapsed);
        assert!(exact.resumed);

        let past = sleep_plan(&sleep_args, || Ok(4_200_000)).unwrap();
        assert_eq!(past.remaining_ms, 0);
        assert!(past.deadline_elapsed);
        assert!(past.resumed);

        // wait.until with started_at_epoch_ms + timeout_ms computes absolute deadline.
        let wait_started = Map::from_iter([
            ("probe".into(), Value::String("file_exists".into())),
            ("path".into(), Value::String(".".into())),
            ("started_at_epoch_ms".into(), Value::from(1_000_000)),
            ("timeout_ms".into(), Value::from(60_000)),
        ]);
        let fresh = wait_plan(&wait_started, || Ok(1_000_000)).unwrap();
        assert_eq!(fresh.deadline_epoch_ms, Some(1_060_000));
        assert_eq!(fresh.remaining_ms, 60_000);
        assert!(!fresh.resumed);
        assert!(!fresh.deadline_elapsed);
        assert!(fresh.emit_durable_metadata);

        let mid = wait_plan(&wait_started, || Ok(1_025_000)).unwrap();
        assert_eq!(mid.deadline_epoch_ms, Some(1_060_000));
        assert_eq!(mid.remaining_ms, 35_000);
        assert!(mid.resumed);
        assert!(!mid.deadline_elapsed);

        let expired = wait_plan(&wait_started, || Ok(1_090_000)).unwrap();
        assert_eq!(expired.deadline_epoch_ms, Some(1_060_000));
        assert_eq!(expired.remaining_ms, 0);
        assert!(expired.resumed);
        assert!(expired.deadline_elapsed);

        // Overflow in started_at_epoch_ms + timeout_ms fails closed.
        let overflow = Map::from_iter([
            ("probe".into(), Value::String("file_exists".into())),
            ("path".into(), Value::String(".".into())),
            ("started_at_epoch_ms".into(), Value::from(i64::MAX)),
            ("timeout_ms".into(), Value::from(10)),
        ]);
        assert!(wait_plan(&overflow, || Ok(0)).is_err());

        // remaining_to_deadline remains exercised for legacy deadline_ms callers.
        let legacy = Map::from_iter([("deadline_ms".into(), Value::from(5_000))]);
        assert_eq!(
            remaining_to_deadline(&legacy, || Ok(2_000)).unwrap(),
            Some(3_000)
        );
        assert_eq!(
            remaining_to_deadline(&Map::new(), || Ok(2_000)).unwrap(),
            None
        );
    }
    #[test]
    fn durable_metadata_preserves_existing_fields_and_reports_elapsed_zero_when_past() {
        let past_plan = plan_deadline_wait(1_000, 2_000, true);
        let mut output = serde_json::json!({ "ready": false, "waited_ms": 0 });
        attach_durable_metadata(&mut output, past_plan, 12, true);
        assert_eq!(output["ready"], false);
        assert_eq!(output["waited_ms"], 0);
        assert_eq!(output["elapsed_ms"], 0);
        assert_eq!(output["remaining_ms"], 0);
        assert_eq!(output["deadline_epoch_ms"], 1_000);
        assert_eq!(output["resumed"], true);

        let active_plan = plan_deadline_wait(2_000, 1_500, true);
        let mut ready_output = serde_json::json!({ "ready": true, "waited_ms": 120 });
        attach_durable_metadata(&mut ready_output, active_plan, 120, false);
        assert_eq!(ready_output["waited_ms"], 120);
        assert_eq!(ready_output["elapsed_ms"], 120);
        assert_eq!(ready_output["remaining_ms"], 380);
        assert_eq!(ready_output["deadline_epoch_ms"], 2_000);
        assert_eq!(ready_output["resumed"], true);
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
