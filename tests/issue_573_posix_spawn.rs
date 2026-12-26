//! Regression and fast-path tests for issue #573 (`use folder` avoiding `pre_exec`).
//!
//! Uses per-test `#[cfg(unix)]` attributes rather than a file-level `#![cfg(unix)]` so this
//! test target still compiles cleanly on non-Unix platforms.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[cfg_attr(not(unix), allow(dead_code))]
#[path = "support/private_answers.rs"]
mod private_answers;

#[cfg_attr(not(unix), allow(dead_code))]
fn manifests() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests")
}

#[cfg_attr(not(unix), allow(dead_code))]
fn true_binary() -> &'static str {
    if Path::new("/bin/true").exists() {
        "/bin/true"
    } else {
        "true"
    }
}

#[cfg_attr(not(unix), allow(dead_code))]
fn median(mut samples: Vec<Duration>) -> Duration {
    samples.sort_unstable();
    samples[samples.len() / 2]
}

#[cfg(unix)]
#[test]
fn working_directory_apply_uses_descriptor_path_on_linux_and_enters_target() {
    use flow::working_dir::WorkingDirectory;
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let sub = root.path().join("work/sub");
    fs::create_dir_all(&sub).unwrap();
    let link = root.path().join("link");
    symlink("work/sub", &link).unwrap();
    let expected = fs::canonicalize(&sub).unwrap();

    let opened = WorkingDirectory::open(&link).unwrap();
    let resolved = opened.resolved_path().unwrap();
    assert_eq!(resolved, expected);
    assert!(opened.same_directory_as(&resolved).unwrap());
    let authorized = opened.authorized(resolved);

    let mut command = Command::new("pwd");
    authorized.apply(&mut command);
    #[cfg(target_os = "linux")]
    if Path::new("/proc/self/fd").is_dir() {
        let current_dir = command.get_current_dir().expect(
            "Linux WorkingDirectory::apply must use /proc/self/fd/<fd> instead of pre_exec",
        );
        assert!(
            current_dir.starts_with("/proc/self/fd/"),
            "expected descriptor path, got {}",
            current_dir.display()
        );
    }
    let output = command.output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim_end(),
        expected.display().to_string()
    );

    let plain = WorkingDirectory::plain(&sub);
    let mut plain_command = Command::new("pwd");
    plain.apply(&mut plain_command);
    assert_eq!(plain_command.get_current_dir(), Some(sub.as_path()));
    let plain_output = plain_command.output().unwrap();
    assert!(plain_output.status.success(), "{plain_output:?}");
    assert_eq!(
        String::from_utf8_lossy(&plain_output.stdout).trim_end(),
        expected.display().to_string()
    );
}

#[cfg(unix)]
#[test]
fn working_directory_duplicate_preserves_descriptor_path() {
    use flow::working_dir::WorkingDirectory;

    let root = tempfile::tempdir().unwrap();
    let work = root.path().join("work");
    fs::create_dir(&work).unwrap();
    let expected = fs::canonicalize(&work).unwrap();

    let opened = WorkingDirectory::open(&work).unwrap();
    let duplicate = opened.duplicate().unwrap();
    drop(opened);

    let mut command = Command::new("pwd");
    duplicate.apply(&mut command);
    #[cfg(target_os = "linux")]
    if Path::new("/proc/self/fd").is_dir() {
        let current_dir = command
            .get_current_dir()
            .expect("duplicated handle must keep /proc/self/fd/<fd> fast path on Linux");
        assert!(
            current_dir.starts_with("/proc/self/fd/"),
            "expected descriptor path, got {}",
            current_dir.display()
        );
    }
    let output = command.output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim_end(),
        expected.display().to_string()
    );
}

#[cfg(unix)]
#[test]
fn use_folder_keeps_opened_inode_after_symlink_swap_and_rename() {
    use flow::working_dir::WorkingDirectory;
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let real = root.path().join("inside/real");
    let moved = root.path().join("inside/moved");
    let outside = root.path().join("outside");
    let link = root.path().join("inside/link");
    fs::create_dir_all(&real).unwrap();
    fs::create_dir_all(&outside).unwrap();
    symlink("real", &link).unwrap();

    let real_canonical = fs::canonicalize(&real).unwrap();
    let opened = WorkingDirectory::open(&link).unwrap();
    let resolved = opened.resolved_path().unwrap();
    assert_eq!(resolved, real_canonical);
    let authorized = opened.authorized(resolved);

    // Swap the symlink to point outside the original target.
    fs::remove_file(&link).unwrap();
    symlink(&outside, &link).unwrap();
    assert!(!authorized.same_directory_as(&outside).unwrap());
    assert!(authorized.same_directory_as(&real).unwrap());

    let mut swapped_cmd = Command::new("pwd");
    authorized.apply(&mut swapped_cmd);
    let swapped_out = swapped_cmd.output().unwrap();
    assert!(swapped_out.status.success(), "{swapped_out:?}");
    assert_eq!(
        String::from_utf8_lossy(&swapped_out.stdout).trim_end(),
        real_canonical.display().to_string(),
        "child followed the swapped symlink instead of the opened descriptor"
    );

    // Rename the real directory and place a fresh directory at the original path.
    fs::rename(&real, &moved).unwrap();
    fs::create_dir(&real).unwrap();
    let moved_canonical = fs::canonicalize(&moved).unwrap();

    let mut renamed_cmd = Command::new("pwd");
    authorized.apply(&mut renamed_cmd);
    let renamed_out = renamed_cmd.output().unwrap();
    assert!(renamed_out.status.success(), "{renamed_out:?}");
    assert_eq!(
        String::from_utf8_lossy(&renamed_out.stdout).trim_end(),
        moved_canonical.display().to_string(),
        "child followed the replacement directory instead of the opened descriptor"
    );
}

#[cfg(unix)]
#[test]
fn use_folder_symlink_escape_is_refused_by_capability_policy() {
    use std::os::unix::fs::symlink;

    const SECRET: &str = "ISSUE-573-SECRET-TOKEN";

    let root = tempfile::tempdir().unwrap();
    let inside = root.path().join("inside");
    let outside = root.path().join("outside");
    fs::create_dir_all(&inside).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("secret.txt"), format!("{SECRET}\n")).unwrap();
    symlink("../outside", inside.join("escape")).unwrap();

    let granted = inside.display().to_string();
    let policy_path = root.path().join("policy.json");
    fs::write(
        &policy_path,
        format!(
            r#"{{"version":1,"host":{{"capabilities":["filesystem.read"],"filesystem":{{"read":["{granted}"]}}}},"applets":{{}}}}"#
        ),
    )
    .unwrap();
    private_answers::make_private(&policy_path);

    fs::write(
        root.path().join("main.program"),
        "use folder \"inside/escape\"\nread \"secret.txt\"\n",
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_execute"))
        .args([
            "run",
            "main.program",
            "--capability-policy",
            "policy.json",
            "--manifest-dir",
        ])
        .arg(manifests())
        .current_dir(root.path())
        .output()
        .unwrap();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!output.status.success(), "{combined}");
    assert!(
        combined.contains("capability policy denies host filesystem access"),
        "{combined}"
    );
    assert!(!combined.contains(SECRET), "secret leaked: {combined}");
}

#[cfg(unix)]
#[test]
fn hundred_spawn_loop_inside_folder_scope_matches_outside_latency() {
    use flow::working_dir::WorkingDirectory;

    let root = tempfile::tempdir().unwrap();
    let work = root.path().join("work");
    fs::create_dir(&work).unwrap();
    let plain = WorkingDirectory::plain(&work);
    let opened = WorkingDirectory::open(&work).unwrap();
    let resolved = opened.resolved_path().unwrap();
    let inside_dir = opened.authorized(resolved);
    let bin = true_binary();

    let run_batch = |dir: &WorkingDirectory, count: usize| {
        let start = Instant::now();
        for _ in 0..count {
            let mut command = Command::new(bin);
            command
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            dir.apply(&mut command);
            assert!(command.spawn().unwrap().wait().unwrap().success());
        }
        start.elapsed()
    };

    // Warm up both paths so initial dynamic-loader/page-cache work does not skew samples.
    let _ = run_batch(&plain, 5);
    let _ = run_batch(&inside_dir, 5);

    let mut outside_samples = Vec::with_capacity(5);
    let mut inside_samples = Vec::with_capacity(5);
    for round in 0..5 {
        if round % 2 == 0 {
            outside_samples.push(run_batch(&plain, 100));
            inside_samples.push(run_batch(&inside_dir, 100));
        } else {
            inside_samples.push(run_batch(&inside_dir, 100));
            outside_samples.push(run_batch(&plain, 100));
        }
    }

    let outside_median = median(outside_samples);
    let inside_median = median(inside_samples);
    let ratio = inside_median.as_secs_f64() / outside_median.as_secs_f64().max(1e-9);
    eprintln!(
        "issue #573 100-spawn median: outside={outside_median:?} inside={inside_median:?} ratio={ratio:.3}"
    );
    // Keep the automated CI bound tolerant of shared-runner jitter; the stricter 5%
    // idle-host acceptance target is measured with `tests/lane_v2_linux_perf.rs`.
    assert!(
        ratio <= 1.50,
        "100-spawn loop inside folder scope regressed: outside={outside_median:?} inside={inside_median:?} ratio={ratio:.3}"
    );
}
