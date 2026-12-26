#![cfg(feature = "tooling")]
//! Udev rule, XDG autostart, networkd-dispatcher, and cron.d hook generators,
//! ownership verification, listing, and uninstall (issue #333). Every test runs
//! inside a temporary directory and never touches `/etc` or `~/.config`.

use flow::desktop_entry::{exec_argv, validate_entry_semantic, FieldContext};
use flow::service_deployment::{
    apply_hook_artifact_install, apply_hook_install, cron_d_directory, install_hook,
    list_installed_hooks, networkd_dispatcher_directory, networkmanager_dispatcher_directory,
    omarchy_theme_set_directory, plan_hook_artifact_install, plan_hook_install, render_cron_d,
    render_network_dispatcher, render_networkd_dispatcher, render_theme_set_hook, render_udev_rule,
    render_xdg_autostart, udev_rules_directory, uninstall_hook, uninstall_networkd_dispatcher,
    xdg_autostart_directory, CronDSpec, HookArtifact, HookKind, HookRoots, HookRunSpec,
    InstallAction, InstallOutcome, NetworkdDispatcherSpec, NetworkdState, UdevMatch, UdevMatchOp,
    UdevRuleSpec, UninstallOutcome, XdgAutostartSpec, GENERATED_MARKER, HOOK_SHA256_PREFIX,
    HOOK_SHEBANG,
};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::Path;
use tempfile::tempdir;

fn sha256_hex(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn base_run(name: &str, program: &str, fingerprint: &str) -> HookRunSpec {
    HookRunSpec {
        name: name.into(),
        executable: "/usr/bin/execute".into(),
        program: program.into(),
        fingerprint: fingerprint.into(),
    }
}

fn udev_spec(fingerprint: &str) -> UdevRuleSpec {
    UdevRuleSpec {
        run: base_run("99-execute-usb", "/home/cam/usb.program", fingerprint),
        matches: vec![
            UdevMatch {
                key: "ACTION".into(),
                op: UdevMatchOp::Equals,
                value: "add".into(),
            },
            UdevMatch {
                key: "SUBSYSTEM".into(),
                op: UdevMatchOp::Equals,
                value: "usb".into(),
            },
            UdevMatch {
                key: "ATTR{idVendor}".into(),
                op: UdevMatchOp::Equals,
                value: "1d6b".into(),
            },
        ],
    }
}

fn autostart_spec(fingerprint: &str) -> XdgAutostartSpec {
    XdgAutostartSpec {
        run: base_run("execute-watch", "/home/cam/watch.program", fingerprint),
        display_name: "Execute Watcher".into(),
        comment: Some("Starts reviewed watcher on login".into()),
        only_show_in: vec!["Hyprland".into(), "GNOME".into()],
        hidden: false,
    }
}

fn networkd_spec(state: NetworkdState, fingerprint: &str) -> NetworkdDispatcherSpec {
    NetworkdDispatcherSpec {
        run: base_run("execute-networkd", "/home/cam/net.program", fingerprint),
        state,
    }
}

fn cron_spec(fingerprint: &str) -> CronDSpec {
    CronDSpec {
        run: base_run("execute-nightly", "/home/cam/nightly.program", fingerprint),
        schedule: "0 3 * * *".into(),
        user: "root".into(),
    }
}

fn assert_lifecycle(
    root: &Path,
    first: &HookArtifact,
    upgraded: &HookArtifact,
    expected_path: &Path,
) {
    let plan = plan_hook_artifact_install(root, first).unwrap();
    assert!(!plan.has_refusal());
    assert_eq!(plan.files[0].action, InstallAction::Create);
    assert_eq!(
        apply_hook_artifact_install(root, &plan, first.kind).unwrap(),
        InstallOutcome::Installed {
            changed: vec![first.file.file_name.clone()],
            unchanged: vec![],
            commands: vec![],
        }
    );
    assert_eq!(
        fs::read_to_string(expected_path).unwrap(),
        first.file.contents
    );

    // Idempotent reinstall.
    let again_plan = plan_hook_artifact_install(root, first).unwrap();
    assert!(!again_plan.has_refusal());
    assert_eq!(again_plan.files[0].action, InstallAction::Unchanged);
    assert_eq!(
        install_hook(root, first).unwrap(),
        InstallOutcome::Installed {
            changed: vec![],
            unchanged: vec![first.file.file_name.clone()],
            commands: vec![],
        }
    );

    // Fingerprint upgrade replaces Execute-owned file.
    let upgrade_plan = plan_hook_artifact_install(root, upgraded).unwrap();
    assert!(!upgrade_plan.has_refusal());
    assert_eq!(upgrade_plan.files[0].action, InstallAction::Replace);
    assert_eq!(
        apply_hook_artifact_install(root, &upgrade_plan, upgraded.kind).unwrap(),
        InstallOutcome::Installed {
            changed: vec![upgraded.file.file_name.clone()],
            unchanged: vec![],
            commands: vec![],
        }
    );
    assert_eq!(
        fs::read_to_string(expected_path).unwrap(),
        upgraded.file.contents
    );

    // Uninstall removes exactly Execute's file, then reports absent.
    let removed = uninstall_hook(first.kind, &first.name, root).unwrap();
    assert_eq!(
        removed,
        UninstallOutcome {
            removed: vec![first.file.file_name.clone()],
            absent: vec![],
        }
    );
    assert!(!expected_path.exists());

    let absent = uninstall_hook(first.kind, &first.name, root).unwrap();
    assert_eq!(
        absent,
        UninstallOutcome {
            removed: vec![],
            absent: vec![first.file.file_name.clone()],
        }
    );
}

#[test]
fn udev_rule_matches_golden_text() {
    let artifact = render_udev_rule(&udev_spec("sha256:aaa111")).unwrap();
    assert_eq!(artifact.kind, HookKind::UdevRule);
    assert_eq!(artifact.name, "99-execute-usb");
    assert_eq!(artifact.file.file_name, "99-execute-usb.rules");
    assert_eq!(artifact.state, None);

    let expected_body = concat!(
        "# Runs one reviewed program on matching udev events.\n",
        "ACTION==\"add\", SUBSYSTEM==\"usb\", ATTR{idVendor}==\"1d6b\", ",
        "RUN+=\"/usr/bin/execute run /home/cam/usb.program --confirm sha256:aaa111\"\n",
    );
    let expected_sha = sha256_hex(expected_body);
    assert_eq!(artifact.body_sha256, expected_sha);
    assert_eq!(
        artifact.file.contents,
        format!("{GENERATED_MARKER}\n{HOOK_SHA256_PREFIX}{expected_sha}\n{expected_body}")
    );
}

#[test]
fn udev_rule_validates_match_keys_and_quotes_or_refuses_hostile_input() {
    let mut quoted = udev_spec("sha256:aaa111");
    quoted.run.program = "/home/cam/usb $HOME %k.program".into();
    let artifact = render_udev_rule(&quoted).unwrap();
    assert!(artifact.file.contents.contains(
        "RUN+=\"/usr/bin/execute run '/home/cam/usb $$HOME %%k.program' --confirm sha256:aaa111\""
    ));

    // Empty match values are allowed (e.g. ENV{FOO}!="").
    let mut env_check = udev_spec("sha256:aaa111");
    env_check.matches = vec![UdevMatch {
        key: "ENV{ID_SERIAL}".into(),
        op: UdevMatchOp::NotEquals,
        value: String::new(),
    }];
    assert!(render_udev_rule(&env_check)
        .unwrap()
        .file
        .contents
        .contains("ENV{ID_SERIAL}!=\"\""));

    // Empty match list refused.
    let mut empty = udev_spec("sha256:aaa111");
    empty.matches.clear();
    assert!(render_udev_rule(&empty).is_err());

    // Side-effecting or malformed keys refused.
    for bad_key in [
        "RUN",
        "PROGRAM",
        "IMPORT{program}",
        "MODE",
        "OWNER",
        "GROUP",
        "OPTIONS",
        "ATTR{}",
        "ATTR{bad..name}",
        "ATTR{unclosed",
        "ENV{a,b}",
        "ENV{a\"b}",
        "SYSCTL{/etc/passwd}",
    ] {
        let mut spec = udev_spec("sha256:aaa111");
        spec.matches[0].key = bad_key.into();
        assert!(render_udev_rule(&spec).is_err(), "accepted key {bad_key:?}");
    }

    // Hostile match values refused.
    for bad_value in [
        "usb\", RUN+=\"/bin/sh",
        "usb\nACTION==\"add\"",
        "usb\\x",
        "usb\0x",
        "usb\tx",
    ] {
        let mut spec = udev_spec("sha256:aaa111");
        spec.matches[0].value = bad_value.into();
        assert!(
            render_udev_rule(&spec).is_err(),
            "accepted value {bad_value:?}"
        );
    }

    // Hostile paths and names refused.
    for bad_path in [
        "relative/usb.program",
        "/home/cam/a\nb.program",
        "/home/cam/a\"b.program",
        "/home/cam/a'b.program",
        "/home/cam/a\\b.program",
        "/home/cam/a\0b.program",
    ] {
        let mut spec = udev_spec("sha256:aaa111");
        spec.run.program = bad_path.into();
        assert!(
            render_udev_rule(&spec).is_err(),
            "accepted path {bad_path:?}"
        );
    }

    let mut dotted = udev_spec("sha256:aaa111");
    dotted.run.name = "99-usb.rules".into();
    assert!(render_udev_rule(&dotted).is_err());

    let mut escape = udev_spec("sha256:aaa111");
    escape.run.name = "../evil".into();
    assert!(render_udev_rule(&escape).is_err());
}

#[test]
fn xdg_autostart_matches_golden_text_and_validates_with_desktop_entry() {
    let artifact = render_xdg_autostart(&autostart_spec("sha256:bbb222")).unwrap();
    assert_eq!(artifact.kind, HookKind::XdgAutostart);
    assert_eq!(artifact.name, "execute-watch");
    assert_eq!(artifact.file.file_name, "execute-watch.desktop");
    assert_eq!(artifact.state, None);

    let expected_body = concat!(
        "[Desktop Entry]\n",
        "Type=Application\n",
        "Name=Execute Watcher\n",
        "Comment=Starts reviewed watcher on login\n",
        "Exec=/usr/bin/execute run /home/cam/watch.program --confirm sha256:bbb222\n",
        "Terminal=false\n",
        "Hidden=false\n",
        "OnlyShowIn=Hyprland;GNOME;\n",
    );
    let expected_sha = sha256_hex(expected_body);
    assert_eq!(artifact.body_sha256, expected_sha);
    assert_eq!(
        artifact.file.contents,
        format!("{GENERATED_MARKER}\n{HOOK_SHA256_PREFIX}{expected_sha}\n{expected_body}")
    );
    validate_entry_semantic(&artifact.file.contents).unwrap();
    assert_eq!(
        exec_argv(&artifact.file.contents, &FieldContext::default())
            .unwrap()
            .unwrap(),
        vec![
            "/usr/bin/execute",
            "run",
            "/home/cam/watch.program",
            "--confirm",
            "sha256:bbb222",
        ]
    );
}

#[test]
fn xdg_autostart_escapes_hostile_paths_and_refuses_bad_fields() {
    let hostile_program = "/home/cam/it's \"a\" $HOME %f `id` \\x.program";
    let mut spec = autostart_spec("sha256:bbb222");
    spec.run.program = hostile_program.into();
    spec.comment = Some("100% safe; really".into());
    let artifact = render_xdg_autostart(&spec).unwrap();
    validate_entry_semantic(&artifact.file.contents).unwrap();
    assert_eq!(
        exec_argv(&artifact.file.contents, &FieldContext::default())
            .unwrap()
            .unwrap(),
        vec![
            "/usr/bin/execute",
            "run",
            hostile_program,
            "--confirm",
            "sha256:bbb222",
        ]
    );

    let mut empty_name = autostart_spec("sha256:bbb222");
    empty_name.display_name = "   ".into();
    assert!(render_xdg_autostart(&empty_name).is_err());

    let mut newline_name = autostart_spec("sha256:bbb222");
    newline_name.display_name = "App\nExec=/bin/sh".into();
    assert!(render_xdg_autostart(&newline_name).is_err());

    let mut newline_comment = autostart_spec("sha256:bbb222");
    newline_comment.comment = Some("Line1\nHidden=true".into());
    assert!(render_xdg_autostart(&newline_comment).is_err());

    let mut bad_de = autostart_spec("sha256:bbb222");
    bad_de.only_show_in = vec!["Hyprland;Bad".into()];
    assert!(render_xdg_autostart(&bad_de).is_err());

    let mut newline_path = autostart_spec("sha256:bbb222");
    newline_path.run.program = "/home/cam/a\nb.program".into();
    assert!(render_xdg_autostart(&newline_path).is_err());

    let mut relative = autostart_spec("sha256:bbb222");
    relative.run.executable = "execute".into();
    assert!(render_xdg_autostart(&relative).is_err());

    let mut dotted = autostart_spec("sha256:bbb222");
    dotted.run.name = "app.desktop".into();
    assert!(render_xdg_autostart(&dotted).is_err());
}

#[test]
fn networkd_dispatcher_matches_golden_text_and_forwards_iface_and_state_safely() {
    let artifact =
        render_networkd_dispatcher(&networkd_spec(NetworkdState::Routable, "sha256:ccc333"))
            .unwrap();
    assert_eq!(artifact.kind, HookKind::NetworkdDispatcher);
    assert_eq!(artifact.name, "execute-networkd");
    assert_eq!(artifact.file.file_name, "execute-networkd");
    assert_eq!(artifact.state, Some(NetworkdState::Routable));

    let expected_body = concat!(
        "# Runs one reviewed program on networkd-dispatcher events for state routable.\n",
        "# Forwards IFACE and STATE safely as literal positional arguments after `--`.\n",
        "exec '/usr/bin/execute' run '/home/cam/net.program' --confirm sha256:ccc333 -- \"${IFACE-}\" \"${STATE-}\"\n",
    );
    let expected_sha = sha256_hex(expected_body);
    assert_eq!(artifact.body_sha256, expected_sha);
    assert_eq!(
        artifact.file.contents,
        format!("{HOOK_SHEBANG}\n{GENERATED_MARKER}\n{HOOK_SHA256_PREFIX}{expected_sha}\n{expected_body}")
    );
    assert_eq!(
        NetworkdState::parse("degraded-carrier").unwrap(),
        NetworkdState::DegradedCarrier
    );
    assert!(NetworkdState::parse("../evil").is_err());
}

#[test]
fn networkd_dispatcher_quotes_hostile_paths_and_refuses_bad_input() {
    let mut spec = networkd_spec(NetworkdState::Configured, "sha256:ccc333");
    spec.run.program = "/home/cam/it's $HOME `x`.program".into();
    let artifact = render_networkd_dispatcher(&spec).unwrap();
    assert!(artifact.file.contents.contains(
        "run '/home/cam/it'\\''s $HOME `x`.program' --confirm sha256:ccc333 -- \"${IFACE-}\" \"${STATE-}\"\n"
    ));

    let mut newline = networkd_spec(NetworkdState::Routable, "sha256:ccc333");
    newline.run.program = "/home/cam/a\nb".into();
    assert!(render_networkd_dispatcher(&newline).is_err());

    let mut dotted = networkd_spec(NetworkdState::Routable, "sha256:ccc333");
    dotted.run.name = "net.sh".into();
    assert!(render_networkd_dispatcher(&dotted).is_err());

    let mut relative = networkd_spec(NetworkdState::Routable, "sha256:ccc333");
    relative.run.executable = "execute".into();
    assert!(render_networkd_dispatcher(&relative).is_err());

    let mut bad_fp = networkd_spec(NetworkdState::Routable, "a b");
    bad_fp.run.fingerprint = "a;b".into();
    assert!(render_networkd_dispatcher(&bad_fp).is_err());
}

#[test]
fn cron_d_matches_golden_text_and_validates_schedule_and_user() {
    let mut spec = cron_spec("sha256:ddd444");
    spec.schedule = "0   3  * * *".into();
    let artifact = render_cron_d(&spec).unwrap();
    assert_eq!(artifact.kind, HookKind::CronD);
    assert_eq!(artifact.name, "execute-nightly");
    assert_eq!(artifact.file.file_name, "execute-nightly");
    assert_eq!(artifact.state, None);

    let expected_body = concat!(
        "# Runs one reviewed program on a cron.d schedule as root.\n",
        "0 3 * * * root '/usr/bin/execute' run '/home/cam/nightly.program' --confirm sha256:ddd444\n",
    );
    let expected_sha = sha256_hex(expected_body);
    assert_eq!(artifact.body_sha256, expected_sha);
    assert_eq!(
        artifact.file.contents,
        format!("{GENERATED_MARKER}\n{HOOK_SHA256_PREFIX}{expected_sha}\n{expected_body}")
    );
}

#[test]
fn cron_d_escapes_percent_and_quotes_and_refuses_bad_input() {
    let mut spec = cron_spec("sha256:ddd444");
    spec.run.program = "/home/cam/it's 100% $HOME.program".into();
    let artifact = render_cron_d(&spec).unwrap();
    assert!(artifact
        .file
        .contents
        .contains("0 3 * * * root '/usr/bin/execute' run '/home/cam/it'\\''s 100\\% $HOME.program' --confirm sha256:ddd444\n"));

    for bad_schedule in [
        "0 3 * *",
        "0 3 * * * *",
        "61 3 * * *",
        "0 3 * * *\n* * * * *",
        "0\t3 * * *",
        "0 3 * * * %",
        "@daily",
        "",
    ] {
        let mut bad = cron_spec("sha256:ddd444");
        bad.schedule = bad_schedule.into();
        assert!(
            render_cron_d(&bad).is_err(),
            "accepted schedule {bad_schedule:?}"
        );
    }

    for bad_user in [
        "",
        "Root",
        "1root",
        "-root",
        "root:0",
        "root\n",
        "root ",
        "a/b",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    ] {
        let mut bad = cron_spec("sha256:ddd444");
        bad.user = bad_user.into();
        assert!(render_cron_d(&bad).is_err(), "accepted user {bad_user:?}");
    }

    let mut dotted = cron_spec("sha256:ddd444");
    dotted.run.name = "nightly.cron".into();
    assert!(render_cron_d(&dotted).is_err());

    let mut newline_path = cron_spec("sha256:ddd444");
    newline_path.run.program = "/home/cam/a\nb.program".into();
    assert!(render_cron_d(&newline_path).is_err());
}

#[test]
fn all_four_new_hook_kinds_install_reinstall_upgrade_and_uninstall() {
    let root = tempdir().unwrap();

    let udev_root = root.path().join("etc-udev");
    let udev_first = render_udev_rule(&udev_spec("sha256:111111")).unwrap();
    let udev_next = render_udev_rule(&udev_spec("sha256:222222")).unwrap();
    assert_lifecycle(
        &udev_root,
        &udev_first,
        &udev_next,
        &udev_rules_directory(&udev_root).join("99-execute-usb.rules"),
    );

    let xdg_root = root.path().join("xdg-config");
    let xdg_first = render_xdg_autostart(&autostart_spec("sha256:111111")).unwrap();
    let xdg_next = render_xdg_autostart(&autostart_spec("sha256:222222")).unwrap();
    assert_lifecycle(
        &xdg_root,
        &xdg_first,
        &xdg_next,
        &xdg_autostart_directory(&xdg_root).join("execute-watch.desktop"),
    );

    let nd_root = root.path().join("etc-networkd-dispatcher");
    let nd_first =
        render_networkd_dispatcher(&networkd_spec(NetworkdState::Routable, "sha256:111111"))
            .unwrap();
    let nd_next =
        render_networkd_dispatcher(&networkd_spec(NetworkdState::Routable, "sha256:222222"))
            .unwrap();
    assert_lifecycle(
        &nd_root,
        &nd_first,
        &nd_next,
        &networkd_dispatcher_directory(&nd_root, NetworkdState::Routable).join("execute-networkd"),
    );

    let cron_root = root.path().join("etc");
    let cron_first = render_cron_d(&cron_spec("sha256:111111")).unwrap();
    let cron_next = render_cron_d(&cron_spec("sha256:222222")).unwrap();
    assert_lifecycle(
        &cron_root,
        &cron_first,
        &cron_next,
        &cron_d_directory(&cron_root).join("execute-nightly"),
    );
}

#[test]
fn foreign_and_tampered_files_are_refused_for_all_four_new_hook_kinds() {
    let root = tempdir().unwrap();
    let artifacts = [
        render_udev_rule(&udev_spec("sha256:111111")).unwrap(),
        render_xdg_autostart(&autostart_spec("sha256:111111")).unwrap(),
        render_networkd_dispatcher(&networkd_spec(NetworkdState::Routable, "sha256:111111"))
            .unwrap(),
        render_cron_d(&cron_spec("sha256:111111")).unwrap(),
    ];

    for (index, artifact) in artifacts.iter().enumerate() {
        let subroot = root.path().join(format!("case-{index}"));
        let dir = artifact.target_dir(&subroot).unwrap();
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join(&artifact.file.file_name);

        // 1. Plain foreign file without Execute marker.
        let foreign = "hand written content\n";
        fs::write(&target, foreign).unwrap();
        assert!(plan_hook_artifact_install(&subroot, artifact)
            .unwrap()
            .has_refusal());
        assert!(install_hook(&subroot, artifact).is_err());
        assert!(uninstall_hook(artifact.kind, &artifact.name, &subroot).is_err());
        assert_eq!(fs::read_to_string(&target).unwrap(), foreign);

        // 2. Spoofed marker without SHA-256 header.
        let header_only = if artifact.kind == HookKind::NetworkdDispatcher {
            format!("{HOOK_SHEBANG}\n{GENERATED_MARKER}\nexec /bin/sh\n")
        } else {
            format!("{GENERATED_MARKER}\n# not ours\n")
        };
        fs::write(&target, &header_only).unwrap();
        assert!(install_hook(&subroot, artifact).is_err());
        assert!(uninstall_hook(artifact.kind, &artifact.name, &subroot).is_err());
        assert_eq!(fs::read_to_string(&target).unwrap(), header_only);

        // 3. Legitimate file tampered after install (SHA-256 mismatch).
        let tampered = format!("{}# hand edit\n", artifact.file.contents);
        fs::write(&target, &tampered).unwrap();
        assert!(install_hook(&subroot, artifact).is_err());
        assert!(uninstall_hook(artifact.kind, &artifact.name, &subroot).is_err());
        assert_eq!(fs::read_to_string(&target).unwrap(), tampered);

        // 4. Directory in place of hook file.
        fs::remove_file(&target).unwrap();
        fs::create_dir(&target).unwrap();
        assert!(install_hook(&subroot, artifact).is_err());
        assert!(uninstall_hook(artifact.kind, &artifact.name, &subroot).is_err());
        assert!(target.is_dir());
    }
}

#[test]
fn networkd_uninstall_refuses_all_when_another_state_holds_a_foreign_file() {
    let root = tempdir().unwrap();
    let owned =
        render_networkd_dispatcher(&networkd_spec(NetworkdState::Routable, "sha256:111111"))
            .unwrap();
    assert!(install_hook(root.path(), &owned).unwrap().is_installed());

    let foreign_dir = networkd_dispatcher_directory(root.path(), NetworkdState::Configured);
    fs::create_dir_all(&foreign_dir).unwrap();
    let foreign_path = foreign_dir.join("execute-networkd");
    fs::write(&foreign_path, "#!/bin/sh\necho foreign\n").unwrap();

    // Cross-state uninstall refuses and removes neither file.
    assert!(uninstall_hook(
        HookKind::NetworkdDispatcher,
        "execute-networkd",
        root.path()
    )
    .is_err());
    assert!(
        networkd_dispatcher_directory(root.path(), NetworkdState::Routable)
            .join("execute-networkd")
            .exists()
    );
    assert!(foreign_path.exists());

    // Single-state uninstall still cleanly removes the Execute-owned one.
    let removed =
        uninstall_networkd_dispatcher(NetworkdState::Routable, "execute-networkd", root.path())
            .unwrap();
    assert_eq!(removed.removed, vec!["execute-networkd"]);
    assert!(foreign_path.exists());
}

#[test]
fn list_installed_hooks_finds_only_execute_owned_hooks_across_all_roots() {
    let root = tempdir().unwrap();
    let omarchy_root = root.path().join("omarchy");
    let nm_root = root.path().join("NetworkManager");
    let udev_root = root.path().join("udev");
    let xdg_root = root.path().join("xdg");
    let nd_root = root.path().join("networkd-dispatcher");
    let etc_root = root.path().join("etc");

    // Existing shim installers.
    let theme_shim = render_theme_set_hook(&base_run(
        "execute-theme",
        "/home/cam/theme.program",
        "sha256:000001",
    ))
    .unwrap();
    let theme_dir = omarchy_theme_set_directory(&omarchy_root);
    let theme_plan = plan_hook_install(&theme_dir, &theme_shim).unwrap();
    assert!(apply_hook_install(&theme_dir, &theme_plan)
        .unwrap()
        .is_installed());
    fs::write(theme_dir.join("foreign.sample"), "#!/bin/sh\necho skip\n").unwrap();

    let nm_shim = render_network_dispatcher(&base_run(
        "execute-nm",
        "/home/cam/nm.program",
        "sha256:000002",
    ))
    .unwrap();
    let nm_dir = networkmanager_dispatcher_directory(&nm_root);
    let nm_plan = plan_hook_install(&nm_dir, &nm_shim).unwrap();
    assert!(apply_hook_install(&nm_dir, &nm_plan)
        .unwrap()
        .is_installed());

    // Four new hook kinds.
    let udev = render_udev_rule(&udev_spec("sha256:000003")).unwrap();
    let xdg = render_xdg_autostart(&autostart_spec("sha256:000004")).unwrap();
    let nd = render_networkd_dispatcher(&networkd_spec(NetworkdState::Degraded, "sha256:000005"))
        .unwrap();
    let cron = render_cron_d(&cron_spec("sha256:000006")).unwrap();
    assert!(install_hook(&udev_root, &udev).unwrap().is_installed());
    assert!(install_hook(&xdg_root, &xdg).unwrap().is_installed());
    assert!(install_hook(&nd_root, &nd).unwrap().is_installed());
    assert!(install_hook(&etc_root, &cron).unwrap().is_installed());

    // Add foreign and tampered files that must not appear in listing.
    fs::write(
        udev_rules_directory(&udev_root).join("10-foreign.rules"),
        "ACTION==\"add\"\n",
    )
    .unwrap();
    fs::write(
        xdg_autostart_directory(&xdg_root).join("tampered.desktop"),
        format!(
            "{GENERATED_MARKER}\n{HOOK_SHA256_PREFIX}{}\n[Desktop Entry]\n",
            "0".repeat(64)
        ),
    )
    .unwrap();
    fs::write(
        cron_d_directory(&etc_root).join("system-job"),
        "0 * * * * root /bin/true\n",
    )
    .unwrap();

    let listed = list_installed_hooks(&HookRoots {
        omarchy_config: Some(omarchy_root),
        networkmanager_config: Some(nm_root),
        udev_config: Some(udev_root),
        xdg_config_home: Some(xdg_root),
        networkd_dispatcher_root: Some(nd_root),
        cron_etc_root: Some(etc_root),
    })
    .unwrap();

    let summary: Vec<(HookKind, &str, Option<NetworkdState>)> = listed
        .iter()
        .map(|entry| (entry.kind, entry.name.as_str(), entry.state))
        .collect();
    assert_eq!(
        summary,
        vec![
            (HookKind::OmarchyThemeSet, "execute-theme", None),
            (HookKind::NetworkManagerDispatcher, "execute-nm", None),
            (HookKind::UdevRule, "99-execute-usb", None),
            (HookKind::XdgAutostart, "execute-watch", None),
            (
                HookKind::NetworkdDispatcher,
                "execute-networkd",
                Some(NetworkdState::Degraded)
            ),
            (HookKind::CronD, "execute-nightly", None),
        ]
    );
    for entry in &listed {
        assert_eq!(entry.sha256.len(), 64);
        assert!(entry.path.is_file());
    }
}

#[cfg(unix)]
#[test]
fn new_hook_file_modes_and_symlink_refusal_are_enforced() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempdir().unwrap();
    let udev = render_udev_rule(&udev_spec("sha256:111111")).unwrap();
    let xdg = render_xdg_autostart(&autostart_spec("sha256:111111")).unwrap();
    let nd = render_networkd_dispatcher(&networkd_spec(NetworkdState::Routable, "sha256:111111"))
        .unwrap();
    let cron = render_cron_d(&cron_spec("sha256:111111")).unwrap();

    assert!(install_hook(root.path(), &udev).unwrap().is_installed());
    assert!(install_hook(root.path(), &xdg).unwrap().is_installed());
    assert!(install_hook(root.path(), &nd).unwrap().is_installed());
    assert!(install_hook(root.path(), &cron).unwrap().is_installed());

    let mode_of = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        mode_of(&udev_rules_directory(root.path()).join(&udev.file.file_name)),
        0o644
    );
    assert_eq!(
        mode_of(&xdg_autostart_directory(root.path()).join(&xdg.file.file_name)),
        0o644
    );
    assert_eq!(
        mode_of(
            &networkd_dispatcher_directory(root.path(), NetworkdState::Routable)
                .join(&nd.file.file_name)
        ),
        0o755
    );
    assert_eq!(
        mode_of(&cron_d_directory(root.path()).join(&cron.file.file_name)),
        0o644
    );

    // Symlink target holding genuine Execute bytes is still refused and never followed.
    let link_root = root.path().join("links");
    let rules_dir = udev_rules_directory(&link_root);
    fs::create_dir_all(&rules_dir).unwrap();
    let outside = root.path().join("outside.rules");
    fs::write(&outside, &udev.file.contents).unwrap();
    let link_path = rules_dir.join(&udev.file.file_name);
    std::os::unix::fs::symlink(&outside, &link_path).unwrap();

    assert!(install_hook(&link_root, &udev).is_err());
    assert!(uninstall_hook(HookKind::UdevRule, &udev.name, &link_root).is_err());
    assert!(fs::symlink_metadata(&link_path)
        .unwrap()
        .file_type()
        .is_symlink());
    assert!(outside.exists());

    let listed = list_installed_hooks(&HookRoots {
        udev_config: Some(link_root),
        ..HookRoots::default()
    })
    .unwrap();
    assert!(listed.is_empty());
}
