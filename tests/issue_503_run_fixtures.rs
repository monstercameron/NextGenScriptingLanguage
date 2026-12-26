//! Issue #503: model fixture selection belongs to the run, not the program.
//!
//! Programs write each model call once (no `if live is true` branching).
//! Run-level `--fixture-dir`, `--model-fixtures`, `--record-fixtures`, and
//! `EXECUTE_MODEL_FIXTURE_DIR` / `EXECUTE_MODEL_RECORD_FIXTURES` supply the
//! mode for `execute run` and `execute test`, while explicit per-call `fixture`
//! overrides win and missing fixtures fail closed with `fixture_missing`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const SIMPLE_PROGRAM: &str = "accept mode as text with default \"ok\"\nuse value mode\n";

fn describe(output: &Output) -> String {
    format!(
        "status {:?} stdout {:?} stderr {:?}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn staged_execute() -> &'static Path {
    use std::sync::OnceLock;
    struct Staged {
        _dir: tempfile::TempDir,
        path: PathBuf,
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

fn execute_cmd(directory: &Path) -> Command {
    let mut command = Command::new(staged_execute());
    command
        .current_dir(directory)
        .env_remove("EXECUTE_MODEL_FIXTURES")
        .env_remove("EXECUTE_MODEL_FIXTURE_DIR")
        .env_remove("EXECUTE_MODEL_RECORD_FIXTURES")
        .env_remove("EXECUTE_MODELS_OFFLINE")
        .env_remove("EXECUTE_MODEL_ALLOW_LOOPBACK");
    command
}

fn write_program(directory: &Path, name: &str, source: &str) -> PathBuf {
    let path = directory.join(name);
    fs::write(&path, source).unwrap();
    path
}

// --- CLI validation (all builds) --------------------------------------------

#[test]
fn run_fixture_dir_alias_rejects_empty_duplicates_and_combinations() {
    let dir = tempfile::tempdir().unwrap();
    let program = write_program(dir.path(), "simple.program", SIMPLE_PROGRAM);
    let program = program.to_str().unwrap();

    let empty = execute_cmd(dir.path())
        .args(["run", program, "--fixture-dir", ""])
        .output()
        .unwrap();
    assert!(!empty.status.success(), "{}", describe(&empty));
    assert!(
        String::from_utf8_lossy(&empty.stderr).contains("requires a directory"),
        "{}",
        describe(&empty)
    );

    let combined = execute_cmd(dir.path())
        .args([
            "run",
            program,
            "--model-fixtures",
            "a",
            "--fixture-dir",
            "b",
        ])
        .output()
        .unwrap();
    assert!(!combined.status.success(), "{}", describe(&combined));
    assert!(
        String::from_utf8_lossy(&combined.stderr).contains("cannot be combined"),
        "{}",
        describe(&combined)
    );

    let dup = execute_cmd(dir.path())
        .args(["run", program, "--fixture-dir", "a", "--fixture-dir", "b"])
        .output()
        .unwrap();
    assert!(!dup.status.success(), "{}", describe(&dup));
    assert!(
        String::from_utf8_lossy(&dup.stderr).contains("specified only once"),
        "{}",
        describe(&dup)
    );

    let record_and_replay = execute_cmd(dir.path())
        .args([
            "run",
            program,
            "--fixture-dir",
            "a",
            "--record-fixtures",
            "b",
        ])
        .output()
        .unwrap();
    assert!(
        !record_and_replay.status.success(),
        "{}",
        describe(&record_and_replay)
    );
    assert!(
        String::from_utf8_lossy(&record_and_replay.stderr).contains("cannot be combined"),
        "{}",
        describe(&record_and_replay)
    );

    let empty_record = execute_cmd(dir.path())
        .args(["run", program, "--record-fixtures", ""])
        .output()
        .unwrap();
    assert!(
        !empty_record.status.success(),
        "{}",
        describe(&empty_record)
    );
    assert!(
        String::from_utf8_lossy(&empty_record.stderr)
            .contains("--record-fixtures requires a directory"),
        "{}",
        describe(&empty_record)
    );
}

#[test]
fn run_validates_fixture_dir_and_record_environment_variables() {
    let dir = tempfile::tempdir().unwrap();
    let program = write_program(dir.path(), "env.program", SIMPLE_PROGRAM);
    let program = program.to_str().unwrap();

    let empty_env = execute_cmd(dir.path())
        .env("EXECUTE_MODEL_FIXTURE_DIR", "")
        .args(["run", program])
        .output()
        .unwrap();
    assert!(!empty_env.status.success(), "{}", describe(&empty_env));
    assert!(
        String::from_utf8_lossy(&empty_env.stderr)
            .contains("EXECUTE_MODEL_FIXTURE_DIR is set but empty"),
        "{}",
        describe(&empty_env)
    );

    // Explicit --fixture-dir wins over empty EXECUTE_MODEL_FIXTURE_DIR.
    let fixtures = dir.path().to_str().unwrap();
    let override_ok = execute_cmd(dir.path())
        .env("EXECUTE_MODEL_FIXTURE_DIR", "")
        .args(["run", program, "--fixture-dir", fixtures])
        .output()
        .unwrap();
    assert!(override_ok.status.success(), "{}", describe(&override_ok));

    let record_without_dir = execute_cmd(dir.path())
        .env("EXECUTE_MODEL_RECORD_FIXTURES", "1")
        .args(["run", program])
        .output()
        .unwrap();
    assert!(
        !record_without_dir.status.success(),
        "{}",
        describe(&record_without_dir)
    );
    assert!(
        String::from_utf8_lossy(&record_without_dir.stderr)
            .contains("EXECUTE_MODEL_RECORD_FIXTURES requires EXECUTE_MODEL_FIXTURE_DIR"),
        "{}",
        describe(&record_without_dir)
    );

    let invalid_record = execute_cmd(dir.path())
        .env("EXECUTE_MODEL_RECORD_FIXTURES", "maybe")
        .args(["run", program])
        .output()
        .unwrap();
    assert!(
        !invalid_record.status.success(),
        "{}",
        describe(&invalid_record)
    );
    assert!(
        String::from_utf8_lossy(&invalid_record.stderr).contains("EXECUTE_MODEL_RECORD_FIXTURES"),
        "{}",
        describe(&invalid_record)
    );
}

#[cfg(feature = "tooling")]
#[test]
fn test_subcommand_validates_fixture_dir_and_record_fixtures_options() {
    let dir = tempfile::tempdir().unwrap();
    let program = write_program(dir.path(), "ok.test.program", SIMPLE_PROGRAM);
    let program = program.to_str().unwrap();

    let empty = execute_cmd(dir.path())
        .args(["test", "--fixture-dir", "", program])
        .output()
        .unwrap();
    assert!(!empty.status.success(), "{}", describe(&empty));
    assert!(
        String::from_utf8_lossy(&empty.stderr).contains("--fixture-dir requires a directory"),
        "{}",
        describe(&empty)
    );

    let conflict = execute_cmd(dir.path())
        .args([
            "test",
            "--model-fixtures",
            "a",
            "--fixture-dir",
            "b",
            program,
        ])
        .output()
        .unwrap();
    assert!(!conflict.status.success(), "{}", describe(&conflict));
    assert!(
        String::from_utf8_lossy(&conflict.stderr).contains("cannot be combined"),
        "{}",
        describe(&conflict)
    );

    let record_conflict = execute_cmd(dir.path())
        .args([
            "test",
            "--fixture-dir",
            "a",
            "--record-fixtures",
            "b",
            program,
        ])
        .output()
        .unwrap();
    assert!(
        !record_conflict.status.success(),
        "{}",
        describe(&record_conflict)
    );
    assert!(
        String::from_utf8_lossy(&record_conflict.stderr).contains("cannot be combined"),
        "{}",
        describe(&record_conflict)
    );
}

// --- Model replay, override, fail-closed miss, and record (model feature) ---

#[cfg(feature = "model")]
mod model_fixtures {
    use super::*;
    use serde_json::{json, Value};
    use sha2::{Digest, Sha256};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::thread;

    const QUESTION: &str = "Is this line an error?";

    fn classify_request(state: &str) -> Value {
        json!({
            "provider": "jev",
            "kind": "classify",
            "model": "jev-latest",
            "state": state,
            "question": QUESTION,
            "labels": ["yes", "no"],
            "minimum": 80
        })
    }

    fn classify_response(choice: &str) -> Value {
        let other = if choice == "yes" { "no" } else { "yes" };
        json!({
            "model": "jev-latest",
            "answers": {
                "decision": {
                    "type": "choice",
                    "choice": choice,
                    "confidence": 0.95,
                    "probabilities": {
                        choice: 0.95,
                        other: 0.05
                    }
                }
            },
            "usage": {"input_tokens": 1, "output_tokens": 1}
        })
    }

    fn request_hash(request: &Value) -> String {
        fn canonical(value: &Value) -> Value {
            match value {
                Value::Object(map) => {
                    let mut keys: Vec<&String> = map.keys().collect();
                    keys.sort();
                    let mut sorted = serde_json::Map::new();
                    for key in keys {
                        sorted.insert(key.clone(), canonical(&map[key]));
                    }
                    Value::Object(sorted)
                }
                Value::Array(items) => Value::Array(items.iter().map(canonical).collect()),
                other => other.clone(),
            }
        }
        let bytes = serde_json::to_vec(&canonical(request)).unwrap();
        Sha256::digest(&bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    fn write_fixture_in_dir(dir: &Path, state: &str, choice: &str) -> PathBuf {
        fs::create_dir_all(dir).unwrap();
        let request = classify_request(state);
        let path = dir.join(format!("{}.json", request_hash(&request)));
        let body = json!({
            "expected_request": request,
            "response": classify_response(choice)
        });
        fs::write(&path, serde_json::to_vec(&body).unwrap()).unwrap();
        path
    }

    fn write_single_call_program(dir: &Path, name: &str) -> PathBuf {
        // Written once with NO `if live is true` branch and NO `fixture` parameter.
        let source = concat!(
            "run jev.classify with question \"Is this line an error?\" and labels [\"yes\", \"no\"] and minimum 80 as raw\n",
            "then parse json as result\n",
            "take text at \"/label\" from result as label\n",
            "take text at \"/transport\" from result as transport\n",
            "run \"printf\" with arguments [\"%s:%s\\n\", label, transport]\n",
        );
        write_program(dir, name, source)
    }

    #[test]
    fn single_program_replays_via_fixture_dir_model_fixtures_and_env() {
        let work = tempfile::tempdir().unwrap();
        let fixtures = work.path().join("fixtures");
        write_fixture_in_dir(&fixtures, "", "yes");
        let program = write_single_call_program(work.path(), "classify.program");
        let program = program.to_str().unwrap();

        for (label, args, env_dir) in [
            (
                "--fixture-dir",
                vec!["run", program, "--fixture-dir", "fixtures"],
                None,
            ),
            (
                "--model-fixtures",
                vec!["run", program, "--model-fixtures", "fixtures"],
                None,
            ),
            (
                "implicit run --fixture-dir",
                vec![program, "--fixture-dir", "fixtures"],
                None,
            ),
            (
                "EXECUTE_MODEL_FIXTURE_DIR",
                vec!["run", program],
                Some("fixtures"),
            ),
        ] {
            let mut command = execute_cmd(work.path());
            command.env("EXECUTE_MODELS_OFFLINE", "1");
            if let Some(dir) = env_dir {
                command.env("EXECUTE_MODEL_FIXTURE_DIR", dir);
            }
            let output = command.args(&args).output().unwrap();
            assert!(output.status.success(), "{label}: {}", describe(&output));
            assert_eq!(
                String::from_utf8_lossy(&output.stdout),
                "yes:fixture\n",
                "{label}: {}",
                describe(&output)
            );
        }
    }

    #[cfg(feature = "tooling")]
    #[test]
    fn execute_test_forwards_relative_fixture_dir_to_isolated_test_runs() {
        let work = tempfile::tempdir().unwrap();
        let fixtures = work.path().join("fixtures");
        write_fixture_in_dir(&fixtures, "", "yes");
        let program = write_single_call_program(work.path(), "classify.test.program");
        let sidecar = work.path().join("classify.test.json");
        fs::write(
            &sidecar,
            json!({
                "env": {"EXECUTE_MODELS_OFFLINE": "1"},
                "expect": {
                    "status": 0,
                    "stdout": "yes:fixture\n"
                }
            })
            .to_string(),
        )
        .unwrap();

        let output = execute_cmd(work.path())
            .args([
                "test",
                "--fixture-dir",
                "fixtures",
                program.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", describe(&output));
    }

    #[test]
    fn explicit_per_call_fixture_overrides_run_level_fixture_dir() {
        let work = tempfile::tempdir().unwrap();
        let run_fixtures = work.path().join("run_fixtures");
        write_fixture_in_dir(&run_fixtures, "", "yes");

        let override_path = work.path().join("override.json");
        let request = classify_request("");
        fs::write(
            &override_path,
            serde_json::to_vec(&json!({
                "expected_request": request,
                "response": classify_response("no")
            }))
            .unwrap(),
        )
        .unwrap();

        let source = concat!(
            "accept override_path as text\n",
            "run jev.classify with question \"Is this line an error?\" and labels [\"yes\", \"no\"] and minimum 80 and fixture override_path as raw\n",
            "then parse json as result\n",
            "take text at \"/label\" from result as label\n",
            "run \"printf\" with arguments [\"%s\\n\", label]\n",
        );
        let program = write_program(work.path(), "override.program", source);

        let output = execute_cmd(work.path())
            .env("EXECUTE_MODELS_OFFLINE", "1")
            .args([
                "run",
                program.to_str().unwrap(),
                "--fixture-dir",
                run_fixtures.to_str().unwrap(),
                "--input",
                &format!("override_path={}", override_path.display()),
            ])
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", describe(&output));
        assert_eq!(String::from_utf8_lossy(&output.stdout), "no\n");
    }

    #[test]
    fn missing_fixture_in_run_fixture_dir_fails_closed() {
        let work = tempfile::tempdir().unwrap();
        let empty_fixtures = work.path().join("empty_fixtures");
        fs::create_dir_all(&empty_fixtures).unwrap();
        let program = write_single_call_program(work.path(), "missing.program");

        let output = execute_cmd(work.path())
            .args([
                "run",
                program.to_str().unwrap(),
                "--fixture-dir",
                empty_fixtures.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(!output.status.success(), "{}", describe(&output));
        assert!(output.stdout.is_empty(), "{}", describe(&output));
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("fixture_missing"),
            "{}",
            describe(&output)
        );
    }

    fn read_http_request(stream: &mut std::net::TcpStream) {
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 1024];
        let mut header_end = None;
        let mut content_length = 0usize;
        loop {
            let n = stream.read(&mut chunk).unwrap();
            if n == 0 {
                break;
            }
            buffer.extend_from_slice(&chunk[..n]);
            if header_end.is_none() {
                if let Some(pos) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                    let end = pos + 4;
                    header_end = Some(end);
                    let headers = String::from_utf8_lossy(&buffer[..pos]);
                    for line in headers.lines() {
                        if let Some((name, val)) = line.split_once(':') {
                            if name.eq_ignore_ascii_case("content-length") {
                                content_length = val.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                }
            }
            if let Some(end) = header_end {
                if buffer.len() >= end + content_length {
                    break;
                }
            }
        }
    }

    #[test]
    fn record_fixtures_writes_valid_fixture_and_replays_offline() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = Arc::clone(&hits);
        let server = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                hits_bg.fetch_add(1, Ordering::SeqCst);
                read_http_request(&mut stream);
                let body = serde_json::to_vec(&classify_response("yes")).unwrap();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(response.as_bytes()).unwrap();
                stream.write_all(&body).unwrap();
            }
        });

        let work = tempfile::tempdir().unwrap();
        let fixtures = work.path().join("recorded");
        let endpoint = format!("http://{addr}/v1/systemone");

        // Offline mode must still reject recording (recording is live).
        let offline_record = execute_cmd(work.path())
            .env("EXECUTE_MODELS_OFFLINE", "1")
            .env("EXECUTE_MODEL_ALLOW_LOOPBACK", "1")
            .args([
                "model",
                "classify",
                "--provider",
                "jev",
                "--endpoint",
                &endpoint,
                "--question",
                QUESTION,
                "--labels",
                "yes",
                "no",
                "--minimum",
                "80",
                "--record-fixtures",
                fixtures.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            !offline_record.status.success(),
            "{}",
            describe(&offline_record)
        );
        assert!(
            String::from_utf8_lossy(&offline_record.stderr).contains("offline"),
            "{}",
            describe(&offline_record)
        );

        // Live record hits the server once and writes a clean hash-named fixture.
        let recorded = execute_cmd(work.path())
            .env("EXECUTE_MODEL_ALLOW_LOOPBACK", "1")
            .args([
                "model",
                "classify",
                "--provider",
                "jev",
                "--endpoint",
                &endpoint,
                "--question",
                QUESTION,
                "--labels",
                "yes",
                "no",
                "--minimum",
                "80",
                "--record-fixtures",
                fixtures.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(recorded.status.success(), "{}", describe(&recorded));
        let recorded_json: Value = serde_json::from_slice(&recorded.stdout).unwrap();
        assert_eq!(recorded_json["transport"], "http_loopback");
        assert_eq!(recorded_json["label"], "yes");
        server.join().unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        let lint = flow::models::lint_fixture_dir(fixtures.to_str().unwrap()).unwrap();
        assert!(
            lint.is_empty(),
            "recorded fixture dir should be clean: {lint:?}"
        );

        // Replay the exact same call offline via EXECUTE_MODEL_FIXTURE_DIR.
        let replayed = execute_cmd(work.path())
            .env("EXECUTE_MODELS_OFFLINE", "1")
            .env("EXECUTE_MODEL_FIXTURE_DIR", fixtures.to_str().unwrap())
            .args([
                "model",
                "classify",
                "--provider",
                "jev",
                "--endpoint",
                &endpoint,
                "--question",
                QUESTION,
                "--labels",
                "yes",
                "no",
                "--minimum",
                "80",
            ])
            .output()
            .unwrap();
        assert!(replayed.status.success(), "{}", describe(&replayed));
        let replayed_json: Value = serde_json::from_slice(&replayed.stdout).unwrap();
        assert_eq!(replayed_json["transport"], "fixture");
        assert_eq!(replayed_json["label"], "yes");
    }
}
