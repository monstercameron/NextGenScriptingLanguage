#![cfg(feature = "tooling")]
//! `execute test` parity features (issue #344): `stdin`, `env`, `now` clock pin,
//! `timeout_ms`, `expect.stdout_bytes`, declarative `fakes` with `expect.calls` and
//! `expect.no_other_calls`, `-j N` / `--jobs N`, `--list`, and `--update`.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use tempfile::TempDir;

fn run_test(args: &[&str], directory: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_execute"))
        .arg("test")
        .args(args)
        .arg(directory)
        .output()
        .unwrap()
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

#[cfg(unix)]
#[test]
fn stdin_is_piped_to_the_test_program() {
    let dir = TempDir::new().unwrap();
    write(
        &dir.path().join("echo_stdin.test.program"),
        "read from stdin as message\nrun \"printf\" with arguments [\"<%s>\", message]\n",
    );
    write(
        &dir.path().join("echo_stdin.test.json"),
        r#"{"stdin": "hello from stdin", "expect": {"stdout": "<hello from stdin>"}}"#,
    );
    let output = run_test(&[], dir.path());
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(output.status.success(), "{stdout}");
    assert!(stdout.contains("ok 1 - echo_stdin"), "{stdout}");
}

#[cfg(unix)]
#[test]
fn env_map_is_passed_to_the_test_program() {
    let dir = TempDir::new().unwrap();
    write(
        &dir.path().join("env.test.program"),
        "run \"sh\" with arguments [\"-c\", \"printf '%s:%s' \\\"$ALPHA\\\" \\\"$BETA\\\"\"]\n",
    );
    write(
        &dir.path().join("env.test.json"),
        r#"{"env": {"ALPHA": "one", "BETA": "two"}, "expect": {"stdout": "one:two"}}"#,
    );
    let output = run_test(&[], dir.path());
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(output.status.success(), "{stdout}");
    assert!(stdout.contains("ok 1 - env"), "{stdout}");
}

#[cfg(unix)]
#[test]
fn now_pin_is_forwarded_via_flag_and_wins_over_ambient_env() {
    let dir = TempDir::new().unwrap();
    write(
        &dir.path().join("clock.test.program"),
        "run time.now as now\n\
         take integer at \"/epoch_s\" from now as epoch\n\
         run time.format with epoch epoch and format \"%Y-%m-%dT%H:%M:%SZ\" and zone \"utc\" as summary\n\
         run \"printf\" with arguments [\"clock=%s\", summary]\n",
    );
    write(
        &dir.path().join("clock.test.json"),
        r#"{"now": 1791970860, "expect": {"stdout": "clock=2026-10-14T09:41:00Z"}}"#,
    );
    let output = Command::new(env!("CARGO_BIN_EXE_execute"))
        .arg("test")
        .arg(dir.path())
        .env("EXECUTE_NOW", "2147483648")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(output.status.success(), "{stdout}");
    assert!(stdout.contains("ok 1 - clock"), "{stdout}");
}

#[cfg(unix)]
#[test]
fn timeout_ms_fails_a_slow_test_case() {
    let dir = TempDir::new().unwrap();
    write(
        &dir.path().join("slow.test.program"),
        "run \"sleep\" with arguments [\"5\"]\n",
    );
    write(
        &dir.path().join("slow.test.json"),
        r#"{"timeout_ms": 150, "expect": {"status": 0}}"#,
    );
    let output = run_test(&[], dir.path());
    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(stdout.contains("not ok 1 - slow"), "{stdout}");
    assert!(stdout.contains("timed out"), "{stdout}");
}

#[cfg(unix)]
#[test]
fn stdout_bytes_matches_hex_and_byte_arrays() {
    let dir = TempDir::new().unwrap();
    write(
        &dir.path().join("hex.test.program"),
        "run \"printf\" with arguments [\"\\377\\000\\001\"]\n",
    );
    write(
        &dir.path().join("hex.test.json"),
        r#"{"expect": {"stdout_bytes": "ff0001"}}"#,
    );
    write(
        &dir.path().join("array.test.program"),
        "run \"printf\" with arguments [\"\\377\\000\\001\"]\n",
    );
    write(
        &dir.path().join("array.test.json"),
        r#"{"expect": {"stdout_bytes": [255, 0, 1]}}"#,
    );
    write(
        &dir.path().join("mismatch.test.program"),
        "run \"printf\" with arguments [\"\\001\\002\"]\n",
    );
    write(
        &dir.path().join("mismatch.test.json"),
        r#"{"expect": {"stdout_bytes": "0x0103"}}"#,
    );
    let output = run_test(&[], dir.path());
    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(stdout.contains("ok 1 - array"), "{stdout}");
    assert!(stdout.contains("ok 2 - hex"), "{stdout}");
    assert!(stdout.contains("not ok 3 - mismatch"), "{stdout}");
    assert!(stdout.contains("stdout bytes"), "{stdout}");
}

#[cfg(unix)]
#[test]
fn fakes_log_calls_and_assert_exact_and_subsequence_matches() {
    let dir = TempDir::new().unwrap();
    let program = "\
        run \"fake-alpha\" with arguments [\"one\", \"hello world\"] as alpha\n\
        run \"fake-beta\" with arguments [\"a\\\"b\\\\c\", \"\"] as beta\n\
        run \"fake-fail\" with arguments [\"boom\"] and keep status as fail_code\n\
        run \"printf\" with arguments [\"%s|%s|%s\", alpha, beta, fail_code]\n";
    let fakes = r#"{
        "fake-alpha": {"stdout": "alpha-out", "stderr": "alpha-err", "exit": 0},
        "fake-beta": {"stdout": "beta-out", "exit": 0},
        "fake-fail": {"stderr": "fail-err", "exit": 2}
    }"#;

    // Exact match with no_other_calls: true passes.
    write(&dir.path().join("exact_ok.test.program"), program);
    write(
        &dir.path().join("exact_ok.test.json"),
        &format!(
            r#"{{
                "fakes": {fakes},
                "expect": {{
                    "status": 0,
                    "stdout": "alpha-out|beta-out|2",
                    "stderr_contains": ["alpha-err", "fail-err"],
                    "calls": [
                        {{"tool": "fake-alpha", "args": ["one", "hello world"]}},
                        {{"tool": "fake-beta", "args": ["a\"b\\c", ""]}},
                        {{"tool": "fake-fail", "args": ["boom"]}}
                    ],
                    "no_other_calls": true
                }}
            }}"#
        ),
    );

    // Subsequence match with no_other_calls: false passes even with extra call.
    write(&dir.path().join("subseq_ok.test.program"), program);
    write(
        &dir.path().join("subseq_ok.test.json"),
        &format!(
            r#"{{
                "fakes": {fakes},
                "expect": {{
                    "calls": [
                        {{"tool": "fake-alpha", "args": ["one", "hello world"]}},
                        {{"tool": "fake-fail", "args": ["boom"]}}
                    ],
                    "no_other_calls": false
                }}
            }}"#
        ),
    );

    // Missing call with no_other_calls: true fails.
    write(&dir.path().join("extra_fail.test.program"), program);
    write(
        &dir.path().join("extra_fail.test.json"),
        &format!(
            r#"{{
                "fakes": {fakes},
                "expect": {{
                    "calls": [
                        {{"tool": "fake-alpha", "args": ["one", "hello world"]}}
                    ],
                    "no_other_calls": true
                }}
            }}"#
        ),
    );

    // Wrong order fails even with no_other_calls: false.
    write(&dir.path().join("order_fail.test.program"), program);
    write(
        &dir.path().join("order_fail.test.json"),
        &format!(
            r#"{{
                "fakes": {fakes},
                "expect": {{
                    "calls": [
                        {{"tool": "fake-fail", "args": ["boom"]}},
                        {{"tool": "fake-alpha", "args": ["one", "hello world"]}}
                    ],
                    "no_other_calls": false
                }}
            }}"#
        ),
    );

    // no_other_calls: true with no calls list fails when any fake is called.
    write(&dir.path().join("none_fail.test.program"), program);
    write(
        &dir.path().join("none_fail.test.json"),
        &format!(
            r#"{{
                "fakes": {fakes},
                "expect": {{
                    "no_other_calls": true
                }}
            }}"#
        ),
    );

    let output = run_test(&[], dir.path());
    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(stdout.contains("ok 1 - exact_ok"), "{stdout}");
    assert!(stdout.contains("not ok 2 - extra_fail"), "{stdout}");
    assert!(stdout.contains("not ok 3 - none_fail"), "{stdout}");
    assert!(stdout.contains("not ok 4 - order_fail"), "{stdout}");
    assert!(stdout.contains("ok 5 - subseq_ok"), "{stdout}");
}

#[cfg(unix)]
#[test]
fn jobs_flag_runs_cases_in_parallel_with_deterministic_order() {
    let dir = TempDir::new().unwrap();
    for index in 1..=6 {
        let name = format!("case_{index}");
        write(
            &dir.path().join(format!("{name}.test.program")),
            &format!("run \"printf\" with arguments [\"ok-{index}\"]\n"),
        );
        write(
            &dir.path().join(format!("{name}.test.json")),
            &format!(r#"{{"expect": {{"stdout": "ok-{index}"}}}}"#),
        );
    }
    let output = run_test(&["-j", "4", "--json"], dir.path());
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["summary"]["total"], 6);
    assert_eq!(report["summary"]["passed"], 6);
    let names: Vec<&str> = report["tests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        vec!["case_1", "case_2", "case_3", "case_4", "case_5", "case_6"]
    );
}

#[cfg(unix)]
#[test]
fn list_prints_discovered_names_without_executing() {
    let dir = TempDir::new().unwrap();
    write(
        &dir.path().join("beta.test.program"),
        "fail with message \"must not run\"\n",
    );
    write(
        &dir.path().join("beta.test.json"),
        r#"{"expect": {"status": 0}}"#,
    );
    write(
        &dir.path().join("alpha.test.program"),
        "run \"printf\" with arguments [\"ok\"]\n",
    );
    let output = run_test(&["--list"], dir.path());
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert_eq!(stdout, "alpha\nbeta\n");
}

#[cfg(unix)]
#[test]
fn update_rewrites_golden_stdout_and_stderr_and_preserves_other_fields() {
    let dir = TempDir::new().unwrap();
    write(
        &dir.path().join("snap.test.program"),
        "run \"sh\" with arguments [\"-c\", \"printf 'fresh:%s' \\\"$TAG\\\"; printf 'fresh-err' >&2\"]\n",
    );
    write(
        &dir.path().join("snap.test.json"),
        r#"{
            "env": {"TAG": "v2"},
            "expect": {
                "status": 0,
                "stdout": "stale-out",
                "stderr": "stale-err"
            }
        }"#,
    );
    let update = run_test(&["--update"], dir.path());
    assert!(
        update.status.success(),
        "{}",
        String::from_utf8_lossy(&update.stdout)
    );
    let updated: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(dir.path().join("snap.test.json")).unwrap())
            .unwrap();
    assert_eq!(updated["env"]["TAG"], "v2");
    assert_eq!(updated["expect"]["status"], 0);
    assert_eq!(updated["expect"]["stdout"], "fresh:v2");
    assert_eq!(updated["expect"]["stderr"], "fresh-err");

    // Re-running without --update must now pass.
    let rerun = run_test(&[], dir.path());
    assert!(
        rerun.status.success(),
        "{}",
        String::from_utf8_lossy(&rerun.stdout)
    );
}
