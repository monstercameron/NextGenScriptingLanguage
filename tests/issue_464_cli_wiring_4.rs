// Command-line wiring for `execute check` on standard input (#464), for several files in one
// `check` (#464) and for `execute migrate scan` (#402). Each test runs the built binary in a
// temporary directory with its default manifests.

use serde_json::Value;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

// A syntax error on line 2 (the first line is valid).
const ONE_ERROR: &str = "accept a as text\nrun \"true\" |\n";
const VALID: &str = "run \"true\"\n";

fn describe(output: &Output) -> String {
    format!(
        "status {:?} stdout {:?} stderr {:?}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn execute(directory: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_execute"))
        .current_dir(directory)
        .args(arguments)
        .output()
        .unwrap()
}

fn execute_with_stdin_bytes(directory: &Path, arguments: &[&str], bytes: &[u8]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_execute"))
        .current_dir(directory)
        .args(arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(bytes).unwrap();
    child.wait_with_output().unwrap()
}

fn execute_with_stdin(directory: &Path, arguments: &[&str], text: &str) -> Output {
    execute_with_stdin_bytes(directory, arguments, text.as_bytes())
}

fn assert_no_null_values(value: &Value, context: &str) {
    match value {
        Value::Null => panic!("unexpected null value in {context}: {value}"),
        Value::Array(items) => {
            for item in items {
                assert_no_null_values(item, context);
            }
        }
        Value::Object(map) => {
            for (key, item) in map {
                assert_no_null_values(item, &format!("{context}.{key}"));
            }
        }
        _ => {}
    }
}

/// The (code, line) of each error diagnostic of one check report, in report order.
fn error_sites(report: &Value) -> Vec<(String, u64)> {
    report["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|diagnostic| diagnostic["severity"] == "error")
        .map(|diagnostic| {
            (
                diagnostic["code"].as_str().unwrap_or_default().to_owned(),
                diagnostic["span"]["line"].as_u64().unwrap_or(0),
            )
        })
        .collect()
}

fn parse_json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("{error}: {}", describe(output)))
}

#[test]
fn stdin_check_reports_the_same_diagnostics_as_the_file() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(directory.path().join("bad.program"), ONE_ERROR).unwrap();
    let from_file = execute(directory.path(), &["check", "bad.program", "--json"]);
    let from_stdin = execute_with_stdin(
        directory.path(),
        &["check", "--stdin", "--path", "bad.program", "--json"],
        ONE_ERROR,
    );
    let from_dash = execute_with_stdin(
        directory.path(),
        &["check", "-", "--path", "bad.program", "--json"],
        ONE_ERROR,
    );
    let file_sites = error_sites(&parse_json(&from_file));
    assert!(!file_sites.is_empty(), "{}", describe(&from_file));
    assert_eq!(
        error_sites(&parse_json(&from_stdin)),
        file_sites,
        "{}",
        describe(&from_stdin)
    );
    assert_eq!(
        error_sites(&parse_json(&from_dash)),
        file_sites,
        "{}",
        describe(&from_dash)
    );
    assert_eq!(from_file.status.code(), from_stdin.status.code());
}

#[test]
fn stdin_check_of_a_valid_program_succeeds_and_names_standard_input_by_default() {
    let directory = tempfile::tempdir().unwrap();
    let output = execute_with_stdin(directory.path(), &["check", "--stdin", "--json"], VALID);
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let report = parse_json(&output);
    assert_eq!(report["ok"], true, "{}", describe(&output));
    assert_eq!(report["path"], "<stdin>");
}

#[test]
fn stdin_check_refuses_fix_and_oversized_input() {
    let directory = tempfile::tempdir().unwrap();
    let fixed = execute_with_stdin(directory.path(), &["check", "--stdin", "--fix"], VALID);
    assert!(!fixed.status.success(), "{}", describe(&fixed));
    assert!(
        String::from_utf8_lossy(&fixed.stderr).contains("standard input"),
        "{}",
        describe(&fixed)
    );
    // Larger than the one mebibyte a called program file may be.
    let oversized = VALID.repeat(100_000);
    let output = execute_with_stdin(directory.path(), &["check", "--stdin"], &oversized);
    assert!(!output.status.success(), "{}", describe(&output));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("larger than 1 MiB"),
        "{}",
        describe(&output)
    );
}

#[test]
fn several_files_each_report_their_error_in_argument_order() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(directory.path().join("a.program"), ONE_ERROR).unwrap();
    fs::write(directory.path().join("b.program"), ONE_ERROR).unwrap();

    let output = execute(
        directory.path(),
        &["check", "a.program", "b.program", "--json"],
    );
    assert_eq!(output.status.code(), Some(1), "{}", describe(&output));
    let reports = parse_json(&output);
    let reports = reports.as_array().expect("an array of per-file documents");
    assert_eq!(reports.len(), 2, "{}", describe(&output));
    assert_eq!(reports[0]["path"], "a.program");
    assert_eq!(reports[1]["path"], "b.program");
    for report in reports {
        assert!(!error_sites(report).is_empty(), "{report}");
    }

    let compact = execute(
        directory.path(),
        &["check", "a.program", "b.program", "--json=compact"],
    );
    assert_eq!(compact.status.code(), Some(1), "{}", describe(&compact));
    let lines: Vec<&str> = std::str::from_utf8(&compact.stdout)
        .unwrap()
        .lines()
        .collect();
    assert_eq!(lines.len(), 2, "{}", describe(&compact));
    let first: Value = serde_json::from_str(lines[0]).unwrap();
    let second: Value = serde_json::from_str(lines[1]).unwrap();
    assert_eq!(first["path"], "a.program");
    assert_eq!(second["path"], "b.program");
}

#[test]
fn a_single_file_keeps_the_object_document() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(directory.path().join("ok.program"), VALID).unwrap();
    let output = execute(directory.path(), &["check", "ok.program", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let report = parse_json(&output);
    assert!(report.is_object(), "{}", describe(&output));
    assert_eq!(report["protocol"], "execute.check/1");
    assert_eq!(report["validation"], "static");
    assert_eq!(report["ok"], true);
    for key in ["path", "path_bytes", "diagnostics"] {
        assert!(report.get(key).is_some(), "missing {key}: {report}");
    }
}

#[test]
fn migrate_scan_reports_the_home_it_was_given() {
    let directory = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let home_text = home.path().to_str().unwrap();
    let output = execute(
        directory.path(),
        &["migrate", "scan", "--home", home_text, "--json"],
    );
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let report = parse_json(&output);
    assert_eq!(report["protocol"], "execute.migrate-scan/1");
}

#[test]
fn single_file_compact_check_emits_one_line_without_utf8_path_bytes_or_nulls() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(directory.path().join("ok.program"), VALID).unwrap();
    let ok_out = execute(directory.path(), &["check", "ok.program", "--json=compact"]);
    assert_eq!(ok_out.status.code(), Some(0), "{}", describe(&ok_out));
    let ok_text = std::str::from_utf8(&ok_out.stdout).unwrap();
    assert_eq!(ok_text.lines().count(), 1, "{}", describe(&ok_out));
    let ok_report: Value = serde_json::from_str(ok_text.trim_end()).unwrap();
    assert_eq!(ok_report["protocol"], "execute.check/1");
    assert_eq!(ok_report["validation"], "static");
    assert_eq!(ok_report["ok"], true);
    assert_eq!(ok_report["path"], "ok.program");
    assert!(ok_report.get("path_bytes").is_none(), "{ok_report}");
    assert_eq!(ok_report["diagnostics"], serde_json::json!([]));
    assert_no_null_values(&ok_report, "ok_compact");

    let fixable = "accept name as text\nrun \"printf\" with arguments [\"%s\", nme]\n";
    fs::write(directory.path().join("fix.program"), fixable).unwrap();
    let fix_out = execute(
        directory.path(),
        &["check", "fix.program", "--json=compact"],
    );
    assert_eq!(fix_out.status.code(), Some(1), "{}", describe(&fix_out));
    let fix_text = std::str::from_utf8(&fix_out.stdout).unwrap();
    assert_eq!(fix_text.lines().count(), 1, "{}", describe(&fix_out));
    let fix_report: Value = serde_json::from_str(fix_text.trim_end()).unwrap();
    assert_eq!(fix_report["ok"], false);
    assert_eq!(fix_report["path"], "fix.program");
    assert!(fix_report.get("path_bytes").is_none(), "{fix_report}");
    assert_no_null_values(&fix_report, "fix_compact");
    let undefined = fix_report["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|diagnostic| diagnostic["code"] == "check.undefined_name")
        .unwrap();
    assert_eq!(undefined["fixes"][0]["edits"][0]["replacement"], "name");
    assert!(
        undefined["fixes"][0]["edits"][0].get("span").is_none(),
        "redundant edit span should be omitted: {undefined}"
    );
}

#[test]
fn stdin_dash_defaults_to_stdin_path_and_compact_omits_path_bytes() {
    let directory = tempfile::tempdir().unwrap();
    let dash = execute_with_stdin(directory.path(), &["check", "-", "--json"], VALID);
    assert_eq!(dash.status.code(), Some(0), "{}", describe(&dash));
    let dash_report = parse_json(&dash);
    assert_eq!(dash_report["ok"], true);
    assert_eq!(dash_report["path"], "<stdin>");
    assert_no_null_values(&dash_report, "dash_json");

    let compact = execute_with_stdin(
        directory.path(),
        &["check", "--stdin", "--json=compact"],
        VALID,
    );
    assert_eq!(compact.status.code(), Some(0), "{}", describe(&compact));
    let compact_text = std::str::from_utf8(&compact.stdout).unwrap();
    assert_eq!(compact_text.lines().count(), 1, "{}", describe(&compact));
    let compact_report: Value = serde_json::from_str(compact_text.trim_end()).unwrap();
    assert_eq!(compact_report["ok"], true);
    assert_eq!(compact_report["path"], "<stdin>");
    assert!(
        compact_report.get("path_bytes").is_none(),
        "{compact_report}"
    );
    assert_no_null_values(&compact_report, "stdin_compact");

    let named = execute_with_stdin(
        directory.path(),
        &["check", "-", "--path", "virtual.program", "--json=compact"],
        ONE_ERROR,
    );
    assert_eq!(named.status.code(), Some(1), "{}", describe(&named));
    let named_text = std::str::from_utf8(&named.stdout).unwrap();
    assert_eq!(named_text.lines().count(), 1, "{}", describe(&named));
    let named_report: Value = serde_json::from_str(named_text.trim_end()).unwrap();
    assert_eq!(named_report["ok"], false);
    assert_eq!(named_report["path"], "virtual.program");
    assert!(named_report.get("path_bytes").is_none(), "{named_report}");
    assert!(!error_sites(&named_report).is_empty(), "{named_report}");
    assert_no_null_values(&named_report, "named_stdin_compact");
}

#[test]
fn stdin_check_rejects_invalid_utf8_and_conflicting_flags() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(directory.path().join("ok.program"), VALID).unwrap();

    let bad_utf8 = execute_with_stdin_bytes(
        directory.path(),
        &["check", "--stdin", "--json"],
        b"\xff\xfe",
    );
    assert!(!bad_utf8.status.success(), "{}", describe(&bad_utf8));
    assert!(
        String::from_utf8_lossy(&bad_utf8.stderr).contains("not UTF-8"),
        "{}",
        describe(&bad_utf8)
    );

    for (arguments, expected) in [
        (
            vec!["check", "--path", "x.program", "ok.program"],
            "--path requires --stdin or -",
        ),
        (
            vec!["check", "--stdin", "ok.program"],
            "--stdin cannot be combined with a workflow file",
        ),
        (
            vec!["check", "--stdin", "--stdin"],
            "--stdin may be specified only once",
        ),
        (
            vec!["check", "--stdin", "--path", "a", "--path", "b"],
            "--path may be specified only once",
        ),
        (
            vec!["check", "ok.program", "--json", "--json=compact"],
            "--json=compact cannot be combined with --json or --format",
        ),
        (
            vec![
                "check",
                "ok.program",
                "--format",
                "github",
                "--json=compact",
            ],
            "--json=compact cannot be combined with --json or --format",
        ),
        (
            vec![
                "check",
                "ok.program",
                "--json=compact",
                "--format",
                "github",
            ],
            "--json=compact cannot be combined with --format github",
        ),
        (
            vec!["explain", "ok.program", "--json=compact"],
            "unknown or unsupported option `--json=compact`",
        ),
    ] {
        let output = execute(directory.path(), &arguments);
        assert!(!output.status.success(), "{}", describe(&output));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(expected),
            "expected {expected:?} for {arguments:?}: {}",
            describe(&output)
        );
    }
}

#[test]
fn several_files_mix_valid_failing_and_missing_in_argument_order() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(directory.path().join("ok.program"), VALID).unwrap();
    fs::write(directory.path().join("ok2.program"), VALID).unwrap();
    fs::write(directory.path().join("bad.program"), ONE_ERROR).unwrap();

    let all_ok = execute(
        directory.path(),
        &["check", "ok.program", "ok2.program", "--json"],
    );
    assert_eq!(all_ok.status.code(), Some(0), "{}", describe(&all_ok));
    let ok_reports = parse_json(&all_ok);
    let ok_reports = ok_reports.as_array().expect("multi-file array");
    assert_eq!(ok_reports.len(), 2);
    assert_eq!(ok_reports[0]["ok"], true);
    assert_eq!(ok_reports[1]["ok"], true);
    assert_no_null_values(&Value::Array(ok_reports.clone()), "all_ok_multi");

    let mixed = execute(
        directory.path(),
        &[
            "check",
            "ok.program",
            "bad.program",
            "missing.program",
            "--json",
        ],
    );
    assert_eq!(mixed.status.code(), Some(1), "{}", describe(&mixed));
    let reports = parse_json(&mixed);
    assert_no_null_values(&reports, "mixed_multi");
    let reports = reports.as_array().expect("multi-file array");
    assert_eq!(reports.len(), 3, "{}", describe(&mixed));
    assert_eq!(reports[0]["path"], "ok.program");
    assert_eq!(reports[0]["ok"], true);
    assert_eq!(reports[1]["path"], "bad.program");
    assert_eq!(reports[1]["ok"], false);
    assert!(!error_sites(&reports[1]).is_empty());
    assert_eq!(reports[2]["path"], "missing.program");
    assert_eq!(reports[2]["ok"], false);
    assert_eq!(reports[2]["diagnostics"][0]["code"], "check_failed");

    let mixed_compact = execute(
        directory.path(),
        &[
            "check",
            "ok.program",
            "bad.program",
            "missing.program",
            "--json=compact",
        ],
    );
    assert_eq!(
        mixed_compact.status.code(),
        Some(1),
        "{}",
        describe(&mixed_compact)
    );
    let lines: Vec<&str> = std::str::from_utf8(&mixed_compact.stdout)
        .unwrap()
        .lines()
        .collect();
    assert_eq!(lines.len(), 3, "{}", describe(&mixed_compact));
    let parsed: Vec<Value> = lines
        .into_iter()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    for (report, expected_path) in
        parsed
            .iter()
            .zip(["ok.program", "bad.program", "missing.program"])
    {
        assert_eq!(report["path"], expected_path);
        assert!(report.get("path_bytes").is_none(), "{report}");
        assert_no_null_values(report, "mixed_compact");
    }
    assert_eq!(parsed[0]["ok"], true);
    assert_eq!(parsed[1]["ok"], false);
    assert_eq!(parsed[2]["ok"], false);
    assert_eq!(parsed[2]["diagnostics"][0]["code"], "check_failed");
}

#[test]
fn deny_warnings_returns_ok_false_with_warning_only_diagnostics() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(
        directory.path().join("warn.program"),
        "run \"echo\" with arguments [\"$HOME/path\"]\n",
    )
    .unwrap();

    let allowed = execute(directory.path(), &["check", "warn.program", "--json"]);
    assert_eq!(allowed.status.code(), Some(0), "{}", describe(&allowed));
    let allowed_report = parse_json(&allowed);
    assert_eq!(allowed_report["ok"], true);
    assert!(
        allowed_report["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|diagnostic| diagnostic["severity"] == "warning"),
        "{allowed_report}"
    );
    assert_no_null_values(&allowed_report, "warning_allowed");

    let denied = execute(
        directory.path(),
        &["check", "warn.program", "--deny-warnings", "--json"],
    );
    assert_eq!(denied.status.code(), Some(1), "{}", describe(&denied));
    let denied_report = parse_json(&denied);
    assert_eq!(denied_report["ok"], false);
    assert!(error_sites(&denied_report).is_empty(), "{denied_report}");
    assert!(
        denied_report["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|diagnostic| diagnostic["severity"] == "warning"),
        "{denied_report}"
    );
    assert_no_null_values(&denied_report, "warning_denied");

    let denied_compact = execute(
        directory.path(),
        &["check", "warn.program", "--deny-warnings", "--json=compact"],
    );
    assert_eq!(
        denied_compact.status.code(),
        Some(1),
        "{}",
        describe(&denied_compact)
    );
    let text = std::str::from_utf8(&denied_compact.stdout).unwrap();
    assert_eq!(text.lines().count(), 1, "{}", describe(&denied_compact));
    let compact_report: Value = serde_json::from_str(text.trim_end()).unwrap();
    assert_eq!(compact_report["ok"], false);
    assert!(
        compact_report.get("path_bytes").is_none(),
        "{compact_report}"
    );
    assert_no_null_values(&compact_report, "warning_denied_compact");
}
