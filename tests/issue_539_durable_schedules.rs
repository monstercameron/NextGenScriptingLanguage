use chrono::{Local, TimeZone};
use flow::manifest::Registry;
use flow::parser::parse;
use flow::runtime::{
    run_service_with_schedule_state, MissedTickPolicy, RunOptions, ScheduleOptions, ServiceLimits,
};
use flow::schedule::{
    compute_due_runs, MissedRunPolicy, ScheduleSpec, ScheduleState, MAX_SCHEDULE_CATCH_UP_RUNS,
    SCHEDULE_STATE_VERSION,
};
use std::time::Duration;

fn local_epoch(year: i32, month: u32, day: u32, hour: u32, minute: u32, second: u32) -> i64 {
    Local
        .with_ymd_and_hms(year, month, day, hour, minute, second)
        .single()
        .expect("valid local wall time")
        .timestamp()
}

#[test]
fn default_missed_run_policy_is_run_once() {
    assert_eq!(MissedRunPolicy::default(), MissedRunPolicy::RunOnce);
}

#[test]
fn schedule_spec_parses_cron_and_intervals_and_rejects_invalid() {
    assert!(matches!(
        ScheduleSpec::parse("*/5 * * * *").unwrap(),
        ScheduleSpec::Cron(_)
    ));
    assert!(matches!(
        ScheduleSpec::parse("cron:0 3 * * *").unwrap(),
        ScheduleSpec::Cron(_)
    ));
    assert_eq!(
        ScheduleSpec::parse("every:60s").unwrap(),
        ScheduleSpec::IntervalSecs(60)
    );
    assert_eq!(
        ScheduleSpec::parse("every:5m").unwrap(),
        ScheduleSpec::IntervalSecs(300)
    );
    assert_eq!(
        ScheduleSpec::parse("interval:2h").unwrap(),
        ScheduleSpec::IntervalSecs(7200)
    );
    assert_eq!(
        ScheduleSpec::parse("every:1d").unwrap(),
        ScheduleSpec::IntervalSecs(86_400)
    );
    assert_eq!(
        ScheduleSpec::parse("every:3000ms").unwrap(),
        ScheduleSpec::IntervalSecs(3)
    );

    for bad in [
        "",
        "   ",
        "every:0s",
        "every:500ms",
        "every:abc",
        "every:10w",
        "interval:",
        "cron:* * *",
    ] {
        assert!(ScheduleSpec::parse(bad).is_err(), "accepted {bad:?}");
    }
}

#[test]
fn interval_downtime_catch_up_policies_skip_run_once_and_catch_up() {
    let spec = "every:60s";
    let base = 1_700_000_000i64;
    let mut state = ScheduleState::new(spec);
    state.record_run(base, Some(base + 60));

    // Down from base to base + 190: missed base+60, base+120, base+180 (3 ticks).
    let now = base + 190;

    let skipped = compute_due_runs(spec, &state, now, MissedRunPolicy::Skip).unwrap();
    assert!(skipped.runs_to_fire.is_empty());
    assert_eq!(skipped.due_count, 3);
    assert_eq!(skipped.missed_count, 3);
    assert_eq!(skipped.next_due_epoch_secs, Some(base + 240));
    assert_eq!(skipped.next_state.last_fired_epoch_secs, Some(base));
    assert_eq!(skipped.next_state.total_runs, 1);
    assert_eq!(skipped.next_state.missed_count, 3);
    assert!(!skipped.clock_stepped_back);

    let run_once = compute_due_runs(spec, &state, now, MissedRunPolicy::RunOnce).unwrap();
    assert_eq!(run_once.runs_to_fire, vec![base + 180]);
    assert_eq!(run_once.due_count, 3);
    assert_eq!(run_once.missed_count, 2);
    assert_eq!(run_once.next_due_epoch_secs, Some(base + 240));
    assert_eq!(run_once.next_state.last_fired_epoch_secs, Some(base + 180));
    assert_eq!(run_once.next_state.total_runs, 2);
    assert_eq!(run_once.next_state.missed_count, 2);

    let catch_two =
        compute_due_runs(spec, &state, now, MissedRunPolicy::CatchUp { max_runs: 2 }).unwrap();
    assert_eq!(catch_two.runs_to_fire, vec![base + 60, base + 120]);
    assert_eq!(catch_two.due_count, 3);
    assert_eq!(catch_two.missed_count, 1);
    assert_eq!(catch_two.next_due_epoch_secs, Some(base + 240));
    assert_eq!(catch_two.next_state.last_fired_epoch_secs, Some(base + 120));
    assert_eq!(catch_two.next_state.total_runs, 3);
    assert_eq!(catch_two.next_state.missed_count, 1);

    let catch_all =
        compute_due_runs(spec, &state, now, MissedRunPolicy::CatchUp { max_runs: 5 }).unwrap();
    assert_eq!(
        catch_all.runs_to_fire,
        vec![base + 60, base + 120, base + 180]
    );
    assert_eq!(catch_all.due_count, 3);
    assert_eq!(catch_all.missed_count, 0);
    assert_eq!(catch_all.next_due_epoch_secs, Some(base + 240));
    assert_eq!(catch_all.next_state.total_runs, 4);

    // Immediate restart after any policy must not re-fire.
    for updated in [
        &skipped.next_state,
        &run_once.next_state,
        &catch_two.next_state,
        &catch_all.next_state,
    ] {
        let immediate = compute_due_runs(
            spec,
            updated,
            now + 5,
            MissedRunPolicy::CatchUp { max_runs: 5 },
        )
        .unwrap();
        assert!(immediate.runs_to_fire.is_empty());
        assert_eq!(immediate.due_count, 0);
    }
}

#[test]
fn cron_downtime_catch_up_policies_skip_run_once_and_catch_up() {
    let spec = "*/5 * * * *";
    let t0 = local_epoch(2024, 6, 10, 10, 0, 0);
    let t1 = local_epoch(2024, 6, 10, 10, 5, 0);
    let t2 = local_epoch(2024, 6, 10, 10, 10, 0);
    let t3 = local_epoch(2024, 6, 10, 10, 15, 0);
    let t4 = local_epoch(2024, 6, 10, 10, 20, 0);
    let now = local_epoch(2024, 6, 10, 10, 16, 30);

    let mut state = ScheduleState::new(spec);
    state.record_run(t0, Some(t1));

    let skipped = compute_due_runs(spec, &state, now, MissedRunPolicy::Skip).unwrap();
    assert!(skipped.runs_to_fire.is_empty());
    assert_eq!(skipped.due_count, 3);
    assert_eq!(skipped.missed_count, 3);
    assert_eq!(skipped.next_due_epoch_secs, Some(t4));

    let run_once = compute_due_runs(spec, &state, now, MissedRunPolicy::RunOnce).unwrap();
    assert_eq!(run_once.runs_to_fire, vec![t3]);
    assert_eq!(run_once.due_count, 3);
    assert_eq!(run_once.missed_count, 2);
    assert_eq!(run_once.next_due_epoch_secs, Some(t4));
    assert_eq!(run_once.next_state.last_fired_epoch_secs, Some(t3));
    assert_eq!(run_once.next_state.total_runs, 2);

    let catch_two =
        compute_due_runs(spec, &state, now, MissedRunPolicy::CatchUp { max_runs: 2 }).unwrap();
    assert_eq!(catch_two.runs_to_fire, vec![t1, t2]);
    assert_eq!(catch_two.due_count, 3);
    assert_eq!(catch_two.missed_count, 1);
    assert_eq!(catch_two.next_due_epoch_secs, Some(t4));

    let catch_all =
        compute_due_runs(spec, &state, now, MissedRunPolicy::CatchUp { max_runs: 10 }).unwrap();
    assert_eq!(catch_all.runs_to_fire, vec![t1, t2, t3]);
    assert_eq!(catch_all.due_count, 3);
    assert_eq!(catch_all.missed_count, 0);
    assert_eq!(catch_all.next_due_epoch_secs, Some(t4));
}

#[test]
fn double_fire_is_prevented_within_same_cron_minute_and_interval_window() {
    // Cron: fired at 10:15:00, restart at 10:15:45 with next_due cleared or stale.
    let cron_spec = "*/5 * * * *";
    let t_fired = local_epoch(2024, 6, 10, 10, 15, 0);
    let mut cron_state = ScheduleState::new(cron_spec);
    cron_state.record_run(t_fired, None);
    let cron_again = compute_due_runs(
        cron_spec,
        &cron_state,
        t_fired + 45,
        MissedRunPolicy::CatchUp { max_runs: 5 },
    )
    .unwrap();
    assert!(cron_again.runs_to_fire.is_empty());
    assert_eq!(cron_again.due_count, 0);

    // Even with a stale next_due equal to the already-fired minute.
    cron_state.next_due_epoch_secs = Some(t_fired);
    let cron_stale = compute_due_runs(
        cron_spec,
        &cron_state,
        t_fired + 59,
        MissedRunPolicy::RunOnce,
    )
    .unwrap();
    assert!(cron_stale.runs_to_fire.is_empty());

    // Interval: fired at base, restart at base + 59s on 60s interval with stale next_due.
    let iv_spec = "every:60s";
    let base = 1_700_000_000i64;
    let mut iv_state = ScheduleState::new(iv_spec);
    iv_state.record_run(base, Some(base));
    let iv_again =
        compute_due_runs(iv_spec, &iv_state, base + 59, MissedRunPolicy::RunOnce).unwrap();
    assert!(iv_again.runs_to_fire.is_empty());
    assert_eq!(iv_again.next_due_epoch_secs, Some(base + 60));

    // At exactly base + 60s, it fires once.
    let iv_due = compute_due_runs(iv_spec, &iv_state, base + 60, MissedRunPolicy::RunOnce).unwrap();
    assert_eq!(iv_due.runs_to_fire, vec![base + 60]);
}

#[test]
fn clock_jump_backwards_and_huge_forward_jumps_are_safe() {
    // Interval backward step by 1 hour.
    let iv_spec = "every:60s";
    let base = 1_700_000_000i64;
    let mut iv_state = ScheduleState::new(iv_spec);
    iv_state.record_run(base, Some(base + 60));
    let back = base - 3600;
    let iv_back = compute_due_runs(
        iv_spec,
        &iv_state,
        back,
        MissedRunPolicy::CatchUp { max_runs: 10 },
    )
    .unwrap();
    assert!(iv_back.clock_stepped_back);
    assert!(iv_back.runs_to_fire.is_empty());
    assert_eq!(iv_back.next_state.last_fired_epoch_secs, Some(back));
    assert_eq!(iv_back.next_state.next_due_epoch_secs, Some(back + 60));

    // Scheduling resumes normally once clock advances past the lowered mark.
    let iv_resumed = compute_due_runs(
        iv_spec,
        &iv_back.next_state,
        back + 60,
        MissedRunPolicy::RunOnce,
    )
    .unwrap();
    assert!(!iv_resumed.clock_stepped_back);
    assert_eq!(iv_resumed.runs_to_fire, vec![back + 60]);

    // Cron backward step by 1 hour.
    let cron_spec = "*/5 * * * *";
    let cbase = local_epoch(2024, 6, 10, 12, 0, 0);
    let mut cstate = ScheduleState::new(cron_spec);
    cstate.record_run(cbase, Some(cbase + 300));
    let cback = cbase - 3600;
    let cron_back = compute_due_runs(
        cron_spec,
        &cstate,
        cback,
        MissedRunPolicy::CatchUp { max_runs: 10 },
    )
    .unwrap();
    assert!(cron_back.clock_stepped_back);
    assert!(cron_back.runs_to_fire.is_empty());
    assert_eq!(cron_back.next_state.last_fired_epoch_secs, Some(cback));
    assert_eq!(cron_back.next_state.next_due_epoch_secs, Some(cback + 300));

    // Cron resumes on next matching minute after step-back.
    let cron_resumed = compute_due_runs(
        cron_spec,
        &cron_back.next_state,
        cback + 310,
        MissedRunPolicy::RunOnce,
    )
    .unwrap();
    assert!(!cron_resumed.clock_stepped_back);
    assert_eq!(cron_resumed.runs_to_fire, vec![cback + 300]);

    // Huge forward jump (10 years) on interval is bounded and exact (no loop hang).
    let ten_years = 10 * 365 * 86_400i64;
    let huge = compute_due_runs(
        iv_spec,
        &iv_state,
        base + ten_years,
        MissedRunPolicy::CatchUp {
            max_runs: usize::MAX,
        },
    )
    .unwrap();
    assert_eq!(huge.runs_to_fire.len(), MAX_SCHEDULE_CATCH_UP_RUNS);
    assert_eq!(huge.runs_to_fire[0], base + 60);
    assert!(huge.missed_count > 0);
    assert!(huge.next_due_epoch_secs.unwrap() > base + ten_years);

    // Huge forward jump on cron is bounded by lookback window and terminates immediately.
    let huge_cron = compute_due_runs(
        cron_spec,
        &cstate,
        cbase + ten_years,
        MissedRunPolicy::CatchUp {
            max_runs: usize::MAX,
        },
    )
    .unwrap();
    assert_eq!(huge_cron.runs_to_fire.len(), MAX_SCHEDULE_CATCH_UP_RUNS);
    assert!(huge_cron.next_due_epoch_secs.unwrap() > cbase + ten_years);
}

#[test]
fn cron_handles_leap_day_and_impossible_date_without_looping() {
    let start = local_epoch(2024, 3, 1, 0, 0, 0);
    let mut leap_state = ScheduleState::new("0 0 29 2 *");
    leap_state.record_run(start, None);
    let leap_due =
        compute_due_runs("0 0 29 2 *", &leap_state, start, MissedRunPolicy::RunOnce).unwrap();
    assert!(leap_due.runs_to_fire.is_empty());
    assert_eq!(
        leap_due.next_due_epoch_secs,
        Some(local_epoch(2028, 2, 29, 0, 0, 0))
    );

    // Feb 31 never occurs; bounded forward search terminates cleanly with None.
    let impossible_state = ScheduleState::new("0 0 31 2 *");
    let impossible = compute_due_runs(
        "0 0 31 2 *",
        &impossible_state,
        start,
        MissedRunPolicy::RunOnce,
    )
    .unwrap();
    assert!(impossible.runs_to_fire.is_empty());
    assert_eq!(impossible.next_due_epoch_secs, None);
}

#[test]
fn spec_change_resets_schedule_without_firing_old_missed_ticks() {
    let base = 1_700_000_000i64;
    let mut state = ScheduleState::new("every:60s");
    state.record_run(base, Some(base + 60));

    let changed = compute_due_runs(
        "every:300s",
        &state,
        base + 1_000,
        MissedRunPolicy::CatchUp { max_runs: 10 },
    )
    .unwrap();
    assert!(changed.runs_to_fire.is_empty());
    assert_eq!(changed.next_state.schedule_spec, "every:300s");
    assert_eq!(changed.next_state.last_fired_epoch_secs, None);
    assert_eq!(changed.next_state.total_runs, 0);
    assert_eq!(changed.next_due_epoch_secs, Some(base + 1_300));
}

#[test]
fn atomic_persistence_round_trips_and_leaves_no_temp_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("schedule-state.json");

    assert_eq!(ScheduleState::load_optional(&path).unwrap(), None);
    assert!(ScheduleState::load(&path).is_err());

    let mut state = ScheduleState::new("0 3 * * *");
    state.record_run(1_700_000_000, Some(1_700_086_400));
    state.missed_count = 2;
    state.save_atomic(&path).unwrap();

    let loaded = ScheduleState::load(&path).unwrap();
    assert_eq!(loaded, state);
    assert_eq!(loaded.version, SCHEDULE_STATE_VERSION);
    assert_eq!(
        ScheduleState::load_optional(&path).unwrap(),
        Some(state.clone())
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "expected private 0600 mode, got {mode:o}");
    }

    // Overwrite and ensure no sibling .tmp files remain.
    state.record_run(1_700_086_400, Some(1_700_172_800));
    state.save_atomic(&path).unwrap();
    assert_eq!(ScheduleState::load(&path).unwrap(), state);

    let entries: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(entries.len(), 1, "unexpected sibling files: {entries:?}");
}

#[test]
fn load_and_save_refuse_corrupt_tampered_versioned_and_directory_targets() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.json");

    // Malformed JSON.
    std::fs::write(&path, "{not valid json").unwrap();
    assert!(ScheduleState::load(&path).is_err());
    assert!(ScheduleState::load_optional(&path).is_err());

    // Tampered state after valid save fails checksum verification.
    let mut state = ScheduleState::new("every:60s");
    state.record_run(1_700_000_000, Some(1_700_000_060));
    state.save_atomic(&path).unwrap();
    let mut json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    json["state"]["total_runs"] = serde_json::json!(999);
    std::fs::write(&path, serde_json::to_vec(&json).unwrap()).unwrap();
    assert!(
        ScheduleState::load(&path)
            .unwrap_err()
            .to_string()
            .contains("checksum"),
        "expected checksum mismatch error"
    );

    // Wrong version rejected.
    json["version"] = serde_json::json!(99);
    std::fs::write(&path, serde_json::to_vec(&json).unwrap()).unwrap();
    assert!(ScheduleState::load(&path).is_err());

    // Legacy v1 cron progress JSON does not pass ScheduleState::load.
    std::fs::write(
        &path,
        r#"{"version":1,"expression":"0 3 * * *","last_minute":28000000}"#,
    )
    .unwrap();
    assert!(ScheduleState::load(&path).is_err());

    // Unknown field rejected.
    let mut unknown = serde_json::json!({
        "version": SCHEDULE_STATE_VERSION,
        "checksum": "0".repeat(64),
        "extra": true,
        "state": {
            "version": SCHEDULE_STATE_VERSION,
            "schedule_spec": "every:60s",
            "last_fired_epoch_secs": null,
            "next_due_epoch_secs": null,
            "missed_count": 0,
            "total_runs": 0
        }
    });
    std::fs::write(&path, serde_json::to_vec(&unknown).unwrap()).unwrap();
    assert!(ScheduleState::load(&path).is_err());
    unknown.as_object_mut().unwrap().remove("extra");
    unknown["checksum"] = serde_json::json!("not-hex");
    std::fs::write(&path, serde_json::to_vec(&unknown).unwrap()).unwrap();
    assert!(ScheduleState::load(&path).is_err());

    // Empty spec rejected on save.
    let bad_state = ScheduleState::new("   ");
    assert!(bad_state.save_atomic(&dir.path().join("bad.json")).is_err());

    // Directory target refused for both load and save.
    assert!(ScheduleState::load(dir.path()).is_err());
    assert!(state.save_atomic(dir.path()).is_err());
}

#[cfg(unix)]
#[test]
fn load_and_save_refuse_symlinks_and_dangling_symlinks() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real.json");
    let link = dir.path().join("link.json");
    let dangling = dir.path().join("dangling.json");
    let missing = dir.path().join("does-not-exist.json");

    let mut state = ScheduleState::new("every:60s");
    state.record_run(1_700_000_000, Some(1_700_000_060));
    state.save_atomic(&real).unwrap();

    symlink(&real, &link).unwrap();
    assert!(ScheduleState::load(&link).is_err());
    assert!(ScheduleState::load_optional(&link).is_err());
    assert!(state.save_atomic(&link).is_err());

    symlink(&missing, &dangling).unwrap();
    assert!(ScheduleState::load(&dangling).is_err());
    assert!(ScheduleState::load_optional(&dangling).is_err());
    assert!(state.save_atomic(&dangling).is_err());
    assert!(!missing.exists());
}

#[test]
fn run_service_with_schedule_state_persists_interval_and_catches_up() {
    let dir = tempfile::tempdir().unwrap();
    let state_path = dir.path().join("interval-state.json");
    let program = parse("every 10 seconds\n  then encode \"tick\" as json\n").unwrap();
    let registry = Registry::default();
    let options = RunOptions {
        max_output_bytes: 1024,
        total_timeout: Some(Duration::from_secs(5)),
        ..RunOptions::new(dir.path().to_owned())
    };
    let limits = ServiceLimits {
        max_runs: Some(2),
        max_record_bytes: 1024,
    };

    // Seed state with 3 overdue ticks (25s ago, 15s ago, 5s ago), leaving the
    // next future tick ~5s out even if wall clock rolls over a second boundary.
    let now = Local::now().timestamp();
    let mut seeded = ScheduleState::new("every:10s");
    seeded.record_run(now - 35, Some(now - 25));
    seeded.save_atomic(&state_path).unwrap();

    let mut emitted = Vec::new();
    let result = run_service_with_schedule_state(
        &program,
        &registry,
        &options,
        &limits,
        &ScheduleOptions {
            missed_ticks: MissedTickPolicy::CatchUp { max_runs: 2 },
            ..ScheduleOptions::default()
        },
        &state_path,
        |bytes, _, _| {
            emitted.push(bytes.to_vec());
            Ok(())
        },
    )
    .unwrap();

    assert_eq!(result.runs, 2);
    assert_eq!(emitted.len(), 2);

    let persisted = ScheduleState::load(&state_path).unwrap();
    assert_eq!(persisted.schedule_spec, "every:10s");
    assert_eq!(persisted.total_runs, 3);
    assert_eq!(persisted.missed_count, 1);
    assert!(persisted.next_due_epoch_secs.unwrap() > now);

    // Immediate restart with short timeout must NOT double-fire before next_due.
    let restart_options = RunOptions {
        max_output_bytes: 1024,
        total_timeout: Some(Duration::from_millis(80)),
        ..RunOptions::new(dir.path().to_owned())
    };
    let mut restart_emitted = Vec::new();
    let restart_res = run_service_with_schedule_state(
        &program,
        &registry,
        &restart_options,
        &ServiceLimits {
            max_runs: Some(1),
            max_record_bytes: 1024,
        },
        &ScheduleOptions {
            missed_ticks: MissedTickPolicy::CatchUp { max_runs: 2 },
            ..ScheduleOptions::default()
        },
        &state_path,
        |bytes, _, _| {
            restart_emitted.push(bytes.to_vec());
            Ok(())
        },
    );
    assert!(
        restart_res.is_err(),
        "expected timeout while waiting for next future tick"
    );
    assert!(
        restart_emitted.is_empty(),
        "immediate restart must not double-fire"
    );
}

#[cfg(unix)]
#[test]
fn run_service_with_schedule_state_refuses_symlink_target() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real.json");
    let link = dir.path().join("link.json");
    symlink(&real, &link).unwrap();

    let program = parse("every 10 seconds\n  then encode \"tick\" as json\n").unwrap();
    let options = RunOptions {
        max_output_bytes: 1024,
        total_timeout: Some(Duration::from_secs(2)),
        ..RunOptions::new(dir.path().to_owned())
    };
    let err = run_service_with_schedule_state(
        &program,
        &Registry::default(),
        &options,
        &ServiceLimits {
            max_runs: Some(1),
            max_record_bytes: 1024,
        },
        &ScheduleOptions::default(),
        &link,
        |_, _, _| Ok(()),
    )
    .unwrap_err();
    assert!(
        format!("{err:#}").contains("symlink"),
        "expected symlink refusal error, got: {err:#}"
    );
}
