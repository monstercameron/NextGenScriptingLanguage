// `run --model-budget` and `EXECUTE_MODEL_BUDGET` (#377): the option is parsed before any
// step runs, a malformed budget is an error that names it, and a program that makes no
// model call is unaffected by a budget.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

const PROGRAM: &str = "use value \"ready\"\n";

fn describe(output: &Output) -> String {
    format!(
        "status {:?} stdout {:?} stderr {:?}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn execute(directory: &Path, budget_variable: Option<&str>, arguments: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_execute"));
    command
        .current_dir(directory)
        .env_remove("EXECUTE_MODEL_BUDGET")
        .args(arguments);
    if let Some(value) = budget_variable {
        command.env("EXECUTE_MODEL_BUDGET", value);
    }
    command.output().unwrap()
}

fn program(directory: &Path) {
    fs::write(directory.join("plain.program"), PROGRAM).unwrap();
}

#[test]
fn a_valid_budget_does_not_change_a_run_without_model_calls() {
    let directory = tempfile::tempdir().unwrap();
    program(directory.path());
    let plain = execute(directory.path(), None, &["run", "plain.program"]);
    assert!(plain.status.success(), "{}", describe(&plain));
    let budgeted = execute(
        directory.path(),
        None,
        &[
            "run",
            "plain.program",
            "--model-budget",
            "calls=1,tokens=1000",
        ],
    );
    assert!(budgeted.status.success(), "{}", describe(&budgeted));
    assert_eq!(budgeted.stdout, plain.stdout);
}

#[test]
fn a_malformed_budget_is_refused_before_the_run() {
    let directory = tempfile::tempdir().unwrap();
    program(directory.path());
    for bad in ["calls", "calls=0", "minutes=5", "calls=1,calls=2"] {
        let output = execute(
            directory.path(),
            None,
            &["run", "plain.program", "--model-budget", bad],
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{bad}: {}", describe(&output));
        assert!(
            stderr.contains("model budget"),
            "{bad}: {}",
            describe(&output)
        );
        assert!(output.stdout.is_empty(), "{bad}: {}", describe(&output));
    }
}

#[test]
fn the_environment_variable_is_used_only_when_the_option_is_absent() {
    let directory = tempfile::tempdir().unwrap();
    program(directory.path());
    let from_variable = execute(directory.path(), Some("bogus"), &["run", "plain.program"]);
    assert!(
        !from_variable.status.success(),
        "{}",
        describe(&from_variable)
    );
    let option_wins = execute(
        directory.path(),
        Some("bogus"),
        &["run", "plain.program", "--model-budget", "calls=3"],
    );
    assert!(option_wins.status.success(), "{}", describe(&option_wins));
}

#[test]
fn the_option_is_refused_outside_run_and_resume() {
    let directory = tempfile::tempdir().unwrap();
    program(directory.path());
    for command in ["check", "explain", "inspect"] {
        let output = execute(
            directory.path(),
            None,
            &[command, "plain.program", "--model-budget", "calls=1"],
        );
        assert!(!output.status.success(), "{command}: {}", describe(&output));
        assert!(output.stdout.is_empty(), "{command}: {}", describe(&output));
    }
}

#[test]
fn duplicate_option_is_refused_before_the_run() {
    let directory = tempfile::tempdir().unwrap();
    program(directory.path());
    let output = execute(
        directory.path(),
        None,
        &[
            "run",
            "plain.program",
            "--model-budget",
            "calls=1",
            "--model-budget",
            "calls=2",
        ],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{}", describe(&output));
    assert!(stderr.contains("--model-budget"), "{}", describe(&output));
    assert!(output.stdout.is_empty(), "{}", describe(&output));
}

#[test]
fn boundary_values_and_key_subsets_are_accepted() {
    let directory = tempfile::tempdir().unwrap();
    program(directory.path());
    for valid in [
        "calls=1",
        "tokens=1",
        "seconds=1",
        "tokens=5,calls=2",
        "calls=10000000,tokens=1000000000000,seconds=31536000",
    ] {
        let output = execute(
            directory.path(),
            None,
            &["run", "plain.program", "--model-budget", valid],
        );
        assert!(output.status.success(), "{valid}: {}", describe(&output));
    }
}

#[test]
fn out_of_range_and_malformed_budgets_are_refused() {
    let directory = tempfile::tempdir().unwrap();
    program(directory.path());
    for bad in [
        "",
        "calls=",
        "calls=-1",
        "calls=+1",
        "calls= 1",
        "calls=1.5",
        "calls=1,",
        "calls=1,,tokens=2",
        "tokens=0",
        "seconds=0",
        "cost=1",
        "calls=10000001",
        "tokens=1000000000001",
        "seconds=31536001",
    ] {
        let output = execute(
            directory.path(),
            None,
            &["run", "plain.program", "--model-budget", bad],
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{bad:?}: {}", describe(&output));
        assert!(
            stderr.contains("model budget"),
            "{bad:?}: {}",
            describe(&output)
        );
        assert!(output.stdout.is_empty(), "{bad:?}: {}", describe(&output));
    }
}

#[test]
fn environment_variable_accepts_a_valid_budget_when_option_is_absent() {
    let directory = tempfile::tempdir().unwrap();
    program(directory.path());
    let output = execute(
        directory.path(),
        Some("calls=2,tokens=500,seconds=10"),
        &["run", "plain.program"],
    );
    assert!(output.status.success(), "{}", describe(&output));
}

#[test]
fn resume_validates_model_budget_before_opening_checkpoint() {
    let directory = tempfile::tempdir().unwrap();
    program(directory.path());
    let output = execute(
        directory.path(),
        None,
        &[
            "resume",
            "plain.program",
            "--checkpoint",
            "missing-checkpoint",
            "--model-budget",
            "calls=0",
        ],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{}", describe(&output));
    assert!(stderr.contains("model budget"), "{}", describe(&output));
    assert!(output.stdout.is_empty(), "{}", describe(&output));
}
