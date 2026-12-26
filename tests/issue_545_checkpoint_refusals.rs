//! Issue #545: Checkpoint refusal diagnostics must explain why each construct
//! cannot be checkpointed and name a concrete alternative, while keeping the
//! refusal upfront (no checkpoint created, no side effect executed) and keeping
//! supported alternatives working under `--checkpoint`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn manifests() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests")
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

fn run_checkpointed(dir: &Path, source: &str, checkpoint_name: &str) -> (Output, PathBuf) {
    let program = dir.join("main.program");
    fs::write(&program, source).unwrap();
    let checkpoint = dir.join(checkpoint_name);
    let output = Command::new(staged_execute())
        .current_dir(dir)
        .args([
            "run",
            program.to_str().unwrap(),
            "--manifest-dir",
            manifests().to_str().unwrap(),
            "--checkpoint",
            checkpoint.to_str().unwrap(),
        ])
        .stdin(Stdio::null())
        .output()
        .expect("run execute");
    (output, checkpoint)
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn assert_refused_with_actionable_diagnostic(
    source: &str,
    checkpoint_name: &str,
    required_fragments: &[&str],
) {
    let dir = tempfile::tempdir().unwrap();
    let (output, checkpoint) = run_checkpointed(dir.path(), source, checkpoint_name);
    assert_ne!(
        output.status.code(),
        Some(0),
        "expected refusal for:\n{source}\nstderr: {}",
        stderr(&output)
    );
    let message = stderr(&output);
    for fragment in required_fragments {
        assert!(
            message.contains(fragment),
            "diagnostic missing {fragment:?}\nsource:\n{source}\nactual stderr:\n{message}"
        );
    }
    assert!(
        !checkpoint.exists(),
        "refused program must not create a checkpoint directory"
    );
    assert!(
        !dir.path().join("forbidden.txt").exists(),
        "refused program must not execute side effects before failing"
    );
}

#[test]
fn refused_constructs_report_why_and_alternatives_upfront() {
    assert_refused_with_actionable_diagnostic(
        "on interrupt\n  run text.trim_final_lf with text \"drained\"\nuse value \"forbidden\"\nthen save to \"forbidden.txt\"\n",
        "ckpt-on-interrupt",
        &[
            "not supported with checkpointed runs",
            "drain-on-interrupt state",
            "on exit",
            "--checkpoint",
        ],
    );
    assert_refused_with_actionable_diagnostic(
        "use value \"forbidden\"\nthen save to \"forbidden.txt\"\nuse value \"raw\"\nthen capture bytes as raw\nthen save to \"out.bin\"\n",
        "ckpt-byte-capture",
        &[
            "byte captures are not supported with checkpointed runs",
            "outside the checkpoint journal",
            "then save to",
            "as NAME",
            "--checkpoint",
        ],
    );
    assert_refused_with_actionable_diagnostic(
        "use value \"forbidden\"\nthen save to \"forbidden.txt\"\nwith temporary file as scratch\n  run text.trim_final_lf with text \"x\"\n",
        "ckpt-temp-scope",
        &[
            "not supported under --checkpoint",
            "ephemeral",
            "on exit",
            "--checkpoint",
        ],
    );
    assert_refused_with_actionable_diagnostic(
        "use value \"forbidden\"\nthen save to \"forbidden.txt\"\nhand over to \"true\"\n",
        "ckpt-hand-over",
        &[
            "not supported under --checkpoint",
            "replaces the current process",
            "`run`",
            "--checkpoint",
        ],
    );
    assert_refused_with_actionable_diagnostic(
        "use value \"forbidden\"\nthen save to \"forbidden.txt\"\nlaunch detached \"true\"\n",
        "ckpt-launch-detached",
        &[
            "not supported under --checkpoint",
            "unowned process",
            "background job",
            "--checkpoint",
        ],
    );
    assert_refused_with_actionable_diagnostic(
        "use value \"forbidden\"\nthen save to \"forbidden.txt\"\nif true is true\n  use folder \".\"\n",
        "ckpt-conditional-use-folder",
        &[
            "checkpointed conditionals cannot change directory",
            "executable identity and cwd tracking",
            "use folder",
            "explicit paths",
        ],
    );
    assert_refused_with_actionable_diagnostic(
        "use value \"forbidden\"\nthen save to \"forbidden.txt\"\nif true is true\n  run cd with path \".\"\n",
        "ckpt-conditional-cd",
        &[
            "checkpointed conditionals cannot change directory",
            "executable identity and cwd tracking",
            "`cd`",
            "explicit paths",
        ],
    );
    assert_refused_with_actionable_diagnostic(
        "use value \"forbidden\"\nthen save to \"forbidden.txt\"\nrun \"true\" interactively\n",
        "ckpt-interactive",
        &[
            "checkpointed and resumed programs do not support interactively",
            "live terminal",
            "non-interactively",
            "--checkpoint",
        ],
    );
}

#[test]
fn supported_alternatives_succeed_under_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let nested = dir.path().join("nested");
    fs::create_dir(&nested).unwrap();

    let (exit_ok, _) = run_checkpointed(
        dir.path(),
        "on exit\n  run text.trim_final_lf with text \"cleanup\"\nrun text.trim_final_lf with text \"main\"\n",
        "ckpt-on-exit",
    );
    assert_eq!(exit_ok.status.code(), Some(0), "{}", stderr(&exit_ok));

    let (folder_ok, _) = run_checkpointed(
        dir.path(),
        "use folder \"nested\"\nrun text.trim_final_lf with text \"inside\"\n",
        "ckpt-top-level-folder",
    );
    assert_eq!(folder_ok.status.code(), Some(0), "{}", stderr(&folder_ok));
}
