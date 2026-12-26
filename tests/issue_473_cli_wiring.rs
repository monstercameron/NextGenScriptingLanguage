// Command-line wiring for `check --fix` (#473), `grammar --format gbnf` (#363) and the
// `shim` line of the help text (#400). Each test runs the built binary in a temporary
// directory.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

// `use value` needs no applet, so the check runs without any manifest.
const UNDEFINED: &str = "accept greeting as text\nuse value greting\n";
const FIXED: &str = "accept greeting as text\nuse value greeting\n";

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

#[test]
fn check_fix_rewrites_an_undefined_name_and_exits_zero() {
    let directory = tempfile::tempdir().unwrap();
    let program = directory.path().join("a1.program");
    fs::write(&program, UNDEFINED).unwrap();
    let output = execute(directory.path(), &["check", "a1.program", "--fix"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{}", describe(&output));
    assert_eq!(fs::read_to_string(&program).unwrap(), FIXED);
    assert!(
        stderr.contains("applied 1 machine fix(es)"),
        "{}",
        describe(&output)
    );
}

#[test]
fn check_fix_leaves_a_program_without_fixes_byte_for_byte() {
    let directory = tempfile::tempdir().unwrap();
    let program = directory.path().join("clean.program");
    fs::write(&program, FIXED).unwrap();
    let output = execute(directory.path(), &["check", "clean.program", "--fix"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{}", describe(&output));
    assert_eq!(fs::read_to_string(&program).unwrap(), FIXED);
    assert!(
        stderr.contains("applied 0 machine fix(es)"),
        "{}",
        describe(&output)
    );
}

#[test]
fn check_fix_refuses_to_read_the_program_from_standard_input() {
    let directory = tempfile::tempdir().unwrap();
    let output = execute(directory.path(), &["check", "/dev/stdin", "--fix"]);
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("standard input"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn grammar_prints_the_gbnf_statement_grammar() {
    let directory = tempfile::tempdir().unwrap();
    let output = execute(directory.path(), &["grammar", "--format", "gbnf"]);
    assert!(output.status.success());
    assert_eq!(
        output.stdout,
        flow::parser::gbnf_grammar().as_bytes(),
        "stdout must be the library grammar unchanged"
    );
}

#[test]
fn grammar_rejects_any_other_format_and_names_gbnf() {
    let directory = tempfile::tempdir().unwrap();
    let output = execute(directory.path(), &["grammar", "--format", "ebnf"]);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("accepts only gbnf"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn help_lists_the_shim_subcommand() {
    let directory = tempfile::tempdir().unwrap();
    let output = execute(directory.path(), &["--help"]);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("execute shim PROGRAM [--name NAME] [--out DIR] [--force]"),
        "{stdout}"
    );
}

#[test]
fn check_fix_dry_run_emits_diff_and_leaves_file_untouched() {
    let directory = tempfile::tempdir().unwrap();
    let program = directory.path().join("dry.program");
    fs::write(&program, UNDEFINED).unwrap();
    let output = execute(
        directory.path(),
        &["check", "dry.program", "--fix", "--dry-run"],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{}", describe(&output));
    assert_eq!(fs::read_to_string(&program).unwrap(), UNDEFINED);
    assert!(
        stdout.contains("--- a/dry.program"),
        "{}",
        describe(&output)
    );
    assert!(
        stdout.contains("+++ b/dry.program"),
        "{}",
        describe(&output)
    );
    assert!(
        stdout.contains("-use value greting"),
        "{}",
        describe(&output)
    );
    assert!(
        stdout.contains("+use value greeting"),
        "{}",
        describe(&output)
    );
    assert!(
        stderr.contains("would apply 1 machine fix(es)"),
        "{}",
        describe(&output)
    );
}

#[test]
fn check_fix_json_and_dry_run_json_report_applied_diff_and_diagnostics() {
    let directory = tempfile::tempdir().unwrap();
    let program = directory.path().join("report.program");
    fs::write(&program, UNDEFINED).unwrap();

    let dry = execute(
        directory.path(),
        &["check", "report.program", "--fix", "--dry-run", "--json"],
    );
    assert!(dry.status.success(), "{}", describe(&dry));
    assert_eq!(fs::read_to_string(&program).unwrap(), UNDEFINED);
    let dry_json: serde_json::Value = serde_json::from_slice(&dry.stdout).unwrap();
    assert_eq!(dry_json["ok"], true, "{dry_json}");
    assert_eq!(dry_json["dry_run"], true, "{dry_json}");
    assert_eq!(
        dry_json["applied"].as_array().unwrap().len(),
        1,
        "{dry_json}"
    );
    assert_eq!(dry_json["applied"][0]["code"], "check.undefined_name");
    assert!(
        dry_json["diff"]
            .as_str()
            .unwrap()
            .contains("+use value greeting"),
        "{dry_json}"
    );
    assert!(dry_json["diagnostics"].is_array(), "{dry_json}");

    let real = execute(
        directory.path(),
        &["check", "report.program", "--fix", "--json"],
    );
    assert!(real.status.success(), "{}", describe(&real));
    assert_eq!(fs::read_to_string(&program).unwrap(), FIXED);
    let real_json: serde_json::Value = serde_json::from_slice(&real.stdout).unwrap();
    assert_eq!(real_json["ok"], true, "{real_json}");
    assert!(real_json.get("dry_run").is_none(), "{real_json}");
    assert_eq!(
        real_json["applied"].as_array().unwrap().len(),
        1,
        "{real_json}"
    );
    assert!(
        real_json["diff"]
            .as_str()
            .unwrap()
            .contains("+use value greeting"),
        "{real_json}"
    );
    assert!(real_json["diagnostics"].is_array(), "{real_json}");
}

#[test]
fn check_fix_only_filters_diagnostic_codes() {
    let directory = tempfile::tempdir().unwrap();
    let program = directory.path().join("only.program");
    fs::write(&program, UNDEFINED).unwrap();

    // Non-matching --only skips the fix.
    let skipped = execute(
        directory.path(),
        &[
            "check",
            "only.program",
            "--fix",
            "--only",
            "applet.unknown",
            "--json",
        ],
    );
    assert!(!skipped.status.success(), "{}", describe(&skipped));
    assert_eq!(fs::read_to_string(&program).unwrap(), UNDEFINED);
    let skipped_json: serde_json::Value = serde_json::from_slice(&skipped.stdout).unwrap();
    assert!(skipped_json["applied"].as_array().unwrap().is_empty());
    assert_eq!(skipped_json["diff"], "");

    // Comma-separated / repeatable --only applies the matching code.
    let applied = execute(
        directory.path(),
        &[
            "check",
            "only.program",
            "--fix",
            "--only",
            "applet.unknown,check.undefined_name",
            "--only",
            "parse.syntax",
        ],
    );
    assert!(applied.status.success(), "{}", describe(&applied));
    assert_eq!(fs::read_to_string(&program).unwrap(), FIXED);
}

#[test]
fn check_fix_refuses_effectful_steps_until_fix_effects() {
    let directory = tempfile::tempdir().unwrap();
    let program = directory.path().join("save.program");
    let broken = "use value \"hi\"\nthen save \"out.txt\"\n";
    let fixed = "use value \"hi\"\nthen save to \"out.txt\"\n";
    fs::write(&program, broken).unwrap();

    let refused = execute(
        directory.path(),
        &["check", "save.program", "--fix", "--json"],
    );
    assert!(!refused.status.success(), "{}", describe(&refused));
    assert_eq!(fs::read_to_string(&program).unwrap(), broken);
    let refused_stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        refused_stderr.contains("--fix=effects"),
        "{}",
        describe(&refused)
    );
    let refused_json: serde_json::Value = serde_json::from_slice(&refused.stdout).unwrap();
    assert!(refused_json["applied"].as_array().unwrap().is_empty());
    assert_eq!(refused_json["diff"], "");
    assert_eq!(
        refused_json["refused_effects"][0]["code"],
        "parse.foreign.save_missing_to"
    );

    let applied = execute(
        directory.path(),
        &["check", "save.program", "--fix=effects"],
    );
    assert!(applied.status.success(), "{}", describe(&applied));
    assert_eq!(fs::read_to_string(&program).unwrap(), fixed);
}

#[test]
fn check_fix_rejects_invalid_option_combinations() {
    let directory = tempfile::tempdir().unwrap();
    let program = directory.path().join("a.program");
    fs::write(&program, FIXED).unwrap();

    for args in [
        &["check", "a.program", "--dry-run"][..],
        &["check", "a.program", "--only", "check.undefined_name"][..],
        &["check", "a.program", "--fix=nope"][..],
        &["check", "a.program", "--fix", "--fix=effects"][..],
    ] {
        let output = execute(directory.path(), args);
        assert!(!output.status.success(), "{args:?}: {}", describe(&output));
    }
}
