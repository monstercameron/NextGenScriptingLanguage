//! Integration tests for the issue #403 differential harness (`flow::compare`).

#[cfg(unix)]
mod unix_support {
    use flow::compare::CompareOptions;
    use std::fs;
    use std::path::{Path, PathBuf};

    pub fn execute_bin() -> PathBuf {
        PathBuf::from(env!("CARGO_BIN_EXE_execute"))
    }

    pub fn base_options() -> CompareOptions {
        CompareOptions {
            execute_bin: Some(execute_bin()),
            manifest_dir: Some(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("manifests")),
            ..Default::default()
        }
    }

    pub fn write_file(path: &Path, contents: &str) {
        fs::write(path, contents).unwrap();
    }
}

#[cfg(unix)]
#[test]
fn differential_pass_matches_stdout_stderr_exit_files_and_fake_calls() {
    use flow::compare::run_compare;
    use unix_support::{base_options, write_file};

    let dir = tempfile::tempdir().unwrap();
    let original = dir.path().join("original.sh");
    let port = dir.path().join("port.program");
    let case_path = dir.path().join("case.json");

    write_file(
        &original,
        "#!/bin/bash\nprintf 'hello %s\\n' \"$1\"\nmytool greet \"$1\"\n",
    );
    write_file(
        &port,
        "execute 1\n\
         accept arguments as list of text from arguments\n\
         accept name as text from argument 1 with default \"\"\n\
         run \"printf\" with arguments [\"hello %s\\n\", name]\n\
         run \"mytool\" with arguments [\"greet\", name] as tool_out and keep status as rc\n\
         run \"printf\" with arguments [\"%s\", tool_out]\n\
         exit with status rc\n",
    );
    write_file(
        &case_path,
        r#"{
  "version": 1,
  "cases": [
    {
      "name": "greet world",
      "argv": ["world"],
      "env": {"DEMO_FLAG": "yes"},
      "fakes": {
        "mytool": {
          "stdout": "tool-out\n",
          "stderr": "tool-err\n",
          "body": "printf 'ok:%s\\n' \"$2\" > result.txt",
          "status": 0
        }
      }
    }
  ]
}"#,
    );

    let report = run_compare(&original, &port, &case_path, &base_options()).unwrap();
    assert!(
        report.is_identical(),
        "expected identical report, got: {}",
        report.to_text()
    );
    assert_eq!(report.exit_code(), 0);
    assert_eq!(report.cases.len(), 1);
    assert_eq!(report.cases[0].original_status, Some(0));
    assert_eq!(report.cases[0].port_status, Some(0));
    assert_eq!(report.cases[0].original_calls.len(), 1);
    assert_eq!(report.cases[0].port_calls.len(), 1);
    assert_eq!(report.cases[0].original_calls[0].tool, "mytool");
    assert_eq!(
        report.cases[0].original_calls[0].args,
        vec!["greet", "world"]
    );
    assert_eq!(report.cases[0].original_calls[0].exit_status, 0);
    assert_eq!(
        report.cases[0].original_calls[0]
            .env
            .get("DEMO_FLAG")
            .map(String::as_str),
        Some("yes")
    );
}

#[cfg(unix)]
#[test]
fn differential_fail_reports_stdout_mismatch() {
    use flow::compare::run_compare;
    use unix_support::{base_options, write_file};

    let dir = tempfile::tempdir().unwrap();
    let original = dir.path().join("original.sh");
    let port = dir.path().join("port.program");
    let case_path = dir.path().join("case.json");

    write_file(&original, "#!/bin/bash\nprintf 'hello\\n'\n");
    write_file(
        &port,
        "execute 1\n\
         accept arguments as list of text from arguments\n\
         run \"printf\" with arguments [\"HELLO\\n\"]\n",
    );
    write_file(&case_path, r#"{"args":[]}"#);

    let report = run_compare(&original, &port, &case_path, &base_options()).unwrap();
    assert!(!report.is_identical());
    assert_eq!(report.exit_code(), 1);
    assert!(report.cases[0]
        .report
        .differences
        .iter()
        .any(|diff| diff.field == "stdout"));
}

#[cfg(unix)]
#[test]
fn differential_fail_reports_exit_mismatch() {
    use flow::compare::run_compare;
    use unix_support::{base_options, write_file};

    let dir = tempfile::tempdir().unwrap();
    let original = dir.path().join("original.sh");
    let port = dir.path().join("port.program");
    let case_path = dir.path().join("case.json");

    write_file(&original, "#!/bin/bash\nexit 0\n");
    write_file(
        &port,
        "execute 1\n\
         accept arguments as list of text from arguments\n\
         exit with status 7\n",
    );
    write_file(&case_path, r#"{"args":[]}"#);

    let report = run_compare(&original, &port, &case_path, &base_options()).unwrap();
    assert!(!report.is_identical());
    assert_eq!(report.exit_code(), 1);
    assert!(report.cases[0]
        .report
        .differences
        .iter()
        .any(|diff| diff.field == "status"));
}

#[cfg(unix)]
#[test]
fn differential_fail_reports_extra_fake_tool_call() {
    use flow::compare::run_compare;
    use unix_support::{base_options, write_file};

    let dir = tempfile::tempdir().unwrap();
    let original = dir.path().join("original.sh");
    let port = dir.path().join("port.program");
    let case_path = dir.path().join("case.json");

    write_file(&original, "#!/bin/bash\nmytool one\n");
    write_file(
        &port,
        "execute 1\n\
         accept arguments as list of text from arguments\n\
         run \"mytool\" with arguments [\"one\"] and keep status as first\n\
         run \"mytool\" with arguments [\"extra\"] and keep status as second\n\
         exit with status second\n",
    );
    write_file(&case_path, r#"{"args":[],"fakes":{"mytool":{"status":0}}}"#);

    let report = run_compare(&original, &port, &case_path, &base_options()).unwrap();
    assert!(!report.is_identical());
    assert_eq!(report.exit_code(), 1);
    assert!(report.cases[0]
        .report
        .differences
        .iter()
        .any(|diff| diff.field == "fake_calls"));
}

#[cfg(unix)]
#[test]
fn differential_fail_reports_file_mismatch() {
    use flow::compare::run_compare;
    use unix_support::{base_options, write_file};

    let dir = tempfile::tempdir().unwrap();
    let original = dir.path().join("original.sh");
    let port = dir.path().join("port.program");
    let case_path = dir.path().join("case.json");

    write_file(&original, "#!/bin/bash\nwriter orig\n");
    write_file(
        &port,
        "execute 1\n\
         accept arguments as list of text from arguments\n\
         run \"writer\" with arguments [\"port\"] and keep status as rc\n\
         exit with status rc\n",
    );
    write_file(
        &case_path,
        r#"{
  "args": [],
  "fakes": {
    "writer": {
      "body": "printf '%s\\n' \"$1\" > out.txt",
      "status": 0
    }
  }
}"#,
    );

    let report = run_compare(&original, &port, &case_path, &base_options()).unwrap();
    assert!(!report.is_identical());
    assert_eq!(report.exit_code(), 1);
    assert!(report.cases[0]
        .report
        .differences
        .iter()
        .any(|diff| diff.field == "files" && diff.path.as_deref() == Some("work/out.txt")));
}

#[cfg(unix)]
#[test]
fn record_case_round_trip_passes_matching_port_and_catches_broken_port() {
    use flow::compare::{record_case, run_compare};
    use serde_json::Value;
    use unix_support::{base_options, write_file};

    let dir = tempfile::tempdir().unwrap();
    let original = dir.path().join("original.sh");
    let good_port = dir.path().join("good.program");
    let broken_port = dir.path().join("broken.program");
    let case_path = dir.path().join("recorded.json");

    write_file(
        &original,
        "#!/bin/bash\nprintf 'hello %s\\n' \"$1\"\nmytool step \"$1\"\n",
    );
    write_file(
        &good_port,
        "execute 1\n\
         accept arguments as list of text from arguments\n\
         accept target as text from argument 1 with default \"\"\n\
         run \"printf\" with arguments [\"hello %s\\n\", target]\n\
         run \"mytool\" with arguments [\"step\", target] and keep status as rc\n\
         exit with status rc\n",
    );
    write_file(
        &broken_port,
        "execute 1\n\
         accept arguments as list of text from arguments\n\
         accept target as text from argument 1 with default \"\"\n\
         run \"printf\" with arguments [\"hello %s\\n\", target]\n\
         run \"mytool\" with arguments [\"wrong\", target] and keep status as rc\n\
         exit with status rc\n",
    );

    let recorded = record_case(
        &original,
        &["world".to_string()],
        &case_path,
        &base_options(),
    )
    .unwrap();
    assert_eq!(recorded.args, vec!["world"]);
    assert_eq!(recorded.expected_stdout.as_deref(), Some("hello world\n"));
    assert_eq!(recorded.expected_stderr.as_deref(), Some(""));
    assert_eq!(recorded.expected_exit, Some(0));
    assert_eq!(recorded.recorded_calls, vec!["mytool [step] [world]"]);

    let raw_json: Value =
        serde_json::from_str(&std::fs::read_to_string(&case_path).unwrap()).unwrap();
    for field in [
        "args",
        "stdin",
        "env",
        "expected_stdout",
        "expected_stderr",
        "expected_exit",
        "recorded_calls",
    ] {
        assert!(
            raw_json.get(field).is_some(),
            "missing recorded field {field}"
        );
    }

    let pass = run_compare(&original, &good_port, &case_path, &base_options()).unwrap();
    assert!(pass.is_identical(), "{}", pass.to_text());
    assert_eq!(pass.exit_code(), 0);

    let fail = run_compare(&original, &broken_port, &case_path, &base_options()).unwrap();
    assert!(!fail.is_identical());
    assert_eq!(fail.exit_code(), 1);
    assert!(fail.cases[0]
        .report
        .differences
        .iter()
        .any(|diff| diff.field == "fake_calls"));
}

#[cfg(unix)]
#[test]
fn cli_and_json_report_output() {
    use flow::compare::{cli, run_compare, PROTOCOL};
    use serde_json::Value;
    use std::path::PathBuf;
    use unix_support::{base_options, execute_bin, write_file};

    let dir = tempfile::tempdir().unwrap();
    let original = dir.path().join("original.sh");
    let good_port = dir.path().join("good.program");
    let bad_port = dir.path().join("bad.program");
    let case_path = dir.path().join("recorded.json");

    write_file(&original, "#!/bin/bash\nprintf 'ok:%s\\n' \"$1\"\n");
    write_file(
        &good_port,
        "execute 1\n\
         accept arguments as list of text from arguments\n\
         accept arg as text from argument 1 with default \"\"\n\
         run \"printf\" with arguments [\"ok:%s\\n\", arg]\n",
    );
    write_file(
        &bad_port,
        "execute 1\n\
         accept arguments as list of text from arguments\n\
         run \"printf\" with arguments [\"bad\\n\"]\n",
    );

    let record_status = cli(&[
        "record".to_string(),
        original.to_string_lossy().into_owned(),
        "--output".to_string(),
        case_path.to_string_lossy().into_owned(),
        "--".to_string(),
        "demo".to_string(),
    ])
    .unwrap();
    assert_eq!(record_status, 0);

    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("manifests");
    let bin = execute_bin();

    let pass_status = cli(&[
        original.to_string_lossy().into_owned(),
        good_port.to_string_lossy().into_owned(),
        "--case".to_string(),
        case_path.to_string_lossy().into_owned(),
        "--json".to_string(),
        "--execute-bin".to_string(),
        bin.to_string_lossy().into_owned(),
        "--manifest-dir".to_string(),
        manifest_dir.to_string_lossy().into_owned(),
    ])
    .unwrap();
    assert_eq!(pass_status, 0);

    let fail_status = cli(&[
        original.to_string_lossy().into_owned(),
        bad_port.to_string_lossy().into_owned(),
        "--case".to_string(),
        case_path.to_string_lossy().into_owned(),
        "--json".to_string(),
        "--execute-bin".to_string(),
        bin.to_string_lossy().into_owned(),
        "--manifest-dir".to_string(),
        manifest_dir.to_string_lossy().into_owned(),
    ])
    .unwrap();
    assert_eq!(fail_status, 1);

    let report = run_compare(&original, &bad_port, &case_path, &base_options()).unwrap();
    let json_text = report.to_json().to_string();
    let value: Value = serde_json::from_str(&json_text).unwrap();
    assert_eq!(value["protocol"], Value::from(PROTOCOL));
    assert_eq!(value["identical"], Value::Bool(false));
    assert_eq!(value["exit_code"], Value::from(1));
    assert_eq!(value["total"], Value::from(1));
    assert_eq!(value["passed"], Value::from(0));
    assert_eq!(value["failed"], Value::from(1));
    assert!(!value["differences"].as_array().unwrap().is_empty());
    assert_eq!(value["cases"].as_array().unwrap().len(), 1);
}
