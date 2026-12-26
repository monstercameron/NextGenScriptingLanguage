//! Integration tests for issue #343: `system.restart_required` combining reboot marker files,
//! kernel module trees and pacman/dpkg kernel packages, named-state service flags, deleted
//! `/proc/<pid>/maps` entries, and `needrestart -b` batch output.

use flow::applets::{execute_in_cwd, AppletErrorKind};
use flow::manifest::Registry;
use flow::named_state;
use flow::restart_required::{
    assess_with_options, parse_needrestart_batch, AssessOptions, Outcome, Reason,
};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

fn args(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

fn write_file(root: &Path, rel: &str, body: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

fn manifest_path(file: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("manifests")
        .join(file)
}

fn call_restart_required(cwd: &Path, arguments: Value) -> Value {
    execute_in_cwd("system.restart_required", &args(arguments), &[], cwd).unwrap()
}

#[test]
fn named_state_service_flags_are_detected_via_applet() {
    let root = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();

    named_state::flag_set(state.path(), "restart-waybar-required").unwrap();
    named_state::flag_set(state.path(), "restart-pipewire-required").unwrap();
    // Unrelated flag must not trigger a restart reason.
    named_state::flag_set(state.path(), "other-state-flag").unwrap();

    // Fixture roots stay isolated when state_dir is omitted.
    let isolated = call_restart_required(root.path(), json!({ "root": root.path() }));
    assert_eq!(isolated["outcome"], json!("none"));
    assert_eq!(isolated["restart_required"], json!(false));
    assert_eq!(isolated["reasons"], json!([]));

    // Passing state_dir surfaces restart-<service>-required flags deterministically.
    let flagged = call_restart_required(
        root.path(),
        json!({
            "root": root.path(),
            "state_dir": state.path(),
        }),
    );
    assert_eq!(flagged["outcome"], json!("restart"));
    assert_eq!(flagged["reboot_required"], json!(false));
    assert_eq!(flagged["restart_required"], json!(true));
    assert_eq!(
        flagged["reasons"],
        json!([
            {
                "kind": "service_flag",
                "service": "pipewire",
                "flag": "restart-pipewire-required",
            },
            {
                "kind": "service_flag",
                "service": "waybar",
                "flag": "restart-waybar-required",
            },
        ])
    );
}

#[test]
fn arch_pacman_kernel_mismatch_and_match_fixtures() {
    let root = tempfile::tempdir().unwrap();
    write_file(root.path(), "proc/sys/kernel/osrelease", "6.8.1-arch1-1\n");
    // Non-kernel packages starting with "linux" must be ignored.
    write_file(
        root.path(),
        "var/lib/pacman/local/linux-firmware-20240513-1/desc",
        "%NAME%\nlinux-firmware\n\n%VERSION%\n20240513-1\n",
    );
    write_file(
        root.path(),
        "var/lib/pacman/local/linux-headers-6.9.2.arch1-1/desc",
        "%NAME%\nlinux-headers\n\n%VERSION%\n6.9.2.arch1-1\n",
    );
    write_file(
        root.path(),
        "var/lib/pacman/local/linux-api-headers-6.8-1/desc",
        "%NAME%\nlinux-api-headers\n\n%VERSION%\n6.8-1\n",
    );
    write_file(
        root.path(),
        "var/lib/pacman/local/linux-6.9.2.arch1-1/desc",
        "%NAME%\nlinux\n\n%VERSION%\n6.9.2.arch1-1\n",
    );
    write_file(
        root.path(),
        "var/lib/pacman/local/linux-6.9.2.arch1-1/files",
        "%FILES%\nusr/\nusr/lib/\nusr/lib/modules/\nusr/lib/modules/6.9.2-arch1-1/\nusr/lib/modules/6.9.2-arch1-1/modules.builtin\n",
    );

    let mismatch = call_restart_required(root.path(), json!({ "root": root.path() }));
    assert_eq!(mismatch["outcome"], json!("reboot"));
    assert_eq!(mismatch["reboot_required"], json!(true));
    assert_eq!(mismatch["restart_required"], json!(false));
    assert_eq!(
        mismatch["reasons"],
        json!([
            {
                "kind": "kernel_package",
                "manager": "pacman",
                "package": "linux",
                "running": "6.8.1-arch1-1",
                "installed": "6.9.2-arch1-1",
                "reboot_required": true,
            }
        ])
    );

    // Overriding running_kernel to match the installed release clears the mismatch.
    let matched = call_restart_required(
        root.path(),
        json!({
            "root": root.path(),
            "running_kernel": "6.9.2-arch1-1",
        }),
    );
    assert_eq!(matched["outcome"], json!("none"));
    assert_eq!(matched["reboot_required"], json!(false));
    assert_eq!(matched["reasons"], json!([]));

    // Desc-only fixture without a sibling files list still detects matching Arch version format.
    let desc_only = tempfile::tempdir().unwrap();
    write_file(
        desc_only.path(),
        "var/lib/pacman/local/linux-6.9.2.arch1-1/desc",
        "%NAME%\nlinux\n\n%VERSION%\n6.9.2.arch1-1\n",
    );
    let desc_match = assess_with_options(
        desc_only.path(),
        &AssessOptions {
            running_kernel: Some("6.9.2-arch1-1"),
            ..AssessOptions::default()
        },
    );
    assert_eq!(desc_match.outcome, Outcome::None);
    assert!(desc_match.reasons.is_empty());

    let desc_mismatch = assess_with_options(
        desc_only.path(),
        &AssessOptions {
            running_kernel: Some("6.9.1-arch1-1"),
            ..AssessOptions::default()
        },
    );
    assert_eq!(desc_mismatch.outcome, Outcome::Reboot);
    assert_eq!(
        desc_mismatch.reasons,
        vec![Reason::KernelPackage {
            manager: "pacman".to_string(),
            package: "linux".to_string(),
            running: "6.9.1-arch1-1".to_string(),
            installed: "6.9.2.arch1-1".to_string(),
            reboot_required: true,
        }]
    );
}

#[test]
fn debian_dpkg_and_reboot_required_marker_with_pkgs() {
    let root = tempfile::tempdir().unwrap();
    write_file(
        root.path(),
        "proc/sys/kernel/osrelease",
        "6.8.0-40-generic\n",
    );
    write_file(
        root.path(),
        "var/run/reboot-required",
        "*** System restart required ***\n",
    );
    write_file(
        root.path(),
        "var/run/reboot-required.pkgs",
        "linux-image-6.8.0-45-generic\nlinux-base\n",
    );
    write_file(
        root.path(),
        "var/lib/dpkg/status",
        "\
Package: linux-image-generic
Status: install ok installed
Version: 6.8.0-45.45

Package: linux-image-6.8.0-30-generic
Status: deinstall ok config-files
Version: 6.8.0-30.30

Package: linux-image-6.8.0-40-generic
Status: install ok installed
Version: 6.8.0-40.40

Package: linux-image-6.8.0-45-generic
Status: install ok installed
Version: 6.8.0-45.45

Package: linux-image-6.8.0-50-generic-dbg
Status: install ok installed
Version: 6.8.0-50.50
",
    );

    let out = call_restart_required(root.path(), json!({ "root": root.path() }));
    assert_eq!(out["outcome"], json!("reboot"));
    assert_eq!(out["reboot_required"], json!(true));
    assert_eq!(out["restart_required"], json!(false));
    assert_eq!(
        out["reasons"],
        json!([
            {
                "kind": "reboot_flag",
                "path": "var/run/reboot-required",
                "packages": ["linux-image-6.8.0-45-generic", "linux-base"],
                "packages_truncated": false,
            },
            {
                "kind": "kernel_package",
                "manager": "dpkg",
                "package": "linux-image-6.8.0-45-generic",
                "running": "6.8.0-40-generic",
                "installed": "6.8.0-45-generic",
                "reboot_required": true,
            },
        ])
    );

    // After rebooting into the newest kernel, keeping the older fallback image is clean.
    let after_reboot = tempfile::tempdir().unwrap();
    write_file(
        after_reboot.path(),
        "var/lib/dpkg/status",
        "\
Package: linux-image-6.8.0-40-generic
Status: install ok installed
Version: 6.8.0-40.40

Package: linux-image-6.8.0-45-generic
Status: install ok installed
Version: 6.8.0-45.45
",
    );
    let clean = assess_with_options(
        after_reboot.path(),
        &AssessOptions {
            running_kernel: Some("6.8.0-45-generic"),
            ..AssessOptions::default()
        },
    );
    assert_eq!(clean.outcome, Outcome::None);
    assert!(clean.reasons.is_empty());
}

#[test]
fn needrestart_batch_parser_and_applet_integration() {
    let batch = "NEEDRESTART-VER: 3.6\r\n\
NEEDRESTART-KCUR: 6.8.0-40-generic\r\n\
NEEDRESTART-KEXP: 6.8.0-45-generic\r\n\
NEEDRESTART-KSTA: 3\r\n\
NEEDRESTART-SVC: ssh.service\r\n\
NEEDRESTART-SVC: dbus.service\r\n\
NEEDRESTART-SVC: ssh.service\r\n\
NEEDRESTART-SVC: user@1000.service\r\n";

    let parsed = parse_needrestart_batch(batch);
    assert_eq!(parsed.kernel_status, Some(3));
    assert_eq!(parsed.current_kernel.as_deref(), Some("6.8.0-40-generic"));
    assert_eq!(parsed.expected_kernel.as_deref(), Some("6.8.0-45-generic"));
    assert_eq!(
        parsed.services,
        vec![
            "dbus.service".to_string(),
            "ssh.service".to_string(),
            "user@1000.service".to_string(),
        ]
    );
    assert!(parsed.kernel_reboot_required());
    assert!(!parsed.services_truncated);

    let root = tempfile::tempdir().unwrap();
    let out = call_restart_required(
        root.path(),
        json!({
            "root": root.path(),
            "needrestart_output": batch,
        }),
    );
    assert_eq!(out["outcome"], json!("reboot"));
    assert_eq!(out["reboot_required"], json!(true));
    assert_eq!(out["restart_required"], json!(true));
    assert_eq!(out["needrestart"]["kernel_status"], json!(3));
    assert_eq!(
        out["needrestart"]["expected_kernel"],
        json!("6.8.0-45-generic")
    );
    assert_eq!(
        out["reasons"],
        json!([
            {
                "kind": "needrestart_kernel",
                "status": 3,
                "current": "6.8.0-40-generic",
                "expected": "6.8.0-45-generic",
                "reboot_required": true,
            },
            {
                "kind": "needrestart_service",
                "service": "dbus.service",
            },
            {
                "kind": "needrestart_service",
                "service": "ssh.service",
            },
            {
                "kind": "needrestart_service",
                "service": "user@1000.service",
            },
        ])
    );

    // KSTA 1 with services calls for restart only.
    let services_only = call_restart_required(
        root.path(),
        json!({
            "root": root.path(),
            "needrestart_output": "NEEDRESTART-KSTA: 1\nNEEDRESTART-SVC: cron.service\n",
        }),
    );
    assert_eq!(services_only["outcome"], json!("restart"));
    assert_eq!(services_only["reboot_required"], json!(false));
    assert_eq!(services_only["restart_required"], json!(true));
    assert_eq!(
        services_only["reasons"],
        json!([{ "kind": "needrestart_service", "service": "cron.service" }])
    );

    // KSTA 1 with no services is clean.
    let clean = call_restart_required(
        root.path(),
        json!({
            "root": root.path(),
            "needrestart_output": "NEEDRESTART-KSTA: 1\n",
        }),
    );
    assert_eq!(clean["outcome"], json!("none"));
    assert_eq!(clean["reasons"], json!([]));
}

#[test]
fn deleted_mappings_in_proc_maps_trigger_restart() {
    let root = tempfile::tempdir().unwrap();
    write_file(root.path(), "proc/420/comm", "Hyprland\n");
    write_file(
        root.path(),
        "proc/420/maps",
        "\
7f10-7f20 r-xp 00000000 08:01 100 /usr/lib/libwlroots-0.18.so (deleted)
7f30-7f40 rw-s 00000000 00:01 101 /memfd:wayland-cursor (deleted)
7f50-7f60 rw-s 00000000 00:05 102 /dev/shm/wl-shm (deleted)
7f70-7f80 rw-s 00000000 00:04 103 /SYSV00000001 (deleted)
7f90-7fa0 r-xp 00000000 08:01 104 /usr/lib/libc.so.6
",
    );

    let out = call_restart_required(root.path(), json!({ "root": root.path() }));
    assert_eq!(out["outcome"], json!("restart"));
    assert_eq!(out["reboot_required"], json!(false));
    assert_eq!(out["restart_required"], json!(true));
    assert_eq!(
        out["reasons"],
        json!([
            {
                "kind": "replaced_binary",
                "pid": 420,
                "command": "Hyprland",
                "path": "/usr/lib/libwlroots-0.18.so",
            }
        ])
    );
}

#[test]
fn omarchy_update_restart_decision_flow() {
    // 1. Clean machine -> none.
    let root = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let clean = call_restart_required(
        root.path(),
        json!({ "root": root.path(), "state_dir": state.path() }),
    );
    assert_eq!(clean["outcome"], json!("none"));

    // 2. Service restart flag -> restart.
    named_state::flag_set(state.path(), "restart-hyprland-required").unwrap();
    let service = call_restart_required(
        root.path(),
        json!({ "root": root.path(), "state_dir": state.path() }),
    );
    assert_eq!(service["outcome"], json!("restart"));
    assert_eq!(service["restart_required"], json!(true));
    assert_eq!(service["reboot_required"], json!(false));

    // 3. Replaced Hyprland library added -> still restart, both reasons present.
    write_file(root.path(), "proc/777/comm", "Hyprland\n");
    write_file(
        root.path(),
        "proc/777/maps",
        "7f00-7f10 r-xp 0 08:01 99 /usr/lib/libhyprlang.so (deleted)\n",
    );
    let binary = call_restart_required(
        root.path(),
        json!({ "root": root.path(), "state_dir": state.path() }),
    );
    assert_eq!(binary["outcome"], json!("restart"));
    assert_eq!(binary["reasons"].as_array().unwrap().len(), 2);

    // 4. Upgraded Arch kernel added -> reboot outranks both service flag and replaced binary.
    write_file(root.path(), "proc/sys/kernel/osrelease", "6.11.5-arch1-1\n");
    write_file(
        root.path(),
        "var/lib/pacman/local/linux-6.11.8.arch1-1/desc",
        "%NAME%\nlinux\n\n%VERSION%\n6.11.8.arch1-1\n",
    );
    let reboot = call_restart_required(
        root.path(),
        json!({ "root": root.path(), "state_dir": state.path() }),
    );
    assert_eq!(reboot["outcome"], json!("reboot"));
    assert_eq!(reboot["reboot_required"], json!(true));
    assert_eq!(reboot["restart_required"], json!(true));
    assert_eq!(reboot["reasons"].as_array().unwrap().len(), 3);
}

#[test]
fn invalid_applet_arguments_are_refused() {
    let root = tempfile::tempdir().unwrap();
    let cases = [
        json!({ "root": "relative/root" }),
        json!({ "root": root.path(), "state_dir": "relative/state" }),
        json!({ "root": root.path(), "running_kernel": 123 }),
        json!({ "root": root.path(), "needrestart_output": true }),
        json!({ "root": root.path(), "check_needrestart": "yes" }),
        json!({ "root": root.path(), "include_state_flags": "yes" }),
    ];
    for case in cases {
        let err = execute_in_cwd(
            "system.restart_required",
            &args(case.clone()),
            &[],
            root.path(),
        )
        .expect_err(&format!("expected invalid input for {case}"));
        assert_eq!(err.kind, AppletErrorKind::Permanent, "case: {case}");
        assert_eq!(err.code, "invalid_request", "case: {case}");
    }
}

#[test]
fn manifest_is_valid_and_ports_match_parameters() {
    let raw = fs::read_to_string(manifest_path("core.system_restart_required.json")).unwrap();
    let registry = Registry::from_sources(&[raw.clone()]).unwrap();
    assert!(registry.resolve("system.restart_required").is_ok());

    let value: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(value["name"], json!("system.restart_required"));

    let params = value["parameters"].as_object().unwrap();
    for key in ["state_dir", "running_kernel", "needrestart_output"] {
        assert_eq!(
            params[key]["type"],
            json!("string"),
            "parameter {key} should have type string"
        );
    }

    let param_keys: BTreeSet<_> = params.keys().cloned().collect();
    let input_keys: BTreeSet<_> = value["contract"]["ports"]["inputs"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    assert_eq!(param_keys, input_keys);

    let mut expected_output_schema = value["contract"]["output"].clone();
    expected_output_schema
        .as_object_mut()
        .unwrap()
        .remove("encoding");
    assert_eq!(
        value["contract"]["ports"]["outputs"]["value"]["schema"],
        expected_output_schema
    );
    assert_eq!(
        value["contract"]["capabilities"],
        json!(["filesystem.read"])
    );
    assert_eq!(value["contract"]["effects"], json!(["filesystem.read"]));
}
