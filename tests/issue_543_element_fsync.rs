//! Issue #543: batched/deferred fsync for pure/retry-safe element begin records,
//! while keeping immediate durable begin records strictly enforced for uncertain
//! external side-effecting elements.
use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use tempfile::tempdir;

fn execute(args: &[&str], directory: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_execute"))
        .args(args)
        .current_dir(directory)
        .output()
        .unwrap()
}

fn write_command_applet(
    manifests: &Path,
    name: &str,
    log: &Path,
    stop_flag: &Path,
    cacheable: bool,
) {
    #[cfg(unix)]
    let (binary, arguments) = {
        let script = manifests.with_file_name(format!("{name}.sh"));
        let body = format!(
            "#!/bin/sh\necho \"$1\" >> '{}'\nif [ \"$1\" = \"STOP\" ] && [ ! -f '{}' ]; then\n  exit 1\nfi\nprintf '%s\\n' \"$1\"\n",
            log.display(),
            stop_flag.display(),
        );
        fs::write(&script, body).unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        (
            "/bin/sh",
            vec![
                serde_json::json!({"literal": script.to_string_lossy()}),
                serde_json::json!({"parameter": "text"}),
            ],
        )
    };
    #[cfg(windows)]
    let (binary, arguments) = {
        let script = manifests.with_file_name(format!("{name}.cmd"));
        let log_str = log.to_string_lossy().replace('"', "\"\"");
        let flag_str = stop_flag.to_string_lossy().replace('"', "\"\"");
        let body = format!(
            "@echo off\r\n>>\"{log_str}\" echo %~1\r\nif \"%~1\"==\"STOP\" if not exist \"{flag_str}\" exit /b 1\r\necho %~1\r\n"
        );
        fs::write(&script, body).unwrap();
        (
            "cmd.exe",
            vec![
                serde_json::json!({"literal": "/D"}),
                serde_json::json!({"literal": "/C"}),
                serde_json::json!({"literal": script.to_string_lossy()}),
                serde_json::json!({"parameter": "text"}),
            ],
        )
    };
    let manifest = serde_json::json!({
        "name": name,
        "binary": binary,
        "accepts_stdin": false,
        "cacheable": cacheable,
        "parameters": {"text": {"type": "string", "required": true}},
        "arguments": arguments,
        "contract": {
            "version": 1,
            "backend": "command",
            "lifecycle": {"kind": "oneshot"},
            "output": {"type": "text", "encoding": "raw", "trim_final_lf": true},
            "outcomes": [{"status": 0, "name": "success", "kind": "success"}],
            "capabilities": [],
            "effects": [],
            "ports": {
                "inputs": {"text": {"schema": {"type": "text"}, "delivery": "single"}},
                "outputs": {"value": {"schema": {"type": "text"}, "delivery": "single"}}
            }
        }
    });
    fs::write(manifests.join(format!("{name}.json")), manifest.to_string()).unwrap();
}

#[test]
fn pure_for_each_skips_uncertain_durable_begins_and_resumes_without_retry_flag() {
    let dir = tempdir().unwrap();
    let mut items: Vec<String> = (0..200).map(|i| format!("\"i{i}\"")).collect();
    items.push("\"STOP\"".to_owned());
    let program = format!(
        "for each item in [{}]\n  if item is \"STOP\"\n    read \"stop-flag.txt\"\n  use value item\n",
        items.join(", ")
    );
    fs::write(dir.path().join("loop.program"), program).unwrap();

    let first = execute(&["run", "loop.program", "--checkpoint", "ck"], dir.path());
    assert_ne!(
        first.status.code(),
        Some(0),
        "expected loop to pause at missing stop-flag.txt; stdout={} stderr={}",
        String::from_utf8_lossy(&first.stdout),
        String::from_utf8_lossy(&first.stderr)
    );

    let raw = fs::read_to_string(dir.path().join("ck").join("elements.jsonl"))
        .expect("elements.jsonl should exist mid-loop");
    let entries: Vec<Value> = raw
        .lines()
        .map(|line| serde_json::from_str(line).expect("valid JSON line"))
        .collect();
    let commits: Vec<&Value> = entries
        .iter()
        .filter(|value| value.get("kind").and_then(Value::as_str) == Some("commit"))
        .collect();
    let uncertain_begins: Vec<&Value> = entries
        .iter()
        .filter(|value| {
            value.get("kind").and_then(Value::as_str) == Some("begin")
                && value.get("uncertain").and_then(Value::as_bool) == Some(true)
        })
        .collect();
    assert_eq!(commits.len(), 200);
    assert!(
        uncertain_begins.is_empty(),
        "pure/retry-safe elements must not emit uncertain durable begins: {uncertain_begins:?}"
    );

    fs::write(dir.path().join("stop-flag.txt"), "go").unwrap();
    let resumed = execute(
        &["resume", "loop.program", "--checkpoint", "ck"],
        dir.path(),
    );
    assert_eq!(
        resumed.status.code(),
        Some(0),
        "plain resume should succeed for retry-safe loop; stdout={} stderr={}",
        String::from_utf8_lossy(&resumed.stdout),
        String::from_utf8_lossy(&resumed.stderr)
    );
}

#[test]
fn uncertain_external_command_keeps_durable_begin_and_gates_resume() {
    let dir = tempdir().unwrap();
    let manifests = dir.path().join("manifests");
    fs::create_dir(&manifests).unwrap();
    let log = dir.path().join("runs.log");
    let stop_flag = dir.path().join("stop-flag.txt");
    write_command_applet(&manifests, "ext.step", &log, &stop_flag, false);

    let program = "for each item in [\"a\", \"b\", \"STOP\"]\n  run ext.step with text item\n";
    fs::write(dir.path().join("ext.program"), program).unwrap();

    let first = execute(
        &[
            "run",
            "ext.program",
            "--manifest-dir",
            manifests.to_str().unwrap(),
            "--checkpoint",
            "ck",
        ],
        dir.path(),
    );
    assert_ne!(
        first.status.code(),
        Some(0),
        "expected external command STOP to fail"
    );

    let raw = fs::read_to_string(dir.path().join("ck").join("elements.jsonl"))
        .expect("elements.jsonl should exist after uncertain failure");
    let entries: Vec<Value> = raw
        .lines()
        .map(|line| serde_json::from_str(line).expect("valid JSON line"))
        .collect();
    for expected_index in 0..=2u64 {
        assert!(
            entries.iter().any(|entry| {
                entry.get("kind").and_then(Value::as_str) == Some("begin")
                    && entry.get("index").and_then(Value::as_u64) == Some(expected_index)
                    && entry.get("uncertain").and_then(Value::as_bool) == Some(true)
            }),
            "missing durable uncertain begin for element {expected_index}: {entries:?}"
        );
    }
    assert!(
        !entries.iter().any(|entry| {
            entry.get("kind").and_then(Value::as_str) == Some("commit")
                && entry.get("index").and_then(Value::as_u64) == Some(2)
        }),
        "failed element 2 must not have a commit record: {entries:?}"
    );

    fs::write(&stop_flag, "go").unwrap();
    let refused = execute(
        &[
            "resume",
            "ext.program",
            "--manifest-dir",
            manifests.to_str().unwrap(),
            "--checkpoint",
            "ck",
        ],
        dir.path(),
    );
    assert_ne!(
        refused.status.code(),
        Some(0),
        "plain resume must refuse uncertain element without --retry-uncertain"
    );
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("--retry-uncertain"),
        "expected refusal to mention --retry-uncertain, got: {}",
        String::from_utf8_lossy(&refused.stderr)
    );

    let retried = execute(
        &[
            "resume",
            "ext.program",
            "--manifest-dir",
            manifests.to_str().unwrap(),
            "--checkpoint",
            "ck",
            "--retry-uncertain",
        ],
        dir.path(),
    );
    assert_eq!(
        retried.status.code(),
        Some(0),
        "resume with --retry-uncertain should succeed; stdout={} stderr={}",
        String::from_utf8_lossy(&retried.stdout),
        String::from_utf8_lossy(&retried.stderr)
    );

    let ran: Vec<String> = fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(|line| line.trim().to_owned())
        .collect();
    assert_eq!(
        ran,
        vec!["a", "b", "STOP", "STOP"],
        "committed uncertain elements must not replay on retry"
    );
}

#[test]
fn cacheable_read_only_native_command_skips_uncertain_begin_and_resumes_plainly() {
    let dir = tempdir().unwrap();
    let manifests = dir.path().join("manifests");
    fs::create_dir(&manifests).unwrap();
    let log = dir.path().join("pure.log");
    let stop_flag = dir.path().join("stop-flag.txt");
    write_command_applet(&manifests, "native.pure", &log, &stop_flag, true);

    let program = "for each item in [\"a\", \"b\", \"STOP\"]\n  run native.pure with text item\n";
    fs::write(dir.path().join("pure.program"), program).unwrap();

    let first = execute(
        &[
            "run",
            "pure.program",
            "--manifest-dir",
            manifests.to_str().unwrap(),
            "--checkpoint",
            "ck",
        ],
        dir.path(),
    );
    assert_ne!(
        first.status.code(),
        Some(0),
        "expected STOP element to fail before stop-flag.txt exists"
    );

    let raw = fs::read_to_string(dir.path().join("ck").join("elements.jsonl"))
        .expect("elements.jsonl should exist mid-loop");
    let entries: Vec<Value> = raw
        .lines()
        .map(|line| serde_json::from_str(line).expect("valid JSON line"))
        .collect();
    assert!(
        entries.iter().all(|entry| {
            !(entry.get("kind").and_then(Value::as_str) == Some("begin")
                && entry.get("uncertain").and_then(Value::as_bool) == Some(true))
        }),
        "cacheable read-only native command must not emit uncertain durable begins: {entries:?}"
    );

    fs::write(&stop_flag, "go").unwrap();
    let resumed = execute(
        &[
            "resume",
            "pure.program",
            "--manifest-dir",
            manifests.to_str().unwrap(),
            "--checkpoint",
            "ck",
        ],
        dir.path(),
    );
    assert_eq!(
        resumed.status.code(),
        Some(0),
        "plain resume should succeed for cacheable read-only native command; stdout={} stderr={}",
        String::from_utf8_lossy(&resumed.stdout),
        String::from_utf8_lossy(&resumed.stderr)
    );
}
