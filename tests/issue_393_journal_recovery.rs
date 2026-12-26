//! Integration tests for issue #393: write-journal recording across
//! Execute-managed filesystem writes (`fs.ensure_file`, `fs.ensure_line`,
//! `conf.*`, `fs.ensure_symlink`, `fs.ensure_dir`, `fs.transaction`) and
//! reverse-order, conflict-safe, crash-resumable rollback via
//! `fs.transaction.recover`.

use flow::applets::{execute_in_cwd, AppletError};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::Path;

fn json_map(value: Value) -> Map<String, Value> {
    value.as_object().cloned().expect("JSON object args")
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut text = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(text, "{byte:02x}");
    }
    text
}

fn run(operation: &str, cwd: &Path, args: Value) -> Result<Value, AppletError> {
    execute_in_cwd(operation, &json_map(args), &[], cwd)
}

fn read_writes_journal(journal_dir: &Path) -> Value {
    let raw = fs::read(journal_dir.join("writes.json")).expect("read writes.json");
    serde_json::from_slice(&raw).expect("valid writes.json envelope")
}

fn rewrite_raw_journal_data(journal_dir: &Path, transform: impl FnOnce(&str) -> String) {
    let path = journal_dir.join("writes.json");
    let raw = fs::read_to_string(&path).expect("read writes.json");
    let marker = "\"data\":";
    let start = raw.find(marker).expect("data field") + marker.len();
    let end = raw.rfind('}').expect("envelope closing brace");
    let old_data = &raw[start..end];
    let new_data = transform(old_data);
    let checksum = sha256_hex(new_data.as_bytes());
    let updated = format!("{{\"checksum\":\"{checksum}\",\"data\":{new_data}}}");
    fs::write(&path, updated).expect("write rewritten writes.json");
}

#[test]
fn multi_step_journal_recording_and_reverse_order_rollback() {
    let temp = tempfile::tempdir().expect("tempdir");
    let cwd = temp.path();
    let journal = cwd.join("write-journal");
    let dir = cwd.join("etc/app");
    let config = dir.join("app.conf");
    let line_file = cwd.join("lines.txt");
    let double_edit = cwd.join("double.txt");

    fs::write(&line_file, "alpha=1\n").expect("seed line file");
    fs::write(&double_edit, "v0").expect("seed double edit file");

    // Step 0: create directory hierarchy.
    let res = run(
        "fs.ensure_dir",
        cwd,
        json!({ "path": dir, "journal_path": journal }),
    )
    .expect("ensure_dir");
    assert_eq!(res["changed"], true);

    // Step 1: create config file inside new directory.
    let res = run(
        "fs.ensure_file",
        cwd,
        json!({ "path": config, "content": "mode=init\n", "journal_path": journal }),
    )
    .expect("ensure_file");
    assert_eq!(res["changed"], true);

    // Step 2: append line via fs.ensure_line.
    let res = run(
        "fs.ensure_line",
        cwd,
        json!({ "path": line_file, "line": "beta=2", "journal_path": journal }),
    )
    .expect("ensure_line");
    assert_eq!(res["changed"], true);

    // Step 3: update key via conf.set.
    let res = run(
        "conf.set",
        cwd,
        json!({
            "path": config,
            "key": "mode",
            "value": "active",
            "journal_path": journal
        }),
    )
    .expect("conf.set");
    assert_eq!(res["changed"], true);

    // Step 4: add managed block via conf.ensure_block.
    let res = run(
        "conf.ensure_block",
        cwd,
        json!({
            "path": config,
            "id": "theme",
            "content": "accent=blue",
            "journal_path": journal
        }),
    )
    .expect("conf.ensure_block");
    assert_eq!(res["changed"], true);

    // Step 5 & 6: two sequential writes to the same file (v0 -> v1 -> v2).
    run(
        "fs.ensure_file",
        cwd,
        json!({ "path": double_edit, "content": "v1", "journal_path": journal }),
    )
    .expect("double edit v1");
    run(
        "fs.ensure_file",
        cwd,
        json!({ "path": double_edit, "content": "v2", "journal_path": journal }),
    )
    .expect("double edit v2");

    // Simulate a crash mid-run: mark the final entry uncommitted on disk.
    rewrite_raw_journal_data(&journal, |data| {
        let pos = data
            .rfind("\"committed\":true")
            .expect("last committed entry");
        let mut out = String::with_capacity(data.len() + 1);
        out.push_str(&data[..pos]);
        out.push_str("\"committed\":false");
        out.push_str(&data[pos + "\"committed\":true".len()..]);
        out
    });

    // Roll back the entire journal in reverse order.
    let report = run(
        "fs.transaction.recover",
        cwd,
        json!({ "journal": journal, "decision": "rollback" }),
    )
    .expect("rollback");
    assert_eq!(report["status"], "rolled_back");
    assert_eq!(report["conflict_count"], 0);
    assert_eq!(report["rolled_back_count"], 7);

    // Verify strict reverse-order entry processing (6, 5, 4, 3, 2, 1, 0).
    let indices: Vec<u64> = report["entries"]
        .as_array()
        .expect("entries array")
        .iter()
        .map(|entry| entry["index"].as_u64().expect("entry index"))
        .collect();
    assert_eq!(indices, vec![6, 5, 4, 3, 2, 1, 0]);

    // All targets are back to their original state.
    assert_eq!(
        fs::read_to_string(&double_edit).expect("read double_edit"),
        "v0"
    );
    assert_eq!(
        fs::read_to_string(&line_file).expect("read line_file"),
        "alpha=1\n"
    );
    assert!(!config.exists(), "created config file must be removed");
    assert!(!dir.exists(), "created leaf dir must be removed");
    assert!(
        !cwd.join("etc").exists(),
        "created parent dir must be removed"
    );
}

#[test]
fn conflict_detection_refuses_to_clobber_external_edits_unless_forced() {
    let temp = tempfile::tempdir().expect("tempdir");
    let cwd = temp.path();
    let journal = cwd.join("write-journal");
    let first = cwd.join("first.conf");
    let second = cwd.join("second.conf");
    fs::write(&first, "orig-first").expect("seed first");
    fs::write(&second, "orig-second").expect("seed second");

    run(
        "fs.ensure_file",
        cwd,
        json!({ "path": first, "content": "new-first", "journal_path": journal }),
    )
    .expect("update first");
    run(
        "fs.ensure_file",
        cwd,
        json!({ "path": second, "content": "new-second", "journal_path": journal }),
    )
    .expect("update second");

    // External concurrent edit on `first`.
    fs::write(&first, "external-user-edit").expect("external edit");

    // Non-forced rollback restores `second` and reports `first` as a conflict.
    let partial = run(
        "fs.transaction.recover",
        cwd,
        json!({ "journal": journal, "decision": "rollback" }),
    )
    .expect("partial rollback report");
    assert_eq!(partial["status"], "partial");
    assert_eq!(partial["conflict_count"], 1);
    assert_eq!(partial["rolled_back_count"], 1);
    assert_eq!(partial["entries"][0]["status"], "rolled_back");
    assert_eq!(partial["entries"][1]["status"], "conflict");
    assert!(partial["entries"][1]["error"].is_string());

    assert_eq!(fs::read_to_string(&first).unwrap(), "external-user-edit");
    assert_eq!(fs::read_to_string(&second).unwrap(), "orig-second");

    // Forward writes and forward completion are refused while rollback is pending.
    let write_err = run(
        "fs.ensure_file",
        cwd,
        json!({
            "path": cwd.join("third.conf"),
            "content": "blocked",
            "journal_path": journal
        }),
    )
    .expect_err("forward write must be refused during pending rollback");
    assert_eq!(write_err.code, "rollback_pending");

    let complete_err = run(
        "fs.transaction.recover",
        cwd,
        json!({ "journal": journal, "decision": "complete" }),
    )
    .expect_err("forward completion must be refused during pending rollback");
    assert_eq!(complete_err.code, "rollback_pending");

    // Forced rollback skips already-rolled-back `second` and restores `first`.
    let forced = run(
        "fs.transaction.recover",
        cwd,
        json!({ "journal": journal, "decision": "rollback", "force": true }),
    )
    .expect("forced rollback");
    assert_eq!(forced["status"], "rolled_back");
    assert_eq!(forced["force"], true);
    assert_eq!(forced["skipped_count"], 1);
    assert_eq!(forced["rolled_back_count"], 1);
    assert_eq!(forced["conflict_count"], 0);
    assert_eq!(fs::read_to_string(&first).unwrap(), "orig-first");
    assert_eq!(fs::read_to_string(&second).unwrap(), "orig-second");
}

#[test]
fn rollback_is_crash_resumable_and_idempotent_across_repeated_recovery() {
    let temp = tempfile::tempdir().expect("tempdir");
    let cwd = temp.path();
    let journal = cwd.join("write-journal");
    let first = cwd.join("first.conf");
    let second = cwd.join("second.conf");
    fs::write(&first, "old-1").expect("seed first");
    fs::write(&second, "old-2").expect("seed second");

    run(
        "fs.ensure_file",
        cwd,
        json!({ "path": first, "content": "new-1", "journal_path": journal }),
    )
    .expect("write first");
    run(
        "fs.ensure_file",
        cwd,
        json!({ "path": second, "content": "new-2", "journal_path": journal }),
    )
    .expect("write second");

    // Simulate a crash during rollback of entry 1: pre-image is already back on
    // disk, `rollback_in_progress` is true, and entry 1 is stuck in `rolling_back`.
    fs::write(&second, "old-2").expect("simulate restored second before crash");
    rewrite_raw_journal_data(&journal, |data| {
        let with_in_progress = data.replace(
            "\"rollback_in_progress\":false",
            "\"rollback_in_progress\":true",
        );
        let pos = with_in_progress
            .rfind("\"rollback_state\":\"pending\"")
            .expect("second entry pending");
        let mut out = String::with_capacity(with_in_progress.len() + 6);
        out.push_str(&with_in_progress[..pos]);
        out.push_str("\"rollback_state\":\"rolling_back\"");
        out.push_str(&with_in_progress[pos + "\"rollback_state\":\"pending\"".len()..]);
        out
    });

    // Resume rollback: finalizes entry 1 (already holding old-2) and rolls back entry 0.
    let pass1 = run(
        "fs.transaction.recover",
        cwd,
        json!({ "journal": journal, "decision": "rollback" }),
    )
    .expect("resumed rollback");
    assert_eq!(pass1["status"], "rolled_back");
    assert_eq!(pass1["rolled_back_count"], 2);
    assert_eq!(fs::read_to_string(&first).unwrap(), "old-1");
    assert_eq!(fs::read_to_string(&second).unwrap(), "old-2");

    let persisted = read_writes_journal(&journal);
    assert_eq!(persisted["data"]["rollback_in_progress"], false);
    assert_eq!(persisted["data"]["rolled_back"], true);
    assert_eq!(
        persisted["data"]["entries"][0]["rollback_state"],
        "rolled_back"
    );
    assert_eq!(
        persisted["data"]["entries"][1]["rollback_state"],
        "rolled_back"
    );

    // Edit `first` after rollback finished; a second recovery pass must NOT
    // repeat the already-completed restore.
    fs::write(&first, "post-rollback-user-edit").expect("edit after rollback");
    let pass2 = run(
        "fs.transaction.recover",
        cwd,
        json!({ "journal": journal, "decision": "rollback" }),
    )
    .expect("second rollback pass");
    assert_eq!(pass2["status"], "rolled_back");
    assert_eq!(pass2["skipped_count"], 2);
    assert_eq!(pass2["rolled_back_count"], 0);
    assert_eq!(
        fs::read_to_string(&first).unwrap(),
        "post-rollback-user-edit"
    );
}

#[cfg(unix)]
#[test]
fn symlink_creation_replacement_and_conflict_rollback() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().expect("tempdir");
    let cwd = temp.path();
    let journal = cwd.join("write-journal");
    let existing_link = cwd.join("current-theme");
    let created_link = cwd.join("new-link");

    // Pre-existing dangling symlink should still be restored verbatim.
    symlink("/themes/old-missing", &existing_link).expect("seed existing symlink");

    run(
        "fs.ensure_symlink",
        cwd,
        json!({
            "path": existing_link,
            "target": "/themes/new-theme",
            "journal_path": journal
        }),
    )
    .expect("replace symlink");
    run(
        "fs.ensure_symlink",
        cwd,
        json!({
            "path": created_link,
            "target": "/themes/extra",
            "journal_path": journal
        }),
    )
    .expect("create symlink");

    assert_eq!(
        fs::read_link(&existing_link).unwrap(),
        Path::new("/themes/new-theme")
    );
    assert_eq!(
        fs::read_link(&created_link).unwrap(),
        Path::new("/themes/extra")
    );

    let report = run(
        "fs.transaction.recover",
        cwd,
        json!({ "journal": journal, "decision": "rollback" }),
    )
    .expect("rollback symlinks");
    assert_eq!(report["status"], "rolled_back");
    assert_eq!(
        fs::read_link(&existing_link).unwrap(),
        Path::new("/themes/old-missing")
    );
    assert!(
        fs::symlink_metadata(&created_link).is_err(),
        "newly created symlink must be removed on rollback"
    );

    // Conflict detection when a symlink target was changed externally.
    let conflict_journal = cwd.join("conflict-link-journal");
    run(
        "fs.ensure_symlink",
        cwd,
        json!({
            "path": existing_link,
            "target": "/themes/managed",
            "journal_path": conflict_journal
        }),
    )
    .expect("repoint symlink");
    fs::remove_file(&existing_link).expect("remove link");
    symlink("/themes/external-override", &existing_link).expect("external repoint");

    let partial = run(
        "fs.transaction.recover",
        cwd,
        json!({ "journal": conflict_journal, "decision": "rollback" }),
    )
    .expect("conflict symlink rollback");
    assert_eq!(partial["status"], "partial");
    assert_eq!(partial["conflict_count"], 1);
    assert_eq!(
        fs::read_link(&existing_link).unwrap(),
        Path::new("/themes/external-override")
    );

    let forced = run(
        "fs.transaction.recover",
        cwd,
        json!({
            "journal": conflict_journal,
            "decision": "rollback",
            "force": true
        }),
    )
    .expect("forced symlink rollback");
    assert_eq!(forced["status"], "rolled_back");
    assert_eq!(
        fs::read_link(&existing_link).unwrap(),
        Path::new("/themes/old-missing")
    );
}

#[cfg(unix)]
#[test]
fn directory_rollback_removes_only_empty_dirs_and_restores_mode() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().expect("tempdir");
    let cwd = temp.path();
    let journal = cwd.join("dir-journal");
    let existing_dir = cwd.join("existing");
    let nested_dir = cwd.join("new-root/child");

    fs::create_dir(&existing_dir).expect("seed existing dir");
    fs::set_permissions(&existing_dir, fs::Permissions::from_mode(0o755)).expect("set 0755");

    run(
        "fs.ensure_dir",
        cwd,
        json!({ "path": existing_dir, "mode": "0700", "journal_path": journal }),
    )
    .expect("chmod existing dir");
    run(
        "fs.ensure_dir",
        cwd,
        json!({ "path": nested_dir, "journal_path": journal }),
    )
    .expect("create nested dir");

    assert_eq!(
        fs::metadata(&existing_dir).unwrap().permissions().mode() & 0o7777,
        0o700
    );
    // Drop an untracked file inside `nested_dir`; rollback must NOT delete it.
    let kept_file = nested_dir.join("user-note.txt");
    fs::write(&kept_file, "do not delete").expect("write user file");

    let report = run(
        "fs.transaction.recover",
        cwd,
        json!({ "journal": journal, "decision": "rollback" }),
    )
    .expect("rollback dirs");
    assert_eq!(report["status"], "partial");
    assert_eq!(report["conflict_count"], 1);
    assert_eq!(report["entries"][0]["kind"], "dir");
    assert_eq!(report["entries"][0]["status"], "conflict");
    assert_eq!(report["entries"][1]["kind"], "dir");
    assert_eq!(report["entries"][1]["status"], "rolled_back");

    assert_eq!(fs::read_to_string(&kept_file).unwrap(), "do not delete");
    assert_eq!(
        fs::metadata(&existing_dir).unwrap().permissions().mode() & 0o7777,
        0o755
    );
}

#[cfg(unix)]
#[test]
fn ensure_file_mode_only_change_rolls_back_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().expect("tempdir");
    let cwd = temp.path();
    let journal = cwd.join("mode-journal");
    let target = cwd.join("secret.conf");
    fs::write(&target, "unchanged").expect("seed file");
    fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).expect("set 0644");

    run(
        "fs.ensure_file",
        cwd,
        json!({
            "path": target,
            "content": "unchanged",
            "mode": "0600",
            "journal_path": journal
        }),
    )
    .expect("tighten mode");
    assert_eq!(
        fs::metadata(&target).unwrap().permissions().mode() & 0o7777,
        0o600
    );

    let report = run(
        "fs.transaction.recover",
        cwd,
        json!({ "journal": journal, "decision": "rollback" }),
    )
    .expect("rollback mode");
    assert_eq!(report["status"], "rolled_back");
    assert_eq!(fs::read_to_string(&target).unwrap(), "unchanged");
    assert_eq!(
        fs::metadata(&target).unwrap().permissions().mode() & 0o7777,
        0o644
    );
}

#[cfg(unix)]
#[test]
fn theme_set_vscode_style_multi_file_recovery_and_conflict() {
    use std::os::unix::fs::{symlink, PermissionsExt};

    let temp = tempfile::tempdir().expect("tempdir");
    let cwd = temp.path();
    let journal = cwd.join("theme-write-journal");
    let tx_journal = cwd.join("obsolete-tx-journal");

    let vscode_dir = cwd.join(".config/Code/User");
    let ext_dir = cwd.join(".vscode/extensions");
    let new_ext_dir = ext_dir.join("omarchy-theme");
    let theme_file = new_ext_dir.join("themes/omarchy-color-theme.json");
    let settings = vscode_dir.join("settings.json");
    let registry = ext_dir.join("extensions.json");
    let obsolete = ext_dir.join(".obsolete");
    let current_link = cwd.join(".config/omarchy/current/theme");

    fs::create_dir_all(&vscode_dir).unwrap();
    fs::create_dir_all(&ext_dir).unwrap();
    fs::create_dir_all(current_link.parent().unwrap()).unwrap();

    let orig_settings = "{\n  \"workbench.colorTheme\": \"OldTheme\"\n}\n";
    let orig_registry = "[{\"identifier\":{\"id\":\"old.theme\"},\"version\":\"0.9.0\"}]\n";
    let orig_obsolete = "{\"local.omarchy-theme-1.0.0\":true}\n";
    fs::write(&settings, orig_settings).unwrap();
    fs::write(&registry, orig_registry).unwrap();
    fs::write(&obsolete, orig_obsolete).unwrap();
    fs::set_permissions(&obsolete, fs::Permissions::from_mode(0o640)).unwrap();
    symlink(cwd.join("themes/old-theme"), &current_link).unwrap();

    // Simulate a 10-theme-set-vscode-style switch writing dirs, files, symlink,
    // and removing `.obsolete` through `fs.transaction`.
    run(
        "fs.ensure_dir",
        cwd,
        json!({ "path": theme_file.parent().unwrap(), "journal_path": journal }),
    )
    .expect("create theme dir");
    run(
        "fs.ensure_file",
        cwd,
        json!({
            "path": theme_file,
            "content": "{\"name\":\"NewTheme\"}\n",
            "journal_path": journal
        }),
    )
    .expect("write theme json");
    run(
        "fs.transaction",
        cwd,
        json!({
            "journal": tx_journal,
            "journal_path": journal,
            "operations": [{
                "path": obsolete,
                "expected_content_hash": sha256_hex(orig_obsolete.as_bytes()),
                "action": "remove"
            }]
        }),
    )
    .expect("remove obsolete via transaction");
    run(
        "fs.ensure_file",
        cwd,
        json!({
            "path": registry,
            "content": "[{\"identifier\":{\"id\":\"local.omarchy-theme\"},\"version\":\"1.0.0\"}]\n",
            "journal_path": journal
        }),
    )
    .expect("update registry");
    run(
        "fs.ensure_file",
        cwd,
        json!({
            "path": settings,
            "content": "{\n  \"workbench.colorTheme\": \"NewTheme\"\n}\n",
            "journal_path": journal
        }),
    )
    .expect("update settings");
    run(
        "fs.ensure_symlink",
        cwd,
        json!({
            "path": current_link,
            "target": cwd.join("themes/new-theme"),
            "journal_path": journal
        }),
    )
    .expect("switch theme symlink");

    // Forced failure after all changes: rollback restores every file, mode,
    // symlink, and removes the newly created extension directory tree.
    let report = run(
        "fs.transaction.recover",
        cwd,
        json!({ "journal": journal, "decision": "rollback" }),
    )
    .expect("rollback theme switch");
    assert_eq!(report["status"], "rolled_back");
    assert_eq!(report["conflict_count"], 0);

    assert_eq!(fs::read_to_string(&settings).unwrap(), orig_settings);
    assert_eq!(fs::read_to_string(&registry).unwrap(), orig_registry);
    assert_eq!(fs::read_to_string(&obsolete).unwrap(), orig_obsolete);
    assert_eq!(
        fs::metadata(&obsolete).unwrap().permissions().mode() & 0o7777,
        0o640
    );
    assert_eq!(
        fs::read_link(&current_link).unwrap(),
        cwd.join("themes/old-theme")
    );
    assert!(!new_ext_dir.exists(), "created extension dir must be gone");

    // Variant: concurrent edit to settings.json leaves it as a reported conflict
    // while restoring all other theme changes.
    let journal2 = cwd.join("theme-write-journal-conflict");
    run(
        "fs.ensure_dir",
        cwd,
        json!({ "path": theme_file.parent().unwrap(), "journal_path": journal2 }),
    )
    .unwrap();
    run(
        "fs.ensure_file",
        cwd,
        json!({ "path": theme_file, "content": "{\"name\":\"NewTheme2\"}\n", "journal_path": journal2 }),
    )
    .unwrap();
    run(
        "fs.ensure_file",
        cwd,
        json!({ "path": settings, "content": "{\"workbench.colorTheme\":\"NewTheme2\"}\n", "journal_path": journal2 }),
    )
    .unwrap();
    run(
        "fs.ensure_symlink",
        cwd,
        json!({ "path": current_link, "target": cwd.join("themes/new-theme-2"), "journal_path": journal2 }),
    )
    .unwrap();

    // User edits settings.json concurrently before rollback.
    let user_settings = "{\"workbench.colorTheme\":\"UserCustom\"}\n";
    fs::write(&settings, user_settings).unwrap();

    let partial = run(
        "fs.transaction.recover",
        cwd,
        json!({ "journal": journal2, "decision": "rollback" }),
    )
    .expect("partial theme rollback");
    assert_eq!(partial["status"], "partial");
    assert_eq!(partial["conflict_count"], 1);
    assert_eq!(fs::read_to_string(&settings).unwrap(), user_settings);
    assert_eq!(
        fs::read_link(&current_link).unwrap(),
        cwd.join("themes/old-theme")
    );
    assert!(
        !new_ext_dir.exists(),
        "non-conflicting created extension dir must be removed"
    );
}

#[test]
fn omitting_journal_path_and_preview_create_no_journal() {
    let temp = tempfile::tempdir().expect("tempdir");
    let cwd = temp.path();
    let journal = cwd.join("unused-journal");
    let target = cwd.join("plain.conf");

    run(
        "fs.ensure_file",
        cwd,
        json!({ "path": target, "content": "plain=1\n" }),
    )
    .expect("plain ensure_file");
    run(
        "fs.ensure_line",
        cwd,
        json!({
            "path": target,
            "line": "preview_only=1",
            "preview": true,
            "journal_path": journal
        }),
    )
    .expect("preview ensure_line");

    assert!(!journal.exists(), "no journal should be created");
    assert_eq!(fs::read_to_string(&target).unwrap(), "plain=1\n");
}
