//! Named locks for programs (#348): try, wait with a timeout, probe, and release on drop.
//! These run on Windows and Unix; the locks are std file locks, which use flock on Unix and
//! LockFileEx on Windows.

use flow::agent::instance::{
    acquire_named_lock, named_lock_held, try_named_lock, validate_lock_name, LockMode,
    NamedLockRegistry, NamedLockWait,
};
use flow::applets::{
    execute_in_cwd, execute_with_context, AppletError, AppletErrorKind, ExecutionBudgetExceeded,
    ExecutionContext,
};
use flow::ast::{Invocation, Value as AstValue};
use flow::contracts::effects_are_read_only;
use flow::manifest::Registry;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

fn lock_dir(root: &Path) -> std::path::PathBuf {
    root.join("locks")
}

#[test]
fn try_takes_the_lock_and_dropping_the_handle_releases_it() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = lock_dir(root.path());

    let held = try_named_lock(&dir, "theme-set", LockMode::Exclusive)
        .expect("try")
        .expect("a free lock is acquired");
    assert_eq!(held.name(), "theme-set");
    assert_eq!(held.mode(), LockMode::Exclusive);
    assert!(named_lock_held(&dir, "theme-set").expect("probe"));

    assert!(
        try_named_lock(&dir, "theme-set", LockMode::Exclusive)
            .expect("second try")
            .is_none(),
        "a second try must see the lock busy"
    );

    drop(held);
    assert!(!named_lock_held(&dir, "theme-set").expect("probe after drop"));
    assert!(try_named_lock(&dir, "theme-set", LockMode::Exclusive)
        .expect("try after drop")
        .is_some());
}

#[test]
fn a_stale_lock_file_with_no_holder_never_blocks() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = lock_dir(root.path());
    fs::create_dir_all(&dir).expect("create dir");
    fs::write(dir.join("stale.lock"), b"left by a crashed run").expect("write stale file");

    assert!(!named_lock_held(&dir, "stale").expect("probe stale"));
    assert!(try_named_lock(&dir, "stale", LockMode::Exclusive)
        .expect("try stale")
        .is_some());
}

#[test]
fn probe_never_creates_a_missing_lock_file() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = lock_dir(root.path());

    assert!(!named_lock_held(&dir, "absent").expect("probe absent"));
    assert!(!dir.join("absent.lock").exists());
}

#[test]
fn shared_holders_coexist_and_block_an_exclusive_try() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = lock_dir(root.path());

    let first = try_named_lock(&dir, "reader", LockMode::Shared)
        .expect("first shared")
        .expect("first shared acquired");
    let second = try_named_lock(&dir, "reader", LockMode::Shared)
        .expect("second shared")
        .expect("second shared acquired alongside the first");
    assert!(
        try_named_lock(&dir, "reader", LockMode::Exclusive)
            .expect("exclusive try")
            .is_none(),
        "an exclusive try must not succeed while shared holders exist"
    );
    assert!(named_lock_held(&dir, "reader").expect("probe shared"));

    drop(first);
    drop(second);
    assert!(try_named_lock(&dir, "reader", LockMode::Exclusive)
        .expect("exclusive after shared")
        .is_some());
}

#[test]
fn waiting_acquire_with_zero_wait_makes_one_attempt() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = lock_dir(root.path());
    let _held = try_named_lock(&dir, "busy", LockMode::Exclusive)
        .expect("try")
        .expect("acquired");

    match acquire_named_lock(&dir, "busy", LockMode::Exclusive, Duration::ZERO).expect("acquire") {
        NamedLockWait::TimedOut { .. } => {}
        NamedLockWait::Acquired { .. } => panic!("a busy lock must not be acquired"),
    }
}

#[test]
fn waiting_acquire_times_out_on_a_busy_lock() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = lock_dir(root.path());
    let _held = try_named_lock(&dir, "busy", LockMode::Exclusive)
        .expect("try")
        .expect("acquired");

    let wait = Duration::from_millis(120);
    match acquire_named_lock(&dir, "busy", LockMode::Exclusive, wait).expect("acquire") {
        NamedLockWait::TimedOut { waited } => assert!(waited >= wait),
        NamedLockWait::Acquired { .. } => panic!("a busy lock must time out"),
    }
}

#[test]
fn waiting_acquire_takes_the_lock_once_the_holder_releases_it() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = lock_dir(root.path());
    let held = try_named_lock(&dir, "handoff", LockMode::Exclusive)
        .expect("try")
        .expect("acquired");

    let releaser = thread::spawn(move || {
        thread::sleep(Duration::from_millis(80));
        drop(held);
    });
    match acquire_named_lock(
        &dir,
        "handoff",
        LockMode::Exclusive,
        Duration::from_secs(30),
    )
    .expect("acquire")
    {
        NamedLockWait::Acquired { lock, waited } => {
            assert!(waited >= Duration::from_millis(60));
            assert_eq!(lock.name(), "handoff");
        }
        NamedLockWait::TimedOut { .. } => panic!("the lock was released well inside the wait"),
    }
    releaser.join().expect("releaser thread");
}

#[test]
fn twenty_parallel_tries_let_only_one_holder_run_at_a_time() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = Arc::new(lock_dir(root.path()));
    let barrier = Arc::new(Barrier::new(20));
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let winners = Arc::new(AtomicUsize::new(0));

    let workers: Vec<_> = (0..20)
        .map(|_| {
            let (dir, barrier, active, peak, winners) = (
                Arc::clone(&dir),
                Arc::clone(&barrier),
                Arc::clone(&active),
                Arc::clone(&peak),
                Arc::clone(&winners),
            );
            thread::spawn(move || {
                barrier.wait();
                if let Some(lock) =
                    try_named_lock(&dir, "debounce", LockMode::Exclusive).expect("try")
                {
                    winners.fetch_add(1, Ordering::SeqCst);
                    let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    thread::sleep(Duration::from_millis(30));
                    active.fetch_sub(1, Ordering::SeqCst);
                    drop(lock);
                }
            })
        })
        .collect();
    for worker in workers {
        worker.join().expect("worker thread");
    }

    assert_eq!(
        peak.load(Ordering::SeqCst),
        1,
        "never more than one holder at once"
    );
    assert!(winners.load(Ordering::SeqCst) >= 1, "at least one try wins");
}

#[test]
fn twenty_parallel_waiting_acquires_serialize_every_critical_section() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = Arc::new(lock_dir(root.path()));
    let barrier = Arc::new(Barrier::new(20));
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let completed = Arc::new(AtomicUsize::new(0));

    let workers: Vec<_> = (0..20)
        .map(|_| {
            let (dir, barrier, active, peak, completed) = (
                Arc::clone(&dir),
                Arc::clone(&barrier),
                Arc::clone(&active),
                Arc::clone(&peak),
                Arc::clone(&completed),
            );
            thread::spawn(move || {
                barrier.wait();
                match acquire_named_lock(
                    &dir,
                    "reload",
                    LockMode::Exclusive,
                    Duration::from_secs(60),
                )
                .expect("acquire")
                {
                    NamedLockWait::Acquired { lock, .. } => {
                        let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                        peak.fetch_max(now, Ordering::SeqCst);
                        thread::sleep(Duration::from_millis(5));
                        active.fetch_sub(1, Ordering::SeqCst);
                        completed.fetch_add(1, Ordering::SeqCst);
                        drop(lock);
                    }
                    NamedLockWait::TimedOut { .. } => panic!("a 60 second wait must not time out"),
                }
            })
        })
        .collect();
    for worker in workers {
        worker.join().expect("worker thread");
    }

    assert_eq!(
        peak.load(Ordering::SeqCst),
        1,
        "critical sections never overlap"
    );
    assert_eq!(
        completed.load(Ordering::SeqCst),
        20,
        "every waiter runs its section"
    );
}

#[test]
fn invalid_names_are_refused_and_create_no_file() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = lock_dir(root.path());

    // 251 bytes: one more than the longest name whose lock file name fits in 255 bytes.
    let too_long = "x".repeat(251);
    let refused = [
        "",
        "../escape",
        "a/b",
        "a\\b",
        "..",
        ".hidden",
        "trailing.",
        "has space",
        "semi;colon",
        "non\u{e9}ascii",
        "CON",
        "nul.txt",
        "lpt1",
        too_long.as_str(),
    ];
    for name in refused {
        assert!(
            validate_lock_name(name).is_err(),
            "name {name:?} must be refused"
        );
        assert!(
            try_named_lock(&dir, name, LockMode::Exclusive).is_err(),
            "try must refuse {name:?}"
        );
    }
    assert!(!root.path().join("escape.lock").exists());
    assert!(named_lock_held(&dir, "../escape").is_err());
}

#[test]
fn accepted_names_are_single_components_inside_the_directory() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = lock_dir(root.path());

    let longest = "n".repeat(250);
    for name in ["theme-set", "x.lock", "a_b-9", "0", longest.as_str()] {
        validate_lock_name(name).expect("valid name");
        let lock = try_named_lock(&dir, name, LockMode::Exclusive)
            .expect("try")
            .expect("free lock");
        drop(lock);
        let created = fs::read_dir(&dir)
            .expect("read lock dir")
            .filter_map(|entry| entry.ok().map(|entry| entry.file_name()))
            .any(|file| file.to_string_lossy() == format!("{name}.lock"));
        assert!(
            created,
            "{name} must create {name}.lock inside the directory"
        );
    }
}

#[test]
fn a_spawned_child_does_not_keep_the_lock_after_the_parent_releases_it() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = lock_dir(root.path());
    let held = try_named_lock(&dir, "spawn", LockMode::Exclusive)
        .expect("try")
        .expect("acquired");

    #[cfg(unix)]
    let mut child = Command::new("sleep")
        .arg("30")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn child");
    #[cfg(windows)]
    let mut child = Command::new("cmd")
        .args(["/C", "ping", "-n", "31", "127.0.0.1"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn child");

    drop(held);
    let probe = named_lock_held(&dir, "spawn");
    let _ = child.kill();
    let _ = child.wait();
    assert!(
        !probe.expect("probe after child spawned"),
        "the child must not hold the lock"
    );
}

fn call_lock_applet(operation: &str, args: Value, cwd: &Path) -> Result<Value, AppletError> {
    let map: Map<String, Value> = args.as_object().cloned().unwrap_or_default();
    execute_in_cwd(operation, &map, b"", cwd)
}

fn lock_invocation(operation: &str, params: &[(&str, AstValue)]) -> Invocation {
    Invocation {
        operation: operation.to_owned(),
        direct: false,
        discard_stderr: false,
        parameters: params
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect::<BTreeMap<_, _>>(),
        binding: Some("result".to_owned()),
        cache: false,
        sensitive_binding: false,
        status_binding: None,
        result_binding: None,
        retry: None,
        timeout_ms: None,
        kill_after_ms: None,
        timeout_signal: None,
    }
}

#[test]
fn lock_applets_try_probe_prevent_double_acquire_and_release_idempotently() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = lock_dir(root.path());
    let dir_str = dir.to_string_lossy().into_owned();
    let name = "applet-basic";

    assert_eq!(
        call_lock_applet(
            "lock.held",
            json!({"name": name, "dir": dir_str}),
            root.path()
        )
        .expect("held absent"),
        json!(false)
    );
    assert!(
        !dir.join(format!("{name}.lock")).exists(),
        "lock.held must not create a missing lock file"
    );

    let first = call_lock_applet(
        "lock.try",
        json!({"name": name, "dir": dir_str}),
        root.path(),
    )
    .expect("first try");
    assert_eq!(first["acquired"], json!(true));
    assert_eq!(first["name"], json!(name));
    assert_eq!(first["mode"], json!("exclusive"));
    assert_eq!(first["wait_ms"], json!(0));
    assert!(first["path"]
        .as_str()
        .expect("path string")
        .ends_with("applet-basic.lock"));

    assert_eq!(
        call_lock_applet(
            "lock.held",
            json!({"name": name, "dir": dir_str}),
            root.path()
        )
        .expect("held while owned"),
        json!(true)
    );

    let second = call_lock_applet(
        "lock.try",
        json!({"name": name, "dir": dir_str}),
        root.path(),
    )
    .expect("second try");
    assert_eq!(second["acquired"], json!(false));
    assert_eq!(second["wait_ms"], json!(0));
    assert_eq!(
        call_lock_applet(
            "lock.held",
            json!({"name": name, "dir": dir_str}),
            root.path()
        )
        .expect("still held after rejected double acquire"),
        json!(true)
    );

    let released = call_lock_applet(
        "lock.release",
        json!({"name": name, "dir": dir_str}),
        root.path(),
    )
    .expect("release");
    assert_eq!(released, json!({"released": true, "name": name}));
    assert_eq!(
        call_lock_applet(
            "lock.held",
            json!({"name": name, "dir": dir_str}),
            root.path()
        )
        .expect("held after release"),
        json!(false)
    );

    let released_again = call_lock_applet(
        "lock.release",
        json!({"name": name, "dir": dir_str}),
        root.path(),
    )
    .expect("second release");
    assert_eq!(released_again, json!({"released": false, "name": name}));
}

#[test]
fn lock_applets_handle_shared_vs_exclusive_modes() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = lock_dir(root.path());
    let dir_str = dir.to_string_lossy().into_owned();
    let name = "applet-shared";

    let external_shared = try_named_lock(&dir, name, LockMode::Shared)
        .expect("external shared")
        .expect("external shared acquired");

    let excl = call_lock_applet(
        "lock.try",
        json!({"name": name, "mode": "exclusive", "dir": dir_str}),
        root.path(),
    )
    .expect("exclusive try against shared");
    assert_eq!(excl["acquired"], json!(false));

    let shared = call_lock_applet(
        "lock.try",
        json!({"name": name, "mode": "shared", "dir": dir_str}),
        root.path(),
    )
    .expect("shared try against shared");
    assert_eq!(shared["acquired"], json!(true));
    assert_eq!(shared["mode"], json!("shared"));

    drop(external_shared);
    assert!(
        try_named_lock(&dir, name, LockMode::Exclusive)
            .expect("external excl while applet holds shared")
            .is_none(),
        "applet shared lock must block external exclusive lock"
    );

    let released = call_lock_applet(
        "lock.release",
        json!({"name": name, "dir": dir_str}),
        root.path(),
    )
    .expect("release shared");
    assert_eq!(released["released"], json!(true));
    assert!(try_named_lock(&dir, name, LockMode::Exclusive)
        .expect("external excl after release")
        .is_some());
}

#[test]
fn lock_acquire_applet_times_out_and_hands_off() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = lock_dir(root.path());
    let dir_str = dir.to_string_lossy().into_owned();
    let name = "applet-acquire";

    let holder = try_named_lock(&dir, name, LockMode::Exclusive)
        .expect("holder")
        .expect("holder acquired");

    let timed_out = call_lock_applet(
        "lock.acquire",
        json!({"name": name, "timeout_ms": 80, "dir": dir_str}),
        root.path(),
    )
    .expect("acquire timeout");
    assert_eq!(timed_out["acquired"], json!(false));
    assert!(
        timed_out["wait_ms"].as_u64().expect("wait_ms") >= 60,
        "wait_ms must reflect the wait duration: {timed_out}"
    );

    let releaser = thread::spawn(move || {
        thread::sleep(Duration::from_millis(60));
        drop(holder);
    });
    let acquired = call_lock_applet(
        "lock.acquire",
        json!({"name": name, "timeout_ms": 5000, "dir": dir_str}),
        root.path(),
    )
    .expect("acquire handoff");
    releaser.join().expect("releaser");
    assert_eq!(acquired["acquired"], json!(true));
    assert_eq!(acquired["name"], json!(name));
    assert_eq!(acquired["mode"], json!("exclusive"));

    assert_eq!(
        call_lock_applet(
            "lock.held",
            json!({"name": name, "dir": dir_str}),
            root.path()
        )
        .expect("held after acquire"),
        json!(true)
    );
    let released = call_lock_applet(
        "lock.release",
        json!({"name": name, "dir": dir_str}),
        root.path(),
    )
    .expect("release after acquire");
    assert_eq!(released["released"], json!(true));
}

#[test]
fn lock_acquire_applet_honors_cooperative_cancellation_while_waiting() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = lock_dir(root.path());
    let name = "applet-cancel";
    let _holder = try_named_lock(&dir, name, LockMode::Exclusive)
        .expect("holder")
        .expect("holder acquired");

    let args: Map<String, Value> = json!({
        "name": name,
        "timeout_ms": 10_000,
        "dir": dir.to_string_lossy(),
    })
    .as_object()
    .cloned()
    .unwrap();

    let cancelled = Arc::new(AtomicBool::new(false));
    let flag_for_thread = Arc::clone(&cancelled);
    let trigger = thread::spawn(move || {
        thread::sleep(Duration::from_millis(50));
        flag_for_thread.store(true, Ordering::SeqCst);
    });
    let checkpoint = || {
        if cancelled.load(Ordering::SeqCst) {
            Err(ExecutionBudgetExceeded::Cancelled)
        } else {
            Ok(())
        }
    };
    let context = ExecutionContext::new(&checkpoint);
    let err = execute_with_context("lock.acquire", &args, b"", root.path(), &context)
        .expect_err("wait must abort on cancellation");
    trigger.join().expect("trigger");
    assert_eq!(err.kind, AppletErrorKind::Cancelled);
}

#[test]
fn lock_applets_reject_invalid_names_modes_dirs_and_timeouts() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = lock_dir(root.path());
    let dir_str = dir.to_string_lossy().into_owned();

    for op in ["lock.try", "lock.acquire", "lock.held", "lock.release"] {
        let err = call_lock_applet(
            op,
            json!({"name": "../escape", "dir": dir_str}),
            root.path(),
        )
        .expect_err("invalid name must fail");
        assert_eq!(err.code, "invalid_request", "{op}: {err}");

        let err = call_lock_applet(
            op,
            json!({"name": "ok", "dir": "relative/dir"}),
            root.path(),
        )
        .expect_err("relative dir must fail");
        assert_eq!(err.code, "invalid_request", "{op}: {err}");
    }

    let err = call_lock_applet(
        "lock.try",
        json!({"name": "ok", "mode": "bogus", "dir": dir_str}),
        root.path(),
    )
    .expect_err("invalid mode must fail");
    assert_eq!(err.code, "invalid_request");

    let err = call_lock_applet(
        "lock.acquire",
        json!({"name": "ok", "timeout_ms": 86_400_001, "dir": dir_str}),
        root.path(),
    )
    .expect_err("excessive timeout must fail");
    assert_eq!(err.code, "invalid_request");
}

#[test]
fn twenty_way_registry_contention_maintains_mutual_exclusion() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = Arc::new(lock_dir(root.path()));
    let registry = Arc::new(NamedLockRegistry::new());
    let barrier = Arc::new(Barrier::new(20));
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let completed = Arc::new(AtomicUsize::new(0));

    let workers: Vec<_> = (0..20)
        .map(|_| {
            let (dir, registry, barrier, active, peak, completed) = (
                Arc::clone(&dir),
                Arc::clone(&registry),
                Arc::clone(&barrier),
                Arc::clone(&active),
                Arc::clone(&peak),
                Arc::clone(&completed),
            );
            thread::spawn(move || {
                barrier.wait();
                let attempt = registry
                    .hold_acquire(&dir, "reg-20", LockMode::Exclusive, Duration::from_secs(60))
                    .expect("hold_acquire");
                assert!(attempt.acquired, "60s wait must acquire");
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(5));
                active.fetch_sub(1, Ordering::SeqCst);
                completed.fetch_add(1, Ordering::SeqCst);
                assert!(
                    registry
                        .release_held(&dir, "reg-20")
                        .expect("release_held")
                        .released
                );
            })
        })
        .collect();
    for worker in workers {
        worker.join().expect("worker");
    }

    assert_eq!(peak.load(Ordering::SeqCst), 1);
    assert_eq!(completed.load(Ordering::SeqCst), 20);
    assert!(!registry.is_held(&dir, "reg-20").expect("final probe"));
}

#[cfg(unix)]
#[test]
fn unix_sigkill_holder_helper() {
    let Some(dir) = std::env::var_os("EXECUTE_348_SIGKILL_DIR") else {
        return;
    };
    let name = std::env::var("EXECUTE_348_SIGKILL_NAME").expect("helper lock name");
    let _held = try_named_lock(Path::new(&dir), &name, LockMode::Exclusive)
        .expect("helper try")
        .expect("helper acquires free lock");
    use std::io::Write;
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(b"locked\n").expect("write ready");
    stdout.flush().expect("flush ready");
    loop {
        thread::sleep(Duration::from_secs(60));
    }
}

#[cfg(unix)]
#[test]
fn unix_sigkill_of_holder_releases_the_lock() {
    use std::io::{BufRead, BufReader};
    let root = tempfile::tempdir().expect("tempdir");
    let dir = lock_dir(root.path());
    let mut child = Command::new(std::env::current_exe().expect("current_exe"))
        .args(["--exact", "unix_sigkill_holder_helper", "--nocapture"])
        .env("EXECUTE_348_SIGKILL_DIR", &dir)
        .env("EXECUTE_348_SIGKILL_NAME", "crash")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn holder child");

    let stdout = child.stdout.take().expect("child stdout");
    let mut reader = BufReader::new(stdout);
    let mut ready = false;
    let mut line = String::new();
    while reader.read_line(&mut line).expect("read helper stdout") > 0 {
        if line.trim() == "locked" {
            ready = true;
            break;
        }
        line.clear();
    }
    assert!(ready, "holder child must signal that it holds the lock");
    assert!(named_lock_held(&dir, "crash").expect("probe while alive"));
    assert!(try_named_lock(&dir, "crash", LockMode::Exclusive)
        .expect("try while alive")
        .is_none());

    // On Unix, Child::kill sends SIGKILL so no Drop handler runs in the holder.
    child.kill().expect("SIGKILL holder");
    let _ = child.wait().expect("reap holder");

    assert!(!named_lock_held(&dir, "crash").expect("probe after SIGKILL"));
    assert!(try_named_lock(&dir, "crash", LockMode::Exclusive)
        .expect("try after SIGKILL")
        .is_some());
}

#[cfg(unix)]
#[test]
fn unix_registry_lock_is_not_inherited_by_spawned_child() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = lock_dir(root.path());
    let registry = NamedLockRegistry::new();
    let attempt = registry
        .hold_try(&dir, "cloexec", LockMode::Exclusive)
        .expect("hold_try");
    assert!(attempt.acquired);

    let mut child = Command::new("/bin/sh")
        .args(["-c", "sleep 30"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn /bin/sh child");

    assert!(
        registry
            .release_held(&dir, "cloexec")
            .expect("release")
            .released
    );
    let probe = registry.is_held(&dir, "cloexec");
    let reacquire = registry.hold_try(&dir, "cloexec", LockMode::Exclusive);
    let _ = child.kill();
    let _ = child.wait();

    assert!(!probe.expect("probe while child lives"));
    assert!(reacquire.expect("reacquire while child lives").acquired);
    assert!(
        registry
            .release_held(&dir, "cloexec")
            .expect("final release")
            .released
    );
}

#[cfg(feature = "agent-advisory")]
#[test]
fn what_if_takes_no_named_lock() {
    let root = tempfile::tempdir().expect("tempdir");
    let manifests = root.path().join("manifests");
    fs::create_dir_all(&manifests).expect("create manifest dir");
    let repo_manifests = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");
    for file in [
        "core.lock_try.json",
        "core.lock_acquire.json",
        "core.lock_held.json",
        "core.lock_release.json",
    ] {
        fs::copy(repo_manifests.join(file), manifests.join(file)).expect("copy manifest");
    }

    let dir = lock_dir(root.path());
    let quoted_dir = serde_json::to_string(&dir.to_string_lossy().into_owned()).expect("quote dir");
    let source = root.path().join("lock.program");
    fs::write(
        &source,
        format!("run lock.try with name \"what-if-lock\" and dir {quoted_dir} as result\n"),
    )
    .expect("write program");

    let output = Command::new(env!("CARGO_BIN_EXE_execute"))
        .arg("run")
        .arg(&source)
        .arg("--manifest-dir")
        .arg(&manifests)
        .arg("--what-if")
        .output()
        .expect("run --what-if");
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !dir.join("what-if-lock.lock").exists(),
        "--what-if must not create the lock file"
    );
    assert!(
        !named_lock_held(&dir, "what-if-lock").expect("probe"),
        "--what-if must not hold the lock"
    );
}

#[test]
fn lock_manifests_validate_and_declare_accurate_effects() {
    let root = tempfile::tempdir().expect("tempdir");
    let manifests_dir = root.path().join("manifests");
    fs::create_dir_all(&manifests_dir).expect("create manifests dir");
    let repo_manifests = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");
    let files = [
        "core.lock_try.json",
        "core.lock_acquire.json",
        "core.lock_held.json",
        "core.lock_release.json",
    ];
    for file in files {
        let raw = fs::read_to_string(repo_manifests.join(file)).expect("read manifest");
        let parsed: Value = serde_json::from_str(&raw).expect("parse manifest json");
        let params = parsed["parameters"].as_object().expect("parameters object");
        let inputs = parsed["contract"]["ports"]["inputs"]
            .as_object()
            .expect("ports.inputs object");
        assert_eq!(
            params.len(),
            inputs.len(),
            "{file}: inputs must match parameters 1:1"
        );
        for (param_name, spec) in params {
            assert_ne!(
                spec["type"],
                json!("text"),
                "{file}: parameter {param_name} must use \"string\", not \"text\""
            );
            assert!(
                inputs.contains_key(param_name),
                "{file}: missing input port for {param_name}"
            );
        }
        let mut expected_output = parsed["contract"]["output"].clone();
        expected_output
            .as_object_mut()
            .expect("output object")
            .remove("encoding");
        assert_eq!(
            expected_output, parsed["contract"]["ports"]["outputs"]["value"]["schema"],
            "{file}: contract.output must match contract.ports.outputs.value.schema"
        );
        fs::write(manifests_dir.join(file), raw).expect("copy manifest");
    }

    let registry = Registry::load(&manifests_dir).expect("load lock manifests");

    let valid_calls = [
        lock_invocation(
            "lock.try",
            &[
                ("name", AstValue::String("theme-set".into())),
                ("mode", AstValue::String("exclusive".into())),
            ],
        ),
        lock_invocation(
            "lock.acquire",
            &[
                ("name", AstValue::String("theme-set".into())),
                ("mode", AstValue::String("shared".into())),
                ("timeout_ms", AstValue::Integer(500)),
            ],
        ),
        lock_invocation(
            "lock.held",
            &[("name", AstValue::String("theme-set".into()))],
        ),
        lock_invocation(
            "lock.release",
            &[("name", AstValue::String("theme-set".into()))],
        ),
    ];
    for call in &valid_calls {
        let manifest = registry.resolve_call(call).expect("resolve call");
        manifest.validate(call).expect("validate call");
        let contract = manifest.execution_contract().expect("execution contract");
        if call.operation == "lock.held" {
            assert!(
                effects_are_read_only(&contract.effects),
                "lock.held must be read-only"
            );
        } else {
            assert!(
                !effects_are_read_only(&contract.effects),
                "{} must declare a non-read-only lock effect",
                call.operation
            );
            assert!(
                contract.effects.iter().any(|e| e == "filesystem.lock"),
                "{} must declare filesystem.lock",
                call.operation
            );
        }
    }

    let bad_mode = lock_invocation(
        "lock.try",
        &[
            ("name", AstValue::String("theme-set".into())),
            ("mode", AstValue::String("invalid".into())),
        ],
    );
    let manifest = registry.resolve_call(&bad_mode).expect("resolve lock.try");
    assert!(
        manifest.validate(&bad_mode).is_err(),
        "invalid mode must fail validation"
    );
}
