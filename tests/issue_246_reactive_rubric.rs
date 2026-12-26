//! Comprehensive verification suite for GitHub issue #246:
//! Reactive programming rubric — "Event sources (files, lines, timers, D-Bus,
//! sockets) drive handlers predictably, with backpressure, clean shutdown and
//! no lost output."

use flow::ast::{ListenSource, Trigger};
use flow::manifest::Registry;
use flow::parser;
use flow::runtime::{
    run_service, run_service_with_schedule_options, run_service_with_schedule_state,
    CalendarDedupPolicy, MissedTickPolicy, RunOptions, ScheduleOptions, ServiceLimits,
};
use flow::schedule::{
    compute_due_runs, CronSchedule, MissedRunPolicy, ScheduleSpec, ScheduleState,
    MAX_SCHEDULE_CATCH_UP_RUNS, SCHEDULE_STATE_VERSION,
};
use flow::stream;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn unix_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock after unix epoch")
        .as_secs() as i64
}

// ---------------------------------------------------------------------------
// 1. Triggered programs (`every`, `on schedule`, `listen to stdin`)
// ---------------------------------------------------------------------------

#[test]
fn triggered_programs_parse_every_cron_and_stdin_listeners() {
    let every = parser::parse("every 5 seconds\n  then encode \"tick\" as json\n")
        .expect("valid interval trigger");
    assert_eq!(
        every.trigger,
        Some(Trigger::Every {
            interval_ms: 5_000,
            line: 1,
        })
    );
    assert_eq!(every.steps.len(), 1);

    let cron = parser::parse("on schedule \"*/5 * * * *\"\n  then encode \"cron\" as json\n")
        .expect("valid cron trigger");
    assert_eq!(
        cron.trigger,
        Some(Trigger::Cron {
            expression: "*/5 * * * *".to_owned(),
            line: 1,
        })
    );
    assert_eq!(cron.steps.len(), 1);

    let stdin = parser::parse(
        "listen to stdin\nwhenever a line arrives as event\n  then encode event as json\n",
    )
    .expect("valid stdin listener trigger");
    assert_eq!(
        stdin.trigger,
        Some(Trigger::Listen {
            source: ListenSource::Stdin,
            binding: "event".to_owned(),
            line: 1,
        })
    );
    assert_eq!(stdin.steps.len(), 1);
}

#[test]
fn triggered_programs_and_schedules_reject_invalid_specs() {
    for source in [
        "every 0 seconds\n  then encode \"x\" as json\n",
        "every 1.5 seconds\n  then encode \"x\" as json\n",
        "every 18446744073709551615 hours\n  then encode \"x\" as json\n",
        "every 1 seconds\n",
        "on schedule \"\"\n  then encode \"x\" as json\n",
        "listen to stdin\nwhenever a line arrives as 3bad\n  then encode \"x\" as json\n",
        "listen to stdin\nwhenever a line arrives as true\n  then encode \"x\" as json\n",
        "every 1 seconds\n  then encode \"x\" as json\n  on schedule \"* * * * *\"\n    then encode \"y\" as json\n",
    ] {
        assert!(
            parser::parse(source).is_err(),
            "expected invalid trigger program to be rejected:\n{source}"
        );
    }

    for bad_cron in [
        "* * * *",
        "* * * * * *",
        "*/0 * * * *",
        "60 * * * *",
        "0 24 * * *",
        "0 0 10-2 * *",
        "JAN * * * *",
    ] {
        assert!(
            CronSchedule::parse(bad_cron).is_err(),
            "expected invalid cron expression {bad_cron:?} to be rejected"
        );
        assert!(
            ScheduleSpec::parse(bad_cron).is_err(),
            "expected invalid schedule spec {bad_cron:?} to be rejected"
        );
    }

    for bad_interval in [
        "",
        "every:",
        "every:0s",
        "every:500ms",
        "every:5weeks",
        "interval:abc",
    ] {
        assert!(
            ScheduleSpec::parse(bad_interval).is_err(),
            "expected invalid interval spec {bad_interval:?} to be rejected"
        );
    }

    assert_eq!(
        ScheduleSpec::parse("every:10s").unwrap(),
        ScheduleSpec::IntervalSecs(10)
    );
    assert_eq!(
        ScheduleSpec::parse("interval:2m").unwrap(),
        ScheduleSpec::IntervalSecs(120)
    );
}

#[test]
fn every_trigger_respects_max_runs_bound_without_lost_output() {
    let dir = tempfile::tempdir().unwrap();
    let program = parser::parse("every 5 milliseconds\n  then encode \"tick\" as json\n").unwrap();
    let options = RunOptions {
        max_output_bytes: 1024,
        total_timeout: Some(Duration::from_secs(5)),
        ..RunOptions::new(dir.path().to_path_buf())
    };
    let limits = ServiceLimits {
        max_runs: Some(3),
        max_record_bytes: 1024,
    };
    let mut emitted = Vec::new();
    let result = run_service(&program, &Registry::default(), &options, &limits, |bytes| {
        emitted.push(bytes.to_vec());
        Ok(())
    })
    .unwrap();
    assert_eq!(result.runs, 3);
    assert_eq!(emitted.len(), 3);
    for payload in &emitted {
        let value: serde_json::Value = serde_json::from_slice(payload).unwrap();
        assert_eq!(value, serde_json::json!("tick"));
    }
}

#[test]
fn service_rejects_zero_max_runs_and_invalid_catch_up_bounds() {
    let dir = tempfile::tempdir().unwrap();
    let program = parser::parse("every 10 milliseconds\n  then encode \"x\" as json\n").unwrap();
    let options = RunOptions::new(dir.path().to_path_buf());
    let registry = Registry::default();

    assert!(run_service(
        &program,
        &registry,
        &options,
        &ServiceLimits {
            max_runs: Some(0),
            max_record_bytes: 1024,
        },
        |_| Ok(()),
    )
    .is_err());

    assert!(run_service_with_schedule_options(
        &program,
        &registry,
        &options,
        &ServiceLimits {
            max_runs: Some(1),
            max_record_bytes: 1024,
        },
        &ScheduleOptions {
            missed_ticks: MissedTickPolicy::CatchUp { max_runs: 0 },
            calendar_dedup: CalendarDedupPolicy::AbsoluteMinute,
        },
        |_, _, _| Ok(()),
    )
    .is_err());

    assert!(run_service_with_schedule_options(
        &program,
        &registry,
        &options,
        &ServiceLimits {
            max_runs: Some(1),
            max_record_bytes: 1024,
        },
        &ScheduleOptions {
            missed_ticks: MissedTickPolicy::CatchUp {
                max_runs: MAX_SCHEDULE_CATCH_UP_RUNS + 1,
            },
            calendar_dedup: CalendarDedupPolicy::AbsoluteMinute,
        },
        |_, _, _| Ok(()),
    )
    .is_err());
}

/// Verifies Wave 11's `wait_until` deadline fix: a long interval wait must
/// wake and abort promptly when `total_timeout` expires instead of sleeping
/// until the scheduled tick deadline.
#[test]
fn total_timeout_cancels_every_and_cron_wait_until_promptly() {
    let dir = tempfile::tempdir().unwrap();
    let registry = Registry::default();

    for source in [
        "every 60 seconds\n  then encode \"never\" as json\n",
        "on schedule \"0 3 * * *\"\n  then encode \"never\" as json\n",
    ] {
        let program = parser::parse(source).unwrap();
        let options = RunOptions {
            max_output_bytes: 1024,
            total_timeout: Some(Duration::from_millis(60)),
            ..RunOptions::new(dir.path().to_path_buf())
        };
        let started = Instant::now();
        let result = run_service_with_schedule_options(
            &program,
            &registry,
            &options,
            &ServiceLimits {
                max_runs: None,
                max_record_bytes: 1024,
            },
            &ScheduleOptions::default(),
            |_, _, _| Ok(()),
        );
        let elapsed = started.elapsed();
        assert!(result.is_err(), "expected timeout error for:\n{source}");
        assert!(
            elapsed < Duration::from_secs(1),
            "total_timeout did not cancel wait_until promptly ({elapsed:?}) for:\n{source}"
        );
    }
}

#[test]
fn schedule_state_catch_up_policies_skip_run_once_and_catch_up() {
    let spec = "every:10s";
    let base = 1_700_000_000i64;
    let mut state = ScheduleState::new(spec);
    state.last_fired_epoch_secs = Some(base);
    state.next_due_epoch_secs = Some(base + 10);
    let now = base + 55; // Due ticks: +10, +20, +30, +40, +50 (5 due).

    // Skip: emit 0 runs, record all 5 missed, advance next_due to +60.
    let skipped = compute_due_runs(spec, &state, now, MissedRunPolicy::Skip).unwrap();
    assert!(skipped.runs_to_fire.is_empty());
    assert_eq!(skipped.due_count, 5);
    assert_eq!(skipped.missed_count, 5);
    assert_eq!(skipped.next_due_epoch_secs, Some(base + 60));
    assert_eq!(skipped.next_state.missed_count, 5);
    assert_eq!(skipped.next_state.total_runs, 0);
    assert!(!skipped.clock_stepped_back);

    // RunOnce: coalesce all 5 into the single latest tick (+50), miss 4.
    let once = compute_due_runs(spec, &state, now, MissedRunPolicy::RunOnce).unwrap();
    assert_eq!(once.runs_to_fire, vec![base + 50]);
    assert_eq!(once.due_count, 5);
    assert_eq!(once.missed_count, 4);
    assert_eq!(once.next_due_epoch_secs, Some(base + 60));
    assert_eq!(once.next_state.total_runs, 1);
    assert_eq!(once.next_state.missed_count, 4);

    // Re-evaluating at the same timestamp must not double-fire.
    let deduped = compute_due_runs(spec, &once.next_state, now, MissedRunPolicy::RunOnce).unwrap();
    assert!(deduped.runs_to_fire.is_empty());
    assert_eq!(deduped.due_count, 0);

    // CatchUp { max_runs: 3 }: emit the 3 earliest ticks chronologically, miss 2.
    let caught_up =
        compute_due_runs(spec, &state, now, MissedRunPolicy::CatchUp { max_runs: 3 }).unwrap();
    assert_eq!(
        caught_up.runs_to_fire,
        vec![base + 10, base + 20, base + 30]
    );
    assert_eq!(caught_up.due_count, 5);
    assert_eq!(caught_up.missed_count, 2);
    assert_eq!(caught_up.next_state.total_runs, 3);
    assert_eq!(caught_up.next_state.missed_count, 2);

    // CatchUp is capped at MAX_SCHEDULE_CATCH_UP_RUNS.
    let far_future = base + (MAX_SCHEDULE_CATCH_UP_RUNS as i64 + 10) * 10;
    let capped = compute_due_runs(
        spec,
        &state,
        far_future,
        MissedRunPolicy::CatchUp { max_runs: 10_000 },
    )
    .unwrap();
    assert_eq!(capped.runs_to_fire.len(), MAX_SCHEDULE_CATCH_UP_RUNS);
    assert_eq!(capped.missed_count, 10);

    // Backward clock jump re-anchors without firing.
    let stepped = compute_due_runs(spec, &state, base - 30, MissedRunPolicy::RunOnce).unwrap();
    assert!(stepped.clock_stepped_back);
    assert!(stepped.runs_to_fire.is_empty());
    assert_eq!(stepped.next_state.last_fired_epoch_secs, Some(base - 30));
    assert_eq!(stepped.next_due_epoch_secs, Some(base - 20));
}

#[test]
fn durable_schedule_state_round_trips_and_rejects_tampering() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("schedule-state.json");
    assert_eq!(ScheduleState::load_optional(&path).unwrap(), None);

    let mut state = ScheduleState::new("every:10s");
    state.record_run(1_700_000_010, Some(1_700_000_020));
    state.missed_count = 2;
    state.save_atomic(&path).unwrap();

    let loaded = ScheduleState::load(&path).unwrap();
    assert_eq!(loaded.version, SCHEDULE_STATE_VERSION);
    assert!(loaded.matches_spec("every:10s"));
    assert_eq!(loaded.last_fired_epoch_secs, Some(1_700_000_010));
    assert_eq!(loaded.next_due_epoch_secs, Some(1_700_000_020));
    assert_eq!(loaded.total_runs, 1);
    assert_eq!(loaded.missed_count, 2);

    // Tampering with persisted state must invalidate the SHA-256 checksum.
    let raw = std::fs::read_to_string(&path).unwrap();
    let tampered = raw.replace("\"total_runs\":1", "\"total_runs\":99");
    assert_ne!(raw, tampered);
    std::fs::write(&path, tampered).unwrap();
    assert!(ScheduleState::load(&path).is_err());
}

#[test]
fn service_applies_durable_schedule_state_policies_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let program = parser::parse("every 10 seconds\n  then encode \"due\" as json\n").unwrap();
    let registry = Registry::default();
    let now = unix_now_secs();

    // 1) Coalesce (RunOnce): 3 overdue ticks collapse into 1 immediate run.
    let coalesce_path = dir.path().join("coalesce.state");
    let mut initial = ScheduleState::new("every:10s");
    initial.last_fired_epoch_secs = Some(now - 30);
    initial.next_due_epoch_secs = Some(now - 20);
    initial.save_atomic(&coalesce_path).unwrap();

    let mut coalesce_out = Vec::new();
    let coalesce_res = run_service_with_schedule_state(
        &program,
        &registry,
        &RunOptions {
            max_output_bytes: 1024,
            total_timeout: Some(Duration::from_secs(2)),
            ..RunOptions::new(dir.path().to_path_buf())
        },
        &ServiceLimits {
            max_runs: Some(1),
            max_record_bytes: 1024,
        },
        &ScheduleOptions {
            missed_ticks: MissedTickPolicy::Coalesce,
            calendar_dedup: CalendarDedupPolicy::AbsoluteMinute,
        },
        &coalesce_path,
        |bytes, _, _| {
            coalesce_out.push(bytes.to_vec());
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(coalesce_res.runs, 1);
    assert_eq!(coalesce_out.len(), 1);
    let after_coalesce = ScheduleState::load(&coalesce_path).unwrap();
    assert_eq!(after_coalesce.total_runs, 1);
    assert_eq!(after_coalesce.missed_count, 2);

    // 2) CatchUp { max_runs: 2 }: 5 overdue ticks emit 2 immediate runs and miss 3.
    let catchup_path = dir.path().join("catchup.state");
    let mut initial = ScheduleState::new("every:10s");
    initial.last_fired_epoch_secs = Some(now - 50);
    initial.next_due_epoch_secs = Some(now - 40);
    initial.save_atomic(&catchup_path).unwrap();

    let mut catchup_out = Vec::new();
    let catchup_res = run_service_with_schedule_state(
        &program,
        &registry,
        &RunOptions {
            max_output_bytes: 1024,
            total_timeout: Some(Duration::from_secs(2)),
            ..RunOptions::new(dir.path().to_path_buf())
        },
        &ServiceLimits {
            max_runs: Some(2),
            max_record_bytes: 1024,
        },
        &ScheduleOptions {
            missed_ticks: MissedTickPolicy::CatchUp { max_runs: 2 },
            calendar_dedup: CalendarDedupPolicy::AbsoluteMinute,
        },
        &catchup_path,
        |bytes, _, _| {
            catchup_out.push(bytes.to_vec());
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(catchup_res.runs, 2);
    assert_eq!(catchup_out.len(), 2);
    let after_catchup = ScheduleState::load(&catchup_path).unwrap();
    assert_eq!(after_catchup.total_runs, 2);
    assert_eq!(after_catchup.missed_count, 3);

    // 3) Skip: 3 overdue ticks are dropped without firing before timeout.
    let skip_path = dir.path().join("skip.state");
    let mut initial = ScheduleState::new("every:10s");
    initial.last_fired_epoch_secs = Some(now - 30);
    initial.next_due_epoch_secs = Some(now - 20);
    initial.save_atomic(&skip_path).unwrap();

    let mut skip_out = Vec::new();
    let started = Instant::now();
    let skip_res = run_service_with_schedule_state(
        &program,
        &registry,
        &RunOptions {
            max_output_bytes: 1024,
            total_timeout: Some(Duration::from_millis(80)),
            ..RunOptions::new(dir.path().to_path_buf())
        },
        &ServiceLimits {
            max_runs: None,
            max_record_bytes: 1024,
        },
        &ScheduleOptions {
            missed_ticks: MissedTickPolicy::Skip,
            calendar_dedup: CalendarDedupPolicy::AbsoluteMinute,
        },
        &skip_path,
        |bytes, _, _| {
            skip_out.push(bytes.to_vec());
            Ok(())
        },
    );
    assert!(skip_res.is_err());
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(skip_out.is_empty());
    let after_skip = ScheduleState::load(&skip_path).unwrap();
    assert_eq!(after_skip.total_runs, 0);
    assert_eq!(after_skip.missed_count, 3);
}

// ---------------------------------------------------------------------------
// 2. Streaming (`flow::stream::parse`, line limits, backpressure/clean EOF)
// ---------------------------------------------------------------------------

#[test]
fn stream_parse_validates_syntax_line_limits_and_stage_contracts() {
    assert!(stream::is_stream(
        "# comment\nstream from cat with path \"events.txt\"\nshow each line\n"
    ));
    assert!(!stream::is_stream("run cat with path \"events.txt\""));

    let parsed = stream::parse(
        "stream from cat with path \"events.txt\"\npipe to tr with from \"a-z\" and to \"A-Z\"\ntake the first 3 lines\nshow each line\n",
    )
    .unwrap();
    assert_eq!(parsed.line_limit, Some(3));
    assert_eq!(parsed.pipeline.steps.len(), 2);

    let registry = Registry::from_sources(&[
        include_str!("../manifests/cat.json"),
        include_str!("../manifests/tr.json"),
        include_str!("../manifests/core.hypr_socket2.json"),
    ])
    .unwrap();
    stream::validate(&parsed, &registry).unwrap();

    // Downstream stage that does not accept stdin must be rejected.
    let bad_pipe = stream::parse(
        "stream from cat with path \"events.txt\"\npipe to hypr.socket2 with socket_path \"/tmp/s\"\nshow each line\n",
    )
    .unwrap();
    assert!(stream::validate(&bad_pipe, &registry).is_err());

    // Invalid line limits and structural violations produce stable error codes.
    let zero_limit =
        stream::parse_detailed("stream from cat\ntake the first 0 lines\nshow each line\n")
            .unwrap_err();
    assert_eq!(zero_limit.code, "check.range");
    assert_eq!(zero_limit.line, 2);

    for bad in [
        "stream from cat\n",
        "stream from cat\nshow each line\ntake the first 2 lines\n",
        "stream from cat\ntake the first 2 lines\npipe to tr with from \"a\" and to \"b\"\nshow each line\n",
        "stream from cat\nshow each line\nshow each line\n",
        "  stream from cat\nshow each line\n",
    ] {
        assert!(
            stream::parse_detailed(bad).is_err(),
            "expected invalid stream to fail:\n{bad}"
        );
    }
}

#[cfg(unix)]
mod unix_streaming {
    use flow::manifest::Registry;
    use flow::runtime::{run_stream, run_stream_with_cancellation, RunOptions};
    use flow::stream;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    fn shell_registry(dir: &std::path::Path, script: &str) -> Registry {
        let manifest = serde_json::json!({
            "name": "test.emit",
            "binary": "/bin/sh",
            "parameters": {},
            "arguments": [{"literal": "-c"}, {"literal": script}],
            "contract": {
                "version": 1,
                "output": {"type": "text", "encoding": "raw"}
            }
        });
        std::fs::write(dir.join("emit.json"), manifest.to_string()).unwrap();
        Registry::load(dir).unwrap()
    }

    #[test]
    fn stream_enforces_line_limit_without_losing_prior_lines() {
        let dir = tempfile::tempdir().unwrap();
        let registry = shell_registry(dir.path(), "printf 'one\\ntwo\\nthree\\nfour\\nfive\\n'");
        let program =
            stream::parse("stream from test.emit\ntake the first 3 lines\nshow each line\n")
                .unwrap();
        let options = RunOptions {
            max_output_bytes: 1024,
            command_timeout: Some(Duration::from_secs(5)),
            ..RunOptions::new(dir.path().to_path_buf())
        };
        let mut lines = Vec::new();
        let result = run_stream(&program, &registry, &options, 1024, |bytes, _, _| {
            lines.push(bytes.to_vec());
            Ok(())
        })
        .unwrap();
        assert_eq!(result.records, 3);
        assert_eq!(
            lines,
            vec![b"one\n".to_vec(), b"two\n".to_vec(), b"three\n".to_vec()]
        );
    }

    #[test]
    fn stream_delivers_unterminated_final_record_on_clean_eof() {
        let dir = tempfile::tempdir().unwrap();
        let registry = shell_registry(dir.path(), "printf 'alpha\\nbeta\\ngamma'");
        let program = stream::parse("stream from test.emit\nshow each line\n").unwrap();
        let options = RunOptions {
            max_output_bytes: 1024,
            command_timeout: Some(Duration::from_secs(5)),
            ..RunOptions::new(dir.path().to_path_buf())
        };
        let mut lines = Vec::new();
        let result = run_stream(&program, &registry, &options, 1024, |bytes, _, _| {
            lines.push(bytes.to_vec());
            Ok(())
        })
        .unwrap();
        assert_eq!(result.records, 3);
        assert_eq!(
            lines,
            vec![b"alpha\n".to_vec(), b"beta\n".to_vec(), b"gamma".to_vec()]
        );
    }

    #[test]
    fn stream_backpressure_and_oversized_record_refusal() {
        let dir = tempfile::tempdir().unwrap();
        let registry = shell_registry(dir.path(), "printf '1\\n2\\n3\\n4\\n5\\n'");
        let program = stream::parse("stream from test.emit\nshow each line\n").unwrap();
        let options = RunOptions {
            max_output_bytes: 1024,
            command_timeout: Some(Duration::from_secs(5)),
            ..RunOptions::new(dir.path().to_path_buf())
        };
        let mut received = Vec::new();
        let result = run_stream(&program, &registry, &options, 16, |bytes, _, _| {
            std::thread::sleep(Duration::from_millis(5));
            received.push(bytes.to_vec());
            Ok(())
        })
        .unwrap();
        assert_eq!(result.records, 5);
        assert_eq!(
            received,
            vec![
                b"1\n".to_vec(),
                b"2\n".to_vec(),
                b"3\n".to_vec(),
                b"4\n".to_vec(),
                b"5\n".to_vec(),
            ]
        );

        // Oversized record is rejected before emission.
        let big_dir = tempfile::tempdir().unwrap();
        let big_registry = shell_registry(big_dir.path(), "printf '0123456789abcdef\\n'");
        let mut big_out = Vec::new();
        let err = run_stream(
            &program,
            &big_registry,
            &RunOptions {
                max_output_bytes: 1024,
                command_timeout: Some(Duration::from_secs(5)),
                ..RunOptions::new(big_dir.path().to_path_buf())
            },
            8,
            |bytes, _, _| {
                big_out.push(bytes.to_vec());
                Ok(())
            },
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("exceeds 8 bytes"),
            "unexpected error: {err:#}"
        );
        assert!(big_out.is_empty());

        // Callback cancellation stops delivery cleanly.
        let cancelled = Arc::new(AtomicBool::new(false));
        let mut partial = Vec::new();
        let cancel_err = run_stream_with_cancellation(
            &program,
            &registry,
            &options,
            16,
            Arc::clone(&cancelled),
            |bytes, flag, _| {
                partial.push(bytes.to_vec());
                if partial.len() == 2 {
                    flag.store(true, Ordering::Release);
                }
                Ok(())
            },
        )
        .unwrap_err();
        assert!(
            format!("{cancel_err:#}").contains("cancelled"),
            "unexpected cancel error: {cancel_err:#}"
        );
        assert_eq!(partial, vec![b"1\n".to_vec(), b"2\n".to_vec()]);
    }
}

// ---------------------------------------------------------------------------
// 3. Reactive graph pipelines (`#[cfg(feature = "graph")]`)
// ---------------------------------------------------------------------------

#[cfg(feature = "graph")]
mod graph_pipelines {
    use anyhow::Result;
    use flow::ast::{Invocation, Value};
    use flow::graph::{
        BufferPolicy, EdgeSpec, GraphContext, GraphExecutor, GraphNode, GraphNodeKind, GraphPlan,
        GraphRunOptions, GraphSession, NodeIo, OutputType, PortRef, PortSchema, PortValue,
        RuntimeGraphExecutor, ValueSchema,
    };
    use flow::manifest::Registry;
    use flow::runtime::RunOptions;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc};
    use std::time::{Duration, Instant};

    fn scalar_schema(kind: OutputType) -> ValueSchema {
        ValueSchema {
            min_items: None,
            scalar_only: false,
            additional_properties: None,
            min_properties: None,
            max_properties: None,
            nonempty: false,
            kind,
            nullable: false,
            items: None,
            fields: BTreeMap::new(),
            required: Vec::new(),
            enum_values: None,
            single_line: false,
            minimum: None,
            pattern: None,
        }
    }

    fn json_list_schema() -> ValueSchema {
        serde_json::from_value(serde_json::json!({
            "type": "list",
            "items": { "type": "json" }
        }))
        .unwrap()
    }

    fn dummy_call(op: &str) -> Invocation {
        Invocation {
            operation: op.to_owned(),
            direct: false,
            discard_stderr: false,
            parameters: BTreeMap::new(),
            binding: None,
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

    fn source_node(id: &str, out_port: &str, schema: ValueSchema) -> GraphNode {
        GraphNode::applet(
            id,
            dummy_call(id),
            BTreeMap::new(),
            BTreeMap::from([(out_port.to_owned(), PortSchema::records(schema))]),
        )
    }

    fn sink_node(id: &str, in_port: &str, schema: ValueSchema) -> GraphNode {
        GraphNode::applet(
            id,
            dummy_call(id),
            BTreeMap::from([(in_port.to_owned(), PortSchema::records(schema.clone()))]),
            BTreeMap::from([("out".to_owned(), PortSchema::records(schema))]),
        )
    }

    fn dummy_registry(names: &[&str]) -> Registry {
        let manifests: Vec<String> = names
            .iter()
            .map(|name| {
                serde_json::json!({
                    "name": name,
                    "binary": "true",
                    "parameters": {},
                    "arguments": []
                })
                .to_string()
            })
            .collect();
        let refs: Vec<&str> = manifests.iter().map(String::as_str).collect();
        Registry::from_sources(&refs).unwrap()
    }

    struct FnExecutor<F>(F);

    impl<F> GraphExecutor for FnExecutor<F>
    where
        F: Fn(&GraphNode, &mut NodeIo, &GraphContext) -> Result<()> + Send + Sync + 'static,
    {
        fn execute(&self, node: &GraphNode, io: &mut NodeIo, context: &GraphContext) -> Result<()> {
            (self.0)(node, io, context)
        }
    }

    #[test]
    fn lossless_edge_applies_backpressure_with_zero_dropped_messages() {
        let mut plan = GraphPlan::new("lossless_backpressure");
        plan.add_node(source_node(
            "producer",
            "out",
            scalar_schema(OutputType::Integer),
        ))
        .unwrap();
        plan.add_node(sink_node(
            "consumer",
            "in",
            scalar_schema(OutputType::Integer),
        ))
        .unwrap();
        plan.add_edge(EdgeSpec::lossless(
            PortRef::new("producer", "out"),
            PortRef::new("consumer", "in"),
            1,
        ));
        plan.validate().unwrap();

        let (first_sent_tx, first_sent_rx) = mpsc::channel();
        let first_sent_rx = std::sync::Mutex::new(first_sent_rx);
        let executor = Arc::new(FnExecutor(
            move |node: &GraphNode, io: &mut NodeIo, _: &GraphContext| {
            match node.id.as_str() {
                "producer" => {
                    io.emit("out", PortValue::Value(Value::Integer(1)))?;
                    let _ = first_sent_tx.send(());
                    for value in 2..=5 {
                        io.emit("out", PortValue::Value(Value::Integer(value)))?;
                    }
                }
                "consumer" => {
                    let _ = first_sent_rx.lock().unwrap().recv();
                    // Allow producer to block on item 2 in the capacity-1 lossless queue.
                    std::thread::sleep(Duration::from_millis(50));
                    while let Some(event) = io.recv("in")? {
                        io.emit("out", event.payload)?;
                    }
                }
                other => panic!("unexpected node {other}"),
            }
            Ok(())
        }));

        let session = GraphSession::start(plan, executor, GraphRunOptions::default()).unwrap();
        let result = session.run_to_completion().unwrap();
        let values: Vec<PortValue> = result.outputs.into_iter().map(|e| e.payload).collect();
        assert_eq!(
            values,
            (1..=5)
                .map(|v| PortValue::Value(Value::Integer(v)))
                .collect::<Vec<_>>()
        );
        assert_eq!(result.dropped_messages, 0);
        assert!(
            result.stalled_sends >= 1,
            "expected lossless producer to stall on full capacity-1 queue"
        );
    }

    #[test]
    fn drop_newest_edge_preserves_oldest_and_counts_drops() {
        let from = PortRef::new("producer", "out");
        let to = PortRef::new("consumer", "in");
        let mut plan = GraphPlan::new("drop_newest_policy");
        plan.add_node(source_node(
            "producer",
            "out",
            scalar_schema(OutputType::Integer),
        ))
        .unwrap();
        plan.add_node(sink_node(
            "consumer",
            "in",
            scalar_schema(OutputType::Integer),
        ))
        .unwrap();
        plan.add_edge(EdgeSpec {
            from: from.clone(),
            to: to.clone(),
            capacity: 1,
            policy: BufferPolicy::DropNewest,
            line: None,
        });
        plan.validate().unwrap();

        let (done_tx, done_rx) = mpsc::channel();
        let done_rx = std::sync::Mutex::new(done_rx);
        let executor = Arc::new(FnExecutor(
            move |node: &GraphNode, io: &mut NodeIo, _: &GraphContext| {
            match node.id.as_str() {
                "producer" => {
                    for value in 1..=4 {
                        io.emit("out", PortValue::Value(Value::Integer(value)))?;
                    }
                    let _ = done_tx.send(());
                }
                "consumer" => {
                    let _ = done_rx.lock().unwrap().recv();
                    while let Some(event) = io.recv("in")? {
                        io.emit("out", event.payload)?;
                    }
                }
                other => panic!("unexpected node {other}"),
            }
            Ok(())
        }));

        let mut session = GraphSession::start(plan, executor, GraphRunOptions::default()).unwrap();
        let mut received = Vec::new();
        while let Some(event) = session.recv_output().unwrap() {
            received.push(event.payload);
        }
        assert_eq!(received, vec![PortValue::Value(Value::Integer(1))]);
        assert_eq!(session.dropped_messages(), 3);
        assert_eq!(session.edge_dropped_messages(&from, &to), Some(3));
        session.cancel_and_join().unwrap();
    }

    #[test]
    fn combinators_validate_and_refuse_invalid_bounds() {
        let mut latest_plan = GraphPlan::new("latest_of_valid");
        latest_plan
            .add_node(source_node(
                "a_src",
                "out",
                scalar_schema(OutputType::Integer),
            ))
            .unwrap();
        latest_plan
            .add_node(source_node("b_src", "out", scalar_schema(OutputType::Text)))
            .unwrap();
        latest_plan
            .add_node(GraphNode {
                id: "latest".to_owned(),
                kind: GraphNodeKind::LatestOf,
                inputs: BTreeMap::from([
                    (
                        "a".to_owned(),
                        PortSchema::records(scalar_schema(OutputType::Integer)),
                    ),
                    (
                        "b".to_owned(),
                        PortSchema::records(scalar_schema(OutputType::Text)),
                    ),
                ]),
                outputs: BTreeMap::from([(
                    "latest".to_owned(),
                    PortSchema::records(scalar_schema(OutputType::Json)),
                )]),
                events: BTreeMap::new(),
                line: None,
            })
            .unwrap();
        latest_plan.add_edge(EdgeSpec::lossless(
            PortRef::new("a_src", "out"),
            PortRef::new("latest", "a"),
            4,
        ));
        latest_plan.add_edge(EdgeSpec::lossless(
            PortRef::new("b_src", "out"),
            PortRef::new("latest", "b"),
            4,
        ));
        let registry = dummy_registry(&["a_src", "b_src"]);
        latest_plan.validate_with_registry(&registry).unwrap();

        // Zip with missing right edge must be refused by registry validation.
        let mut bad_zip = GraphPlan::new("bad_zip");
        bad_zip
            .add_node(source_node(
                "left_src",
                "out",
                scalar_schema(OutputType::Integer),
            ))
            .unwrap();
        bad_zip
            .add_node(GraphNode {
                id: "zip".to_owned(),
                kind: GraphNodeKind::Zip,
                inputs: BTreeMap::from([
                    (
                        "left".to_owned(),
                        PortSchema::records(scalar_schema(OutputType::Integer)),
                    ),
                    (
                        "right".to_owned(),
                        PortSchema::records(scalar_schema(OutputType::Integer)),
                    ),
                ]),
                outputs: BTreeMap::from([(
                    "pairs".to_owned(),
                    PortSchema::records(json_list_schema()),
                )]),
                events: BTreeMap::new(),
                line: None,
            })
            .unwrap();
        bad_zip.add_edge(EdgeSpec::lossless(
            PortRef::new("left_src", "out"),
            PortRef::new("zip", "left"),
            4,
        ));
        assert!(bad_zip
            .validate_with_registry(&dummy_registry(&["left_src"]))
            .is_err());

        // KeyedJoin with max_pending_per_side == 0 must be refused statically.
        let mut bad_join = GraphPlan::new("bad_join");
        bad_join
            .add_node(source_node(
                "left_src",
                "out",
                scalar_schema(OutputType::Json),
            ))
            .unwrap();
        bad_join
            .add_node(source_node(
                "right_src",
                "out",
                scalar_schema(OutputType::Json),
            ))
            .unwrap();
        bad_join
            .add_node(GraphNode {
                id: "join".to_owned(),
                kind: GraphNodeKind::KeyedJoin {
                    key_pointer: "/id".to_owned(),
                    max_pending_per_side: 0,
                },
                inputs: BTreeMap::from([
                    (
                        "left".to_owned(),
                        PortSchema::records(scalar_schema(OutputType::Json)),
                    ),
                    (
                        "right".to_owned(),
                        PortSchema::records(scalar_schema(OutputType::Json)),
                    ),
                ]),
                outputs: BTreeMap::from([(
                    "joined".to_owned(),
                    PortSchema::records(scalar_schema(OutputType::Json)),
                )]),
                events: BTreeMap::new(),
                line: None,
            })
            .unwrap();
        bad_join.add_edge(EdgeSpec::lossless(
            PortRef::new("left_src", "out"),
            PortRef::new("join", "left"),
            4,
        ));
        bad_join.add_edge(EdgeSpec::lossless(
            PortRef::new("right_src", "out"),
            PortRef::new("join", "right"),
            4,
        ));
        let err = bad_join.validate().unwrap_err();
        assert!(
            format!("{err:#}").contains("max_pending_per_side"),
            "unexpected validation error: {err:#}"
        );
    }

    #[test]
    fn keyed_join_overflow_fails_closed_via_runtime_graph_executor() {
        let dir = tempfile::tempdir().unwrap();
        let registry =
            Registry::from_sources(&[include_str!("../manifests/core.json_parse.json")]).unwrap();

        let mut left_call = dummy_call("json.parse");
        left_call.parameters.insert(
            "text".to_owned(),
            Value::String(r#"[{"id":1},{"id":2},{"id":3}]"#.to_owned()),
        );
        let mut right_call = dummy_call("json.parse");
        right_call.parameters.insert(
            "text".to_owned(),
            Value::String(r#"[{"id":99}]"#.to_owned()),
        );

        let mut plan = GraphPlan::new("keyed_join_overflow");
        plan.add_node(GraphNode::applet(
            "left_src",
            left_call,
            BTreeMap::new(),
            BTreeMap::from([(
                "value".to_owned(),
                PortSchema::records(scalar_schema(OutputType::Json)),
            )]),
        ))
        .unwrap();
        plan.add_node(GraphNode::applet(
            "right_src",
            right_call,
            BTreeMap::new(),
            BTreeMap::from([(
                "value".to_owned(),
                PortSchema::records(scalar_schema(OutputType::Json)),
            )]),
        ))
        .unwrap();
        plan.add_node(GraphNode {
            id: "join".to_owned(),
            kind: GraphNodeKind::KeyedJoin {
                key_pointer: "/id".to_owned(),
                max_pending_per_side: 2,
            },
            inputs: BTreeMap::from([
                (
                    "left".to_owned(),
                    PortSchema::records(scalar_schema(OutputType::Json)),
                ),
                (
                    "right".to_owned(),
                    PortSchema::records(scalar_schema(OutputType::Json)),
                ),
            ]),
            outputs: BTreeMap::from([(
                "joined".to_owned(),
                PortSchema::records(scalar_schema(OutputType::Json)),
            )]),
            events: BTreeMap::new(),
            line: None,
        })
        .unwrap();
        plan.add_edge(EdgeSpec::lossless(
            PortRef::new("left_src", "value"),
            PortRef::new("join", "left"),
            8,
        ));
        plan.add_edge(EdgeSpec::lossless(
            PortRef::new("right_src", "value"),
            PortRef::new("join", "right"),
            8,
        ));
        plan.validate_with_registry(&registry).unwrap();

        let executor = Arc::new(RuntimeGraphExecutor::new(
            registry,
            RunOptions::new(dir.path().to_path_buf()),
        ));
        let session = GraphSession::start(plan, executor, GraphRunOptions::default()).unwrap();
        let err = session
            .run_to_completion()
            .expect_err("KeyedJoin must refuse overflow past max_pending_per_side");
        let message = format!("{err:#}");
        assert!(
            message.contains("pending buffer overflow") && message.contains("limit 2"),
            "unexpected overflow error: {message}"
        );
    }

    #[test]
    fn zip_latest_of_and_keyed_join_execute_end_to_end_via_runtime_graph_executor() {
        let dir = tempfile::tempdir().unwrap();
        let registry =
            Registry::from_sources(&[include_str!("../manifests/core.json_parse.json")]).unwrap();

        let records_node = |id: &str, json_text: &str| {
            let mut call = dummy_call("json.parse");
            call.parameters
                .insert("text".to_owned(), Value::String(json_text.to_owned()));
            GraphNode::applet(
                id,
                call,
                BTreeMap::new(),
                BTreeMap::from([(
                    "value".to_owned(),
                    PortSchema::records(scalar_schema(OutputType::Json)),
                )]),
            )
        };

        // 1) Zip: [1,2,3] x [10,20] -> [[1,10],[2,20]] (surplus 3 held)
        let mut zip_plan = GraphPlan::new("zip_e2e");
        zip_plan
            .add_node(records_node("left_src", "[1,2,3]"))
            .unwrap();
        zip_plan
            .add_node(records_node("right_src", "[10,20]"))
            .unwrap();
        zip_plan
            .add_node(GraphNode {
                id: "zip".to_owned(),
                kind: GraphNodeKind::Zip,
                inputs: BTreeMap::from([
                    (
                        "left".to_owned(),
                        PortSchema::records(scalar_schema(OutputType::Json)),
                    ),
                    (
                        "right".to_owned(),
                        PortSchema::records(scalar_schema(OutputType::Json)),
                    ),
                ]),
                outputs: BTreeMap::from([(
                    "pairs".to_owned(),
                    PortSchema::records(json_list_schema()),
                )]),
                events: BTreeMap::new(),
                line: None,
            })
            .unwrap();
        zip_plan.add_edge(EdgeSpec::lossless(
            PortRef::new("left_src", "value"),
            PortRef::new("zip", "left"),
            8,
        ));
        zip_plan.add_edge(EdgeSpec::lossless(
            PortRef::new("right_src", "value"),
            PortRef::new("zip", "right"),
            8,
        ));
        zip_plan.validate_with_registry(&registry).unwrap();
        let zip_exec = Arc::new(RuntimeGraphExecutor::new(
            registry.clone(),
            RunOptions::new(dir.path().to_path_buf()),
        ));
        let zip_res = GraphSession::start(zip_plan, zip_exec, GraphRunOptions::default())
            .unwrap()
            .run_to_completion()
            .unwrap();
        let zip_values: Vec<PortValue> = zip_res.outputs.into_iter().map(|e| e.payload).collect();
        assert_eq!(
            zip_values,
            vec![
                PortValue::Value(Value::List(vec![Value::Integer(1), Value::Integer(10)])),
                PortValue::Value(Value::List(vec![Value::Integer(2), Value::Integer(20)])),
            ]
        );

        // 2) LatestOf: combines latest values once both inputs have emitted.
        let mut latest_plan = GraphPlan::new("latest_e2e");
        latest_plan
            .add_node(records_node("a_src", "[1,2]"))
            .unwrap();
        latest_plan
            .add_node(records_node("b_src", r#"["x"]"#))
            .unwrap();
        latest_plan
            .add_node(GraphNode {
                id: "latest".to_owned(),
                kind: GraphNodeKind::LatestOf,
                inputs: BTreeMap::from([
                    (
                        "a".to_owned(),
                        PortSchema::records(scalar_schema(OutputType::Json)),
                    ),
                    (
                        "b".to_owned(),
                        PortSchema::records(scalar_schema(OutputType::Json)),
                    ),
                ]),
                outputs: BTreeMap::from([(
                    "latest".to_owned(),
                    PortSchema::records(scalar_schema(OutputType::Json)),
                )]),
                events: BTreeMap::new(),
                line: None,
            })
            .unwrap();
        latest_plan.add_edge(EdgeSpec::lossless(
            PortRef::new("a_src", "value"),
            PortRef::new("latest", "a"),
            8,
        ));
        latest_plan.add_edge(EdgeSpec::lossless(
            PortRef::new("b_src", "value"),
            PortRef::new("latest", "b"),
            8,
        ));
        latest_plan.validate_with_registry(&registry).unwrap();
        let latest_exec = Arc::new(RuntimeGraphExecutor::new(
            registry.clone(),
            RunOptions::new(dir.path().to_path_buf()),
        ));
        let latest_res = GraphSession::start(latest_plan, latest_exec, GraphRunOptions::default())
            .unwrap()
            .run_to_completion()
            .unwrap();
        assert!(
            !latest_res.outputs.is_empty(),
            "LatestOf must emit combined record once both inputs arrive"
        );
        let final_record = match &latest_res.outputs.last().unwrap().payload {
            PortValue::Value(Value::Record(fields)) => fields,
            other => panic!("expected record payload, got {other:?}"),
        };
        assert_eq!(final_record.get("a"), Some(&Value::Integer(2)));
        assert_eq!(final_record.get("b"), Some(&Value::String("x".to_owned())));

        // 3) KeyedJoin happy path: matches on /id FIFO regardless of arrival order.
        let mut join_plan = GraphPlan::new("join_e2e");
        join_plan
            .add_node(records_node(
                "left_src",
                r#"[{"id":1,"s":"L1"},{"id":2,"s":"L2"}]"#,
            ))
            .unwrap();
        join_plan
            .add_node(records_node(
                "right_src",
                r#"[{"id":2,"s":"R2"},{"id":1,"s":"R1"}]"#,
            ))
            .unwrap();
        join_plan
            .add_node(GraphNode {
                id: "join".to_owned(),
                kind: GraphNodeKind::KeyedJoin {
                    key_pointer: "/id".to_owned(),
                    max_pending_per_side: 4,
                },
                inputs: BTreeMap::from([
                    (
                        "left".to_owned(),
                        PortSchema::records(scalar_schema(OutputType::Json)),
                    ),
                    (
                        "right".to_owned(),
                        PortSchema::records(scalar_schema(OutputType::Json)),
                    ),
                ]),
                outputs: BTreeMap::from([(
                    "joined".to_owned(),
                    PortSchema::records(scalar_schema(OutputType::Json)),
                )]),
                events: BTreeMap::new(),
                line: None,
            })
            .unwrap();
        join_plan.add_edge(EdgeSpec::lossless(
            PortRef::new("left_src", "value"),
            PortRef::new("join", "left"),
            8,
        ));
        join_plan.add_edge(EdgeSpec::lossless(
            PortRef::new("right_src", "value"),
            PortRef::new("join", "right"),
            8,
        ));
        join_plan.validate_with_registry(&registry).unwrap();
        let join_exec = Arc::new(RuntimeGraphExecutor::new(
            registry,
            RunOptions::new(dir.path().to_path_buf()),
        ));
        let join_res = GraphSession::start(join_plan, join_exec, GraphRunOptions::default())
            .unwrap()
            .run_to_completion()
            .unwrap();
        assert_eq!(join_res.outputs.len(), 2);
        let mut keys = Vec::new();
        for event in &join_res.outputs {
            let PortValue::Value(Value::Record(fields)) = &event.payload else {
                panic!("expected joined record");
            };
            keys.push(fields.get("key").cloned());
        }
        keys.sort_by_key(|k| match k {
            Some(Value::Integer(n)) => *n,
            _ => -1,
        });
        assert_eq!(keys, vec![Some(Value::Integer(1)), Some(Value::Integer(2))]);
    }

    #[test]
    fn graph_timer_cancels_promptly_on_flag_and_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let make_plan = || {
            let mut plan = GraphPlan::new("timer_cancel");
            plan.add_node(GraphNode {
                id: "timer".to_owned(),
                kind: GraphNodeKind::Timer {
                    interval_ms: 60_000,
                },
                inputs: BTreeMap::new(),
                outputs: BTreeMap::new(),
                events: BTreeMap::from([(
                    "tick".to_owned(),
                    PortSchema::events(scalar_schema(OutputType::Integer)),
                )]),
                line: None,
            })
            .unwrap();
            plan.validate().unwrap();
            plan
        };

        // 1) Cooperative external cancellation flag.
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancel_trigger = Arc::clone(&cancelled);
        let executor = Arc::new(RuntimeGraphExecutor::new(
            Registry::default(),
            RunOptions::new(dir.path().to_path_buf()),
        ));
        let mut session = GraphSession::start(
            make_plan(),
            executor,
            GraphRunOptions {
                cancelled: Arc::clone(&cancelled),
                ..GraphRunOptions::default()
            },
        )
        .unwrap();
        let canceller = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            cancel_trigger.store(true, Ordering::Release);
        });
        let started = Instant::now();
        let err = session.recv_output().unwrap_err();
        canceller.join().unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(
            format!("{err:#}").contains("cancelled"),
            "unexpected cancel error: {err:#}"
        );
        let _ = session.cancel_and_join();

        // 2) Absolute deadline expiry.
        let executor = Arc::new(RuntimeGraphExecutor::new(
            Registry::default(),
            RunOptions::new(dir.path().to_path_buf()),
        ));
        let mut session = GraphSession::start(
            make_plan(),
            executor,
            GraphRunOptions {
                deadline: Some(Instant::now() + Duration::from_millis(60)),
                ..GraphRunOptions::default()
            },
        )
        .unwrap();
        let started = Instant::now();
        let err = session.recv_output().unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(
            format!("{err:#}").contains("deadline exceeded"),
            "unexpected deadline error: {err:#}"
        );
        let _ = session.cancel_and_join();
    }
}

// ---------------------------------------------------------------------------
// 4. Reactive event source manifests present and indexed
// ---------------------------------------------------------------------------

#[test]
fn reactive_event_source_manifests_are_present_and_indexed() {
    // Note: the repository ships `core.dbus_monitor_user.json` and
    // `core.dbus_monitor_system.json` (not `core.dbus_monitor.json`), and
    // `tail.follow.json` (not `core.fs_watch.json`), alongside
    // `core.hypr_socket2.json` and `core.hypr_events.json`.
    let sources = [
        (
            "core.hypr_socket2.json",
            "hypr.socket2",
            include_str!("../manifests/core.hypr_socket2.json"),
        ),
        (
            "core.hypr_events.json",
            "hypr.events",
            include_str!("../manifests/core.hypr_events.json"),
        ),
        (
            "core.dbus_monitor_user.json",
            "dbus.monitor_user",
            include_str!("../manifests/core.dbus_monitor_user.json"),
        ),
        (
            "core.dbus_monitor_system.json",
            "dbus.monitor_system",
            include_str!("../manifests/core.dbus_monitor_system.json"),
        ),
        (
            "tail.follow.json",
            "tail.follow",
            include_str!("../manifests/tail.follow.json"),
        ),
    ];

    let index = flow::bundled_manifests::index().expect("bundled manifest index");
    let raw_sources: Vec<&str> = sources.iter().map(|(_, _, body)| *body).collect();
    let registry = Registry::from_sources(&raw_sources).expect("event source manifests parse");

    for (file, name, _) in &sources {
        assert!(
            index.lookup_file(file).is_some(),
            "missing bundled manifest index entry for {file}"
        );
        let manifest = registry
            .resolve(name)
            .unwrap_or_else(|e| panic!("failed to resolve {name}: {e:#}"));
        assert_eq!(manifest.name, *name);
        assert!(
            !manifest.cacheable,
            "streaming event source {name} must not be cacheable"
        );
    }

    assert!(!registry.resolve("hypr.socket2").unwrap().accepts_stdin);
    assert!(!registry.resolve("hypr.events").unwrap().accepts_stdin);
    assert!(!registry.resolve("dbus.monitor_user").unwrap().accepts_stdin);
    assert!(
        !registry
            .resolve("dbus.monitor_system")
            .unwrap()
            .accepts_stdin
    );
}
