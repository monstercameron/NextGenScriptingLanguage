//! Static errors from `check`, `explain`, `inspect`, `help`, `run`,
//! `run --what-if`, `run --confirm` and `resume` use the same diagnostic code
//! and span, and gate refusals carry stable codes.

use serde_json::Value;
use std::path::Path;
use std::process::{Command, Output, Stdio};

/// The program from the issue: `if n is 3` compares the text input with an integer.
const PROGRAM: &str = "define a program named count_it
  accept path as text
  run \"printf\" with arguments [\"3\"]
run program count_it with path \"a\" as n
if n is 3
  run \"printf\" with arguments [\"three\\n\"]
";

const PARSE_ERROR_PROGRAM: &str = "if\n";

fn run(directory: &Path, arguments: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_execute"));
    command
        .args(arguments)
        .current_dir(directory)
        .stdin(Stdio::null());
    if arguments.contains(&"--what-if") || arguments.contains(&"--confirm") {
        #[cfg(unix)]
        command.env("XDG_STATE_HOME", directory.join("what-if-state"));
        #[cfg(windows)]
        command.env("LOCALAPPDATA", directory.join("what-if-local-app-data"));
    }
    if arguments.first() != Some(&"help") {
        // A private manifest folder keeps the run off the repository's manifests.
        let manifests = directory.join("manifests");
        std::fs::create_dir_all(&manifests).unwrap();
        let helper = serde_json::json!({
            "name": "ok.helper",
            "binary": env!("CARGO_BIN_EXE_execute"),
            "accepts_stdin": false,
            "parameters": {},
            "arguments": [{ "literal": "--version" }]
        });
        std::fs::write(manifests.join("ok.helper.json"), helper.to_string()).unwrap();
        command.arg("--manifest-dir").arg(&manifests);
    }
    command.output().unwrap()
}

fn final_json_line(stderr: &[u8]) -> Value {
    let text = String::from_utf8_lossy(stderr);
    let last = text
        .lines()
        .last()
        .unwrap_or_else(|| panic!("stderr is empty, expected a JSON object"));
    serde_json::from_str(last)
        .unwrap_or_else(|error| panic!("final stderr line is not JSON ({error}): {text}"))
}

fn assert_static_error(output: &Output, label: &str, expected_code: &str, expected_line: u64) {
    assert!(
        !output.status.success(),
        "{label} accepted a program that does not check"
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "",
        "{label} wrote stdout before failing; stderr: {}",
        String::from_utf8_lossy(&output.stderr).replace('\n', " | ")
    );
    let object = final_json_line(&output.stderr);
    assert_eq!(object["protocol"], "execute.error/1", "{label}: {object}");
    assert_eq!(object["category"], "static", "{label}: {object}");
    assert_eq!(object["code"], expected_code, "{label}: {object}");
    assert_eq!(object["exit_code"], 1, "{label}: {object}");
    assert_eq!(object["span"]["line"], expected_line, "{label}: {object}");
    assert!(
        object["message"]
            .as_str()
            .unwrap()
            .starts_with(&format!("line {expected_line}: ")),
        "{label}: {object}"
    );
}

#[test]
fn static_error_keeps_code_span_and_category_for_all_subcommands() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("count_it.program"), PROGRAM).unwrap();

    let check = run(directory.path(), &["check", "count_it.program", "--json"]);
    assert!(!check.status.success(), "check accepted invalid program");
    let check_report: Value = serde_json::from_slice(&check.stdout).unwrap();
    assert_eq!(check_report["protocol"], "execute.check/1");
    assert_eq!(check_report["ok"], false);
    let diagnostic = check_report["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["severity"] == "error")
        .expect("check report has an error diagnostic");
    let expected_code = diagnostic["code"]
        .as_str()
        .expect("check diagnostic has a code")
        .to_owned();
    assert_ne!(expected_code, "execute_error");
    assert!(
        diagnostic["span"]["line"] == 5
            || diagnostic["message"]
                .as_str()
                .is_some_and(|message| message.starts_with("line 5: ")),
        "{diagnostic}"
    );

    let cases: Vec<(&str, Vec<&str>)> = vec![
        (
            "explain",
            vec!["explain", "count_it.program", "--json-errors"],
        ),
        (
            "inspect",
            vec!["inspect", "count_it.program", "--json-errors"],
        ),
        ("help", vec!["help", "count_it.program", "--json-errors"]),
        ("run", vec!["run", "count_it.program", "--json-errors"]),
        (
            "run --what-if",
            vec!["run", "count_it.program", "--what-if", "--json-errors"],
        ),
        (
            "run --confirm",
            vec![
                "run",
                "count_it.program",
                "--confirm",
                "deadbeef",
                "--json-errors",
            ],
        ),
        (
            "resume",
            vec![
                "resume",
                "count_it.program",
                "--checkpoint",
                "ck",
                "--json-errors",
            ],
        ),
    ];

    for (label, arguments) in cases {
        let output = run(directory.path(), &arguments);
        assert_static_error(&output, label, "check.type_mismatch", 5);
    }
}

#[test]
fn parse_error_keeps_code_span_and_category_for_gate_subcommands() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("bad.program"), PARSE_ERROR_PROGRAM).unwrap();

    let check = run(directory.path(), &["check", "bad.program", "--json"]);
    assert!(
        !check.status.success(),
        "check accepted unparseable program"
    );
    let check_report: Value = serde_json::from_slice(&check.stdout).unwrap();
    assert_eq!(check_report["protocol"], "execute.check/1");
    assert_eq!(check_report["ok"], false);
    let diagnostic = check_report["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["severity"] == "error")
        .expect("check report has an error diagnostic");
    let expected_code = diagnostic["code"]
        .as_str()
        .expect("check diagnostic has a code")
        .to_owned();
    assert_ne!(expected_code, "execute_error");
    assert_eq!(diagnostic["span"]["line"], 1);

    let cases: Vec<(&str, Vec<&str>)> = vec![
        ("explain", vec!["explain", "bad.program", "--json-errors"]),
        ("inspect", vec!["inspect", "bad.program", "--json-errors"]),
        ("help", vec!["help", "bad.program", "--json-errors"]),
        (
            "run --what-if",
            vec!["run", "bad.program", "--what-if", "--json-errors"],
        ),
        (
            "run --confirm",
            vec![
                "run",
                "bad.program",
                "--confirm",
                "deadbeef",
                "--json-errors",
            ],
        ),
        (
            "resume",
            vec![
                "resume",
                "bad.program",
                "--checkpoint",
                "ck",
                "--json-errors",
            ],
        ),
    ];

    for (label, arguments) in cases {
        let output = run(directory.path(), &arguments);
        assert_static_error(&output, label, &expected_code, 1);
    }
}

#[cfg(feature = "agent-advisory")]
#[test]
fn gate_failures_emit_stable_codes_under_json_errors() {
    let directory = tempfile::tempdir().unwrap();

    // Policy header denial
    std::fs::write(
        directory.path().join("denied.program"),
        "# execute-policy: allow none\nuse value \"x\"\nthen save to \"written.txt\"\n",
    )
    .unwrap();
    let denied = run(
        directory.path(),
        &["run", "denied.program", "--json-errors"],
    );
    assert!(!denied.status.success());
    let object = final_json_line(&denied.stderr);
    assert_eq!(object["protocol"], "execute.error/1");
    assert_eq!(object["code"], "policy.denied");
    assert_eq!(object["category"], "policy");
    assert_eq!(object["exit_code"], 1);
    assert!(
        object["message"]
            .as_str()
            .unwrap()
            .contains("execute-policy header denies effects"),
        "{object}"
    );
    assert!(!directory.path().join("written.txt").exists());

    // Confirm fingerprint mismatch
    std::fs::write(
        directory.path().join("valid.program"),
        "use value \"payload\"\nthen save to \"out.txt\"\n",
    )
    .unwrap();
    let mismatch = run(
        directory.path(),
        &[
            "run",
            "valid.program",
            "--confirm",
            "0000000000000000",
            "--json-errors",
        ],
    );
    assert!(!mismatch.status.success());
    let object = final_json_line(&mismatch.stderr);
    assert_eq!(object["protocol"], "execute.error/1");
    assert_eq!(object["code"], "plan.changed");
    assert_eq!(object["category"], "policy");
    assert_eq!(object["exit_code"], 1);
    assert!(
        object["message"]
            .as_str()
            .unwrap()
            .contains("plan changed since --what-if"),
        "{object}"
    );
    assert!(!directory.path().join("out.txt").exists());

    // Confirm report validation mismatch
    std::fs::write(directory.path().join("bad-report.json"), "not json").unwrap();
    let bad_report = run(
        directory.path(),
        &[
            "run",
            "valid.program",
            "--confirm",
            "0000000000000000",
            "--confirm-report",
            "bad-report.json",
            "--json-errors",
        ],
    );
    assert!(!bad_report.status.success());
    let object = final_json_line(&bad_report.stderr);
    assert_eq!(object["protocol"], "execute.error/1");
    assert_eq!(object["code"], "confirm.mismatch");
    assert_eq!(object["category"], "policy");
    assert_eq!(object["exit_code"], 1);
}

#[test]
fn single_instance_lock_failure_emits_instance_locked_code() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("valid.program"),
        "use value \"payload\"\n",
    )
    .unwrap();
    let lock_path = directory.path().join("run.lock");
    let holder = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .unwrap();
    holder.try_lock().unwrap();

    let output = run(
        directory.path(),
        &[
            "run",
            "valid.program",
            "--single-instance",
            "run.lock",
            "--json-errors",
        ],
    );
    assert!(!output.status.success());
    let object = final_json_line(&output.stderr);
    assert_eq!(object["protocol"], "execute.error/1");
    assert_eq!(object["code"], "instance.locked");
    assert_eq!(object["category"], "execution");
    assert_eq!(object["exit_code"], 1);
}
