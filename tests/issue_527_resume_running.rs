//! Issue #527: checkpoint active-process recording, `checkpoint status`
//! `still_running` reporting, resume refusal while a recorded process is alive,
//! `boot_id`/`start_time` mismatch ignoring dead/recycled PIDs, and
//! `kill_orphans` cleanup.

#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
#[cfg(unix)]
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::{Child, Command};
#[cfg(unix)]
use std::time::{Duration, Instant};

#[cfg(unix)]
fn copy_dir_private(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    fs::set_permissions(dst, fs::Permissions::from_mode(0o700)).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&src_path).unwrap();
        if meta.is_dir() {
            copy_dir_private(&src_path, &dst_path);
        } else if meta.is_file() {
            fs::copy(&src_path, &dst_path).unwrap();
            fs::set_permissions(&dst_path, fs::Permissions::from_mode(0o600)).unwrap();
        }
    }
}

#[cfg(unix)]
fn wait_for_file(path: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    false
}

#[cfg(unix)]
fn wait_for_exit(child: &mut Child, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

#[cfg(unix)]
#[derive(serde::Serialize)]
struct JournalProcessRecord {
    pid: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    process_group: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    boot_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    start_time: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    step_id: Option<String>,
}

/// Replace the `"processes":[...]` array inside the raw `journal.json` envelope
/// `data` string without reordering any sibling fields, so the recomputed
/// SHA-256 checksum matches `JournalDisk`'s canonical serialization.
#[cfg(unix)]
fn replace_journal_processes(dir: &Path, processes: &[JournalProcessRecord]) {
    use sha2::{Digest, Sha256};

    #[derive(serde::Deserialize)]
    struct Envelope<'a> {
        #[serde(borrow)]
        data: &'a serde_json::value::RawValue,
    }

    let journal_path = dir.join("journal.json");
    let raw = fs::read_to_string(&journal_path).unwrap();
    let envelope: Envelope<'_> = serde_json::from_str(&raw).unwrap();
    let data = envelope.data.get();
    let marker = "\"processes\":[";
    let start = data
        .find(marker)
        .expect("snapshot journal must contain in_flight.processes");
    let arr_start = start + marker.len() - 1;
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escape = false;
    let mut arr_end = None;
    for (offset, ch) in data[arr_start..].char_indices() {
        if in_string {
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '[' => depth += 1,
            ']' => {
                depth -= 1;
                if depth == 0 {
                    arr_end = Some(arr_start + offset + 1);
                    break;
                }
            }
            _ => {}
        }
    }
    let arr_end = arr_end.expect("unterminated processes array in journal.json");
    let encoded = serde_json::to_string(processes).unwrap();
    let new_data = format!("{}{encoded}{}", &data[..arr_start], &data[arr_end..]);
    let checksum = format!("{:x}", Sha256::digest(new_data.as_bytes()));
    let updated = format!("{{\"checksum\":\"{checksum}\",\"data\":{new_data}}}");
    fs::write(&journal_path, updated).unwrap();
    fs::set_permissions(&journal_path, fs::Permissions::from_mode(0o600)).unwrap();
}

#[cfg(unix)]
fn write_live_script(cwd: &Path, pid_file: &Path, release_file: &Path) -> PathBuf {
    let script = cwd.join("stage.sh");
    let body = format!(
        "#!/bin/sh\necho $$ > '{}'\nwhile [ ! -f '{}' ]; do sleep 0.02; done\nprintf done\n",
        pid_file.display(),
        release_file.display()
    );
    fs::write(&script, body).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    script
}

#[cfg(unix)]
fn spawn_with_recorded_checkpoint() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf, Child, u32) {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().join("work");
    let ckpt = temp.path().join("ckpt");
    let snapshot = temp.path().join("ckpt-snapshot");
    let pid_file = temp.path().join("stage.pid");
    let release_file = temp.path().join("release");
    fs::create_dir_all(&cwd).unwrap();
    let _script = write_live_script(&cwd, &pid_file, &release_file);
    let program_path = cwd.join("main.program");
    let source = "run \"./stage.sh\"\n";
    fs::write(&program_path, source).unwrap();

    let runner_program = program_path.clone();
    let runner_ckpt = ckpt.clone();
    let runner_cwd = cwd.clone();
    let handle = std::thread::spawn(move || {
        let program = flow::parser::parse(source).unwrap();
        let registry = flow::manifest::Registry::default();
        let options = flow::runtime::RunOptions::new(runner_cwd);
        let checkpoint = flow::runtime::CheckpointOptions {
            directory: runner_ckpt,
            program_path: runner_program,
            resume: false,
            retry_uncertain: false,
        };
        flow::runtime::run_checkpointed(&program, &registry, &options, &checkpoint)
    });

    assert!(
        wait_for_file(&pid_file, Duration::from_secs(5)),
        "stage script did not write pid file"
    );
    let child_pid: u32 = fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    // Wait until the runtime durably records `child_pid` in `journal.json`.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut recorded = false;
    while Instant::now() < deadline {
        if let Ok(raw) = fs::read_to_string(ckpt.join("journal.json")) {
            if let Ok(json) = serde_json::from_str::<serde_json::Value>(&raw) {
                if json["data"]["in_flight"]["processes"]
                    .as_array()
                    .is_some_and(|list| list.iter().any(|p| p["pid"] == child_pid))
                {
                    recorded = true;
                    break;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(
        recorded,
        "journal.json did not durably record live stage pid {child_pid}"
    );

    // Copy the live checkpoint (with the live child's ProcessRecord) before releasing it.
    copy_dir_private(&ckpt, &snapshot);

    // Release the stage and verify `processes` is cleared on exit.
    fs::write(&release_file, b"go").unwrap();
    let result = handle.join().unwrap().unwrap();
    assert_eq!(result.output, b"done");

    let final_journal: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(ckpt.join("journal.json")).unwrap()).unwrap();
    assert!(
        final_journal["data"]["in_flight"].is_null(),
        "completed checkpoint should have no in_flight node"
    );

    // Spawn a fresh live sleep child and point the snapshot journal at its identity
    // for the status/refusal/mismatch/kill tests below.
    let child = Command::new("sleep")
        .arg("30")
        .process_group(0)
        .spawn()
        .unwrap();
    let pid = child.id();
    let boot_id = current_boot_id();
    let start_time = proc_start_time(pid);
    let snap_json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(snapshot.join("journal.json")).unwrap()).unwrap();
    let step_id = snap_json["data"]["in_flight"]["step_id"]
        .as_str()
        .map(str::to_owned);
    replace_journal_processes(
        &snapshot,
        &[JournalProcessRecord {
            pid,
            process_group: Some(pid),
            boot_id,
            start_time,
            step_id,
        }],
    );

    (temp, cwd, program_path, snapshot, child, pid)
}

#[cfg(target_os = "linux")]
fn current_boot_id() -> Option<String> {
    fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

#[cfg(all(unix, not(target_os = "linux")))]
fn current_boot_id() -> Option<String> {
    None
}

#[cfg(target_os = "linux")]
fn proc_start_time(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after = stat.rsplit_once(')')?.1;
    let mut fields = after.split_whitespace();
    let _state = fields.next()?;
    fields.nth(18)?.parse::<u64>().ok()
}

#[cfg(all(unix, not(target_os = "linux")))]
fn proc_start_time(_pid: u32) -> Option<u64> {
    None
}

#[cfg(unix)]
#[test]
fn records_live_stage_reports_status_refuses_resume_and_kills_orphans() {
    let (_temp, cwd, program_path, snapshot, mut child, pid) = spawn_with_recorded_checkpoint();

    // Verify `journal.json` has durable identity fields.
    let journal: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(snapshot.join("journal.json")).unwrap()).unwrap();
    let recorded = &journal["data"]["in_flight"]["processes"][0];
    assert_eq!(recorded["pid"], pid);
    assert_eq!(recorded["process_group"], pid);
    if cfg!(target_os = "linux") {
        assert!(recorded["boot_id"].as_str().is_some());
        assert!(recorded["start_time"].as_u64().is_some());
    }

    // `checkpoint status` reports `still_running` in JSON and text.
    let summary = flow::agent::checkpoint::summarize(&snapshot).unwrap();
    let still_running = summary["still_running"]
        .as_array()
        .expect("still_running must be present for live child");
    assert_eq!(still_running.len(), 1);
    assert_eq!(still_running[0]["pid"], pid);
    assert_eq!(still_running[0]["pgid"], pid);

    let status_out = Command::new(env!("CARGO_BIN_EXE_execute"))
        .args(["checkpoint", "status", &snapshot.to_string_lossy()])
        .output()
        .expect("run checkpoint status");
    assert!(
        status_out.status.success(),
        "{}",
        String::from_utf8_lossy(&status_out.stderr)
    );
    let status_text = String::from_utf8_lossy(&status_out.stdout);
    assert!(
        status_text.contains(&format!("still running: pid {pid}")),
        "{status_text}"
    );

    // Resume refuses while the recorded child is alive.
    let source = fs::read_to_string(&program_path).unwrap();
    let program = flow::parser::parse(&source).unwrap();
    let registry = flow::manifest::Registry::default();
    let options = flow::runtime::RunOptions::new(cwd);
    let checkpoint = flow::runtime::CheckpointOptions {
        directory: snapshot.clone(),
        program_path,
        resume: true,
        retry_uncertain: true,
    };
    let error = flow::runtime::run_checkpointed(&program, &registry, &options, &checkpoint)
        .err()
        .expect("resume must refuse while recorded child is alive");
    let message = format!("{error:#}");
    assert!(message.contains(&pid.to_string()), "{message}");
    assert!(message.contains("--kill-orphans"), "{message}");
    assert!(
        child.try_wait().unwrap().is_none(),
        "refused resume must leave child alive"
    );

    // `kill_orphans` terminates the verified child and clears `processes`.
    let killed =
        flow::agent::checkpoint::kill_orphans(&snapshot, Duration::from_millis(200)).unwrap();
    assert_eq!(killed, vec![pid]);
    assert!(
        wait_for_exit(&mut child, Duration::from_secs(2)),
        "kill_orphans must terminate the live child"
    );

    let after_summary = flow::agent::checkpoint::summarize(&snapshot).unwrap();
    assert!(
        after_summary.get("still_running").is_none(),
        "still_running must be cleared after kill_orphans: {after_summary}"
    );
}

#[cfg(unix)]
#[test]
fn boot_id_and_start_time_mismatch_ignore_live_pid() {
    let (_temp, cwd, program_path, snapshot, mut child, pid) = spawn_with_recorded_checkpoint();
    let source = fs::read_to_string(&program_path).unwrap();
    let program = flow::parser::parse(&source).unwrap();
    let registry = flow::manifest::Registry::default();
    let options = flow::runtime::RunOptions::new(cwd);
    let checkpoint = flow::runtime::CheckpointOptions {
        directory: snapshot.clone(),
        program_path,
        resume: true,
        retry_uncertain: false,
    };

    let snap_json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(snapshot.join("journal.json")).unwrap()).unwrap();
    let step_id = snap_json["data"]["in_flight"]["step_id"]
        .as_str()
        .map(str::to_owned);

    // Case 1: boot_id mismatch (simulating a reboot).
    replace_journal_processes(
        &snapshot,
        &[JournalProcessRecord {
            pid,
            process_group: Some(pid),
            boot_id: Some("00000000-0000-0000-0000-000000000000".to_owned()),
            start_time: proc_start_time(pid),
            step_id: step_id.clone(),
        }],
    );
    let summary = flow::agent::checkpoint::summarize(&snapshot).unwrap();
    assert!(
        summary.get("still_running").is_none(),
        "mismatched boot_id must not be reported as still running: {summary}"
    );
    let err = flow::runtime::run_checkpointed(&program, &registry, &options, &checkpoint)
        .err()
        .expect("uncertain node should still require --retry-uncertain");
    assert!(
        !format!("{err:#}").contains("still-running process"),
        "mismatched boot_id must not block resume as still running: {err:#}"
    );

    // Case 2: start_time mismatch (simulating a recycled PID on the same boot).
    if cfg!(target_os = "linux") {
        let actual_boot = current_boot_id().unwrap();
        let actual_start = proc_start_time(pid).unwrap();
        replace_journal_processes(
            &snapshot,
            &[JournalProcessRecord {
                pid,
                process_group: Some(pid),
                boot_id: Some(actual_boot),
                start_time: Some(actual_start.wrapping_add(1)),
                step_id,
            }],
        );
        let summary = flow::agent::checkpoint::summarize(&snapshot).unwrap();
        assert!(
            summary.get("still_running").is_none(),
            "mismatched start_time must not be reported as still running: {summary}"
        );
        let killed =
            flow::agent::checkpoint::kill_orphans(&snapshot, Duration::from_millis(100)).unwrap();
        assert!(
            killed.is_empty(),
            "mismatched start_time must never be killed"
        );
    }

    assert!(
        child.try_wait().unwrap().is_none(),
        "unrelated live child must remain untouched"
    );
    let _ = child.kill();
    let _ = child.wait();
}
