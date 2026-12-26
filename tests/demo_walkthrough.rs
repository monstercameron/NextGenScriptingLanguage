//! CI check for the flagship demo: `examples/demo/walkthrough.sh` and the full 6-stage
//! lifecycle (write/inspect, validate, approve, run with `--checkpoint` + `--record`,
//! inspect with `show-run` / `checkpoint status` / `repair --suggest`, repair & resume
//! without duplicating committed work) using the fake compositor. Unix only, because the
//! compositor is a shell script that the runtime launches directly.

#[cfg(all(unix, feature = "agent-advisory", feature = "records"))]
mod unix {
    use std::fs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output};
    use std::sync::OnceLock;
    use tempfile::TempDir;

    struct Staged {
        _dir: TempDir,
        path: PathBuf,
    }

    /// Stage single-link copies of `execute` and its sibling helpers (`execute-applet`,
    /// and `execute-model` when present), matching `tests/common/staged_helpers.rs`
    /// without requiring the `model` feature.
    fn staged_execute() -> &'static Path {
        static BUNDLE: OnceLock<Staged> = OnceLock::new();
        BUNDLE
            .get_or_init(|| {
                let source = Path::new(env!("CARGO_BIN_EXE_execute"));
                let dir = source.parent().expect("Cargo binaries have a parent");
                let stage_dir =
                    tempfile::tempdir().expect("stage a private directory for the execute bundle");
                let mut execute = None;
                for name in ["execute", "execute-applet", "execute-model"] {
                    let src = dir.join(name);
                    if !src.exists() {
                        continue;
                    }
                    let dst = stage_dir.path().join(name);
                    fs::copy(&src, &dst).expect("copy bundled binary");
                    fs::set_permissions(&dst, fs::Permissions::from_mode(0o755))
                        .expect("set staged binary permissions");
                    assert_eq!(
                        fs::metadata(&dst).expect("stat staged binary").nlink(),
                        1,
                        "staged {} must have exactly one link",
                        dst.display()
                    );
                    if name == "execute" {
                        execute = Some(dst);
                    }
                }
                Staged {
                    _dir: stage_dir,
                    path: execute.expect("execute binary must be staged"),
                }
            })
            .path
            .as_path()
    }

    fn demo_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/demo")
    }

    fn manifests_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests")
    }

    fn fake_tools(root: &Path) -> PathBuf {
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let tool = bin.join("hyprctl");
        fs::copy(demo_dir().join("fixtures/bin/hyprctl"), &tool).unwrap();
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
        bin
    }

    fn demo_inputs(root: &Path) -> Vec<String> {
        [
            "theme_name=dark".to_owned(),
            format!("themes_root={}", root.join("themes").display()),
            format!("current_link={}", root.join("current/theme").display()),
            format!("templates={}", demo_dir().join("templates/*.tpl").display()),
            "values_json={\"background\":\"#1e1e2e\",\"foreground\":\"#cdd6f4\"}".to_owned(),
        ]
        .into_iter()
        .flat_map(|pair| ["--input".to_owned(), pair])
        .collect()
    }

    fn run_execute(
        root: &Path,
        bin: &Path,
        args: &[&str],
        with_inputs: bool,
        program: Option<&Path>,
    ) -> Output {
        let mut command = Command::new(staged_execute());
        command.current_dir(root);
        if let Some((verb, rest)) = args.split_first() {
            command.arg(verb);
            if let Some(prog) = program {
                command.arg(prog);
            }
            command.args(rest);
        }
        if with_inputs {
            command.args(demo_inputs(root));
        }
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        command
            .env("PATH", path)
            .env("DEMO_LOG", root.join("calls.log"));
        command.output().unwrap()
    }

    #[test]
    fn the_flagship_walkthrough_runs_end_to_end_without_network_or_models() {
        let script = demo_dir().join("walkthrough.sh");
        // Keep EXECUTE on Cargo's binary for the `--from-record` flow: a staged
        // unstripped debug `execute-applet` (>64 MiB) causes `repair --from-record`
        // to refuse the `oversize:<bytes>` identity marker. Pass the single-link
        // staged bundle as EXECUTE_CHECKPOINT so `--checkpoint` passes the hardlink
        // trust gate, matching an installed layout.
        let output = Command::new("bash")
            .arg(&script)
            .env("EXECUTE", env!("CARGO_BIN_EXE_execute"))
            .env("EXECUTE_CHECKPOINT", staged_execute())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "walkthrough failed\n{stdout}\n{stderr}"
        );
        assert!(stdout.contains("walkthrough complete"), "{stdout}");
        for step in [
            "== 1. write",
            "== 2. validate",
            "check --json ok",
            "fmt --check ok",
            "explain --json ok",
            "== 3. what-if",
            "== 4. confirm",
            "== 4b. inspect",
            "show-run, checkpoint status (status: failed), and repair --suggest ok",
            "== 5. repair",
            "== 6. resume",
            "resumed cleanly (status: completed)",
            "== 7. verify",
            "2 reload calls",
        ] {
            assert!(stdout.contains(step), "missing {step}\n{stdout}");
        }
    }

    #[test]
    fn the_full_six_stage_lifecycle_records_checkpoint_and_resumes_without_duplicate_work() {
        let root = TempDir::new().unwrap();
        let bin = fake_tools(root.path());
        let manifests = manifests_dir();
        let manifests_str = manifests.to_str().unwrap();
        let program = root.path().join("theme-refresh.program");
        let checkpoint = root.path().join("checkpoint");
        let record = root.path().join("record");
        let checkpoint_str = checkpoint.to_str().unwrap();
        let record_str = record.to_str().unwrap();

        // 1. Write & inspect the realistic .program
        fs::create_dir_all(root.path().join("themes")).unwrap();
        fs::create_dir_all(root.path().join("current")).unwrap();
        let source = fs::read_to_string(demo_dir().join("theme-refresh.program")).unwrap();
        assert!(
            source.starts_with("# execute-policy: allow reads writes process undeclared\n"),
            "missing policy header"
        );
        fs::write(&program, &source).unwrap();

        let inspect = run_execute(
            root.path(),
            &bin,
            &["inspect", "--manifest-dir", manifests_str],
            false,
            Some(&program),
        );
        assert!(
            inspect.status.success(),
            "inspect failed: {}",
            String::from_utf8_lossy(&inspect.stderr)
        );
        let inspect_json: serde_json::Value = serde_json::from_slice(&inspect.stdout).unwrap();
        assert_eq!(inspect_json["inputs"].as_array().unwrap().len(), 5);

        // 2. Validate with check --json, fmt --check, and explain --json (no side effects)
        let check = run_execute(
            root.path(),
            &bin,
            &["check", "--manifest-dir", manifests_str, "--json"],
            true,
            Some(&program),
        );
        assert!(
            check.status.success(),
            "check --json failed: {}",
            String::from_utf8_lossy(&check.stderr)
        );
        let check_json: serde_json::Value = serde_json::from_slice(&check.stdout).unwrap();
        assert_eq!(check_json["ok"], true);
        assert_eq!(check_json["diagnostics"].as_array().unwrap().len(), 0);

        let fmt = Command::new(staged_execute())
            .args(["fmt", "--check"])
            .arg(&program)
            .output()
            .unwrap();
        assert!(
            fmt.status.success(),
            "fmt --check failed: {}",
            String::from_utf8_lossy(&fmt.stderr)
        );

        let explain = run_execute(
            root.path(),
            &bin,
            &["explain", "--manifest-dir", manifests_str, "--json"],
            true,
            Some(&program),
        );
        assert!(
            explain.status.success(),
            "explain --json failed: {}",
            String::from_utf8_lossy(&explain.stderr)
        );
        let explain_json: serde_json::Value = serde_json::from_slice(&explain.stdout).unwrap();
        assert_eq!(explain_json["protocol"], "execute.explain/2");
        assert!(!explain_json["steps"].as_array().unwrap().is_empty());
        assert!(
            !root.path().join("current/theme").exists(),
            "validation must not touch the filesystem"
        );

        // 3. Approve: --what-if yields a fingerprint; a mismatched --confirm is refused
        let what_if = run_execute(
            root.path(),
            &bin,
            &["run", "--manifest-dir", manifests_str, "--what-if"],
            true,
            Some(&program),
        );
        assert!(
            what_if.status.success(),
            "--what-if failed: {}",
            String::from_utf8_lossy(&what_if.stderr)
        );
        let what_if_json: serde_json::Value = serde_json::from_slice(&what_if.stdout).unwrap();
        assert_eq!(what_if_json["protocol"], "execute.what_if/2");
        let fingerprint = what_if_json["fingerprint"].as_str().unwrap();
        assert!(!fingerprint.is_empty());
        assert!(!root.path().join("current/theme").exists());

        let wrong_confirm = run_execute(
            root.path(),
            &bin,
            &[
                "run",
                "--manifest-dir",
                manifests_str,
                "--confirm",
                "0000000000000000000000000000000000000000000000000000000000000000",
            ],
            true,
            Some(&program),
        );
        assert!(!wrong_confirm.status.success());
        assert!(
            !root.path().join("current/theme").exists(),
            "mismatched --confirm must not run"
        );

        // 4. Run with --checkpoint + --record and hit the deterministic reload failure
        let failed = run_execute(
            root.path(),
            &bin,
            &[
                "run",
                "--manifest-dir",
                manifests_str,
                "--confirm",
                fingerprint,
                "--checkpoint",
                checkpoint_str,
                "--record",
                record_str,
            ],
            true,
            Some(&program),
        );
        assert!(!failed.status.success(), "reload must fail initially");
        assert!(
            String::from_utf8_lossy(&failed.stderr).contains("reload failed"),
            "{}",
            String::from_utf8_lossy(&failed.stderr)
        );
        assert!(record.join("run.json").is_file());
        assert!(checkpoint.join("journal.json").is_file());
        assert_eq!(
            fs::read_link(root.path().join("current/theme")).unwrap(),
            root.path().join("themes/dark")
        );

        // 5. Inspect with show-run, checkpoint status, and repair --suggest
        let show_run = run_execute(
            root.path(),
            &bin,
            &["show-run", record_str, "--json"],
            false,
            None,
        );
        assert!(
            show_run.status.success(),
            "show-run failed: {}",
            String::from_utf8_lossy(&show_run.stderr)
        );
        let show_json: serde_json::Value = serde_json::from_slice(&show_run.stdout).unwrap();
        assert_eq!(show_json["ok"], false);
        assert!(show_json["checkpoint"].as_str().is_some());
        assert_eq!(show_json["failed_step"]["line"], 23);
        assert_eq!(show_json["failed_step"]["applets"][0], "hyprctl");
        assert_eq!(show_json["failed_step"]["status"], 1);
        assert_eq!(show_json["failed_step"]["certainty"], "uncertain");

        let status_before = run_execute(
            root.path(),
            &bin,
            &["checkpoint", "status", checkpoint_str, "--json"],
            false,
            None,
        );
        assert!(
            status_before.status.success(),
            "checkpoint status failed: {}",
            String::from_utf8_lossy(&status_before.stderr)
        );
        let status_before_json: serde_json::Value =
            serde_json::from_slice(&status_before.stdout).unwrap();
        assert_eq!(
            status_before_json["protocol"],
            "execute.checkpoint_status/1"
        );
        assert_eq!(status_before_json["journal"]["status"], "failed");
        assert_eq!(status_before_json["journal"]["completed_nodes"], 6);
        assert_eq!(status_before_json["journal"]["in_flight"]["line"], 23);
        assert_eq!(
            status_before_json["journal"]["in_flight"]["retry_safe"],
            false
        );
        assert_eq!(
            status_before_json["resume_action"],
            "requires_retry_uncertain"
        );
        assert_eq!(
            status_before_json["unresolved_uncertain"]
                .as_array()
                .unwrap()
                .len(),
            1
        );

        let suggest = run_execute(
            root.path(),
            &bin,
            &[
                "repair",
                checkpoint_str,
                "--suggest",
                "--format",
                "json",
                "--manifest-dir",
                manifests_str,
            ],
            false,
            None,
        );
        assert!(
            suggest.status.success(),
            "repair --suggest failed: {}",
            String::from_utf8_lossy(&suggest.stderr)
        );
        let suggest_json: serde_json::Value = serde_json::from_slice(&suggest.stdout).unwrap();
        assert_eq!(suggest_json["protocol"], "execute.repair.suggest/1");
        assert_eq!(suggest_json["strategy"], "manual_inspection");
        assert_eq!(suggest_json["redacted_evidence"]["uncertain"], true);
        assert_eq!(suggest_json["redacted_evidence"]["in_flight_line"], 23);
        assert_eq!(suggest_json["redacted_evidence"]["retry_safe"], false);
        assert_eq!(suggest_json["redacted_evidence"]["exit_code"], 1);

        // 6. Repair and resume cleanly without duplicating already-committed work
        let repair = run_execute(
            root.path(),
            &bin,
            &[
                "repair",
                checkpoint_str,
                "--manifest-dir",
                manifests_str,
                "--op",
                "replace-command 23 run \"hyprctl\" with arguments [\"reload\", \"--recover\"]",
            ],
            false,
            None,
        );
        assert!(
            repair.status.success(),
            "repair failed: {}",
            String::from_utf8_lossy(&repair.stderr)
        );
        assert!(
            String::from_utf8_lossy(&repair.stdout).contains("repair 1 applied"),
            "{}",
            String::from_utf8_lossy(&repair.stdout)
        );
        assert!(checkpoint.join("repairs.jsonl").is_file());

        let resumed = run_execute(
            root.path(),
            &bin,
            &[
                "resume",
                "--manifest-dir",
                manifests_str,
                "--checkpoint",
                checkpoint_str,
                "--retry-uncertain",
            ],
            true,
            Some(&program),
        );
        assert!(
            resumed.status.success(),
            "resume failed: {}",
            String::from_utf8_lossy(&resumed.stderr)
        );
        assert!(String::from_utf8_lossy(&resumed.stdout).contains("theme dark active"));

        let status_after = run_execute(
            root.path(),
            &bin,
            &["checkpoint", "status", checkpoint_str, "--json"],
            false,
            None,
        );
        assert!(status_after.status.success());
        let status_after_json: serde_json::Value =
            serde_json::from_slice(&status_after.stdout).unwrap();
        assert_eq!(status_after_json["journal"]["status"], "completed");
        assert_eq!(status_after_json["journal"]["completed_nodes"], 8);
        assert_eq!(
            status_after_json["resume_action"],
            "restores_completed_result"
        );
        assert!(status_after_json["unresolved_uncertain"]
            .as_array()
            .unwrap()
            .is_empty());

        let alacritty = fs::read_to_string(root.path().join("themes/dark/alacritty.toml")).unwrap();
        assert!(alacritty.contains("#1e1e2e"), "{alacritty}");
        let mako = fs::read_to_string(root.path().join("themes/dark/mako.conf")).unwrap();
        assert!(mako.contains("#cdd6f4"), "{mako}");

        let calls = fs::read_to_string(root.path().join("calls.log")).unwrap();
        let lines: Vec<&str> = calls.lines().collect();
        assert_eq!(
            lines,
            vec!["hyprctl reload", "hyprctl reload --recover"],
            "expected exactly two reload calls without duplicating committed work"
        );
    }
}
