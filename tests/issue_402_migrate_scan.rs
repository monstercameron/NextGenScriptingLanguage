//! Integration tests for issue #402: user customisation migration scanner.
//!
//! Covers hooks, `~/.local/bin` scripts, systemd user units (`*.service`, `*.timer`),
//! shell rc files (`.bashrc`, `.zshrc`, `.config/fish/config.fish`), command-to-applet
//! mapping (built-in and via `Registry`), sourced pattern detection, symlink / unreadable /
//! oversized handling, deterministic JSON output, `migrate_scan_cli`, and backwards
//! compatibility of `scan()`.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use flow::manifest::Registry;
use flow::migrate_scan::{
    map_commands_to_applets, migrate_scan_cli, render_customizations_json,
    render_customizations_text, render_json, render_text, scan, scan_user_customizations,
    scan_user_customizations_with_options, CustomizationItem, CustomizationKind,
    CustomizationReport, Limits, MigrationClass, Verdict, DEFAULT_LIMITS, PROTOCOL,
};
use serde_json::Value;

fn write(home: &Path, rel: &str, body: &[u8]) {
    let path = home.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create fixture directory");
    }
    fs::write(&path, body).expect("write fixture file");
}

fn item<'a>(report: &'a CustomizationReport, path: &str) -> &'a CustomizationItem {
    report
        .items
        .iter()
        .find(|entry| entry.path == path)
        .unwrap_or_else(|| panic!("no item for {path} in {:?}", report.items))
}

fn mapped_applets(item: &CustomizationItem, command: &str) -> Vec<String> {
    item.applet_mappings
        .iter()
        .find(|m| m.command == command)
        .map(|m| m.applets.clone())
        .unwrap_or_default()
}

#[test]
fn scans_full_user_home_tree_across_all_customization_kinds() {
    let home = tempfile::tempdir().expect("tempdir");

    // Hooks and hook .d directories
    write(
        home.path(),
        ".config/omarchy/hooks/theme-set",
        b"#!/bin/bash\nnotify-send \"Theme changed\"\n",
    );
    write(
        home.path(),
        ".config/omarchy/hooks/theme-set.d/10-colors",
        b"#!/bin/bash\ncat <<EOF\naccent=blue\nEOF\n",
    );
    write(
        home.path(),
        ".config/omarchy/hooks/theme-set.d/20-blocked",
        b"#!/bin/bash\neval \"$cmd\"\n",
    );
    // Non-.d directory under hooks is skipped with a finding
    write(
        home.path(),
        ".config/omarchy/hooks/misc/ignored.sh",
        b"#!/bin/sh\necho skip\n",
    );

    // ~/.local/bin scripts
    write(
        home.path(),
        ".local/bin/tidy",
        b"#!/bin/sh\ncurl -s https://example.invalid | jq '.items'\n",
    );
    write(
        home.path(),
        ".local/bin/env-only",
        b"#!/bin/sh\nexport MY_VAR=1\ncd /tmp\n",
    );
    write(
        home.path(),
        ".local/bin/notes.txt",
        b"just some plain notes\n",
    );

    // Systemd user units
    write(
        home.path(),
        ".config/systemd/user/backup.service",
        b"[Unit]\nDescription=Notify backup\n[Service]\nExecStart=/usr/bin/notify-send \"backup done\"\n",
    );
    write(
        home.path(),
        ".config/systemd/user/inline.service",
        b"[Unit]\nDescription=Inline shell\n[Service]\nExecStart=-/bin/sh -c \"notify-send hi\"\n",
    );
    write(
        home.path(),
        ".config/systemd/user/blocked.service",
        b"[Unit]\nDescription=Blocked inline shell\n[Service]\nExecStart=/bin/bash -c \"eval \\\"$x\\\"\"\n",
    );
    write(
        home.path(),
        ".config/systemd/user/envfile.service",
        b"[Unit]\nDescription=EnvFile unit\n[Service]\nEnvironmentFile=%h/.config/app.env\nExecStart=/usr/bin/notify-send ok\n",
    );
    write(
        home.path(),
        ".config/systemd/user/broken.service",
        b"[Unit]\nDescription=Missing service section\n",
    );
    write(
        home.path(),
        ".config/systemd/user/backup.timer",
        b"[Unit]\nDescription=Daily backup\n[Timer]\nOnCalendar=daily\n",
    );
    write(
        home.path(),
        ".config/systemd/user/empty.timer",
        b"[Unit]\nDescription=No trigger\n[Timer]\n",
    );
    write(
        home.path(),
        ".config/systemd/user/README.txt",
        b"not a unit file\n",
    );

    // Shell rc files
    write(
        home.path(),
        ".bashrc",
        b"# export IGNORED=1\necho \"alias cd source\"\nexport EDITOR=nvim\nalias ll='ls -la'\ncd \"$HOME\"\nsource ~/.profile\n",
    );
    write(
        home.path(),
        ".zshrc",
        b"source ~/.oh-my-zsh.sh\ngit status\n",
    );
    write(
        home.path(),
        ".config/fish/config.fish",
        b"set -gx PATH /usr/local/bin $PATH\nabbr -a gst git status\nhyprctl monitors\n",
    );

    let report = scan_user_customizations(&[home.path()]).expect("scan customizations");
    assert_eq!(report.protocol, PROTOCOL);
    assert!(!report.truncated);
    assert_eq!(report.roots.len(), 1);

    // Hooks
    let hook = item(&report, ".config/omarchy/hooks/theme-set");
    assert_eq!(hook.kind, CustomizationKind::Hook);
    assert_eq!(hook.classification, MigrationClass::Portable);
    assert_eq!(hook.verdict, Verdict::Portable);
    assert_eq!(mapped_applets(hook, "notify-send"), vec!["notify.send"]);

    let hook_d_partial = item(&report, ".config/omarchy/hooks/theme-set.d/10-colors");
    assert_eq!(hook_d_partial.kind, CustomizationKind::HookD);
    assert_eq!(hook_d_partial.classification, MigrationClass::Partial);
    assert!(mapped_applets(hook_d_partial, "cat").contains(&"cat".to_string()));

    let hook_d_blocked = item(&report, ".config/omarchy/hooks/theme-set.d/20-blocked");
    assert_eq!(hook_d_blocked.kind, CustomizationKind::HookD);
    assert_eq!(hook_d_blocked.classification, MigrationClass::ManualReview);
    assert_eq!(hook_d_blocked.verdict, Verdict::Blocked);

    assert!(report
        .findings
        .iter()
        .any(|f| f.kind == "not_walked" && f.path == ".config/omarchy/hooks/misc"));

    // ~/.local/bin
    let tidy = item(&report, ".local/bin/tidy");
    assert_eq!(tidy.kind, CustomizationKind::LocalBin);
    assert_eq!(tidy.classification, MigrationClass::Portable);
    assert!(mapped_applets(tidy, "curl").contains(&"http.get".to_string()));
    assert!(mapped_applets(tidy, "jq").contains(&"json.parse".to_string()));

    let env_only = item(&report, ".local/bin/env-only");
    assert_eq!(env_only.classification, MigrationClass::KeepSourced);
    assert_eq!(env_only.sourced_patterns, vec!["cd", "export"]);

    let notes = item(&report, ".local/bin/notes.txt");
    assert_eq!(notes.classification, MigrationClass::ManualReview);
    assert_eq!(notes.verdict, Verdict::NotAScript);

    // Systemd units
    assert!(report
        .items
        .iter()
        .all(|i| i.path != ".config/systemd/user/README.txt"));

    let backup_svc = item(&report, ".config/systemd/user/backup.service");
    assert_eq!(backup_svc.kind, CustomizationKind::SystemdService);
    assert_eq!(backup_svc.classification, MigrationClass::Portable);
    assert_eq!(
        mapped_applets(backup_svc, "notify-send"),
        vec!["notify.send"]
    );
    assert_eq!(
        backup_svc.exec_commands,
        vec!["/usr/bin/notify-send \"backup done\""]
    );

    let inline_svc = item(&report, ".config/systemd/user/inline.service");
    assert_eq!(inline_svc.classification, MigrationClass::Partial);
    assert_eq!(
        mapped_applets(inline_svc, "notify-send"),
        vec!["notify.send"]
    );

    let blocked_svc = item(&report, ".config/systemd/user/blocked.service");
    assert_eq!(blocked_svc.classification, MigrationClass::ManualReview);
    assert_eq!(blocked_svc.verdict, Verdict::Blocked);

    let envfile_svc = item(&report, ".config/systemd/user/envfile.service");
    assert_eq!(envfile_svc.classification, MigrationClass::Partial);

    let broken_svc = item(&report, ".config/systemd/user/broken.service");
    assert_eq!(broken_svc.classification, MigrationClass::ManualReview);
    assert_eq!(broken_svc.verdict, Verdict::Unknown);

    let backup_timer = item(&report, ".config/systemd/user/backup.timer");
    assert_eq!(backup_timer.kind, CustomizationKind::SystemdTimer);
    assert_eq!(backup_timer.classification, MigrationClass::Portable);

    let empty_timer = item(&report, ".config/systemd/user/empty.timer");
    assert_eq!(empty_timer.kind, CustomizationKind::SystemdTimer);
    assert_eq!(empty_timer.classification, MigrationClass::ManualReview);

    // Shell rc files
    let bashrc = item(&report, ".bashrc");
    assert_eq!(bashrc.kind, CustomizationKind::ShellRc);
    assert_eq!(bashrc.classification, MigrationClass::KeepSourced);
    assert_eq!(
        bashrc.sourced_patterns,
        vec!["alias", "cd", "export", "source"]
    );

    let zshrc = item(&report, ".zshrc");
    assert_eq!(zshrc.kind, CustomizationKind::ShellRc);
    assert_eq!(zshrc.classification, MigrationClass::KeepSourced);
    assert_eq!(zshrc.sourced_patterns, vec!["source"]);
    assert_eq!(mapped_applets(zshrc, "git"), vec!["git.commit"]);

    let fishrc = item(&report, ".config/fish/config.fish");
    assert_eq!(fishrc.kind, CustomizationKind::ShellRc);
    assert_eq!(fishrc.classification, MigrationClass::KeepSourced);
    assert_eq!(fishrc.sourced_patterns, vec!["alias", "export"]);
    assert!(mapped_applets(fishrc, "hyprctl").contains(&"hypr.monitors".to_string()));

    // Totals match individual items
    assert_eq!(report.totals.items, report.items.len());
    assert_eq!(
        report.totals.items,
        report.totals.portable
            + report.totals.partial
            + report.totals.keep_sourced
            + report.totals.manual_review
    );

    // Readable text summary contains expected sections
    let text = render_customizations_text(&report);
    assert!(text.contains("portable"));
    assert!(text.contains("partial"));
    assert!(text.contains("keep-sourced"));
    assert!(text.contains("manual-review"));
    assert!(text.contains("notify-send -> notify.send"));
    assert!(text.contains("sourced patterns:"));
    assert!(text.contains("finding not_walked:"));
}

#[test]
fn shell_rc_without_sourced_patterns_is_portable() {
    let home = tempfile::tempdir().expect("tempdir");
    write(
        home.path(),
        ".bashrc",
        b"# just comments\necho \"export alias cd source\"\n",
    );
    let report = scan_user_customizations(&[home.path()]).expect("scan");
    let bashrc = item(&report, ".bashrc");
    assert_eq!(bashrc.classification, MigrationClass::Portable);
    assert!(bashrc.sourced_patterns.is_empty());
}

#[test]
fn json_output_is_deterministic_across_repeated_scans() {
    let home = tempfile::tempdir().expect("tempdir");
    write(
        home.path(),
        ".local/bin/z-tool",
        b"#!/bin/sh\ngrep foo bar | sort\n",
    );
    write(home.path(), ".local/bin/a-tool", b"#!/bin/sh\nls\n");
    write(
        home.path(),
        ".config/systemd/user/sync.timer",
        b"[Timer]\nOnBootSec=5m\n",
    );
    write(home.path(), ".bashrc", b"export FOO=bar\n");

    let first = serde_json::to_string_pretty(&render_customizations_json(
        &scan_user_customizations(&[home.path()]).expect("first scan"),
    ))
    .expect("serialize first");
    let second = serde_json::to_string_pretty(&render_customizations_json(
        &scan_user_customizations(&[home.path()]).expect("second scan"),
    ))
    .expect("serialize second");
    assert_eq!(first, second);

    let value: Value = serde_json::from_str(&first).expect("parse json");
    assert_eq!(value["protocol"], PROTOCOL);
    let paths: Vec<&str> = value["items"]
        .as_array()
        .expect("items array")
        .iter()
        .map(|i| i["path"].as_str().expect("path string"))
        .collect();
    assert_eq!(
        paths,
        vec![
            ".bashrc",
            ".config/systemd/user/sync.timer",
            ".local/bin/a-tool",
            ".local/bin/z-tool"
        ]
    );
}

#[test]
fn map_commands_uses_registry_when_supplied() {
    let custom_manifest = r#"{
        "name": "custom.demo",
        "description": "Demo mapping applet",
        "phrases": ["demo mapping"],
        "binary": "/usr/local/bin/demo-tool",
        "accepts_stdin": false,
        "cacheable": false,
        "parameters": {},
        "arguments": [],
        "contract": {
            "version": 1,
            "backend": "command",
            "lifecycle": { "kind": "oneshot" },
            "output": { "type": "text", "encoding": "raw" },
            "capabilities": ["process.exec"],
            "effects": []
        }
    }"#;
    let registry = Registry::from_sources(&[custom_manifest]).expect("build registry");
    let commands = vec![
        "/usr/local/bin/demo-tool".to_string(),
        "/usr/bin/notify-send".to_string(),
        "unknown-command".to_string(),
    ];
    let mappings = map_commands_to_applets(&commands, Some(&registry));
    assert_eq!(mappings.len(), 2);
    assert_eq!(mappings[0].command, "demo-tool");
    assert_eq!(mappings[0].applets, vec!["custom.demo"]);
    assert_eq!(mappings[1].command, "notify-send");
    assert_eq!(mappings[1].applets, vec!["notify.send"]);
}

#[test]
fn oversized_file_and_entry_cap_are_handled_safely() {
    let home = tempfile::tempdir().expect("tempdir");
    write(home.path(), ".local/bin/huge", &[b'#'; 64]);
    write(home.path(), ".local/bin/a", b"#!/bin/sh\necho a\n");
    write(home.path(), ".local/bin/b", b"#!/bin/sh\necho b\n");

    let oversized = scan_user_customizations_with_options(
        &[home.path()],
        Limits {
            max_file_bytes: 8,
            ..DEFAULT_LIMITS
        },
        None,
    )
    .expect("scan oversized");
    let huge = item(&oversized, ".local/bin/huge");
    assert_eq!(huge.classification, MigrationClass::ManualReview);
    assert_eq!(huge.verdict, Verdict::Unknown);
    assert!(huge
        .reason
        .as_deref()
        .is_some_and(|r| r.contains("not read")));

    let capped = scan_user_customizations_with_options(
        &[home.path()],
        Limits {
            max_entries: 2,
            ..DEFAULT_LIMITS
        },
        None,
    )
    .expect("scan capped");
    assert_eq!(capped.items.len(), 2);
    assert!(capped.truncated);
    assert!(capped.findings.iter().any(|f| f.kind == "truncated"));
}

#[cfg(unix)]
#[test]
fn symlink_cases_are_reported_without_crashing_or_escaping_root() {
    use std::os::unix::fs::symlink;

    let home = tempfile::tempdir().expect("tempdir");
    let outside = tempfile::tempdir().expect("tempdir");

    write(
        outside.path(),
        "secret.sh",
        b"#!/bin/sh\neval \"$secret\"\n",
    );
    write(
        home.path(),
        ".local/bin/real-tool",
        b"#!/bin/sh\nnotify-send hi\n",
    );
    fs::create_dir_all(home.path().join(".local/bin/subdir")).expect("create subdir");

    let bin = home.path().join(".local/bin");
    symlink(bin.join("real-tool"), bin.join("in-home-link")).expect("in-home symlink");
    symlink(outside.path().join("secret.sh"), bin.join("escape-link")).expect("escape symlink");
    symlink(bin.join("does-not-exist"), bin.join("dangling-link")).expect("dangling symlink");
    symlink(bin.join("subdir"), bin.join("dir-link")).expect("dir symlink");
    symlink(bin.join("loop-b"), bin.join("loop-a")).expect("loop-a symlink");
    symlink(bin.join("loop-a"), bin.join("loop-b")).expect("loop-b symlink");

    let report = scan_user_customizations(&[home.path()]).expect("scan with symlinks");

    let inside = item(&report, ".local/bin/in-home-link");
    assert!(inside.is_symlink);
    assert!(inside.symlink_target.is_some());
    assert_eq!(inside.classification, MigrationClass::Portable);

    let escaped = item(&report, ".local/bin/escape-link");
    assert!(escaped.is_symlink);
    assert_eq!(escaped.classification, MigrationClass::ManualReview);
    assert_eq!(escaped.verdict, Verdict::Unknown);
    assert!(escaped.external_commands.is_empty());
    assert!(escaped.features.is_empty());
    assert!(report
        .findings
        .iter()
        .any(|f| f.kind == "link_leaves_home" && f.path == ".local/bin/escape-link"));

    let dangling = item(&report, ".local/bin/dangling-link");
    assert!(dangling.is_symlink);
    assert_eq!(dangling.classification, MigrationClass::ManualReview);
    assert_eq!(dangling.verdict, Verdict::Unknown);
    assert!(report
        .findings
        .iter()
        .any(|f| f.kind == "unreadable" && f.path == ".local/bin/dangling-link"));

    assert!(report
        .findings
        .iter()
        .any(|f| f.kind == "link_not_followed" && f.path == ".local/bin/dir-link"));

    let loop_a = item(&report, ".local/bin/loop-a");
    assert!(loop_a.is_symlink);
    assert_eq!(loop_a.classification, MigrationClass::ManualReview);
    assert_eq!(loop_a.verdict, Verdict::Unknown);
}

#[cfg(unix)]
#[test]
fn unreadable_file_produces_finding_without_crashing() {
    use std::os::unix::fs::PermissionsExt;

    let home = tempfile::tempdir().expect("tempdir");
    write(
        home.path(),
        ".local/bin/locked",
        b"#!/bin/sh\necho secret\n",
    );
    let locked = home.path().join(".local/bin/locked");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).expect("chmod 000");

    let report = scan_user_customizations(&[home.path()]).expect("scan unreadable");
    // Restore permissions so tempdir cleanup always succeeds.
    let _ = fs::set_permissions(&locked, fs::Permissions::from_mode(0o644));

    let found = item(&report, ".local/bin/locked");
    // When running as root, the OS may still allow reading mode 0o000 files.
    if found.verdict == Verdict::Unknown {
        assert_eq!(found.classification, MigrationClass::ManualReview);
        assert!(report
            .findings
            .iter()
            .any(|f| f.kind == "unreadable" && f.path == ".local/bin/locked"));
    }
}

#[test]
fn cli_helper_handles_flags_json_text_and_errors() {
    let home = tempfile::tempdir().expect("tempdir");
    write(
        home.path(),
        ".local/bin/hello",
        b"#!/bin/sh\nnotify-send hi\n",
    );
    let home_str = home.path().to_str().expect("utf8 path").to_string();

    let json_args = vec![
        "scan".to_string(),
        "--home".to_string(),
        home_str.clone(),
        "--json".to_string(),
    ];
    let json_out = migrate_scan_cli(&json_args).expect("cli json");
    let parsed: Value = serde_json::from_str(&json_out).expect("parse cli json");
    assert_eq!(parsed["protocol"], PROTOCOL);
    assert_eq!(parsed["totals"]["portable"], 1);

    let text_args = vec!["--root".to_string(), home_str.clone()];
    let text_out = migrate_scan_cli(&text_args).expect("cli text");
    assert!(text_out.contains(".local/bin/hello"));
    assert!(text_out.contains("notify-send -> notify.send"));

    let help_out = migrate_scan_cli(&["--help".to_string()]).expect("cli help");
    assert!(help_out.contains("usage:"));

    assert!(migrate_scan_cli(&["--unknown-flag".to_string()]).is_err());
    assert!(migrate_scan_cli(&["--home".to_string()]).is_err());
    assert!(migrate_scan_cli(&["--max-bytes".to_string(), "nope".to_string()]).is_err());
}

#[test]
fn legacy_scan_api_remains_backwards_compatible() {
    let home = tempfile::tempdir().expect("tempdir");
    write(
        home.path(),
        ".config/omarchy/hooks/theme-set",
        b"#!/bin/sh\necho ok\n",
    );
    write(
        home.path(),
        ".config/omarchy/hooks/theme-set.d/10-run",
        b"#!/bin/sh\ncat <<EOF\nhi\nEOF\n",
    );
    write(home.path(), ".local/bin/tidy", b"#!/bin/sh\necho tidy\n");
    // Extra locations discovered by scan_user_customizations must not leak into scan().
    write(
        home.path(),
        ".config/systemd/user/backup.service",
        b"[Service]\nExecStart=/usr/bin/notify-send hi\n",
    );
    write(home.path(), ".bashrc", b"export FOO=bar\n");

    let report = scan(home.path()).expect("legacy scan");
    assert_eq!(report.protocol, PROTOCOL);
    assert_eq!(report.totals.entries, 3);

    let json = render_json(&report);
    let top_keys: BTreeSet<&str> = json
        .as_object()
        .expect("object")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        top_keys,
        BTreeSet::from([
            "protocol",
            "home",
            "totals",
            "truncated",
            "entries",
            "findings"
        ])
    );

    let kinds: BTreeSet<&str> = json["entries"]
        .as_array()
        .expect("entries array")
        .iter()
        .map(|entry| entry["kind"].as_str().expect("kind string"))
        .collect();
    assert_eq!(kinds, BTreeSet::from(["hook", "hook_d", "local_bin"]));

    let text = render_text(&report);
    assert!(text.contains("3 entries:"));
}

#[test]
fn duplicate_roots_are_deduplicated_and_missing_root_errors() {
    let home = tempfile::tempdir().expect("tempdir");
    write(home.path(), ".local/bin/one", b"#!/bin/sh\necho one\n");

    let report =
        scan_user_customizations(&[home.path(), home.path()]).expect("scan duplicate roots");
    assert_eq!(report.items.len(), 1);
    assert_eq!(report.roots.len(), 1);

    let missing = home.path().join("does-not-exist");
    assert!(scan_user_customizations(&[missing.as_path()]).is_err());
}
