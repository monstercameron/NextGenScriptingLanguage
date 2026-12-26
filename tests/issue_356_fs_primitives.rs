use flow::applets::{execute_in_cwd, AppletError};
use flow::manifest::Registry;
use serde_json::{json, Map, Value};
use std::fs;
use std::path::Path;
use tempfile::tempdir;

fn run(operation: &str, args: Value, cwd: &Path) -> Result<Value, AppletError> {
    let map: Map<String, Value> = args.as_object().cloned().unwrap_or_default();
    execute_in_cwd(operation, &map, b"", cwd)
}

#[cfg(unix)]
#[test]
fn free_space_reports_positive_bytes_and_errors_for_missing_path() {
    let dir = tempdir().unwrap();
    let info = run("fs.free_space", json!({ "path": dir.path() }), dir.path()).unwrap();
    let available = info["available_bytes"].as_u64().unwrap();
    let free = info["free_bytes"].as_u64().unwrap();
    let total = info["total_bytes"].as_u64().unwrap();
    assert!(total > 0, "expected positive total_bytes: {info}");
    assert!(free > 0, "expected positive free_bytes: {info}");
    assert!(available > 0, "expected positive available_bytes: {info}");
    assert!(
        available <= total,
        "available_bytes exceeded total_bytes: {info}"
    );
    assert!(free <= total, "free_bytes exceeded total_bytes: {info}");
    assert!(info["path"].is_string(), "expected string path: {info}");

    let err = run(
        "fs.free_space",
        json!({ "path": dir.path().join("does-not-exist-356") }),
        dir.path(),
    )
    .unwrap_err();
    assert_eq!(err.code, "not_found");
}

#[test]
fn remove_handles_single_file_missing_ok_and_refuses_non_recursive_dir() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("single.txt");
    fs::write(&file, b"hello").unwrap();

    let removed = run("fs.remove", json!({ "path": "single.txt" }), dir.path()).unwrap();
    assert_eq!(removed, json!({ "removed": true, "entries_removed": 1 }));
    assert!(!file.exists());

    let missing_err = run("fs.remove", json!({ "path": "single.txt" }), dir.path()).unwrap_err();
    assert_eq!(missing_err.code, "not_found");

    let missing_ok = run(
        "fs.remove",
        json!({ "path": "single.txt", "missing_ok": true }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(
        missing_ok,
        json!({ "removed": false, "entries_removed": 0 })
    );

    let folder = dir.path().join("folder");
    fs::create_dir(&folder).unwrap();
    let dir_err = run("fs.remove", json!({ "path": "folder" }), dir.path()).unwrap_err();
    assert_eq!(dir_err.code, "invalid_request");
    assert!(folder.is_dir());

    let root_err = run(
        "fs.remove",
        json!({ "path": "/", "recursive": true }),
        dir.path(),
    )
    .unwrap_err();
    assert_eq!(root_err.code, "invalid_request");
}

#[cfg(unix)]
#[test]
fn remove_recursive_never_follows_symlinks_and_enforces_within_guard() {
    use std::os::unix::fs::symlink;

    let root = tempdir().unwrap();
    let sandbox = root.path().join("sandbox");
    let outside_dir = root.path().join("outside");
    let target = sandbox.join("target");
    fs::create_dir_all(target.join("nested")).unwrap();
    fs::create_dir_all(&outside_dir).unwrap();
    fs::write(target.join("nested/inside.txt"), b"inside").unwrap();
    let outside_file = outside_dir.join("secret.txt");
    fs::write(&outside_file, b"keep-me").unwrap();
    symlink(&outside_file, target.join("escape-file-link")).unwrap();
    symlink(&outside_dir, target.join("escape-dir-link")).unwrap();

    // Traversal escaping `within` must be refused.
    let escape_err = run(
        "fs.remove",
        json!({
            "path": "../outside/secret.txt",
            "within": &sandbox,
        }),
        &sandbox,
    )
    .unwrap_err();
    assert_eq!(escape_err.code, "invalid_request");
    assert!(outside_file.exists());

    // Direct root refusal even with `within`.
    let root_err = run(
        "fs.remove",
        json!({
            "path": "/",
            "recursive": true,
            "within": &sandbox,
        }),
        &sandbox,
    )
    .unwrap_err();
    assert_eq!(root_err.code, "invalid_request");

    // Top-level symlink inside `within` pointing outside `within` must be refused.
    let top_link = sandbox.join("top-escape");
    symlink(&outside_file, &top_link).unwrap();
    let link_escape_err = run(
        "fs.remove",
        json!({
            "path": "top-escape",
            "within": &sandbox,
        }),
        &sandbox,
    )
    .unwrap_err();
    assert_eq!(link_escape_err.code, "invalid_request");
    assert!(outside_file.exists());

    // Recursive delete removes `target` and its symlink entries without touching `outside_dir`.
    let removed = run(
        "fs.remove",
        json!({
            "path": "target",
            "recursive": true,
            "within": &sandbox,
        }),
        &sandbox,
    )
    .unwrap();
    assert_eq!(removed["removed"], true);
    assert!(removed["entries_removed"].as_u64().unwrap() >= 5);
    assert!(!target.exists());
    assert_eq!(fs::read(&outside_file).unwrap(), b"keep-me");
    assert!(outside_dir.is_dir());
}

#[cfg(unix)]
#[test]
fn chmod_accepts_octal_and_integer_is_idempotent_and_refuses_symlinks() {
    use std::os::unix::fs::{symlink, PermissionsExt};

    let dir = tempdir().unwrap();
    let file = dir.path().join("script.sh");
    fs::write(&file, b"#!/bin/sh\n").unwrap();

    let first = run(
        "fs.chmod",
        json!({ "path": "script.sh", "mode": "0755" }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(first["changed"], true);
    assert_eq!(first["mode"], 0o755);
    assert_eq!(
        fs::metadata(&file).unwrap().permissions().mode() & 0o7777,
        0o755
    );

    let second = run(
        "fs.chmod",
        json!({ "path": "script.sh", "mode": "755" }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(second["changed"], false);
    assert_eq!(second["mode"], 0o755);

    let third = run(
        "fs.chmod",
        json!({ "path": "script.sh", "mode": 0o640 }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(third["changed"], true);
    assert_eq!(third["mode"], 0o640);
    assert_eq!(
        fs::metadata(&file).unwrap().permissions().mode() & 0o7777,
        0o640
    );

    let link = dir.path().join("script-link");
    symlink(&file, &link).unwrap();
    let symlink_err = run(
        "fs.chmod",
        json!({ "path": "script-link", "mode": "0600" }),
        dir.path(),
    )
    .unwrap_err();
    assert_eq!(symlink_err.code, "invalid_request");

    let bad_mode = run(
        "fs.chmod",
        json!({ "path": "script.sh", "mode": "0999" }),
        dir.path(),
    )
    .unwrap_err();
    assert_eq!(bad_mode.code, "invalid_request");
}

#[cfg(unix)]
#[test]
fn chown_current_owner_is_idempotent_and_rejects_invalid_args() {
    use std::os::unix::fs::MetadataExt;

    let dir = tempdir().unwrap();
    let file = dir.path().join("owned.txt");
    fs::write(&file, b"data").unwrap();
    let meta = fs::symlink_metadata(&file).unwrap();
    let uid = meta.uid();
    let gid = meta.gid();

    let noop = run(
        "fs.chown",
        json!({ "path": "owned.txt", "uid": uid, "gid": gid }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(noop, json!({ "changed": false, "uid": uid, "gid": gid }));

    let missing_ids = run("fs.chown", json!({ "path": "owned.txt" }), dir.path()).unwrap_err();
    assert_eq!(missing_ids.code, "invalid_request");

    let bad_uid = run(
        "fs.chown",
        json!({ "path": "owned.txt", "uid": -1 }),
        dir.path(),
    )
    .unwrap_err();
    assert_eq!(bad_uid.code, "invalid_request");
}

#[cfg(target_os = "linux")]
#[test]
fn swap_exchanges_theme_directories_atomically_without_missing_window() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread;

    let dir = tempdir().unwrap();
    let current = dir.path().join("current");
    let staged = dir.path().join("staged");
    fs::create_dir(&current).unwrap();
    fs::create_dir(&staged).unwrap();
    fs::write(current.join("theme.toml"), b"name = \"old\"\n").unwrap();
    fs::write(staged.join("theme.toml"), b"name = \"new\"\n").unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let saw_missing = Arc::new(AtomicBool::new(false));
    let stop_obs = Arc::clone(&stop);
    let saw_missing_obs = Arc::clone(&saw_missing);
    let current_obs = current.clone();
    let observer = thread::spawn(move || {
        while !stop_obs.load(Ordering::Relaxed) {
            if !current_obs.join("theme.toml").exists() {
                saw_missing_obs.store(true, Ordering::SeqCst);
                break;
            }
        }
    });

    let swapped = run(
        "fs.swap",
        json!({ "left": &current, "right": &staged }),
        dir.path(),
    )
    .unwrap();
    stop.store(true, Ordering::SeqCst);
    observer.join().unwrap();

    assert!(
        !saw_missing.load(Ordering::SeqCst),
        "observer saw missing directory during swap"
    );
    assert_eq!(swapped["swapped"], true);
    assert_eq!(swapped["method"], "renameat2");
    assert_eq!(
        fs::read_to_string(current.join("theme.toml")).unwrap(),
        "name = \"new\"\n"
    );
    assert_eq!(
        fs::read_to_string(staged.join("theme.toml")).unwrap(),
        "name = \"old\"\n"
    );

    let same_err = run(
        "fs.swap",
        json!({ "left": &current, "right": &current }),
        dir.path(),
    )
    .unwrap_err();
    assert_eq!(same_err.code, "invalid_request");

    let missing_err = run(
        "fs.swap",
        json!({ "left": &current, "right": dir.path().join("absent") }),
        dir.path(),
    )
    .unwrap_err();
    assert_eq!(missing_err.code, "not_found");
}

#[cfg(unix)]
#[test]
fn touch_and_mkdir_support_parents_mode_idempotency_and_no_create() {
    use std::os::unix::fs::{symlink, PermissionsExt};

    let dir = tempdir().unwrap();

    let made = run(
        "fs.mkdir",
        json!({ "path": "a/b/c", "mode": "0750" }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(made, json!({ "created": true, "path": "a/b/c" }));
    assert_eq!(
        fs::metadata(dir.path().join("a/b/c"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o750
    );

    let again = run("fs.mkdir", json!({ "path": "a/b/c" }), dir.path()).unwrap();
    assert_eq!(again, json!({ "created": false, "path": "a/b/c" }));

    let no_parents = run(
        "fs.mkdir",
        json!({ "path": "missing/child", "parents": false }),
        dir.path(),
    )
    .unwrap_err();
    assert_eq!(no_parents.code, "not_found");

    let skipped = run(
        "fs.touch",
        json!({ "path": "a/b/c/never.txt", "no_create": true }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(
        skipped,
        json!({ "created": false, "path": "a/b/c/never.txt" })
    );
    assert!(!dir.path().join("a/b/c/never.txt").exists());

    let touched = run(
        "fs.touch",
        json!({ "path": "a/b/c/stamp.txt", "mtime_unix_ms": 1_700_000_000_000_i64 }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(
        touched,
        json!({ "created": true, "path": "a/b/c/stamp.txt" })
    );
    let mtime = fs::metadata(dir.path().join("a/b/c/stamp.txt"))
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    assert_eq!(mtime, 1_700_000_000_000);

    let touched_again = run("fs.touch", json!({ "path": "a/b/c/stamp.txt" }), dir.path()).unwrap();
    assert_eq!(
        touched_again,
        json!({ "created": false, "path": "a/b/c/stamp.txt" })
    );

    let link = dir.path().join("a/b/c/stamp-link");
    symlink("stamp.txt", &link).unwrap();
    let link_err = run(
        "fs.touch",
        json!({ "path": "a/b/c/stamp-link", "no_follow": true }),
        dir.path(),
    )
    .unwrap_err();
    assert_eq!(link_err.code, "invalid_request");
}

#[test]
fn issue_356_manifests_validate_via_registry_from_sources() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");
    let names = [
        "core.fs_free_space.json",
        "core.fs_remove.json",
        "core.fs_chmod.json",
        "core.fs_chown.json",
        "core.fs_swap.json",
        "core.fs_touch.json",
        "core.fs_mkdir.json",
    ];
    let sources: Vec<String> = names
        .iter()
        .map(|name| fs::read_to_string(manifest_dir.join(name)).unwrap())
        .collect();
    let registry = Registry::from_sources(&sources).unwrap();
    for expected in [
        "fs.free_space",
        "fs.remove",
        "fs.chmod",
        "fs.chown",
        "fs.swap",
        "fs.touch",
        "fs.mkdir",
    ] {
        assert!(
            registry.resolve(expected).is_ok(),
            "missing manifest {expected} in registry"
        );
    }
}
