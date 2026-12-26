#![cfg(feature = "model")]
//! Issue 377: `run --model-budget calls=N` refuses the call after the budget is spent
//! with the typed `model_budget_exhausted` failure, and `try` takes the fallback branch.
//! Every model call replays a fixture from a temporary directory; no network is contacted.

use serde_json::json;
use sha2::{Digest, Sha256};
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

const QUESTION: &str = "Is this line an error?";

fn describe(output: &Output) -> String {
    format!(
        "status {:?} stdout {:?} stderr {:?}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// The fixture file name is the SHA-256 of the canonical (sorted-key) JSON request,
/// as `request_hash` computes it inside the library.
fn write_classify_fixture(directory: &Path) {
    let request = json!({
        "provider": "jev", "kind": "classify", "model": "jev-latest",
        "state": "", "question": QUESTION,
        "labels": ["yes", "no"], "minimum": 80
    });
    let bytes = serde_json::to_vec(&request).unwrap();
    let name: String = Sha256::digest(&bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let response = json!({
        "expected_request": request,
        "response": {
            "model": "jev-latest",
            "answers": {"decision": {
                "type": "choice", "choice": "yes", "confidence": 0.9,
                "probabilities": {"yes": 0.9, "no": 0.1}
            }},
            "usage": {"input_tokens": 1, "output_tokens": 1}
        }
    });
    let fixtures = directory.join("fixtures");
    fs::create_dir_all(&fixtures).unwrap();
    fs::write(
        fixtures.join(format!("{name}.json")),
        serde_json::to_vec(&response).unwrap(),
    )
    .unwrap();
}

/// Fifty classify calls. Each success prints one `ok` line and each caught failure prints
/// one `refused` line. A value produced with `then` inside the loop reaches stdout only
/// once, as the final value of the program, so the catch prints directly.
fn loop_program(directory: &Path) {
    let source = concat!(
        "repeat 50 times\n",
        "  try\n",
        "    run jev.classify with question \"Is this line an error?\" and labels [\"yes\", \"no\"] and minimum 80 as classification\n",
        "    run \"printf\" with arguments [\"ok\\n\"]\n",
        "  catch failure\n",
        "    run \"printf\" with arguments [\"refused\\n\"]\n",
    );
    fs::write(directory.join("loop.program"), source).unwrap();
}

fn staged_execute() -> &'static Path {
    use std::sync::OnceLock;
    struct Staged {
        _dir: tempfile::TempDir,
        path: std::path::PathBuf,
    }
    static BUNDLE: OnceLock<Staged> = OnceLock::new();
    BUNDLE
        .get_or_init(|| {
            let source = Path::new(env!("CARGO_BIN_EXE_execute"));
            let dir = source.parent().expect("Cargo binaries have a parent");
            let stage_dir = tempfile::tempdir().expect("stage execute bundle");
            let mut execute = None;
            for name in ["execute", "execute-applet", "execute-model"] {
                let src = dir.join(name);
                if !src.exists() {
                    continue;
                }
                let dst = stage_dir.path().join(name);
                fs::copy(&src, &dst).expect("copy bundled binary");
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(&dst, fs::Permissions::from_mode(0o755))
                        .expect("chmod staged binary");
                }
                if name == "execute" {
                    execute = Some(dst);
                }
            }
            Staged {
                _dir: stage_dir,
                path: execute.expect("execute binary staged"),
            }
        })
        .path
        .as_path()
}

fn run(directory: &Path, extra: &[&str]) -> Output {
    let mut command = Command::new(staged_execute());
    command
        .current_dir(directory)
        .env_remove("EXECUTE_MODEL_BUDGET")
        .env_remove("EXECUTE_MODEL_FIXTURES")
        .args(["run", "loop.program", "--model-fixtures", "fixtures"])
        .args(extra);
    command.output().unwrap()
}

#[test]
fn the_call_after_the_budget_is_refused_and_the_fallback_runs() {
    let directory = tempfile::tempdir().unwrap();
    write_classify_fixture(directory.path());
    loop_program(directory.path());
    let output = run(directory.path(), &["--model-budget", "calls=10"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let successes = stdout.lines().filter(|line| *line == "ok").count();
    let refusals = stdout.lines().filter(|line| *line == "refused").count();
    assert_eq!(successes, 10, "{}", describe(&output));
    assert_eq!(refusals, 40, "{}", describe(&output));
}

fn write_ask_fixture(directory: &Path) {
    let request = json!({
        "provider": "openai",
        "kind": "generate",
        "model": "gpt-fixture",
        "state": "",
        "instruction": "Say hi.",
        "max_tokens": 100
    });
    let bytes = serde_json::to_vec(&request).unwrap();
    let name: String = Sha256::digest(&bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let response = json!({
        "expected_request": request,
        "response": {
            "model": "gpt-fixture",
            "status": "completed",
            "error": null,
            "incomplete_details": null,
            "output": [{
                "type": "message",
                "role": "assistant",
                "status": "completed",
                "content": [{ "type": "output_text", "text": "hi" }]
            }],
            "usage": { "input_tokens": 10, "output_tokens": 20, "total_tokens": 30 }
        }
    });
    let fixtures = directory.join("fixtures");
    fs::create_dir_all(&fixtures).unwrap();
    fs::write(
        fixtures.join(format!("{name}.json")),
        serde_json::to_vec(&response).unwrap(),
    )
    .unwrap();
}

fn run_program(
    directory: &Path,
    program: &str,
    budget_env: Option<&str>,
    extra: &[&str],
) -> Output {
    let mut command = Command::new(staged_execute());
    command
        .current_dir(directory)
        .env_remove("EXECUTE_MODEL_BUDGET")
        .env_remove("EXECUTE_MODEL_FIXTURES")
        .args(["run", program, "--model-fixtures", "fixtures"])
        .args(extra);
    if let Some(value) = budget_env {
        command.env("EXECUTE_MODEL_BUDGET", value);
    }
    command.output().unwrap()
}

#[test]
fn without_a_budget_all_fifty_calls_run() {
    let directory = tempfile::tempdir().unwrap();
    write_classify_fixture(directory.path());
    loop_program(directory.path());
    let output = run(directory.path(), &[]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let successes = stdout.lines().filter(|line| *line == "ok").count();
    assert_eq!(successes, 50, "{}", describe(&output));
    assert!(
        !stdout.contains("model_budget_exhausted"),
        "{}",
        describe(&output)
    );
}

#[test]
fn token_budget_accounts_for_default_reservation_and_settled_usage() {
    let directory = tempfile::tempdir().unwrap();
    write_classify_fixture(directory.path());
    loop_program(directory.path());

    // Jev calls omit --max-tokens, so each reserves 512 tokens before settling
    // to usage.total_tokens = 2. A cap of 511 refuses every call.
    let refused_all = run(directory.path(), &["--model-budget", "tokens=511"]);
    let refused_stdout = String::from_utf8_lossy(&refused_all.stdout);
    assert_eq!(
        refused_stdout.lines().filter(|line| *line == "ok").count(),
        0,
        "{}",
        describe(&refused_all)
    );
    assert_eq!(
        refused_stdout
            .lines()
            .filter(|line| *line == "refused")
            .count(),
        50,
        "{}",
        describe(&refused_all)
    );

    // With tokens=520: calls 1..=5 start at 0,2,4,6,8 (+512 <= 520) and settle
    // to 10; call 6 would reserve 10 + 512 = 522 > 520 and is refused.
    let partial = run(directory.path(), &["--model-budget", "tokens=520"]);
    let partial_stdout = String::from_utf8_lossy(&partial.stdout);
    assert_eq!(
        partial_stdout.lines().filter(|line| *line == "ok").count(),
        5,
        "{}",
        describe(&partial)
    );
    assert_eq!(
        partial_stdout
            .lines()
            .filter(|line| *line == "refused")
            .count(),
        45,
        "{}",
        describe(&partial)
    );
}

#[test]
fn explicit_max_tokens_drives_reservation_under_a_token_budget() {
    let directory = tempfile::tempdir().unwrap();
    write_ask_fixture(directory.path());
    let source = concat!(
        "repeat 10 times\n",
        "  try\n",
        "    run llm.ask with model \"gpt-fixture\" and instruction \"Say hi.\" and max_tokens 100 as answer\n",
        "    run \"printf\" with arguments [\"ok\\n\"]\n",
        "  catch failure\n",
        "    run \"printf\" with arguments [\"refused\\n\"]\n",
    );
    fs::write(directory.path().join("ask.program"), source).unwrap();

    // Each call reserves 100 and settles to 30: calls 1..=3 check 0+100, 30+100,
    // 60+100 <= 160; call 4 checks 90+100 = 190 > 160 and is refused.
    let output = run_program(
        directory.path(),
        "ask.program",
        None,
        &["--model-budget", "tokens=160"],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        stdout.lines().filter(|line| *line == "ok").count(),
        3,
        "{}",
        describe(&output)
    );
    assert_eq!(
        stdout.lines().filter(|line| *line == "refused").count(),
        7,
        "{}",
        describe(&output)
    );
}

#[test]
fn environment_budget_enforces_limit_and_flag_overrides_it() {
    let directory = tempfile::tempdir().unwrap();
    write_classify_fixture(directory.path());
    loop_program(directory.path());

    let from_env = run_program(directory.path(), "loop.program", Some("calls=2"), &[]);
    let env_stdout = String::from_utf8_lossy(&from_env.stdout);
    assert_eq!(
        env_stdout.lines().filter(|line| *line == "ok").count(),
        2,
        "{}",
        describe(&from_env)
    );
    assert_eq!(
        env_stdout.lines().filter(|line| *line == "refused").count(),
        48,
        "{}",
        describe(&from_env)
    );

    let overridden = run_program(
        directory.path(),
        "loop.program",
        Some("calls=2"),
        &["--model-budget", "calls=4"],
    );
    let override_stdout = String::from_utf8_lossy(&overridden.stdout);
    assert_eq!(
        override_stdout.lines().filter(|line| *line == "ok").count(),
        4,
        "{}",
        describe(&overridden)
    );
    assert_eq!(
        override_stdout
            .lines()
            .filter(|line| *line == "refused")
            .count(),
        46,
        "{}",
        describe(&overridden)
    );
}

#[test]
fn uncaught_budget_exhaustion_fails_with_typed_diagnostic() {
    let directory = tempfile::tempdir().unwrap();
    write_classify_fixture(directory.path());
    let source = concat!(
        "repeat 3 times\n",
        "  run jev.classify with question \"Is this line an error?\" and labels [\"yes\", \"no\"] and minimum 80 as classification\n",
    );
    fs::write(directory.path().join("uncaught.program"), source).unwrap();

    let output = run_program(
        directory.path(),
        "uncaught.program",
        None,
        &["--model-budget", "calls=1"],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{}", describe(&output));
    assert!(
        stderr.contains("model_budget_exhausted"),
        "{}",
        describe(&output)
    );
}
