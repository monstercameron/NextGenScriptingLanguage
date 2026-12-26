//! Integration tests for GitHub issue #547: durable wall-clock deadline
//! support on `time.sleep` and `wait.until`, plus manifest invariants.

use flow::applets::{
    self, AppletError, AppletErrorKind, ExecutionBudgetExceeded, ExecutionContext,
};
use flow::ast::StepKind;
use flow::manifest::Registry;
use flow::parser;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static CLOCK_LOCK: Mutex<()> = Mutex::new(());

struct PinnedClockGuard<'a> {
    _lock: MutexGuard<'a, ()>,
    previous: Option<String>,
}

impl<'a> PinnedClockGuard<'a> {
    fn pin_seconds(epoch_s: i64) -> Self {
        let lock = CLOCK_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let previous = std::env::var("EXECUTE_NOW").ok();
        std::env::set_var("EXECUTE_NOW", epoch_s.to_string());
        Self {
            _lock: lock,
            previous,
        }
    }

    fn real_clock() -> Self {
        let lock = CLOCK_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let previous = std::env::var("EXECUTE_NOW").ok();
        std::env::remove_var("EXECUTE_NOW");
        Self {
            _lock: lock,
            previous,
        }
    }
}

impl Drop for PinnedClockGuard<'_> {
    fn drop(&mut self) {
        match &self.previous {
            Some(value) => std::env::set_var("EXECUTE_NOW", value),
            None => std::env::remove_var("EXECUTE_NOW"),
        }
    }
}

fn call_sleep(args: Value) -> Result<Value, AppletError> {
    applets::execute("time.sleep", args.as_object().unwrap(), b"")
}

fn call_sleep_ctx(args: Value, ctx: &ExecutionContext<'_>) -> Result<Value, AppletError> {
    applets::execute_with_context(
        "time.sleep",
        args.as_object().unwrap(),
        b"",
        Path::new("."),
        ctx,
    )
}

fn call_wait(args: Value, cwd: &Path) -> Result<Value, AppletError> {
    applets::execute_in_cwd("wait.until", args.as_object().unwrap(), b"", cwd)
}

fn call_wait_ctx(
    args: Value,
    cwd: &Path,
    ctx: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    applets::execute_with_context("wait.until", args.as_object().unwrap(), b"", cwd, ctx)
}

fn real_now_ms() -> i64 {
    let duration = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    i64::try_from(duration.as_millis()).unwrap()
}

fn load_manifest_json(name: &str) -> (String, Value) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("manifests")
        .join(name);
    let raw = fs::read_to_string(&path).unwrap();
    let parsed: Value = serde_json::from_str(&raw).unwrap();
    (raw, parsed)
}

fn validate_program(manifest_name: &str, applet_name: &str, source: &str) -> Result<(), String> {
    let (raw, _) = load_manifest_json(manifest_name);
    let registry = Registry::from_sources(&[raw]).unwrap();
    let manifest = registry.resolve(applet_name).unwrap();
    let program = parser::parse(source).unwrap();
    let StepKind::Invoke { call, .. } = &program.steps[0].kind else {
        panic!("expected invocation step in {source:?}");
    };
    manifest.validate(call).map_err(|err| err.to_string())
}

#[test]
fn time_sleep_until_epoch_ms_past_and_zero_remaining_return_immediately() {
    let pinned_s = 1_800_000_000_i64;
    let pinned_ms = pinned_s * 1_000;
    let _clock = PinnedClockGuard::pin_seconds(pinned_s);

    // Deadline strictly in the past returns immediately.
    let started = Instant::now();
    let past = call_sleep(json!({ "until_epoch_ms": pinned_ms - 60_000 })).unwrap();
    assert_eq!(past, Value::Bool(true));
    assert!(started.elapsed() < Duration::from_secs(2));

    // Zero remaining (deadline == now) returns immediately.
    let started = Instant::now();
    let exact = call_sleep(json!({ "until_epoch_ms": pinned_ms })).unwrap();
    assert_eq!(exact, Value::Bool(true));
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[test]
fn time_sleep_until_epoch_ms_waits_for_future_deadline() {
    let _clock = PinnedClockGuard::real_clock();
    let target = real_now_ms() + 35;
    let started = Instant::now();
    let result = call_sleep(json!({ "until_epoch_ms": target })).unwrap();
    assert_eq!(result, Value::Bool(true));
    assert!(started.elapsed() >= Duration::from_millis(15));
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn time_sleep_until_epoch_ms_validates_types_bounds_and_exclusivity() {
    let pinned_s = 1_800_000_000_i64;
    let pinned_ms = pinned_s * 1_000;
    let _clock = PinnedClockGuard::pin_seconds(pinned_s);

    // Exceeding the 24-hour bound fails closed.
    let err = call_sleep(json!({ "until_epoch_ms": pinned_ms + 86_400_001 })).unwrap_err();
    assert_eq!(err.code, "invalid_request");
    assert_eq!(err.kind, AppletErrorKind::Permanent);

    // Non-integer types fail closed.
    for bad in [
        json!("1800000000000"),
        json!(1.5),
        json!(true),
        json!(null),
        json!([]),
        json!({}),
    ] {
        let err = call_sleep(json!({ "until_epoch_ms": bad })).unwrap_err();
        assert_eq!(err.code, "invalid_request", "bad={bad}");
        assert_eq!(err.kind, AppletErrorKind::Permanent, "bad={bad}");
    }

    // Mutually exclusive with deadline_ms, milliseconds, and seconds.
    for conflict in [
        json!({ "until_epoch_ms": pinned_ms, "deadline_ms": pinned_ms }),
        json!({ "until_epoch_ms": pinned_ms, "milliseconds": 1 }),
        json!({ "until_epoch_ms": pinned_ms, "seconds": 0 }),
        json!({ "until_epoch_ms": pinned_ms, "deadline_ms": pinned_ms, "milliseconds": 0 }),
    ] {
        let err = call_sleep(conflict.clone()).unwrap_err();
        assert_eq!(err.code, "invalid_request", "conflict={conflict}");
    }

    // Existing parameters remain 100% backwards-compatible.
    assert_eq!(
        call_sleep(json!({ "milliseconds": 0 })).unwrap(),
        json!(true)
    );
    assert_eq!(call_sleep(json!({ "seconds": 0 })).unwrap(), json!(true));
    assert_eq!(
        call_sleep(json!({ "deadline_ms": pinned_ms })).unwrap(),
        json!(true)
    );
}

#[test]
fn wait_until_resumes_across_simulated_restarts_with_deadline_and_started_at() {
    let dir = tempfile::tempdir().unwrap();
    let start_s = 1_800_000_000_i64;
    let start_ms = start_s * 1_000;
    let deadline_ms = start_ms + 3_600_000; // 1 hour later
    let absent = dir.path().join("never.ready");

    // Simulate restart at +70 minutes (past the 1-hour deadline): returns immediately.
    {
        let _clock = PinnedClockGuard::pin_seconds(start_s + 4_200);
        let started = Instant::now();
        let res = call_wait(
            json!({
                "probe": "file_exists",
                "path": absent,
                "deadline_epoch_ms": deadline_ms,
            }),
            dir.path(),
        )
        .unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(res["ready"], false);
        assert_eq!(res["waited_ms"], 0);
        assert_eq!(res["elapsed_ms"], 0);
        assert_eq!(res["remaining_ms"], 0);
        assert_eq!(res["deadline_epoch_ms"], deadline_ms);
        assert_eq!(res["resumed"], true);

        // Same resume using started_at_epoch_ms + timeout_ms.
        let res_started = call_wait(
            json!({
                "probe": "file_exists",
                "path": absent,
                "started_at_epoch_ms": start_ms,
                "timeout_ms": 3_600_000,
            }),
            dir.path(),
        )
        .unwrap();
        assert_eq!(res_started["ready"], false);
        assert_eq!(res_started["waited_ms"], 0);
        assert_eq!(res_started["elapsed_ms"], 0);
        assert_eq!(res_started["remaining_ms"], 0);
        assert_eq!(res_started["deadline_epoch_ms"], deadline_ms);
        assert_eq!(res_started["resumed"], true);
    }

    // Simulate target appearing while down: past deadline still detects readiness immediately.
    let present = dir.path().join("arrived.ready");
    fs::write(&present, b"ok").unwrap();
    {
        let _clock = PinnedClockGuard::pin_seconds(start_s + 4_200);
        let res = call_wait(
            json!({
                "probe": "file_exists",
                "path": present,
                "deadline_epoch_ms": deadline_ms,
            }),
            dir.path(),
        )
        .unwrap();
        assert_eq!(res["ready"], true);
        assert_eq!(res["waited_ms"], 0);
        assert_eq!(res["elapsed_ms"], 0);
        assert_eq!(res["remaining_ms"], 0);
        assert_eq!(res["deadline_epoch_ms"], deadline_ms);
        assert_eq!(res["resumed"], true);
    }

    // Fresh invocation using started_at_epoch_ms == now reports resumed: false.
    {
        let _clock = PinnedClockGuard::pin_seconds(start_s);
        let res = call_wait(
            json!({
                "probe": "file_exists",
                "path": present,
                "started_at_epoch_ms": start_ms,
                "timeout_ms": 3_600_000,
            }),
            dir.path(),
        )
        .unwrap();
        assert_eq!(res["ready"], true);
        assert_eq!(res["deadline_epoch_ms"], deadline_ms);
        assert_eq!(res["resumed"], false);
        assert!(res["remaining_ms"].as_u64().unwrap() <= 3_600_000);
    }

    // Legacy timeout_ms and deadline_ms preserve their original output shape.
    {
        let _clock = PinnedClockGuard::pin_seconds(start_s);
        let legacy_timeout = call_wait(
            json!({
                "probe": "file_exists",
                "path": absent,
                "timeout_ms": 0,
            }),
            dir.path(),
        )
        .unwrap();
        assert_eq!(legacy_timeout["ready"], false);
        assert!(legacy_timeout.get("elapsed_ms").is_none());
        assert!(legacy_timeout.get("resumed").is_none());

        let legacy_deadline = call_wait(
            json!({
                "probe": "file_exists",
                "path": absent,
                "deadline_ms": start_ms,
            }),
            dir.path(),
        )
        .unwrap();
        assert_eq!(legacy_deadline["ready"], false);
        assert!(legacy_deadline.get("elapsed_ms").is_none());
        assert!(legacy_deadline.get("resumed").is_none());
    }
}

#[test]
fn wait_until_deadline_epoch_ms_waits_for_event_and_times_out_cleanly() {
    let _clock = PinnedClockGuard::real_clock();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("event.flag");

    let writer_path = target.clone();
    let writer = thread::spawn(move || {
        thread::sleep(Duration::from_millis(35));
        fs::write(&writer_path, b"ready").unwrap();
    });
    let ready_deadline = real_now_ms() + 1_500;
    let ready_res = call_wait(
        json!({
            "probe": "file_exists",
            "path": target,
            "interval_ms": 10,
            "deadline_epoch_ms": ready_deadline,
        }),
        dir.path(),
    )
    .unwrap();
    writer.join().unwrap();
    assert_eq!(ready_res["ready"], true);
    assert_eq!(ready_res["resumed"], true);
    assert_eq!(ready_res["deadline_epoch_ms"], ready_deadline);
    assert_eq!(ready_res["waited_ms"], ready_res["elapsed_ms"]);
    assert!(ready_res["remaining_ms"].as_u64().unwrap() > 0);

    let missing = dir.path().join("never-exists.flag");
    let timeout_deadline = real_now_ms() + 50;
    let timeout_res = call_wait(
        json!({
            "probe": "file_exists",
            "path": missing,
            "interval_ms": 10,
            "deadline_epoch_ms": timeout_deadline,
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(timeout_res["ready"], false);
    assert_eq!(timeout_res["resumed"], true);
    assert_eq!(timeout_res["deadline_epoch_ms"], timeout_deadline);
    assert_eq!(timeout_res["remaining_ms"], 0);
    assert_eq!(timeout_res["waited_ms"], timeout_res["elapsed_ms"]);
}

#[test]
fn wait_until_durable_parameters_validate_types_bounds_and_conflicts() {
    let pinned_s = 1_800_000_000_i64;
    let pinned_ms = pinned_s * 1_000;
    let _clock = PinnedClockGuard::pin_seconds(pinned_s);
    let dir = tempfile::tempdir().unwrap();

    // Remaining time beyond 24 hours fails closed.
    let err = call_wait(
        json!({
            "probe": "file_exists",
            "path": ".",
            "deadline_epoch_ms": pinned_ms + 86_400_001,
        }),
        dir.path(),
    )
    .unwrap_err();
    assert_eq!(err.code, "invalid_request");

    // Overflow in started_at_epoch_ms + timeout_ms fails closed.
    let err = call_wait(
        json!({
            "probe": "file_exists",
            "path": ".",
            "started_at_epoch_ms": i64::MAX,
            "timeout_ms": 10,
        }),
        dir.path(),
    )
    .unwrap_err();
    assert_eq!(err.code, "invalid_request");

    // Conflicting and incomplete combinations fail closed.
    for bad in [
        json!({ "probe": "file_exists", "path": ".", "deadline_epoch_ms": pinned_ms, "timeout_ms": 10 }),
        json!({ "probe": "file_exists", "path": ".", "deadline_epoch_ms": pinned_ms, "deadline_ms": pinned_ms }),
        json!({ "probe": "file_exists", "path": ".", "deadline_epoch_ms": pinned_ms, "started_at_epoch_ms": pinned_ms }),
        json!({ "probe": "file_exists", "path": ".", "started_at_epoch_ms": pinned_ms }),
        json!({ "probe": "file_exists", "path": ".", "started_at_epoch_ms": pinned_ms, "deadline_ms": pinned_ms }),
        json!({ "probe": "file_exists", "path": ".", "deadline_epoch_ms": "later" }),
        json!({ "probe": "file_exists", "path": ".", "started_at_epoch_ms": "earlier", "timeout_ms": 10 }),
    ] {
        let err = call_wait(bad.clone(), dir.path()).unwrap_err();
        assert_eq!(err.code, "invalid_request", "bad={bad}");
        assert_eq!(err.kind, AppletErrorKind::Permanent, "bad={bad}");
    }
}

#[test]
fn cancellation_stops_durable_sleep_and_wait_promptly() {
    let _clock = PinnedClockGuard::real_clock();
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("still-missing.flag");

    // Pre-cancelled context stops even past-deadline sleep and wait.
    let pre_cancel = || Err(ExecutionBudgetExceeded::Cancelled);
    let pre_ctx = ExecutionContext::new(&pre_cancel);
    assert_eq!(
        call_sleep_ctx(json!({ "until_epoch_ms": 0 }), &pre_ctx)
            .unwrap_err()
            .kind,
        AppletErrorKind::Cancelled
    );
    assert_eq!(
        call_wait_ctx(
            json!({ "probe": "file_exists", "path": missing, "deadline_epoch_ms": 0 }),
            dir.path(),
            &pre_ctx,
        )
        .unwrap_err()
        .kind,
        AppletErrorKind::Cancelled
    );

    // Mid-sleep cooperative cancellation via until_epoch_ms.
    let cancelled = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&cancelled);
    let trigger = thread::spawn(move || {
        thread::sleep(Duration::from_millis(25));
        flag.store(true, Ordering::SeqCst);
    });
    let check = || {
        if cancelled.load(Ordering::SeqCst) {
            Err(ExecutionBudgetExceeded::Cancelled)
        } else {
            Ok(())
        }
    };
    let start = Instant::now();
    let err = call_sleep_ctx(
        json!({ "until_epoch_ms": real_now_ms() + 5_000 }),
        &ExecutionContext::new(&check),
    )
    .unwrap_err();
    trigger.join().unwrap();
    assert_eq!(err.kind, AppletErrorKind::Cancelled);
    assert!(start.elapsed() < Duration::from_secs(2));

    // Mid-wait cooperative cancellation via deadline_epoch_ms.
    let cancelled = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&cancelled);
    let trigger = thread::spawn(move || {
        thread::sleep(Duration::from_millis(25));
        flag.store(true, Ordering::SeqCst);
    });
    let check = || {
        if cancelled.load(Ordering::SeqCst) {
            Err(ExecutionBudgetExceeded::Cancelled)
        } else {
            Ok(())
        }
    };
    let start = Instant::now();
    let err = call_wait_ctx(
        json!({
            "probe": "file_exists",
            "path": missing,
            "interval_ms": 10,
            "deadline_epoch_ms": real_now_ms() + 5_000,
        }),
        dir.path(),
        &ExecutionContext::new(&check),
    )
    .unwrap_err();
    trigger.join().unwrap();
    assert_eq!(err.kind, AppletErrorKind::Cancelled);
    assert!(start.elapsed() < Duration::from_secs(2));
}

#[test]
fn manifests_satisfy_contract_invariants_and_validate_new_optional_parameters() {
    for (file, name, new_params, expected_existing) in [
        (
            "core.time_sleep.json",
            "time.sleep",
            &["until_epoch_ms"][..],
            &["milliseconds", "seconds", "deadline_ms"][..],
        ),
        (
            "core.wait_until.json",
            "wait.until",
            &["deadline_epoch_ms", "started_at_epoch_ms"][..],
            &[
                "probe",
                "host",
                "path",
                "since_mtime_ms",
                "pid",
                "interval_ms",
                "port",
                "timeout_ms",
                "deadline_ms",
            ][..],
        ),
    ] {
        let (raw, manifest) = load_manifest_json(file);
        let registry = Registry::from_sources(&[raw]).unwrap();
        assert!(
            registry.resolve(name).is_ok(),
            "{file} did not resolve {name}"
        );

        let parameters = manifest["parameters"].as_object().unwrap();
        let inputs = manifest["contract"]["ports"]["inputs"].as_object().unwrap();
        let param_keys: BTreeSet<&str> = parameters.keys().map(String::as_str).collect();
        let input_keys: BTreeSet<&str> = inputs.keys().map(String::as_str).collect();
        assert_eq!(
            param_keys, input_keys,
            "{file}: parameters must match contract.ports.inputs 1:1"
        );

        let mut output_sans_encoding = manifest["contract"]["output"].as_object().unwrap().clone();
        output_sans_encoding.remove("encoding");
        let port_output_schema = manifest["contract"]["ports"]["outputs"]["value"]["schema"]
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(
            output_sans_encoding, port_output_schema,
            "{file}: contract.output sans encoding must match ports.outputs.value.schema"
        );

        for (param_name, spec) in parameters {
            let description = spec["description"].as_str().unwrap_or("");
            assert!(
                !description.trim().is_empty(),
                "{file}: parameter {param_name} must have a non-empty description"
            );
        }

        for param in new_params {
            let spec = parameters
                .get(*param)
                .unwrap_or_else(|| panic!("{file}: missing {param}"));
            assert_eq!(spec["required"], false, "{file}: {param} must be optional");
            assert_eq!(spec["type"], "integer", "{file}: {param} must be integer");
        }
        for param in expected_existing {
            assert!(
                parameters.contains_key(*param),
                "{file}: existing parameter {param} was removed"
            );
        }
    }

    // Valid new static invocations pass manifest validation.
    for (manifest_file, applet, source) in [
        (
            "core.time_sleep.json",
            "time.sleep",
            "run time.sleep with until_epoch_ms 1800000000000\n",
        ),
        (
            "core.wait_until.json",
            "wait.until",
            "run wait.until with probe \"file_exists\" and path \".\" and deadline_epoch_ms 1800000000000\n",
        ),
        (
            "core.wait_until.json",
            "wait.until",
            "run wait.until with probe \"file_exists\" and path \".\" and started_at_epoch_ms 1800000000000 and timeout_ms 60000\n",
        ),
    ] {
        validate_program(manifest_file, applet, source)
            .unwrap_or_else(|err| panic!("expected valid {source:?}: {err}"));
    }

    // Conflicting or incomplete static invocations fail manifest validation.
    for (manifest_file, applet, source) in [
        (
            "core.time_sleep.json",
            "time.sleep",
            "run time.sleep with until_epoch_ms 1 and deadline_ms 1\n",
        ),
        (
            "core.time_sleep.json",
            "time.sleep",
            "run time.sleep with until_epoch_ms 1 and milliseconds 0\n",
        ),
        (
            "core.wait_until.json",
            "wait.until",
            "run wait.until with probe \"file_exists\" and path \".\" and deadline_epoch_ms 1 and timeout_ms 0\n",
        ),
        (
            "core.wait_until.json",
            "wait.until",
            "run wait.until with probe \"file_exists\" and path \".\" and deadline_epoch_ms 1 and deadline_ms 1\n",
        ),
        (
            "core.wait_until.json",
            "wait.until",
            "run wait.until with probe \"file_exists\" and path \".\" and started_at_epoch_ms 1\n",
        ),
        (
            "core.wait_until.json",
            "wait.until",
            "run wait.until with probe \"file_exists\" and path \".\" and started_at_epoch_ms 1 and deadline_ms 1\n",
        ),
        (
            "core.wait_until.json",
            "wait.until",
            "run wait.until with probe \"file_exists\" and path \".\" and started_at_epoch_ms 1 and deadline_epoch_ms 1\n",
        ),
    ] {
        assert!(
            validate_program(manifest_file, applet, source).is_err(),
            "expected invalid {source:?}"
        );
    }
}
