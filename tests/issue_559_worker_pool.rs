//! Issue #559: worker pool configurable capacity + LRU/idle eviction,
//! per-identity concurrency, stat-tuple cached binary identity, and cached
//! policy fingerprints.

#[path = "../src/runtime/worker_backend.rs"]
mod worker_backend;

mod capabilities {
    pub use flow::capabilities::*;
}

mod manifest {
    pub use flow::manifest::*;
}

mod security {
    pub use flow::security::*;
}

mod working_dir {
    pub use flow::working_dir::*;
}

#[cfg(unix)]
#[path = "../src/platform/unix_ffi.rs"]
pub(crate) mod unix_ffi_source;

#[cfg(unix)]
mod platform {
    pub(crate) use super::unix_ffi_source as unix_ffi;
}

#[cfg(windows)]
#[path = "../src/platform/windows.rs"]
#[allow(dead_code)]
pub(crate) mod windows_platform;

#[cfg(windows)]
mod platform {
    pub(crate) use crate::windows_platform as windows;
}

#[cfg(windows)]
pub(crate) fn record_cancel_signal(_signal: i32) {}

#[cfg(windows)]
pub(crate) const DRAIN_CANCELLED: u8 = 3;

#[cfg(windows)]
pub(crate) fn request_drain(state: &std::sync::atomic::AtomicU8) -> bool {
    state
        .compare_exchange(
            0,
            1,
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::SeqCst,
        )
        .is_ok()
}

#[cfg(windows)]
#[path = "../src/platform/publish.rs"]
#[allow(dead_code)]
mod publish;

#[cfg(unix)]
const _: fn() = || {
    let _ = (
        platform::unix_ffi::set_close_on_exec,
        platform::unix_ffi::duplicate_cloexec,
        platform::unix_ffi::effective_uid,
    );
};

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;
use worker_backend::{WorkerLaunch, WorkerLimits, WorkerPool, WorkerRequest, MAX_POOL_CAPACITY};

const MAX_FRAME: usize = 1024 * 1024;
const MAX_STDERR: usize = 4096;

fn python3() -> PathBuf {
    let binary = if cfg!(windows) {
        "python.exe"
    } else {
        "python3"
    };
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|directory| directory.join(binary))
        .find(|candidate| candidate.is_file())
        .expect("Python 3 is available for fixture tests")
}

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/json_lines_worker.py")
}

fn fixture_registry() -> manifest::Registry {
    let source = serde_json::json!({
        "name": "worker.fixture",
        "binary": python3().to_string_lossy(),
        "arguments": [],
        "contract": {
            "version": 1,
            "backend": "json_lines_worker",
            "lifecycle": {"kind": "json_lines"}
        }
    });
    manifest::Registry::from_sources(&[source.to_string()]).expect("valid fixture manifest")
}

fn launch_with_binary(
    directory: &TempDir,
    registry: manifest::Registry,
    binary: PathBuf,
    startup_arguments: Vec<OsString>,
) -> WorkerLaunch {
    WorkerLaunch::inherited(
        registry,
        "worker.fixture".to_owned(),
        binary,
        directory.path().to_path_buf(),
        startup_arguments,
        WorkerLimits {
            protocol_version: 1,
            timeout: Duration::from_secs(5),
            max_frame_bytes: MAX_FRAME,
            max_stderr_bytes: MAX_STDERR,
        },
    )
    .expect("valid worker launch")
}

fn launch(directory: &TempDir, mode: &str, registry: manifest::Registry) -> WorkerLaunch {
    launch_with_binary(
        directory,
        registry,
        python3(),
        vec![
            fixture().into_os_string(),
            OsString::from("--worker"),
            OsString::from(mode),
            directory.path().join("launches").into_os_string(),
            directory.path().join("effects").into_os_string(),
        ],
    )
}

fn request(input: &[u8]) -> WorkerRequest {
    WorkerRequest {
        arguments: Vec::new(),
        input: input.to_vec(),
        value: None,
        json_output: false,
        max_output_bytes: MAX_FRAME,
        sensitivity: security::SensitivitySet::from_label(flow::contracts::Sensitivity::Unknown),
        deadline: None,
        cancelled: Arc::new(AtomicBool::new(false)),
        spawned: Arc::new(AtomicBool::new(false)),
    }
}

fn launch_pids(path: &Path) -> Vec<i32> {
    std::fs::read_to_string(path)
        .expect("worker launch markers")
        .lines()
        .map(|line| line.parse::<i32>().expect("numeric worker pid"))
        .collect()
}

#[cfg(unix)]
fn process_exists(pid: i32) -> bool {
    // SAFETY: signal 0 sends nothing and takes only a pid read from this test's launch marker.
    unsafe { libc::kill(pid, 0) == 0 }
}

#[cfg(windows)]
fn process_exists(pid: i32) -> bool {
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
    };
    // SAFETY: `pid` is read from this test's launch marker; a non-null handle is closed immediately.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid as u32) };
    if handle.is_null() {
        return false;
    }
    // SAFETY: `handle` is non-null and was returned by OpenProcess immediately above.
    unsafe { CloseHandle(handle) };
    true
}

#[cfg(unix)]
fn assert_reaped(pid: i32) {
    // SAFETY: signal 0 sends nothing; errno is inspected immediately on the next line.
    let result = unsafe { libc::kill(pid, 0) };
    assert_eq!(result, -1, "worker process {pid} is still alive");
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH),
        "worker process {pid} was not reaped"
    );
}

#[cfg(windows)]
fn assert_reaped(pid: i32) {
    assert!(!process_exists(pid), "worker process {pid} is still alive");
}

#[test]
fn configurable_capacity_and_lru_eviction_honor_limits() {
    assert!(WorkerPool::with_capacity(0).is_err());
    assert!(WorkerPool::with_capacity(MAX_POOL_CAPACITY + 1).is_err());
    assert!(WorkerPool::with_capacity(4)
        .unwrap()
        .with_per_identity_concurrency(0)
        .is_err());
    assert!(WorkerPool::with_capacity(4)
        .unwrap()
        .with_per_identity_concurrency(5)
        .is_err());
    assert!(WorkerPool::default()
        .with_idle_timeout(Some(Duration::ZERO))
        .is_err());

    let default_pool = WorkerPool::default();
    assert_eq!(default_pool.capacity(), 16);
    assert_eq!(default_pool.max_per_identity(), 8);
    assert_eq!(default_pool.idle_timeout(), Some(Duration::from_secs(60)));

    let custom_pool = WorkerPool::with_capacity(3)
        .expect("valid custom capacity")
        .with_per_identity_concurrency(2)
        .expect("valid per-identity concurrency")
        .with_idle_timeout(None)
        .expect("idle timeout disabled");
    assert_eq!(custom_pool.capacity(), 3);
    assert_eq!(custom_pool.max_per_identity(), 2);
    assert_eq!(custom_pool.idle_timeout(), None);

    let directory = TempDir::new().expect("temporary directory");
    let registry = fixture_registry();
    registry.set_host_state(Some(capabilities::ExecutionMode::Trusted));
    let make_launch = |id: usize| {
        let mut l = launch(&directory, "sequence", registry.clone());
        l.environment.retain(|(k, _)| k != OsStr::new("POOL_ID"));
        l.environment
            .push((OsString::from("POOL_ID"), OsString::from(id.to_string())));
        l
    };

    for id in 0..3 {
        let response = custom_pool
            .invoke(make_launch(id), request(b"warm"))
            .expect("initial identity fits");
        assert!(response.spawned_process);
        assert_eq!(response.output, b"1");
    }

    // Touch identity 0 so identity 1 becomes the least recently used idle slot.
    let reused = custom_pool
        .invoke(make_launch(0), request(b"touch"))
        .expect("identity 0 is reused");
    assert!(!reused.spawned_process);
    assert_eq!(reused.output, b"2");

    let initial_pids = launch_pids(&directory.path().join("launches"));
    assert_eq!(initial_pids.len(), 3);

    // Admitting identity 3 must evict identity 1, not identity 0 or 2.
    let admitted = custom_pool
        .invoke(make_launch(3), request(b"new"))
        .expect("capacity evicts LRU idle slot");
    assert!(admitted.spawned_process);

    assert_reaped(initial_pids[1]);
    assert!(process_exists(initial_pids[0]));
    assert!(process_exists(initial_pids[2]));
    assert_eq!(custom_pool.retained_worker_count(), 3);

    let all_pids = launch_pids(&directory.path().join("launches"));
    drop(custom_pool);
    for pid in all_pids {
        assert_reaped(pid);
    }
}

#[test]
fn idle_timeout_evicts_and_reaps_expired_workers() {
    let directory = TempDir::new().expect("temporary directory");
    let registry = fixture_registry();
    registry.set_host_state(Some(capabilities::ExecutionMode::Trusted));
    let pool = WorkerPool::with_capacity(4)
        .expect("valid capacity")
        .with_idle_timeout(Some(Duration::from_millis(80)))
        .expect("valid idle timeout");
    let worker_launch = launch(&directory, "sequence", registry);

    let first = pool
        .invoke(worker_launch.clone(), request(b"one"))
        .expect("first worker");
    assert!(first.spawned_process);
    assert_eq!(first.output, b"1");
    assert_eq!(pool.retained_worker_count(), 1);

    let first_pid = launch_pids(&directory.path().join("launches"))[0];
    thread::sleep(Duration::from_millis(120));
    assert_eq!(pool.evict_expired_idle(), 1);
    assert_eq!(pool.retained_worker_count(), 0);
    assert_reaped(first_pid);

    let second = pool
        .invoke(worker_launch.clone(), request(b"two"))
        .expect("second worker after explicit eviction");
    assert!(second.spawned_process);
    assert_eq!(second.output, b"1");
    let second_pid = launch_pids(&directory.path().join("launches"))[1];

    // Automatic eviction inside invoke() also retires expired idle workers.
    thread::sleep(Duration::from_millis(120));
    let third = pool
        .invoke(worker_launch, request(b"three"))
        .expect("third worker after automatic idle eviction");
    assert!(third.spawned_process);
    assert_eq!(third.output, b"1");
    assert_reaped(second_pid);

    let all_pids = launch_pids(&directory.path().join("launches"));
    drop(pool);
    for pid in all_pids {
        assert_reaped(pid);
    }
}

#[test]
fn concurrent_same_identity_uses_multiple_workers_in_parallel() {
    let directory = TempDir::new().expect("temporary directory");
    let barrier_dir = directory.path().join("barrier");
    std::fs::create_dir_all(&barrier_dir).expect("barrier dir");
    let script_path = directory.path().join("parallel_worker.py");
    std::fs::write(
        &script_path,
        r#"import json, os, sys, time
marker = sys.argv[1]
barrier = sys.argv[2]
expected = int(sys.argv[3])
pid = os.getpid()
with open(marker, "a", encoding="ascii") as f:
    f.write(f"{pid}\n")
for line in sys.stdin.buffer:
    req = json.loads(line)
    slot_file = os.path.join(barrier, f"{pid}-{req['id']}")
    with open(slot_file, "w", encoding="ascii") as f:
        f.write("ready\n")
    deadline = time.monotonic() + 3.0
    reached = False
    while time.monotonic() < deadline:
        if len(os.listdir(barrier)) >= expected:
            reached = True
            break
        time.sleep(0.01)
    resp = {
        "id": req["id"],
        "status": 0 if reached else 1,
        "output": list(str(pid).encode("ascii")),
    }
    sys.stdout.buffer.write(json.dumps(resp).encode("ascii") + b"\n")
    sys.stdout.buffer.flush()
"#,
    )
    .expect("write parallel worker fixture");

    let marker = directory.path().join("parallel.pids");
    let workers = 4;
    let registry = fixture_registry();
    registry.set_host_state(Some(capabilities::ExecutionMode::Trusted));
    let worker_launch = launch_with_binary(
        &directory,
        registry,
        python3(),
        vec![
            script_path.into_os_string(),
            marker.clone().into_os_string(),
            barrier_dir.clone().into_os_string(),
            OsString::from(workers.to_string()),
        ],
    );
    let pool = Arc::new(
        WorkerPool::with_capacity(workers)
            .expect("valid capacity")
            .with_per_identity_concurrency(workers)
            .expect("valid per-identity concurrency"),
    );

    let started = Instant::now();
    let handles = (0..workers)
        .map(|_| {
            let pool = Arc::clone(&pool);
            let worker_launch = worker_launch.clone();
            thread::spawn(move || {
                let response = pool
                    .invoke(worker_launch, request(b"go"))
                    .expect("parallel worker succeeds");
                assert_eq!(response.status, 0, "all 4 workers must overlap at barrier");
                String::from_utf8(response.output).expect("pid ascii")
            })
        })
        .collect::<Vec<_>>();

    let returned_pids = handles
        .into_iter()
        .map(|h| h.join().expect("thread did not panic"))
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(
        returned_pids.len(),
        workers,
        "same identity must run concurrently on {workers} distinct workers"
    );
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "barrier completed in parallel without serializing"
    );

    let launched = launch_pids(&marker);
    assert_eq!(launched.len(), workers);
    assert_eq!(pool.retained_worker_count(), workers);

    // A subsequent call reuses one of the warm idle workers.
    let warm = pool
        .invoke(worker_launch, request(b"warm"))
        .expect("warm worker reuse");
    assert!(!warm.spawned_process);
    assert_eq!(launch_pids(&marker).len(), workers);

    drop(pool);
    for pid in launched {
        assert_reaped(pid);
    }
}

#[cfg(unix)]
#[test]
fn stat_tuple_caches_binary_identity_and_invalidates_on_change() {
    use std::os::unix::fs::PermissionsExt;

    let directory = TempDir::new().expect("temporary directory");
    let script_path = directory.path().join("stat_worker.sh");
    let write_script = |path: &Path, body: &str| {
        std::fs::write(path, body).expect("write script");
        let mut perms = std::fs::metadata(path).expect("metadata").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(path, perms).expect("chmod");
    };

    write_script(
        &script_path,
        "#!/bin/sh\nwhile IFS= read -r line; do\n  id=$(printf '%s' \"$line\" | sed 's/.*\"id\":\\([0-9]*\\).*/\\1/')\n  printf '{\"id\":%s,\"status\":0,\"output\":[49]}\\n' \"$id\"\ndone\n",
    );

    let registry = fixture_registry();
    registry.set_host_state(Some(capabilities::ExecutionMode::Trusted));
    let pool = WorkerPool::default();
    let worker_launch =
        launch_with_binary(&directory, registry.clone(), script_path.clone(), vec![]);

    let first = pool
        .invoke(worker_launch.clone(), request(b""))
        .expect("first invocation");
    assert_eq!(first.output, b"1");
    assert!(first.spawned_process);
    assert_eq!(pool.binary_hash_count(), 1);

    // Repeated invocations hit the stat-tuple cache without rehashing.
    for _ in 0..5 {
        let next = pool
            .invoke(worker_launch.clone(), request(b""))
            .expect("cached invocation");
        assert_eq!(next.output, b"1");
        assert!(!next.spawned_process);
    }
    assert_eq!(
        pool.binary_hash_count(),
        1,
        "unchanged stat tuple must not rehash the binary"
    );

    // Changing length/content in place invalidates the cache immediately.
    write_script(
        &script_path,
        "#!/bin/sh\n# changed length\nwhile IFS= read -r line; do\n  id=$(printf '%s' \"$line\" | sed 's/.*\"id\":\\([0-9]*\\).*/\\1/')\n  printf '{\"id\":%s,\"status\":0,\"output\":[50]}\\n' \"$id\"\ndone\n",
    );
    let changed_len = pool
        .invoke(worker_launch.clone(), request(b""))
        .expect("rehashed after content change");
    assert_eq!(changed_len.output, b"2");
    assert!(changed_len.spawned_process);
    assert_eq!(pool.binary_hash_count(), 2);

    // Atomic rename (new inode, same length) invalidates the cache immediately.
    let replacement = directory.path().join("stat_worker.new");
    write_script(
        &replacement,
        "#!/bin/sh\n# changed inode!\nwhile IFS= read -r line; do\n  id=$(printf '%s' \"$line\" | sed 's/.*\"id\":\\([0-9]*\\).*/\\1/')\n  printf '{\"id\":%s,\"status\":0,\"output\":[51]}\\n' \"$id\"\ndone\n",
    );
    std::fs::rename(&replacement, &script_path).expect("atomic rename");
    let changed_inode = pool
        .invoke(worker_launch, request(b""))
        .expect("rehashed after inode change");
    assert_eq!(changed_inode.output, b"3");
    assert!(changed_inode.spawned_process);
    assert_eq!(pool.binary_hash_count(), 3);

    // Retargeting a symlink invalidates via canonical_path change.
    let target_a = directory.path().join("target_a.sh");
    let target_b = directory.path().join("target_b.sh");
    let link = directory.path().join("worker_link.sh");
    write_script(
        &target_a,
        "#!/bin/sh\nwhile IFS= read -r line; do\n  id=$(printf '%s' \"$line\" | sed 's/.*\"id\":\\([0-9]*\\).*/\\1/')\n  printf '{\"id\":%s,\"status\":0,\"output\":[65]}\\n' \"$id\"\ndone\n",
    );
    write_script(
        &target_b,
        "#!/bin/sh\nwhile IFS= read -r line; do\n  id=$(printf '%s' \"$line\" | sed 's/.*\"id\":\\([0-9]*\\).*/\\1/')\n  printf '{\"id\":%s,\"status\":0,\"output\":[66]}\\n' \"$id\"\ndone\n",
    );
    std::os::unix::fs::symlink(&target_a, &link).expect("symlink a");
    let link_launch = launch_with_binary(&directory, registry, link.clone(), vec![]);
    assert_eq!(
        pool.invoke(link_launch.clone(), request(b""))
            .unwrap()
            .output,
        b"A"
    );
    assert_eq!(pool.binary_hash_count(), 4);
    assert_eq!(
        pool.invoke(link_launch.clone(), request(b""))
            .unwrap()
            .output,
        b"A"
    );
    assert_eq!(pool.binary_hash_count(), 4);

    std::fs::remove_file(&link).expect("remove symlink");
    std::os::unix::fs::symlink(&target_b, &link).expect("symlink b");
    assert_eq!(pool.invoke(link_launch, request(b"")).unwrap().output, b"B");
    assert_eq!(pool.binary_hash_count(), 5);
}

#[test]
fn policy_fingerprint_is_cached_per_pool_and_invalidated_on_policy_change() {
    let directory = TempDir::new().expect("temporary directory");
    let granted_root = std::fs::canonicalize(directory.path())
        .expect("canonical temp dir")
        .display()
        .to_string();
    let registry = fixture_registry();
    registry.set_host_state(Some(capabilities::ExecutionMode::Trusted));
    let policy_one = capabilities::CapabilityPolicy::from_json(
        &serde_json::json!({
            "version": 1,
            "applets": {
                "worker.fixture": {
                    "capabilities": ["process.exec", "filesystem.read", "filesystem.write"],
                    "filesystem": {
                        "read": [&granted_root],
                        "write": [&granted_root]
                    }
                }
            }
        })
        .to_string(),
    )
    .expect("valid policy one");
    registry.set_host_state(Some(policy_one));

    let pool = WorkerPool::default();
    let fp_first = pool
        .policy_fingerprint_for(&registry, "worker.fixture")
        .expect("compute policy fingerprint")
        .expect("policy present");
    assert_eq!(pool.policy_fingerprint_compute_count(), 1);

    let cloned_registry = registry.clone();
    for _ in 0..10 {
        let fp = pool
            .policy_fingerprint_for(&cloned_registry, "worker.fixture")
            .expect("cached policy fingerprint")
            .expect("policy present");
        assert_eq!(fp, fp_first);
    }
    assert_eq!(
        pool.policy_fingerprint_compute_count(),
        1,
        "unchanged policy must reuse cached fingerprint"
    );

    let worker_launch = launch(&directory, "echo_input", registry.clone());
    for _ in 0..5 {
        let response = pool
            .invoke(worker_launch.clone(), request(b"ok"))
            .expect("worker invoke succeeds under cached policy");
        assert_eq!(response.output, b"ok");
    }
    assert_eq!(
        pool.policy_fingerprint_compute_count(),
        1,
        "ensure_policy_unchanged must hit the token/cache fast path"
    );

    let policy_two = capabilities::CapabilityPolicy::from_json(
        &serde_json::json!({
            "version": 1,
            "applets": {
                "worker.fixture": {
                    "capabilities": ["process.exec", "filesystem.read", "filesystem.write"],
                    "filesystem": {
                        "read": [&granted_root],
                        "write": [&granted_root]
                    },
                    "environment": ["FLOW_CACHE_CHECK"]
                }
            }
        })
        .to_string(),
    )
    .expect("valid policy two");
    registry.set_host_state(Some(policy_two));

    let fp_second = pool
        .policy_fingerprint_for(&registry, "worker.fixture")
        .expect("recomputed policy fingerprint")
        .expect("policy present");
    assert_ne!(fp_first, fp_second);
    assert_eq!(pool.policy_fingerprint_compute_count(), 2);

    let error = pool
        .invoke(worker_launch, request(b"stale"))
        .expect_err("launch prepared under old policy must be rejected");
    assert!(
        error.to_string().contains("policy changed"),
        "unexpected error: {error:#}"
    );
}

#[cfg(unix)]
#[test]
fn per_slot_sensitivity_history_survives_sibling_failure() {
    let directory = TempDir::new().expect("temporary directory");
    let script_path = directory.path().join("sens_worker.py");
    std::fs::write(
        &script_path,
        r#"import json, os, sys, time
barrier = sys.argv[1]
first_marker = sys.argv[2]
pid = os.getpid()
for line in sys.stdin.buffer:
    req = json.loads(line)
    mode = req["arguments"][0] if req["arguments"] else "ok"
    if mode == "pause":
        with open(first_marker, "w", encoding="ascii") as f:
            f.write(f"{pid}\n")
        deadline = time.monotonic() + 3.0
        while not os.path.exists(barrier) and time.monotonic() < deadline:
            time.sleep(0.01)
    elif mode == "fail_eof":
        with open(barrier, "w", encoding="ascii") as f:
            f.write("go\n")
        raise SystemExit(0)
    resp = {"id": req["id"], "status": 0, "output": list(b"ok")}
    sys.stdout.buffer.write(json.dumps(resp).encode("ascii") + b"\n")
    sys.stdout.buffer.flush()
"#,
    )
    .expect("write sensitivity worker fixture");

    let barrier = directory.path().join("fail_barrier");
    let first_marker = directory.path().join("first_ready");
    let registry = fixture_registry();
    registry.set_host_state(Some(capabilities::ExecutionMode::Trusted));
    let worker_launch = launch_with_binary(
        &directory,
        registry,
        python3(),
        vec![
            script_path.into_os_string(),
            barrier.clone().into_os_string(),
            first_marker.clone().into_os_string(),
        ],
    );
    let pool = Arc::new(
        WorkerPool::with_capacity(2)
            .expect("valid capacity")
            .with_per_identity_concurrency(2)
            .expect("valid concurrency"),
    );

    let secret_set = security::SensitivitySet::from_label(flow::contracts::Sensitivity::Secret);
    let mut pause_req = request(b"secret");
    pause_req.arguments = vec!["pause".to_owned()];
    pause_req.sensitivity = secret_set.clone();
    let t1_pool = Arc::clone(&pool);
    let t1_launch = worker_launch.clone();
    let t1 = thread::spawn(move || t1_pool.invoke(t1_launch, pause_req));

    let wait_deadline = Instant::now() + Duration::from_secs(3);
    while !first_marker.exists() && Instant::now() < wait_deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(first_marker.exists(), "first secret worker reached pause");

    // Second concurrent slot runs with Secret, then fails with EOF.
    let mut fail_req = request(b"secret");
    fail_req.arguments = vec!["fail_eof".to_owned()];
    fail_req.sensitivity = secret_set;
    assert!(pool.invoke(worker_launch.clone(), fail_req).is_err());

    // First secret worker finishes normally and stays retained with Secret history.
    assert_eq!(t1.join().expect("t1 thread").expect("t1 ok").output, b"ok");

    // Failing slot 2 must not have wiped slot 1's Secret sensitivity history.
    let mut public_req = request(b"public");
    public_req.sensitivity =
        security::SensitivitySet::from_label(flow::contracts::Sensitivity::Public);
    let rejected = pool
        .invoke(worker_launch, public_req)
        .expect_err("public call must still be rejected by surviving slot's secret history");
    assert!(rejected.to_string().contains("request was not started"));
}

#[cfg(feature = "graph")]
#[test]
fn isolated_like_preserves_capacity_concurrency_and_idle_timeout() {
    let pool = WorkerPool::with_capacity(6)
        .expect("valid capacity")
        .with_per_identity_concurrency(3)
        .expect("valid concurrency")
        .with_idle_timeout(Some(Duration::from_secs(12)))
        .expect("valid idle timeout");
    let isolated = pool.isolated_like();
    assert_eq!(isolated.capacity(), 6);
    assert_eq!(isolated.max_per_identity(), 3);
    assert_eq!(isolated.idle_timeout(), Some(Duration::from_secs(12)));
    assert_eq!(isolated.retained_worker_count(), 0);
}
