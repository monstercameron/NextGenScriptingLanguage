use flow::ast::Value;
use flow::manifest::Registry;
use flow::parser::parse;
use flow::runtime::{
    run_service_with_lifecycle, HandlerLifecycleHooks, HandlerState, RunOptions, ScheduleOptions,
    ServiceLimits, DEFAULT_CLEANUP_TIMEOUT, DEFAULT_HANDLER_STATE_MAX_BYTES,
    DEFAULT_HANDLER_STATE_MAX_KEYS,
};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

fn default_options(dir: &std::path::Path) -> RunOptions {
    RunOptions {
        max_output_bytes: 16 * 1024,
        total_timeout: Some(Duration::from_secs(5)),
        ..RunOptions::new(dir.to_owned())
    }
}

fn default_limits(max_runs: Option<usize>) -> ServiceLimits {
    ServiceLimits {
        max_runs,
        max_record_bytes: 4096,
    }
}

#[test]
fn handler_state_enforces_max_keys_and_max_bytes_transactionally() {
    let state = HandlerState::default();
    assert_eq!(state.max_keys(), DEFAULT_HANDLER_STATE_MAX_KEYS);
    assert_eq!(state.max_bytes(), DEFAULT_HANDLER_STATE_MAX_BYTES);
    assert_eq!(DEFAULT_CLEANUP_TIMEOUT, Duration::from_secs(5));
    assert!(state.is_empty());
    assert_eq!(state.byte_len(), 0);

    // Zero limits permit an empty map but reject any insertion.
    let mut zero_keys = HandlerState::new(0, 1024);
    assert!(zero_keys
        .set("k".to_owned(), Value::Integer(1))
        .unwrap_err()
        .to_string()
        .contains("max_keys"));
    assert!(zero_keys.is_empty());

    let mut bounded = HandlerState::new(2, 64);
    bounded.set("a".to_owned(), Value::Integer(1)).unwrap();
    bounded.set("b".to_owned(), Value::Integer(2)).unwrap();
    let before_bytes = bounded.byte_len();
    assert!(before_bytes > 0);

    // Third distinct key is rejected without mutating existing entries.
    let key_err = bounded
        .set("c".to_owned(), Value::Integer(3))
        .unwrap_err()
        .to_string();
    assert!(key_err.contains("max_keys"), "{key_err}");
    assert_eq!(bounded.len(), 2);
    assert_eq!(bounded.byte_len(), before_bytes);

    // Replacing an existing key with an oversized value rolls back cleanly.
    let byte_err = bounded
        .set("a".to_owned(), Value::String("x".repeat(64)))
        .unwrap_err()
        .to_string();
    assert!(byte_err.contains("max_bytes"), "{byte_err}");
    assert_eq!(bounded.get("a"), Some(&Value::Integer(1)));
    assert_eq!(bounded.byte_len(), before_bytes);

    // Removing a key updates len and byte_len accurately.
    assert_eq!(bounded.remove("b"), Some(Value::Integer(2)));
    assert_eq!(bounded.len(), 1);
    assert!(bounded.byte_len() < before_bytes);

    // Excluded and `@`-prefixed keys are skipped by apply_bindings, while
    // keys already tracked remain persisted.
    let mut excluded = BTreeSet::new();
    excluded.insert("event".to_owned());
    excluded.insert("a".to_owned());
    let mut next = BTreeMap::new();
    next.insert("a".to_owned(), Value::Integer(99));
    next.insert("event".to_owned(), Value::String("payload".repeat(20)));
    next.insert("@internal".to_owned(), Value::Bool(true));
    bounded.apply_bindings(&next, &excluded).unwrap();
    assert_eq!(bounded.get("a"), Some(&Value::Integer(99)));
    assert_eq!(bounded.get("event"), None);
    assert_eq!(bounded.get("@internal"), None);

    // from_entries rejects oversized initial state up front.
    let mut oversized = BTreeMap::new();
    oversized.insert("big".to_owned(), Value::String("y".repeat(64)));
    assert!(HandlerState::from_entries(oversized, 4, 24).is_err());
}

#[test]
fn setup_runs_once_and_cleanup_runs_on_max_runs() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("events.log");
    let log_lit = serde_json::to_string(&log_path.to_string_lossy()).unwrap();
    let setup = parse(&format!(
        "use value \"setup\\n\"\nthen append to {log_lit}\n"
    ))
    .unwrap();
    let cleanup = parse(&format!(
        "use value \"cleanup\\n\"\nthen append to {log_lit}\n"
    ))
    .unwrap();
    let program = parse(&format!(
        "every 5 milliseconds\n  use value \"tick\\n\"\n  then append to {log_lit}\n"
    ))
    .unwrap();
    let hooks = HandlerLifecycleHooks {
        setup: Some(setup),
        cleanup: Some(cleanup),
        ..HandlerLifecycleHooks::default()
    };

    let (result, _state) = run_service_with_lifecycle(
        &program,
        &Registry::default(),
        &default_options(dir.path()),
        &default_limits(Some(3)),
        &ScheduleOptions::default(),
        &hooks,
        |_, _, _| Ok(()),
    )
    .unwrap();

    assert_eq!(result.runs, 3);
    assert_eq!(
        std::fs::read_to_string(&log_path).unwrap(),
        "setup\ntick\ntick\ntick\ncleanup\n"
    );
}

#[cfg(unix)]
#[test]
fn listener_eof_runs_setup_once_and_cleanup_once() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("listener.log");
    let log_lit = serde_json::to_string(&log_path.to_string_lossy()).unwrap();
    let manifest = serde_json::json!({
        "name": "test.three_lines",
        "binary": "/bin/sh",
        "parameters": {},
        "arguments": [{"literal": "-c"}, {"literal": "printf 'one\\ntwo\\nthree\\n'"}],
        "contract": {
            "version": 1,
            "output": {"type": "bytes", "encoding": "raw"}
        }
    });
    let registry = Registry::from_sources(&[manifest.to_string()]).unwrap();
    let setup = parse(&format!(
        "use value \"setup\\n\"\nthen append to {log_lit}\n"
    ))
    .unwrap();
    let cleanup = parse(&format!(
        "use value \"cleanup\\n\"\nthen append to {log_lit}\n"
    ))
    .unwrap();
    let program = parse(&format!(
        "listen to test.three_lines\nwhenever a line arrives as event\n  use value event\n  then append to {log_lit}\n"
    ))
    .unwrap();
    let hooks = HandlerLifecycleHooks {
        setup: Some(setup),
        cleanup: Some(cleanup),
        ..HandlerLifecycleHooks::default()
    };

    let (result, _state) = run_service_with_lifecycle(
        &program,
        &registry,
        &default_options(dir.path()),
        &default_limits(None),
        &ScheduleOptions::default(),
        &hooks,
        |_, _, _| Ok(()),
    )
    .unwrap();

    assert_eq!(result.runs, 3);
    assert_eq!(
        std::fs::read_to_string(&log_path).unwrap(),
        "setup\none\ntwo\nthree\ncleanup\n"
    );
}

#[test]
fn initial_state_is_visible_to_setup_handlers_and_cleanup() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("state.log");
    let log_lit = serde_json::to_string(&log_path.to_string_lossy()).unwrap();
    let setup = parse(&format!(
        "accept label as text\nuse value label\nthen append to {log_lit}\n"
    ))
    .unwrap();
    let cleanup = parse(&format!(
        "accept label as text\nuse value label\nthen append to {log_lit}\n"
    ))
    .unwrap();
    let program = parse(&format!(
        "accept label as text\nevery 5 milliseconds\n  use value label\n  then append to {log_lit}\n"
    ))
    .unwrap();
    let mut initial_state = BTreeMap::new();
    initial_state.insert("label".to_owned(), Value::String("ok|".to_owned()));
    let hooks = HandlerLifecycleHooks {
        setup: Some(setup),
        cleanup: Some(cleanup),
        initial_state,
        ..HandlerLifecycleHooks::default()
    };

    let (result, state) = run_service_with_lifecycle(
        &program,
        &Registry::default(),
        &default_options(dir.path()),
        &default_limits(Some(2)),
        &ScheduleOptions::default(),
        &hooks,
        |_, _, _| Ok(()),
    )
    .unwrap();

    assert_eq!(result.runs, 2);
    assert_eq!(state.get("label"), Some(&Value::String("ok|".to_owned())));
    assert_eq!(std::fs::read_to_string(&log_path).unwrap(), "ok|ok|ok|ok|");
}

#[test]
fn oversized_initial_state_rejected_before_setup_runs() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("setup.ran");
    let marker_lit = serde_json::to_string(&marker.to_string_lossy()).unwrap();
    let setup = parse(&format!("use value \"ran\"\nthen save to {marker_lit}\n")).unwrap();
    let program = parse("every 5 milliseconds\n  then encode \"x\" as json\n").unwrap();
    let mut initial_state = BTreeMap::new();
    initial_state.insert("blob".to_owned(), Value::String("z".repeat(128)));
    let hooks = HandlerLifecycleHooks {
        setup: Some(setup),
        initial_state,
        max_state_bytes: 32,
        ..HandlerLifecycleHooks::default()
    };

    let err = run_service_with_lifecycle(
        &program,
        &Registry::default(),
        &default_options(dir.path()),
        &default_limits(Some(1)),
        &ScheduleOptions::default(),
        &hooks,
        |_, _, _| Ok(()),
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("max_bytes"), "{err:#}");
    assert!(
        !marker.exists(),
        "setup must not run when initial_state is invalid"
    );
}

#[test]
fn cleanup_runs_on_deadline_cancellation() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("cancel.log");
    let log_lit = serde_json::to_string(&log_path.to_string_lossy()).unwrap();
    let setup = parse(&format!(
        "use value \"setup\\n\"\nthen append to {log_lit}\n"
    ))
    .unwrap();
    let cleanup = parse(&format!(
        "use value \"cleanup\\n\"\nthen append to {log_lit}\n"
    ))
    .unwrap();
    let program = parse("every 60 seconds\n  then encode \"tick\" as json\n").unwrap();
    let options = RunOptions {
        max_output_bytes: 1024,
        total_timeout: Some(Duration::from_millis(60)),
        ..RunOptions::new(dir.path().to_owned())
    };
    let hooks = HandlerLifecycleHooks {
        setup: Some(setup),
        cleanup: Some(cleanup),
        cleanup_timeout: Duration::from_secs(2),
        ..HandlerLifecycleHooks::default()
    };

    let err = run_service_with_lifecycle(
        &program,
        &Registry::default(),
        &options,
        &default_limits(None),
        &ScheduleOptions::default(),
        &hooks,
        |_, _, _| Ok(()),
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("deadline"), "{err:#}");
    assert_eq!(
        std::fs::read_to_string(&log_path).unwrap(),
        "setup\ncleanup\n"
    );
}

#[cfg(unix)]
#[test]
fn cleanup_timeout_bounds_hanging_cleanup() {
    let dir = tempfile::tempdir().unwrap();
    let cleanup = parse("run \"sleep\" with arguments [\"10\"]\n").unwrap();
    let program = parse("every 5 milliseconds\n  then encode \"ok\" as json\n").unwrap();
    let hooks = HandlerLifecycleHooks {
        cleanup: Some(cleanup),
        cleanup_timeout: Duration::from_millis(120),
        ..HandlerLifecycleHooks::default()
    };

    let started = std::time::Instant::now();
    let err = run_service_with_lifecycle(
        &program,
        &Registry::default(),
        &default_options(dir.path()),
        &default_limits(Some(1)),
        &ScheduleOptions::default(),
        &hooks,
        |_, _, _| Ok(()),
    )
    .unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(3));
    assert!(format!("{err:#}").contains("cleanup failed"), "{err:#}");
}

#[cfg(unix)]
#[test]
fn cleanup_runs_when_handler_fails() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("fail.log");
    let log_lit = serde_json::to_string(&log_path.to_string_lossy()).unwrap();
    let setup = parse(&format!(
        "use value \"setup\\n\"\nthen append to {log_lit}\n"
    ))
    .unwrap();
    let cleanup = parse(&format!(
        "use value \"cleanup\\n\"\nthen append to {log_lit}\n"
    ))
    .unwrap();
    let program =
        parse("every 5 milliseconds\n  run \"sh\" with arguments [\"-c\", \"exit 7\"]\n").unwrap();
    let hooks = HandlerLifecycleHooks {
        setup: Some(setup),
        cleanup: Some(cleanup),
        ..HandlerLifecycleHooks::default()
    };

    let err = run_service_with_lifecycle(
        &program,
        &Registry::default(),
        &default_options(dir.path()),
        &default_limits(Some(2)),
        &ScheduleOptions::default(),
        &hooks,
        |_, _, _| Ok(()),
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("exit"), "{err:#}");
    assert_eq!(
        std::fs::read_to_string(&log_path).unwrap(),
        "setup\ncleanup\n"
    );
}

#[cfg(feature = "live")]
#[test]
fn state_persists_across_every_ticks_and_into_cleanup() {
    let dir = tempfile::tempdir().unwrap();
    let out_path = dir.path().join("cleanup_state.txt");
    let out_lit = serde_json::to_string(&out_path.to_string_lossy()).unwrap();
    let setup = parse("use value \"s1\" as session\n").unwrap();
    let cleanup = parse(&format!(
        "accept session as text\naccept seen as text\nuse value seen\nthen save to {out_lit}\n"
    ))
    .unwrap();
    let program = parse(
        "every 5 milliseconds\n  use value \"updated\" as seen\n  then encode \"ok\" as json\n",
    )
    .unwrap();
    let hooks = HandlerLifecycleHooks {
        setup: Some(setup),
        cleanup: Some(cleanup),
        ..HandlerLifecycleHooks::default()
    };

    let (result, state) = run_service_with_lifecycle(
        &program,
        &Registry::default(),
        &default_options(dir.path()),
        &default_limits(Some(3)),
        &ScheduleOptions::default(),
        &hooks,
        |_, _, _| Ok(()),
    )
    .unwrap();

    assert_eq!(result.runs, 3);
    assert_eq!(state.get("session"), Some(&Value::String("s1".to_owned())));
    assert_eq!(
        state.get("seen"),
        Some(&Value::String("updated".to_owned()))
    );
    assert_eq!(std::fs::read_to_string(&out_path).unwrap(), "updated");
}

#[cfg(all(unix, feature = "live"))]
#[test]
fn state_persists_across_listen_events_excluding_event_binding() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = serde_json::json!({
        "name": "test.events",
        "binary": "/bin/sh",
        "parameters": {},
        "arguments": [{"literal": "-c"}, {"literal": "printf 'alpha\\nbeta\\ngamma\\n'"}],
        "contract": {
            "version": 1,
            "output": {"type": "bytes", "encoding": "raw"}
        }
    });
    let registry = Registry::from_sources(&[manifest.to_string()]).unwrap();
    let program = parse(
        "listen to test.events\nwhenever a line arrives as event\n  use value event as last_event\n  then encode event as json\n",
    )
    .unwrap();
    let hooks = HandlerLifecycleHooks::default();

    let (result, state) = run_service_with_lifecycle(
        &program,
        &registry,
        &default_options(dir.path()),
        &default_limits(None),
        &ScheduleOptions::default(),
        &hooks,
        |_, _, _| Ok(()),
    )
    .unwrap();

    assert_eq!(result.runs, 3);
    assert_eq!(state.get("event"), None);
    assert_eq!(
        state.get("last_event"),
        Some(&Value::String("gamma\n".to_owned()))
    );
}

#[cfg(feature = "live")]
#[test]
fn handler_exceeding_max_state_bytes_stops_and_runs_cleanup() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("cleanup.ran");
    let marker_lit = serde_json::to_string(&marker.to_string_lossy()).unwrap();
    let cleanup = parse(&format!("use value \"done\"\nthen save to {marker_lit}\n")).unwrap();
    let big = "a".repeat(80);
    let program = parse(&format!(
        "every 5 milliseconds\n  use value \"{big}\" as huge\n  then encode \"ok\" as json\n"
    ))
    .unwrap();
    let hooks = HandlerLifecycleHooks {
        cleanup: Some(cleanup),
        max_state_bytes: 32,
        ..HandlerLifecycleHooks::default()
    };

    let err = run_service_with_lifecycle(
        &program,
        &Registry::default(),
        &default_options(dir.path()),
        &default_limits(Some(2)),
        &ScheduleOptions::default(),
        &hooks,
        |_, _, _| Ok(()),
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("max_bytes"), "{err:#}");
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "done");
}

#[cfg(feature = "live")]
#[test]
fn handler_exceeding_max_state_keys_stops_and_runs_cleanup() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("cleanup.ran");
    let marker_lit = serde_json::to_string(&marker.to_string_lossy()).unwrap();
    let cleanup = parse(&format!("use value \"done\"\nthen save to {marker_lit}\n")).unwrap();
    let program = parse(
        "every 5 milliseconds\n  use value 1 as k1\n  use value 2 as k2\n  then encode \"ok\" as json\n",
    )
    .unwrap();
    let hooks = HandlerLifecycleHooks {
        cleanup: Some(cleanup),
        max_state_keys: 1,
        ..HandlerLifecycleHooks::default()
    };

    let err = run_service_with_lifecycle(
        &program,
        &Registry::default(),
        &default_options(dir.path()),
        &default_limits(Some(2)),
        &ScheduleOptions::default(),
        &hooks,
        |_, _, _| Ok(()),
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("max_keys"), "{err:#}");
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "done");
}
