#![cfg(feature = "tooling")]
//! Issue #362 parity tests for `execute run-parts`:
//! - `--wait-for-lock FILE[:SECONDS]` (presence lock files, OS advisory locks, exit 75)
//! - `--interpreter SUFFIX=ARGV` (mixed `.sh`/`.py`/`.program` directories & validation)
//! - `--scope once|boot|always|instance` (state keying & `--pending`)
//! - `--post-run HOOK` (executable and `.program` hooks, summary env vars, JSON safety)

use std::fs::{self, OpenOptions};
use std::path::Path;
use std::process::{Command, Output};
use std::time::Duration;
use tempfile::TempDir;

fn run_parts(cwd: &Path, arguments: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_execute"));
    cmd.current_dir(cwd).arg("run-parts").args(arguments);
    for (key, value) in envs {
        cmd.env(key, value);
    }
    cmd.output().unwrap()
}

fn save_program(text: &str, output: &str) -> String {
    format!("run \"printf\" with arguments [\"{text}\"]\nthen save to \"{output}\"\n")
}

#[cfg(unix)]
fn make_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut permissions = fs::metadata(path).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions).unwrap();
}

#[test]
fn wait_for_lock_presence_file_acquires_after_removal() {
    let directory = TempDir::new().unwrap();
    let root = directory.path();
    fs::create_dir(root.join("parts")).unwrap();
    fs::write(
        root.join("parts/01-first.program"),
        save_program("ran", "first.txt"),
    )
    .unwrap();
    let lock = root.join("db.lck");
    fs::write(&lock, "12345").unwrap();

    let lock_to_remove = lock.clone();
    let releaser = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(250));
        fs::remove_file(lock_to_remove).unwrap();
    });

    let output = run_parts(
        root,
        &["--wait-for-lock", "db.lck:5", "--json", "parts"],
        &[],
    );
    releaser.join().unwrap();

    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["summary"]["ran"], 1);
    assert!(root.join("first.txt").exists());
}

#[test]
fn wait_for_lock_presence_file_times_out_with_exit_75() {
    let directory = TempDir::new().unwrap();
    let root = directory.path();
    fs::create_dir(root.join("parts")).unwrap();
    fs::write(
        root.join("parts/01-first.program"),
        save_program("ran", "first.txt"),
    )
    .unwrap();
    fs::write(root.join("db.lck"), "locked").unwrap();

    let output = run_parts(
        root,
        &["--wait-for-lock", "db.lck:0", "--json", "parts"],
        &[],
    );
    assert_eq!(output.status.code(), Some(75), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["protocol"], "execute.run-parts/1");
    assert_eq!(report["status"], "locked");
    assert_eq!(report["exit"], 75);
    assert!(
        !root.join("first.txt").exists(),
        "program ran while lock was held"
    );
}

#[test]
fn wait_for_lock_os_lock_acquires_when_released_even_if_file_remains() {
    let directory = TempDir::new().unwrap();
    let root = directory.path();
    fs::create_dir(root.join("parts")).unwrap();
    fs::write(
        root.join("parts/01-first.program"),
        save_program("ran", "first.txt"),
    )
    .unwrap();
    let lock_path = root.join("apt.lock");
    let lock_file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .unwrap();
    lock_file.lock().unwrap();

    let releaser = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(250));
        drop(lock_file);
    });

    let output = run_parts(
        root,
        &["--wait-for-lock", "apt.lock:5", "--json", "parts"],
        &[],
    );
    releaser.join().unwrap();

    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["summary"]["ran"], 1);
    assert!(lock_path.exists(), "lock file should remain on disk");
    assert!(root.join("first.txt").exists());
}

#[test]
fn wait_for_lock_os_lock_times_out_with_exit_75() {
    let directory = TempDir::new().unwrap();
    let root = directory.path();
    fs::create_dir(root.join("parts")).unwrap();
    fs::write(
        root.join("parts/01-first.program"),
        save_program("ran", "first.txt"),
    )
    .unwrap();
    let lock_file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(root.join("apt.lock"))
        .unwrap();
    lock_file.lock().unwrap();

    let output = run_parts(
        root,
        &["--wait-for-lock", "apt.lock:1", "--json", "parts"],
        &[],
    );
    drop(lock_file);

    assert_eq!(output.status.code(), Some(75), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["status"], "locked");
    assert_eq!(report["exit"], 75);
    assert!(!root.join("first.txt").exists());
}

#[test]
fn wait_for_lock_repeatable_default_timeout_and_invalid_specs() {
    let directory = TempDir::new().unwrap();
    let root = directory.path();
    fs::create_dir(root.join("parts")).unwrap();
    fs::write(
        root.join("parts/01-first.program"),
        save_program("ran", "first.txt"),
    )
    .unwrap();

    // Default timeout (30s) succeeds immediately when the lock file is absent.
    let ok = run_parts(root, &["--wait-for-lock", "absent.lck", "parts"], &[]);
    assert!(
        ok.status.success(),
        "{}",
        String::from_utf8_lossy(&ok.stderr)
    );
    assert!(root.join("first.txt").exists());
    fs::remove_file(root.join("first.txt")).unwrap();

    // Repeatable: first is absent, second is present -> exit 75 before running.
    fs::write(root.join("second.lck"), "busy").unwrap();
    let timed_out = run_parts(
        root,
        &[
            "--wait-for-lock",
            "absent.lck:1",
            "--wait-for-lock",
            "second.lck:0",
            "parts",
        ],
        &[],
    );
    assert_eq!(timed_out.status.code(), Some(75), "{timed_out:?}");
    assert!(!root.join("first.txt").exists());

    for bad in [":5", "foo:", "foo:-1", "foo:abc"] {
        let output = run_parts(root, &["--wait-for-lock", bad, "parts"], &[]);
        assert!(
            !output.status.success(),
            "expected error for --wait-for-lock {bad:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn mixed_interpreter_directory_runs_sh_py_and_program_in_order() {
    let directory = TempDir::new().unwrap();
    let root = directory.path();
    let parts = root.join("parts");
    fs::create_dir(&parts).unwrap();

    let order_file = root.join("order.txt");
    let py_wrapper = root.join("py_runner.sh");
    fs::write(
        &py_wrapper,
        format!(
            "#!/bin/sh\nset -eu\nflag=\"$1\"\nscript=\"$2\"\nprintf 'py:%s:%s:%s\\n' \"$flag\" \"$EXECUTE_RUN_PARTS_NAME\" \"$(cat \"$script\")\" >> '{}'\n",
            order_file.display()
        ),
    )
    .unwrap();
    make_executable(&py_wrapper);

    fs::write(
        parts.join("01-first.sh"),
        format!(
            "printf 'sh:%s\\n' \"$EXECUTE_RUN_PARTS_NAME\" >> '{}'\n",
            order_file.display()
        ),
    )
    .unwrap();
    fs::write(
        parts.join("02-second.program"),
        format!(
            "run \"sh\" with arguments [\"-c\", \"printf 'program:02-second.program\\\\n' >> '{}'\"]\n",
            order_file.display()
        ),
    )
    .unwrap();
    fs::write(parts.join("03-third.py"), "hello").unwrap();

    let py_spec = format!(".py={},--mode", py_wrapper.display());
    let first = run_parts(
        root,
        &[
            "--once",
            "state",
            "--json",
            "--interpreter",
            ".sh=/bin/sh,-eu",
            "--interpreter",
            &py_spec,
            "parts",
        ],
        &[],
    );
    assert!(
        first.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&first.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&first.stdout).unwrap();
    assert_eq!(report["summary"]["ran"], 3);
    assert_eq!(report["results"][0]["name"], "01-first.sh");
    assert_eq!(report["results"][0]["foreign"], true);
    assert_eq!(report["results"][1]["name"], "02-second.program");
    assert_eq!(report["results"][1]["foreign"], false);
    assert_eq!(report["results"][2]["name"], "03-third.py");
    assert_eq!(report["results"][2]["foreign"], true);
    assert_eq!(
        fs::read_to_string(&order_file).unwrap(),
        "sh:01-first.sh\nprogram:02-second.program\npy:--mode:03-third.py:hello\n"
    );

    // Second invocation skips all three.
    let second = run_parts(
        root,
        &[
            "--once",
            "state",
            "--json",
            "--interpreter",
            ".sh=/bin/sh,-eu",
            "--interpreter",
            &py_spec,
            "parts",
        ],
        &[],
    );
    assert!(second.status.success());
    let report: serde_json::Value = serde_json::from_slice(&second.stdout).unwrap();
    assert_eq!(report["summary"]["skipped"], 3);
    assert_eq!(report["summary"]["ran"], 0);

    // --pending reports none pending (exit 1).
    let none_pending = run_parts(
        root,
        &[
            "--once",
            "state",
            "--pending",
            "--interpreter",
            ".sh=/bin/sh,-eu",
            "--interpreter",
            &py_spec,
            "parts",
        ],
        &[],
    );
    assert_eq!(none_pending.status.code(), Some(1));

    // A failing foreign script stops the run and remains pending.
    fs::write(parts.join("04-fail.sh"), "exit 1\n").unwrap();
    fs::write(
        parts.join("05-after.program"),
        save_program("after", "after.txt"),
    )
    .unwrap();
    let failed = run_parts(
        root,
        &[
            "--once",
            "state",
            "--json",
            "--interpreter",
            ".sh=/bin/sh,-eu",
            "--interpreter",
            &py_spec,
            "parts",
        ],
        &[],
    );
    assert_eq!(failed.status.code(), Some(1));
    assert!(!root.join("after.txt").exists());

    let pending = run_parts(
        root,
        &[
            "--once",
            "state",
            "--pending",
            "--json",
            "--interpreter",
            ".sh=/bin/sh,-eu",
            "--interpreter",
            &py_spec,
            "parts",
        ],
        &[],
    );
    assert_eq!(pending.status.code(), Some(0));
    let pending_report: serde_json::Value = serde_json::from_slice(&pending.stdout).unwrap();
    assert_eq!(
        pending_report["pending"],
        serde_json::json!(["04-fail.sh", "05-after.program"])
    );
}

#[test]
fn interpreter_rejects_empty_traversal_duplicate_and_program_override() {
    let directory = TempDir::new().unwrap();
    let root = directory.path();
    fs::create_dir(root.join("parts")).unwrap();

    for bad in [
        "=/bin/sh",
        "../sh=/bin/sh",
        "dir/sh=/bin/sh",
        r"dir\sh=/bin/sh",
        "..=/bin/sh",
        ".=/bin/sh",
        ".program=/bin/sh",
        ".sh=",
        ".sh=/bin/sh,",
    ] {
        let output = run_parts(root, &["--interpreter", bad, "parts"], &[]);
        assert!(
            !output.status.success(),
            "expected error for --interpreter {bad:?}"
        );
    }

    let duplicate = run_parts(
        root,
        &[
            "--interpreter",
            ".sh=/bin/sh",
            "--interpreter",
            ".sh=/bin/bash",
            "parts",
        ],
        &[],
    );
    assert!(!duplicate.status.success());
}

#[test]
fn scope_once_persists_with_bare_name_key() {
    let directory = TempDir::new().unwrap();
    let root = directory.path();
    fs::create_dir(root.join("parts")).unwrap();
    fs::write(
        root.join("parts/01-first.program"),
        save_program("once", "out.txt"),
    )
    .unwrap();

    let first = run_parts(
        root,
        &["--once", "state", "--scope", "once", "--json", "parts"],
        &[],
    );
    assert!(first.status.success());
    let report: serde_json::Value = serde_json::from_slice(&first.stdout).unwrap();
    assert_eq!(report["scope"], "once");
    assert_eq!(report["summary"]["ran"], 1);

    let second = run_parts(
        root,
        &["--once", "state", "--scope", "once", "--json", "parts"],
        &[],
    );
    assert!(second.status.success());
    let report: serde_json::Value = serde_json::from_slice(&second.stdout).unwrap();
    assert_eq!(report["summary"]["skipped"], 1);

    let state: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(root.join("state/state.json")).unwrap()).unwrap();
    assert!(state.get("01-first.program").is_some(), "{state}");
}

#[test]
fn scope_always_runs_every_time_even_with_once_state() {
    let directory = TempDir::new().unwrap();
    let root = directory.path();
    fs::create_dir(root.join("parts")).unwrap();
    fs::write(
        root.join("parts/01-first.program"),
        save_program("always", "out.txt"),
    )
    .unwrap();

    for _ in 0..2 {
        let output = run_parts(
            root,
            &["--once", "state", "--scope", "always", "--json", "parts"],
            &[],
        );
        assert!(output.status.success());
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["scope"], "always");
        assert_eq!(report["summary"]["ran"], 1);
    }
    assert!(!root.join("state/state.json").exists());

    // --pending with --scope always works without --once and lists every entry.
    let pending = run_parts(
        root,
        &["--scope", "always", "--pending", "--json", "parts"],
        &[],
    );
    assert_eq!(pending.status.code(), Some(0));
    let report: serde_json::Value = serde_json::from_slice(&pending.stdout).unwrap();
    assert_eq!(report["scope"], "always");
    assert_eq!(report["pending"], serde_json::json!(["01-first.program"]));
}

#[test]
fn scope_boot_keys_state_by_boot_token() {
    let directory = TempDir::new().unwrap();
    let root = directory.path();
    fs::create_dir(root.join("parts")).unwrap();
    fs::write(
        root.join("parts/01-first.program"),
        save_program("boot", "out.txt"),
    )
    .unwrap();

    let boot_a = [("EXECUTE_BOOT_ID", "boot-alpha")];
    let boot_b = [("EXECUTE_BOOT_ID", "boot-beta")];

    let first = run_parts(
        root,
        &["--once", "state", "--scope", "boot", "--json", "parts"],
        &boot_a,
    );
    assert!(first.status.success());
    let report: serde_json::Value = serde_json::from_slice(&first.stdout).unwrap();
    assert_eq!(report["scope"], "boot");
    assert_eq!(report["summary"]["ran"], 1);

    let second = run_parts(
        root,
        &["--once", "state", "--scope", "boot", "--json", "parts"],
        &boot_a,
    );
    assert!(second.status.success());
    let report: serde_json::Value = serde_json::from_slice(&second.stdout).unwrap();
    assert_eq!(report["summary"]["skipped"], 1);

    let pending_a = run_parts(
        root,
        &["--once", "state", "--scope", "boot", "--pending", "parts"],
        &boot_a,
    );
    assert_eq!(pending_a.status.code(), Some(1));

    let pending_b = run_parts(
        root,
        &["--once", "state", "--scope", "boot", "--pending", "parts"],
        &boot_b,
    );
    assert_eq!(pending_b.status.code(), Some(0));

    let third = run_parts(
        root,
        &["--once", "state", "--scope", "boot", "--json", "parts"],
        &boot_b,
    );
    assert!(third.status.success());
    let report: serde_json::Value = serde_json::from_slice(&third.stdout).unwrap();
    assert_eq!(report["summary"]["ran"], 1);

    let state: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(root.join("state/state.json")).unwrap()).unwrap();
    assert!(state.get("boot:boot-alpha:01-first.program").is_some());
    assert!(state.get("boot:boot-beta:01-first.program").is_some());
}

#[test]
fn scope_instance_keys_state_by_instance_token() {
    let directory = TempDir::new().unwrap();
    let root = directory.path();
    fs::create_dir(root.join("parts")).unwrap();
    fs::write(
        root.join("parts/01-first.program"),
        save_program("instance", "out.txt"),
    )
    .unwrap();

    let inst_a = [("EXECUTE_INSTANCE_ID", "i-aaa")];
    let inst_b = [("EXECUTE_INSTANCE_ID", "i-bbb")];

    let first = run_parts(
        root,
        &["--once", "state", "--scope", "instance", "--json", "parts"],
        &inst_a,
    );
    assert!(first.status.success());
    let report: serde_json::Value = serde_json::from_slice(&first.stdout).unwrap();
    assert_eq!(report["scope"], "instance");
    assert_eq!(report["summary"]["ran"], 1);

    let second = run_parts(
        root,
        &["--once", "state", "--scope", "instance", "--json", "parts"],
        &inst_a,
    );
    assert!(second.status.success());
    let report: serde_json::Value = serde_json::from_slice(&second.stdout).unwrap();
    assert_eq!(report["summary"]["skipped"], 1);

    let third = run_parts(
        root,
        &["--once", "state", "--scope", "instance", "--json", "parts"],
        &inst_b,
    );
    assert!(third.status.success());
    let report: serde_json::Value = serde_json::from_slice(&third.stdout).unwrap();
    assert_eq!(report["summary"]["ran"], 1);

    let state: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(root.join("state/state.json")).unwrap()).unwrap();
    assert!(state.get("instance:i-aaa:01-first.program").is_some());
    assert!(state.get("instance:i-bbb:01-first.program").is_some());
}

#[test]
fn scope_requires_once_except_always() {
    let directory = TempDir::new().unwrap();
    let root = directory.path();
    fs::create_dir(root.join("parts")).unwrap();

    for scope in ["once", "boot", "instance"] {
        let output = run_parts(
            root,
            &["--scope", scope, "parts"],
            &[
                ("EXECUTE_BOOT_ID", "boot-1"),
                ("EXECUTE_INSTANCE_ID", "i-1"),
            ],
        );
        assert!(
            !output.status.success(),
            "expected --scope {scope} without --once to fail"
        );
    }
}

#[cfg(unix)]
#[test]
fn post_run_hook_receives_summary_env_on_success_and_failure() {
    let directory = TempDir::new().unwrap();
    let root = directory.path();
    let parts = root.join("parts");
    fs::create_dir(&parts).unwrap();
    fs::write(parts.join("01-ok.program"), save_program("ok", "ok.txt")).unwrap();

    let hook_log = root.join("hook.log");
    let hook = root.join("hook.sh");
    fs::write(
        &hook,
        format!(
            "#!/bin/sh\nset -eu\necho hook-stdout-should-go-to-stderr\nprintf 'status=%s\\nexit=%s\\nscope=%s\\ntotal=%s\\nran=%s\\nskipped=%s\\nchanged=%s\\nfailed=%s\\nnot_run=%s\\nfirst_failed=%s\\nsummary_json=%s\\n' \"$EXECUTE_RUN_PARTS_STATUS\" \"$EXECUTE_RUN_PARTS_EXIT\" \"$EXECUTE_RUN_PARTS_SCOPE\" \"$EXECUTE_RUN_PARTS_TOTAL\" \"$EXECUTE_RUN_PARTS_RAN\" \"$EXECUTE_RUN_PARTS_SKIPPED\" \"$EXECUTE_RUN_PARTS_CHANGED\" \"$EXECUTE_RUN_PARTS_FAILED\" \"$EXECUTE_RUN_PARTS_NOT_RUN\" \"$EXECUTE_RUN_PARTS_FIRST_FAILED\" \"$EXECUTE_RUN_PARTS_SUMMARY_JSON\" > '{}'\n",
            hook_log.display()
        ),
    )
    .unwrap();
    make_executable(&hook);

    let ok_output = run_parts(
        root,
        &[
            "--once",
            "state",
            "--json",
            "--post-run",
            hook.to_str().unwrap(),
            "parts",
        ],
        &[],
    );
    assert!(
        ok_output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&ok_output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&ok_output.stdout).unwrap();
    assert_eq!(report["summary"]["ran"], 1);
    let log = fs::read_to_string(&hook_log).unwrap();
    assert!(log.contains("status=ok\n"), "{log}");
    assert!(log.contains("exit=0\n"), "{log}");
    assert!(log.contains("scope=once\n"), "{log}");
    assert!(log.contains("total=1\n"), "{log}");
    assert!(log.contains("ran=1\n"), "{log}");
    assert!(log.contains("failed=0\n"), "{log}");
    assert!(log.contains("first_failed=\n"), "{log}");

    // Now add a failing part and a skipped-due-to-stop part.
    fs::write(
        parts.join("02-fail.program"),
        "run \"no-such-tool-for-post-run-test\"\n",
    )
    .unwrap();
    fs::write(
        parts.join("03-last.program"),
        save_program("last", "last.txt"),
    )
    .unwrap();

    let fail_output = run_parts(
        root,
        &[
            "--once",
            "state",
            "--json",
            "--post-run",
            hook.to_str().unwrap(),
            "parts",
        ],
        &[],
    );
    assert_eq!(fail_output.status.code(), Some(1));
    let report: serde_json::Value = serde_json::from_slice(&fail_output.stdout).unwrap();
    assert_eq!(report["summary"]["skipped"], 1);
    assert_eq!(report["summary"]["failed"], 1);
    assert_eq!(report["summary"]["not_run"], 1);
    let log = fs::read_to_string(&hook_log).unwrap();
    assert!(log.contains("status=failed\n"), "{log}");
    assert!(log.contains("exit=1\n"), "{log}");
    assert!(log.contains("skipped=1\n"), "{log}");
    assert!(log.contains("failed=1\n"), "{log}");
    assert!(log.contains("not_run=1\n"), "{log}");
    assert!(log.contains("first_failed=02-fail.program\n"), "{log}");
    assert!(log.contains("summary_json={"), "{log}");
}

#[cfg(unix)]
#[test]
fn post_run_hook_failure_fails_run_and_lock_timeout_skips_hook() {
    let directory = TempDir::new().unwrap();
    let root = directory.path();
    fs::create_dir(root.join("parts")).unwrap();
    fs::write(
        root.join("parts/01-ok.program"),
        save_program("ok", "ok.txt"),
    )
    .unwrap();

    let hook_log = root.join("hook.log");
    let failing_hook = root.join("fail_hook.sh");
    fs::write(
        &failing_hook,
        format!("#!/bin/sh\nprintf ran > '{}'\nexit 1\n", hook_log.display()),
    )
    .unwrap();
    make_executable(&failing_hook);

    // On lock timeout (exit 75), the post-run hook must not run.
    fs::write(root.join("db.lck"), "busy").unwrap();
    let locked = run_parts(
        root,
        &[
            "--wait-for-lock",
            "db.lck:0",
            "--post-run",
            failing_hook.to_str().unwrap(),
            "parts",
        ],
        &[],
    );
    assert_eq!(locked.status.code(), Some(75));
    assert!(!hook_log.exists());

    // After removing the lock, the failing hook causes exit 1 while stdout stays valid JSON.
    fs::remove_file(root.join("db.lck")).unwrap();
    let output = run_parts(
        root,
        &[
            "--json",
            "--post-run",
            failing_hook.to_str().unwrap(),
            "parts",
        ],
        &[],
    );
    assert_eq!(output.status.code(), Some(1));
    assert!(hook_log.exists());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["summary"]["ran"], 1);
}

#[test]
fn post_run_program_hook_runs_execute_program() {
    let directory = TempDir::new().unwrap();
    let root = directory.path();
    fs::create_dir(root.join("parts")).unwrap();
    fs::write(
        root.join("parts/01-ok.program"),
        save_program("ok", "ok.txt"),
    )
    .unwrap();
    fs::write(
        root.join("hook.program"),
        save_program("hook-ran", "program-hook.txt"),
    )
    .unwrap();

    let output = run_parts(root, &["--post-run", "hook.program", "parts"], &[]);
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fs::read_to_string(root.join("program-hook.txt")).unwrap(),
        "hook-ran"
    );
}
