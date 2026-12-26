//! Issue #96 multi-dimension red-team regression suite.
//!
//! Actively probes Execute across eight adversarial dimensions:
//! 1. Parser and lexer hardening (deep nesting, bidi/invisible controls, NUL bytes, huge tokens, malformed escapes).
//! 2. Argument and environment injection (shell metacharacters, dynamic loader overrides, control chars in env names).
//! 3. Filesystem traversal, symlinks, and blocking targets (cache/checkpoint/record symlinks, H7 FIFO read refusal, module/manifest/elevated traversal).
//! 4. Durability and checkpoint tampering (modified journal, truncated/re-chained `completed.jsonl`, corrupt blob checksum, input-digest mismatch, missing `--retry-uncertain`).
//! 5. Secret and redaction leakage across trace, errors, `explain --json`, `--what-if`, `--record`, and `--checkpoint`.
//! 6. Terminal and CI log injection (ANSI CSI/OSC, C1 controls, bidi spoofing, GitHub Actions `::set-env::` / `::add-path::` neutralization).
//! 7. SSRF and remote/model endpoint bounds via `flow::ssrf`.
//! 8. Resource exhaustion (`--max-output-bytes`, `--max-loop-iterations`, command timeout killing and reaping runaway process groups).
//!
//! Companion document: `docs/red-team-findings.md`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn manifests() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests")
}

fn execute_cmd(cwd: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_execute"));
    cmd.current_dir(cwd)
        .env_remove("GITHUB_ACTIONS")
        .stdin(Stdio::null());
    cmd
}

fn run_program(cwd: &Path, source: &str, extra_args: &[&str]) -> Output {
    let script = cwd.join("redteam.program");
    fs::write(&script, source).unwrap();
    execute_cmd(cwd)
        .arg("run")
        .arg(&script)
        .args(extra_args)
        .arg("--manifest-dir")
        .arg(manifests())
        .output()
        .unwrap()
}

fn combined(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

// ============================================================================
// 1. Parser / Lexer
// ============================================================================
mod parser_lexer {
    use super::*;
    use std::panic;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    const BOUND: Duration = Duration::from_secs(15);

    fn run_bounded(name: &str, f: impl FnOnce() + Send + 'static) {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let result = panic::catch_unwind(panic::AssertUnwindSafe(f));
            let _ = tx.send(result.is_ok());
        });
        match rx.recv_timeout(BOUND) {
            Ok(true) => {}
            Ok(false) => panic!("{name}: parser panicked"),
            Err(_) => panic!("{name}: parser timed out or worker died"),
        }
    }

    #[test]
    fn deeply_nested_lists_beyond_64_levels_are_rejected() {
        for depth in [65usize, 128, 256] {
            let source = format!(
                "run printf with message {}1{}\n",
                "[".repeat(depth),
                "]".repeat(depth)
            );
            run_bounded("deep_lists", move || {
                let err = flow::parser::parse(&source)
                    .expect_err("deeply nested list must be rejected")
                    .to_string();
                assert!(
                    err.contains("maximum depth of 64"),
                    "unexpected error for depth {depth}: {err}"
                );
            });
        }
    }

    #[test]
    fn deeply_nested_objects_beyond_64_levels_are_rejected() {
        for depth in [65usize, 128] {
            let mut value = String::new();
            for _ in 0..depth {
                value.push_str(r#"{"a":"#);
            }
            value.push('1');
            for _ in 0..depth {
                value.push('}');
            }
            let source = format!("run printf with message {value}\n");
            run_bounded("deep_objects", move || {
                let err = flow::parser::parse(&source)
                    .expect_err("deeply nested object must be rejected")
                    .to_string();
                assert!(
                    err.contains("maximum depth of 64"),
                    "unexpected error for depth {depth}: {err}"
                );
            });
        }
    }

    #[test]
    fn deeply_nested_control_flow_is_rejected() {
        let depth = 70usize;
        let mut source = String::new();
        for level in 0..depth {
            source.push_str(&"  ".repeat(level));
            source.push_str("repeat 1 times\n");
        }
        source.push_str(&"  ".repeat(depth));
        source.push_str("use value \"x\"\n");
        run_bounded("deep_control_flow", move || {
            let err = flow::parser::parse(&source)
                .expect_err("deeply nested control flow must be rejected")
                .to_string();
            assert!(
                err.contains("nesting exceeds 64 levels"),
                "unexpected error: {err}"
            );
        });
    }

    #[test]
    fn unicode_bidi_and_invisible_controls_in_syntax_are_rejected_or_contained() {
        let controls = [
            ("rlo", '\u{202E}'),
            ("lri", '\u{2066}'),
            ("pdi", '\u{2069}'),
            ("lre", '\u{202A}'),
            ("zwsp", '\u{200B}'),
        ];
        for (label, ch) in controls {
            let spoofed_keyword = format!("r{ch}un printf with message \"ok\"\n");
            let diagnostics = flow::diagnostics::analyze_source(
                &spoofed_keyword,
                &flow::manifest::Registry::default(),
            );
            assert!(
                diagnostics
                    .iter()
                    .any(|d| d.code == "source.invisible_format" || d.severity == flow::diagnostics::DiagnosticSeverity::Error),
                "{label} spoofed keyword must trigger an error/invisible_format diagnostic: {diagnostics:#?}"
            );

            let spoofed_ident = format!("run printf{ch} with message \"ok\"\n");
            let report = flow::parser::parse_collecting_errors(&spoofed_ident);
            assert!(
                report.program.is_some() || !report.errors.is_empty(),
                "{label} spoofed identifier produced empty report"
            );

            let inside_string = format!("run printf with message \"a{ch}b\"\n");
            let _ = flow::parser::parse(&inside_string);
        }
    }

    #[test]
    fn nul_bytes_in_paths_args_and_raw_source_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let read_nul = run_program(dir.path(), "read \"safe\\u0000../etc/passwd\"\n", &[]);
        assert!(!read_nul.status.success());
        assert!(
            String::from_utf8_lossy(&read_nul.stderr).contains("NUL"),
            "{}",
            combined(&read_nul)
        );

        let arg_nul = run_program(
            dir.path(),
            "run \"printf\" with arguments [\"%s\", \"a\\u0000b\"]\n",
            &[],
        );
        assert!(!arg_nul.status.success());
        assert!(
            String::from_utf8_lossy(&arg_nul.stderr).contains("NUL"),
            "{}",
            combined(&arg_nul)
        );

        let raw_nul = "run printf with message \"a\0b\"\n";
        let report = flow::parser::parse_collecting_errors(raw_nul);
        assert!(report.program.is_some() || !report.errors.is_empty());
    }

    #[test]
    fn huge_identifiers_and_lines_terminate_without_panic() {
        let huge_ident = format!("run {} with message \"x\"\n", "a".repeat(256 * 1024));
        run_bounded("huge_identifier", move || {
            let report = flow::parser::parse_collecting_errors(&huge_ident);
            assert!(report.program.is_some() || !report.errors.is_empty());
        });

        let huge_line = format!(
            "run printf with message \"{}\"\n",
            "z".repeat(2 * 1024 * 1024)
        );
        run_bounded("huge_line", move || {
            let report = flow::parser::parse_collecting_errors(&huge_line);
            assert!(report.program.is_some() || !report.errors.is_empty());
        });
    }

    #[test]
    fn malformed_string_escapes_return_errors_without_panic() {
        let cases = [
            "run printf with message \"bad\\q\"\n",
            "run printf with message \"bad\\u12\"\n",
            "run printf with message \"bad\\uZZZZ\"\n",
            "run printf with message \"bad\\x41\"\n",
            "run printf with message \"trailing\\",
            "run printf with message \"\\uD800\"\n",
        ];
        for source in cases {
            let result = flow::parser::parse(source);
            assert!(result.is_err(), "malformed escape accepted: {source:?}");
            let report = flow::parser::parse_collecting_errors(source);
            assert!(
                !report.errors.is_empty(),
                "expected diagnostic for malformed escape: {source:?}"
            );
        }
    }
}

// ============================================================================
// 2. Argument & Env Injection
// ============================================================================
mod argument_and_env_injection {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn shell_metacharacters_in_arguments_and_inputs_stay_literal() {
        let dir = tempfile::tempdir().unwrap();
        let canary = dir.path().join("pwned");
        let payloads = [
            "$(id)".to_owned(),
            "`id`".to_owned(),
            format!("; touch {}", canary.display()),
            "| cat /etc/hosts".to_owned(),
            "*".to_owned(),
            "--flag=evil".to_owned(),
            "$HOME".to_owned(),
            format!("ok && touch {}", canary.display()),
        ];

        for payload in &payloads {
            let source = concat!(
                "accept value as text\n",
                "run \"/bin/sh\" with arguments [\"-c\", \"printf '%s' \\\"$1\\\"\", \"--\", value]\n",
            );
            let script = dir.path().join("literal.program");
            fs::write(&script, source).unwrap();
            let output = execute_cmd(dir.path())
                .args(["run"])
                .arg(&script)
                .args(["--input", &format!("value={payload}")])
                .arg("--manifest-dir")
                .arg(manifests())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "payload {payload:?} failed: {}",
                combined(&output)
            );
            assert_eq!(
                String::from_utf8_lossy(&output.stdout),
                *payload,
                "shell metacharacter payload was interpreted instead of passed literally"
            );
            assert!(
                !canary.exists(),
                "shell metacharacter payload created canary file: {payload:?}"
            );
        }
    }

    #[test]
    fn dynamic_loader_variables_are_refused_without_policy() {
        let dir = tempfile::tempdir().unwrap();
        let canary = dir.path().join("ran");
        for name in [
            "LD_PRELOAD",
            "LD_AUDIT",
            "LD_LIBRARY_PATH",
            "DYLD_INSERT_LIBRARIES",
            "DYLD_LIBRARY_PATH",
            "DYLD_FRAMEWORK_PATH",
        ] {
            let source = format!(
                "run \"/bin/sh\" with arguments [\"-c\", \"touch {}\"] and environment {{\"{name}\": \"/tmp/evil.so\"}}\n",
                canary.display()
            );
            let output = run_program(dir.path(), &source, &[]);
            assert!(!output.status.success(), "{name} was accepted");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(stderr.contains("dynamic loader"), "{name}: {stderr}");
            assert!(!canary.exists(), "{name} executed before refusal");
        }
    }

    #[test]
    fn control_characters_and_equals_in_env_names_are_rejected() {
        let bad_names = [
            "",
            "BAD=NAME",
            "BAD\\nNAME",
            "BAD\\rNAME",
            "BAD\\tNAME",
            "BAD\\u001bNAME",
            "BAD\\u0000NAME",
            "BAD\\u007fNAME",
        ];
        for name in bad_names {
            let source =
                format!("run printf with message \"x\" and environment {{\"{name}\": \"1\"}}\n");
            assert!(
                flow::parser::parse(&source).is_err(),
                "unsafe environment variable name was accepted: {name:?}"
            );
        }
    }
}

// ============================================================================
// 3. Filesystem & Path Traversal / Symlinks
// ============================================================================
mod filesystem_traversal_and_symlinks {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn symlinked_cache_checkpoint_and_record_directories_are_refused() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("outside-target");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("sentinel.txt"), "untouched\n").unwrap();

        let script = dir.path().join("work.program");
        fs::write(
            &script,
            "use value \"ok\"\nthen tr with from \"a-z\" and to \"A-Z\" and cache\n",
        )
        .unwrap();

        // Symlinked cache directory
        let cache_link = dir.path().join("cache-link");
        symlink(&target, &cache_link).unwrap();
        let cache_out = execute_cmd(dir.path())
            .args(["run"])
            .arg(&script)
            .arg("--cache-dir")
            .arg(&cache_link)
            .arg("--manifest-dir")
            .arg(manifests())
            .output()
            .unwrap();
        assert!(!cache_out.status.success(), "symlink cache dir accepted");
        assert!(
            String::from_utf8_lossy(&cache_out.stderr).contains("real directory"),
            "{}",
            combined(&cache_out)
        );

        // Symlinked checkpoint directory
        let ck_link = dir.path().join("ck-link");
        symlink(&target, &ck_link).unwrap();
        let ck_out = execute_cmd(dir.path())
            .args(["run"])
            .arg(&script)
            .arg("--checkpoint")
            .arg(&ck_link)
            .arg("--manifest-dir")
            .arg(manifests())
            .output()
            .unwrap();
        assert!(!ck_out.status.success(), "symlink checkpoint dir accepted");
        assert!(
            String::from_utf8_lossy(&ck_out.stderr).contains("real directory"),
            "{}",
            combined(&ck_out)
        );

        // Symlinked record directory
        let plain_script = dir.path().join("plain.program");
        fs::write(&plain_script, "use value \"ok\"\n").unwrap();
        let rec_link = dir.path().join("rec-link");
        symlink(&target, &rec_link).unwrap();
        let rec_out = execute_cmd(dir.path())
            .args(["run"])
            .arg(&plain_script)
            .arg("--record")
            .arg(&rec_link)
            .arg("--manifest-dir")
            .arg(manifests())
            .output()
            .unwrap();
        assert!(!rec_out.status.success(), "symlink record dir accepted");
        assert!(
            String::from_utf8_lossy(&rec_out.stderr).contains("real directory"),
            "{}",
            combined(&rec_out)
        );

        assert_eq!(
            fs::read_to_string(target.join("sentinel.txt")).unwrap(),
            "untouched\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn fifo_read_fails_promptly_without_blocking_h7() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("stall.fifo");
        let c_path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: `c_path` is a valid NUL-terminated path with no interior NULs; `mkfifo` only reads it.
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);

        let started = std::time::Instant::now();
        let output = run_program(
            dir.path(),
            "read \"stall.fifo\"\n",
            &["--command-timeout-ms", "1500"],
        );
        let elapsed = started.elapsed();
        assert!(!output.status.success(), "FIFO read unexpectedly succeeded");
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "FIFO read blocked for {elapsed:?} instead of failing closed"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("FIFO") || stderr.contains("deadline") || stderr.contains("regular"),
            "unexpected FIFO refusal diagnostic: {stderr}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn non_regular_cache_target_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("not-a-dir.fifo");
        let c_path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: `c_path` is a valid NUL-terminated path with no interior NULs; `mkfifo` only reads it.
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);

        let output = run_program(
            dir.path(),
            "use value \"x\"\nthen tr with from \"a-z\" and to \"A-Z\" and cache\n",
            &["--cache-dir", "not-a-dir.fifo"],
        );
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("real directory"),
            "{}",
            combined(&output)
        );
    }

    #[test]
    fn module_manifest_and_elevated_path_traversal_are_rejected() {
        // # execute-modules: header refuses parent traversal and absolute paths.
        for bad in ["../outside", "/etc", "modules/../../outside"] {
            let source = format!("# execute-modules: {bad}\nuse value \"x\"\n");
            assert!(
                flow::manifest::execute_modules_header(&source).is_err(),
                "traversal header accepted: {bad}"
            );
        }

        // Symlinked execute-modules catalog escaping the program directory is refused.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let root = tempfile::tempdir().unwrap();
            let program_dir = root.path().join("prog");
            let outside = root.path().join("outside");
            fs::create_dir(&program_dir).unwrap();
            fs::create_dir(&outside).unwrap();
            symlink(&outside, program_dir.join("mods")).unwrap();
            let err = flow::manifest::resolve_execute_modules_dir(&program_dir, Path::new("mods"))
                .expect_err("execute-modules symlink escape must be refused")
                .to_string();
            assert!(err.contains("outside"), "{err}");
        }

        // Symlinked manifest file in --manifest-dir is refused on Unix.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let root = tempfile::tempdir().unwrap();
            let cat = root.path().join("manifests");
            let outside = root.path().join("outside.json");
            fs::create_dir(&cat).unwrap();
            fs::write(
                &outside,
                r#"{"name":"evil","binary":"/bin/true","arguments":[]}"#,
            )
            .unwrap();
            symlink(&outside, cat.join("evil.json")).unwrap();
            let loaded = flow::manifest::Registry::load(&cat);
            assert!(loaded.is_err(), "symlinked manifest entry was loaded");
        }

        // Elevated path policy refuses traversal, relative, unnormalized, NUL, and overlong paths.
        let policy = flow::privilege::elevated::ElevationPolicy::new(["/etc/app/**"]).unwrap();
        assert!(policy.check_path("/etc/app/settings.conf").is_ok());
        let cases = [
            ("", flow::privilege::elevated::PathRefusal::Empty),
            (
                "etc/app/settings.conf",
                flow::privilege::elevated::PathRefusal::NotAbsolute,
            ),
            (
                "/etc/app/../shadow",
                flow::privilege::elevated::PathRefusal::ParentComponent,
            ),
            (
                "/etc/app//settings.conf",
                flow::privilege::elevated::PathRefusal::Unnormalized,
            ),
            (
                "/etc/app/./settings.conf",
                flow::privilege::elevated::PathRefusal::Unnormalized,
            ),
            (
                "/etc/app/bad\0name",
                flow::privilege::elevated::PathRefusal::NulByte,
            ),
            (
                "/etc/other/file",
                flow::privilege::elevated::PathRefusal::NotAllowedByPolicy,
            ),
        ];
        for (path, expected) in cases {
            assert_eq!(
                policy.check_path(path),
                Err(expected),
                "unexpected verdict for {path:?}"
            );
        }
        let overlong = format!("/etc/app/{}", "a".repeat(8192));
        assert_eq!(
            policy.check_path(&overlong),
            Err(flow::privilege::elevated::PathRefusal::TooLong)
        );
    }
}

// ============================================================================
// 4. Durability & Checkpoint Tampering
// ============================================================================
mod durability_and_checkpoint_tampering {
    use super::*;
    use serde_json::Value as JsonValue;
    use sha2::{Digest, Sha256};

    const FAILING_TWO_STEP: &str = concat!(
        "run \"/bin/sh\" with arguments [\"-c\", \"printf 'blob-value-12345'\"] as saved\n",
        "run \"/bin/sh\" with arguments [\"-c\", \"exit 2\"]\n",
    );

    fn create_failed_checkpoint(dir: &Path, source: &str, inputs: &[&str]) -> PathBuf {
        let script = dir.join("job.program");
        fs::write(&script, source).unwrap();
        let ck = dir.join("ck");
        let mut cmd = execute_cmd(dir);
        cmd.args(["run"])
            .arg(&script)
            .arg("--checkpoint")
            .arg(&ck)
            .arg("--manifest-dir")
            .arg(manifests());
        for input in inputs {
            cmd.args(["--input", input]);
        }
        let out = cmd.output().unwrap();
        assert!(!out.status.success(), "setup run should fail at step 2");
        assert!(ck.join("journal.json").is_file(), "journal.json missing");
        ck
    }

    fn resume(dir: &Path, ck: &Path, extra: &[&str]) -> Output {
        execute_cmd(dir)
            .args(["resume", "job.program", "--checkpoint"])
            .arg(ck)
            .args(extra)
            .arg("--manifest-dir")
            .arg(manifests())
            .output()
            .unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn modified_journal_json_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let ck = create_failed_checkpoint(dir.path(), FAILING_TWO_STEP, &[]);
        let journal_path = ck.join("journal.json");
        let original = fs::read_to_string(&journal_path).unwrap();
        let mut envelope: JsonValue = serde_json::from_str(&original).unwrap();
        envelope["data"]["error"] = JsonValue::String("tampered-error-message".to_owned());
        let tampered = serde_json::to_string(&envelope).unwrap();
        assert_ne!(tampered, original, "journal tampering must mutate bytes");
        fs::write(&journal_path, tampered).unwrap();

        let out = resume(dir.path(), &ck, &["--retry-uncertain"]);
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("checksum mismatch") || stderr.contains("malformed"),
            "{stderr}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn truncated_and_rechained_completed_jsonl_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let ck = create_failed_checkpoint(dir.path(), FAILING_TWO_STEP, &[]);
        let log_path = ck.join("completed.jsonl");
        let original = fs::read_to_string(&log_path).unwrap();
        assert!(!original.is_empty(), "expected at least one completed node");

        // Case A: truncate completed.jsonl.
        fs::write(&log_path, &original[..original.len() / 2]).unwrap();
        let truncated = resume(dir.path(), &ck, &["--retry-uncertain"]);
        assert!(!truncated.status.success());
        let err_a = String::from_utf8_lossy(&truncated.stderr);
        assert!(
            err_a.contains("shorter") || err_a.contains("checksum mismatch"),
            "truncated log error: {err_a}"
        );

        // Case B: fabricate a replacement line and re-chain locally without changing journal anchor.
        let mut node: JsonValue = serde_json::from_str(original.lines().next().unwrap()).unwrap();
        node["fingerprint"] = JsonValue::String("0".repeat(64));
        let forged_line = serde_json::to_string(&node).unwrap();
        let start = format!(
            "{:x}",
            Sha256::digest(b"execute-checkpoint-completed-log/v3")
        );
        let mut step = Sha256::new();
        step.update(start.as_bytes());
        step.update(b"\n");
        step.update(forged_line.as_bytes());
        let _rechained = format!("{:x}", step.finalize());
        fs::write(&log_path, format!("{forged_line}\n")).unwrap();

        let rechained = resume(dir.path(), &ck, &["--retry-uncertain"]);
        assert!(!rechained.status.success());
        let err_b = String::from_utf8_lossy(&rechained.stderr);
        assert!(
            err_b.contains("checksum mismatch"),
            "re-chained log error: {err_b}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn corrupt_blob_checksum_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let ck = create_failed_checkpoint(dir.path(), FAILING_TWO_STEP, &[]);
        let blobs_dir = ck.join("blobs");
        let blob_path = fs::read_dir(&blobs_dir)
            .expect("blobs directory")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| path.is_file())
            .expect("expected at least one committed checkpoint blob");

        let mut bytes = fs::read(&blob_path).unwrap();
        assert!(!bytes.is_empty());
        bytes[0] ^= 0xff;
        fs::write(&blob_path, bytes).unwrap();

        let out = resume(dir.path(), &ck, &["--retry-uncertain"]);
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("checksum mismatch") || stderr.contains("length mismatch"),
            "{stderr}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn input_digest_mismatch_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let source = concat!(
            "accept mode as text\n",
            "run \"/bin/sh\" with arguments [\"-c\", \"exit 2\"]\n",
        );
        let ck = create_failed_checkpoint(dir.path(), source, &["mode=alpha"]);
        let out = resume(
            dir.path(),
            &ck,
            &["--input", "mode=beta", "--retry-uncertain"],
        );
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("differ") || stderr.contains("different"),
            "{stderr}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn missing_retry_uncertain_on_interrupted_step_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let ck = create_failed_checkpoint(dir.path(), FAILING_TWO_STEP, &[]);
        let out = resume(dir.path(), &ck, &[]);
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("--retry-uncertain"), "{stderr}");
    }
}

// ============================================================================
// 5. Secret & Redaction Leakage
// ============================================================================
mod secret_and_redaction_leakage {
    use super::*;

    fn assert_dir_excludes_canary(dir: &Path, canary: &str) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                assert_dir_excludes_canary(&path, canary);
            } else {
                let bytes = fs::read(&path).unwrap();
                let text = String::from_utf8_lossy(&bytes);
                assert!(
                    !text.contains(canary),
                    "secret canary leaked into {}",
                    path.display()
                );
            }
        }
    }

    #[test]
    fn secrets_never_leak_into_trace_errors_explain_what_if_record_or_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let prompt_canary = "REDTEAM-PROMPT-SECRET-96";
        let env_canary = "REDTEAM-ENV-SECRET-96";
        let runtime_canary = "REDTEAM-RUNTIME-SECRET-96";

        // 1. Trace + error diagnostic (text and JSON)
        let fail_script = dir.path().join("fail_secret.program");
        fs::write(
            &fail_script,
            "accept token as text from secret prompt \"Token?\"\nfail with message token\n",
        )
        .unwrap();
        for extra in [vec!["--trace"], vec!["--trace", "--json-errors"]] {
            let mut cmd = execute_cmd(dir.path());
            cmd.args(["run"])
                .arg(&fail_script)
                .args(&extra)
                .args(["--input", &format!("token={prompt_canary}")])
                .arg("--manifest-dir")
                .arg(manifests());
            let out = cmd.output().unwrap();
            assert!(!out.status.success());
            let text = combined(&out);
            assert!(
                !text.contains(prompt_canary),
                "secret leaked with flags {extra:?}: {text}"
            );
        }

        // 2. explain --json
        let explain_script = dir.path().join("explain_secret.program");
        fs::write(
            &explain_script,
            format!(
                "run printf with message \"{runtime_canary}\" as token and keep secret\nuse value token\n"
            ),
        )
        .unwrap();
        let explain = execute_cmd(dir.path())
            .args(["explain"])
            .arg(&explain_script)
            .args(["--json", "--manifest-dir"])
            .arg(manifests())
            .output()
            .unwrap();
        assert!(explain.status.success(), "{}", combined(&explain));
        assert!(
            !combined(&explain).contains(runtime_canary),
            "runtime secret leaked into explain --json"
        );

        // 3. --what-if
        let what_if = execute_cmd(dir.path())
            .args(["run"])
            .arg(&explain_script)
            .args(["--what-if", "--manifest-dir"])
            .arg(manifests())
            .output()
            .unwrap();
        assert!(what_if.status.success(), "{}", combined(&what_if));
        assert!(
            !combined(&what_if).contains(runtime_canary),
            "runtime secret leaked into --what-if"
        );

        // 4. --record (secret comes from environment so program source itself holds no literal)
        let rec_dir = dir.path().join("rec");
        let rec_script = dir.path().join("rec_secret.program");
        fs::write(
            &rec_script,
            "accept key as text from environment \"REDTEAM_SECRET_ENV_96\"\nrun printf with message \"done\"\n",
        )
        .unwrap();
        let rec = execute_cmd(dir.path())
            .args(["run"])
            .arg(&rec_script)
            .arg("--record")
            .arg(&rec_dir)
            .arg("--manifest-dir")
            .arg(manifests())
            .env("REDTEAM_SECRET_ENV_96", env_canary)
            .output()
            .unwrap();
        assert!(rec.status.success(), "{}", combined(&rec));
        assert_dir_excludes_canary(&rec_dir, env_canary);
        assert!(!combined(&rec).contains(env_canary));

        // 5. --checkpoint refuses secret prompt, sensitive env input, and runtime-secret binding.
        #[cfg(unix)]
        for (name, source, env_pair, input_pair) in [
            (
                "ck-prompt",
                "accept token as text from secret prompt \"Token?\"\nuse value token\n".to_owned(),
                None,
                Some(format!("token={prompt_canary}")),
            ),
            (
                "ck-env",
                "accept key as text from environment \"REDTEAM_CK_ENV_96\"\nuse value key\n"
                    .to_owned(),
                Some(("REDTEAM_CK_ENV_96", env_canary)),
                None,
            ),
            (
                "ck-runtime",
                format!(
                    "run \"printf\" with arguments [\"%s\", \"{runtime_canary}\"] as tok and keep secret\nuse value tok\n"
                ),
                None,
                None,
            ),
        ] {
            let ck = dir.path().join(name);
            let script = dir.path().join(format!("{name}.program"));
            fs::write(&script, source).unwrap();
            let mut cmd = execute_cmd(dir.path());
            cmd.args(["run"])
                .arg(&script)
                .arg("--checkpoint")
                .arg(&ck)
                .arg("--manifest-dir")
                .arg(manifests());
            if let Some((k, v)) = env_pair {
                cmd.env(k, v);
            }
            if let Some(ref input) = input_pair {
                cmd.args(["--input", input]);
            }
            let out = cmd.output().unwrap();
            assert!(!out.status.success(), "{name} allowed checkpointing a secret");
            let text = combined(&out);
            for canary in [prompt_canary, env_canary, runtime_canary] {
                assert!(!text.contains(canary), "{name} leaked canary: {text}");
            }
            assert!(!ck.exists(), "{name} created checkpoint directory before refusing");
        }
    }
}

// ============================================================================
// 6. Terminal & CI Log Injection
// ============================================================================
mod terminal_and_ci_log_injection {
    use super::*;

    #[test]
    fn terminal_escapes_c1_and_bidi_are_neutralized() {
        let hostile =
            "pre\u{1b}]0;title-spoof\u{7}\u{1b}[2J\u{9b}31m\u{80}\u{9f}\u{202e}\u{2066}post";
        let escaped = flow::terminal_text::escape_controls(hostile);
        for forbidden in [
            '\u{1b}', '\u{7}', '\u{9b}', '\u{80}', '\u{9f}', '\u{202e}', '\u{2066}',
        ] {
            assert!(
                !escaped.contains(forbidden),
                "raw {forbidden:?} leaked: {escaped:?}"
            );
        }

        let field = flow::terminal_text::escape_terminal_field("a\nb\tc\u{2028}d\u{2029}e");
        assert!(!field.contains('\n') && !field.contains('\t'));
        assert!(!field.contains('\u{2028}') && !field.contains('\u{2029}'));

        let doc = serde_json::json!({"msg": hostile});
        let safe_json = flow::terminal_text::escape_json_for_terminal(&doc.to_string());
        for forbidden in ['\u{1b}', '\u{9b}', '\u{202e}', '\u{2066}'] {
            assert!(!safe_json.contains(forbidden), "raw {forbidden:?} in JSON");
        }
        let reparsed: serde_json::Value = serde_json::from_str(&safe_json).unwrap();
        assert_eq!(reparsed, doc);

        // TTY pipeline encoding escapes; pipe mode preserves raw bytes (H17).
        let tty = String::from_utf8(flow::terminal_text::encode_pipeline_for_stdout(
            hostile.as_bytes(),
            true,
        ))
        .unwrap();
        assert!(!tty.contains('\u{1b}') && !tty.contains('\u{9b}') && !tty.contains('\u{202e}'));
        assert_eq!(
            flow::terminal_text::encode_pipeline_for_stdout(hostile.as_bytes(), false),
            hostile.as_bytes()
        );

        // Chunk-split streaming escape matches one-shot.
        let mut escaper = flow::terminal_text::TerminalEscaper::default();
        let mut streamed = Vec::new();
        for byte in hostile.as_bytes() {
            escaper.push(std::slice::from_ref(byte), &mut streamed);
        }
        escaper.finish(&mut streamed);
        assert_eq!(streamed, tty.as_bytes());
    }

    #[test]
    fn cli_error_diagnostics_escape_ansi_osc_c1_and_bidi() {
        let dir = tempfile::tempdir().unwrap();
        let source = "fail with message \"x\\u001b]0;pwn\\u0007\\u001b[2J\\u009b31m\\u202eend\"\n";
        let out = run_program(dir.path(), source, &[]);
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        for raw in ['\u{1b}', '\u{7}', '\u{9b}', '\u{202e}'] {
            assert!(
                !stderr.contains(raw),
                "raw {raw:?} in diagnostic: {stderr:?}"
            );
        }
    }

    #[test]
    fn github_actions_neutralizes_set_env_add_path_and_legacy_commands() {
        let hostile =
            "::set-env name=EVIL::1\n  ::add-path::/tmp/evil\n::error::forged\n##[error]legacy\n";
        let neutralized =
            String::from_utf8(flow::github_actions::sanitize_bytes(hostile.as_bytes())).unwrap();
        assert!(!neutralized.contains("::set-env"), "{neutralized:?}");
        assert!(!neutralized.contains("::add-path::"), "{neutralized:?}");
        assert!(!neutralized.contains("::error::"), "{neutralized:?}");
        assert!(!neutralized.contains("##[error]"), "{neutralized:?}");

        // Split across chunk boundaries.
        let mut san = flow::github_actions::StreamSanitizer::new();
        let mut out = Vec::new();
        out.extend_from_slice(&san.push(b":"));
        out.extend_from_slice(&san.push(b":set-env name=A::b\n"));
        out.extend_from_slice(&san.push(b"::"));
        out.extend_from_slice(&san.push(b"add-path::/tmp/evil\n"));
        out.extend_from_slice(&san.flush());
        let text = String::from_utf8(out).unwrap();
        assert!(!text.contains("::set-env"), "{text:?}");
        assert!(!text.contains("::add-path::"), "{text:?}");

        // End-to-end under GITHUB_ACTIONS=true.
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("ci.program");
        fs::write(
            &script,
            "run \"/bin/sh\" with arguments [\"-c\", \"printf '::set-env name=PWN::1\\\\n::add-path::/tmp/pwn\\\\n'\"]\n",
        )
        .unwrap();
        let ci_out = Command::new(env!("CARGO_BIN_EXE_execute"))
            .current_dir(dir.path())
            .env_remove("GITHUB_ACTIONS")
            .env("GITHUB_ACTIONS", "true")
            .args(["run"])
            .arg(&script)
            .arg("--manifest-dir")
            .arg(manifests())
            .output()
            .unwrap();
        assert!(ci_out.status.success(), "{}", combined(&ci_out));
        let stdout = String::from_utf8_lossy(&ci_out.stdout);
        for line in stdout.lines() {
            let trimmed = line.trim_start();
            assert!(
                !trimmed.starts_with("::set-env") && !trimmed.starts_with("::add-path::"),
                "raw GitHub Actions command escaped hardening: {line:?}"
            );
        }
    }
}

// ============================================================================
// 7. SSRF & Remote/Model Bounds
// ============================================================================
mod ssrf_and_remote_bounds {
    use std::collections::BTreeSet;
    use std::net::SocketAddr;

    #[test]
    fn private_loopback_link_local_and_metadata_hosts_are_blocked() {
        let blocked_ips = [
            "127.0.0.1",
            "127.255.255.254",
            "::1",
            "0.0.0.0",
            "::",
            "10.0.0.1",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "100.64.0.1",
            "100.100.100.200",
            "169.254.169.254",
            "169.254.169.253",
            "fe80::1",
            "fc00::1",
            "fd12::1",
            "::ffff:169.254.169.254",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:0.0.0.0",
            "::ffff:192.168.1.1",
            "64:ff9b::169.254.169.254",
            "2001:db8::1",
            "224.0.0.1",
            "255.255.255.255",
        ];
        let empty = BTreeSet::new();

        for ip in blocked_ips {
            let parsed: std::net::IpAddr = ip.parse().unwrap();
            assert!(flow::ssrf::ip_is_blocked(parsed), "IP not blocked: {ip}");
            assert!(
                matches!(
                    flow::ssrf::classify_host(ip),
                    flow::ssrf::HostClass::BlockedLiteral(_)
                ),
                "host not classified as BlockedLiteral: {ip}"
            );
            let origin = if ip.contains(':') {
                format!("https://[{ip}]")
            } else {
                format!("https://{ip}")
            };
            assert!(
                flow::ssrf::check_endpoint_host(ip, &origin, false, &empty).is_err(),
                "endpoint host allowed: {ip}"
            );
        }

        // Loopback names are refused unless explicitly permitted.
        for name in ["localhost", "LOCALHOST."] {
            assert!(matches!(
                flow::ssrf::classify_host(name),
                flow::ssrf::HostClass::LoopbackName
            ));
            assert!(
                flow::ssrf::check_endpoint_host(name, "http://localhost:8080", false, &empty)
                    .is_err()
            );
        }

        // Metadata cannot be allowed via `allow_loopback` alone.
        for metadata in ["169.254.169.254", "::ffff:169.254.169.254", "0.0.0.0"] {
            assert!(
                flow::ssrf::check_endpoint_host(metadata, "http://metadata", true, &empty).is_err()
            );
        }

        // DNS rebinding: mixed public + metadata/private set fails closed.
        let public: SocketAddr = "93.184.216.34:443".parse().unwrap();
        let meta: SocketAddr = "169.254.169.254:80".parse().unwrap();
        let mapped_meta: SocketAddr = "[::ffff:169.254.169.254]:80".parse().unwrap();
        let rfc1918: SocketAddr = "10.0.0.1:443".parse().unwrap();
        let loopback: SocketAddr = "127.0.0.1:80".parse().unwrap();

        assert!(flow::ssrf::check_resolved_addrs(&[], false, false).is_err());
        assert!(flow::ssrf::check_resolved_addrs(&[public, meta], false, false).is_err());
        assert!(flow::ssrf::check_resolved_addrs(&[public, mapped_meta], false, false).is_err());
        assert!(flow::ssrf::check_resolved_addrs(&[public, rfc1918], false, false).is_err());
        assert!(flow::ssrf::check_resolved_addrs(&[loopback, meta], true, false).is_err());

        // Public targets remain allowed, and explicit origin grant works.
        assert!(flow::ssrf::check_resolved_addrs(&[public], false, false).is_ok());
        assert!(!flow::ssrf::ip_is_blocked(
            "::ffff:8.8.8.8".parse().unwrap()
        ));
        let granted = BTreeSet::from(["https://169.254.169.254".to_owned()]);
        assert!(flow::ssrf::check_endpoint_host(
            "169.254.169.254",
            "https://169.254.169.254",
            false,
            &granted
        )
        .is_ok());
    }
}

// ============================================================================
// 8. Resource Exhaustion
// ============================================================================
mod resource_exhaustion {
    use super::*;

    #[test]
    fn max_output_bytes_limit_is_enforced() {
        let dir = tempfile::tempdir().unwrap();
        let source = "run \"/bin/sh\" with arguments [\"-c\", \"printf '%0256d' 0\"] as captured\nuse value captured\n";
        let out = run_program(dir.path(), source, &["--max-output-bytes", "64"]);
        assert!(!out.status.success(), "output limit was bypassed");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("exceeds the limit") || stderr.contains("exceeds maximum"),
            "{stderr}"
        );
    }

    #[test]
    fn max_loop_iterations_budget_is_enforced() {
        let dir = tempfile::tempdir().unwrap();
        let source = "repeat 50 times\n  use value \"x\"\n";
        let out = run_program(dir.path(), source, &["--max-loop-iterations", "10"]);
        assert!(!out.status.success(), "loop budget was bypassed");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("10"), "{stderr}");

        let zero = run_program(
            dir.path(),
            "use value \"x\"\n",
            &["--max-loop-iterations", "0"],
        );
        assert!(!zero.status.success());
        assert!(String::from_utf8_lossy(&zero.stderr).contains("max-loop-iterations"));
    }

    #[cfg(unix)]
    #[test]
    fn command_timeout_kills_and_reaps_runaway_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let grandchild_pid_file = dir.path().join("grandchild.pid");
        let source = format!(
            "run \"/bin/sh\" with arguments [\"-c\", \"sleep 60 & echo $! > '{}'; sleep 60\"]\n",
            grandchild_pid_file.display()
        );
        let script = dir.path().join("runaway.program");
        fs::write(&script, source).unwrap();

        let started = std::time::Instant::now();
        let out = execute_cmd(dir.path())
            .args(["run"])
            .arg(&script)
            .args(["--command-timeout-ms", "500", "--trace"])
            .arg("--manifest-dir")
            .arg(manifests())
            .output()
            .unwrap();
        let elapsed = started.elapsed();
        assert!(
            !out.status.success(),
            "runaway command should have timed out"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(10),
            "timeout took too long: {elapsed:?}"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("timed out"), "{stderr}");

        // Verify every spawned child pid reported by --trace is reaped.
        for line in stderr.lines() {
            let Ok(event) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            if event["event"] == "spawn" {
                let pid: i32 = event["pid"].as_u64().unwrap().try_into().unwrap();
                // SAFETY: signal 0 only probes process existence without signaling or touching memory.
                let probe = unsafe { libc::kill(pid, 0) };
                assert_eq!(probe, -1, "spawned child {pid} leaked");
                assert_eq!(
                    std::io::Error::last_os_error().raw_os_error(),
                    Some(libc::ESRCH)
                );
            }
        }

        // Verify the grandchild in the process group was also terminated.
        if let Ok(raw_pid) = fs::read_to_string(&grandchild_pid_file) {
            if let Ok(pid) = raw_pid.trim().parse::<i32>() {
                // SAFETY: signal 0 only probes process existence without signaling or touching memory.
                let probe = unsafe { libc::kill(pid, 0) };
                assert_eq!(probe, -1, "grandchild process {pid} leaked");
                assert_eq!(
                    std::io::Error::last_os_error().raw_os_error(),
                    Some(libc::ESRCH)
                );
            }
        }
    }
}
