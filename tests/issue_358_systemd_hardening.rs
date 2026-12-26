#![cfg(feature = "tooling")]

use flow::manifest::Registry;
use flow::service_deployment::{
    render_for_workflow_with_hardening, HardeningMode, ServiceFormat, WorkflowServiceRequest,
};
use serde_json::json;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Command;
use tempfile::tempdir;

const FULL_DERIVED_DEFAULTS: &[&str] = &[
    "PrivateTmp=yes",
    "PrivateDevices=yes",
    "ProtectKernelTunables=yes",
    "ProtectKernelModules=yes",
    "ProtectControlGroups=yes",
    "RestrictNamespaces=yes",
    "LockPersonality=yes",
    "RestrictRealtime=yes",
    "SystemCallArchitectures=native",
    "UMask=0077",
];

const NO_PRIVILEGE_DIRECTIVES: &[&str] = &[
    "NoNewPrivileges=yes",
    "CapabilityBoundingSet=",
    "RestrictSUIDSGID=yes",
];

const BASELINE_DIRECTIVES: &[&str] = &[
    "PrivateTmp=yes",
    "ProtectKernelTunables=yes",
    "ProtectKernelModules=yes",
    "ProtectControlGroups=yes",
    "LockPersonality=yes",
];

fn manifest_json(name: &str, binary: &str, capabilities: &[&str], effects: &[&str]) -> String {
    json!({
        "name": name,
        "description": format!("Test applet {name}"),
        "binary": binary,
        "cacheable": false,
        "parameters": {},
        "arguments": [],
        "contract": {
            "version": 1,
            "backend": "command",
            "lifecycle": { "kind": "oneshot" },
            "output": { "type": "text", "encoding": "raw" },
            "capabilities": capabilities,
            "effects": effects
        }
    })
    .to_string()
}

fn test_registry() -> Registry {
    let reader = manifest_json(
        "reader",
        "cat",
        &["process.exec", "filesystem.read"],
        &["filesystem.read"],
    );
    let writer = manifest_json(
        "writer",
        "writer",
        &["process.exec", "filesystem.write"],
        &["filesystem.write"],
    );
    let fetcher = manifest_json(
        "fetcher",
        "fetcher",
        &["process.exec", "network.connect"],
        &["network.connect"],
    );
    let runner = manifest_json("runner", "runner", &["process.exec"], &["process.exec"]);
    let sudo = manifest_json("elevate", "sudo", &["process.exec"], &["process.exec"]);
    Registry::from_sources(&[reader, writer, fetcher, runner, sudo]).unwrap()
}

fn has_line(unit: &str, expected: &str) -> bool {
    unit.lines().any(|line| line == expected)
}

fn assert_lines(unit: &str, expected: &[&str]) {
    for directive in expected {
        assert!(
            has_line(unit, directive),
            "expected directive `{directive}` in unit:\n{unit}"
        );
    }
}

fn render_unit(
    format: ServiceFormat,
    workflow_source: &str,
    policy: Option<serde_json::Value>,
    registry: &Registry,
    hardening: HardeningMode,
    label: &str,
) -> String {
    let dir = tempdir().unwrap();
    let workflow = dir.path().join("task.program");
    fs::write(&workflow, workflow_source).unwrap();
    let work = dir.path().join("work");
    fs::create_dir(&work).unwrap();
    let policy_path = policy.map(|value| {
        let path = dir.path().join("policy.json");
        fs::write(&path, value.to_string()).unwrap();
        path
    });
    let executable = std::env::current_exe().unwrap();
    let inputs = BTreeMap::new();
    let arguments: Vec<String> = Vec::new();
    render_for_workflow_with_hardening(
        &WorkflowServiceRequest {
            format,
            workflow_path: &workflow,
            executable: &executable,
            working_directory: &work,
            manifest_directory: None,
            execution_mode: None,
            capability_policy: policy_path.as_deref(),
            data_flow_policy: None,
            child_environment_allowlist: None,
            answers_file: None,
            label: Some(label),
            inputs: &inputs,
            program_arguments: &arguments,
            persistent: false,
        },
        registry,
        hardening,
    )
    .unwrap_or_else(|error| panic!("render failed for {label}: {error:#}"))
}

fn systemd_analyze_available() -> bool {
    Command::new("systemd-analyze")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
}

fn verify_unit_file(path: &Path, user_mode: bool) {
    let mut command = Command::new("systemd-analyze");
    if user_mode {
        command.arg("--user");
    }
    let output = command.arg("verify").arg(path).output().unwrap();
    assert!(
        output.status.success(),
        "systemd-analyze {}verify {} failed:\nstdout:\n{}\nstderr:\n{}",
        if user_mode { "--user " } else { "" },
        path.display(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

fn verify_rendered_service(label: &str, contents: &str) {
    let dir = tempdir().unwrap();
    let service_path = dir.path().join(format!("{label}.service"));
    fs::write(&service_path, contents).unwrap();
    verify_unit_file(&service_path, false);
    verify_unit_file(&service_path, true);
}

fn verify_rendered_timer_pair(label: &str, contents: &str) {
    let marker = format!("\n# ---- service unit: save as {label}.service\n");
    let (timer, service) = contents
        .split_once(&marker)
        .expect("rendered timer output should contain service unit section");
    let dir = tempdir().unwrap();
    let timer_path = dir.path().join(format!("{label}.timer"));
    let service_path = dir.path().join(format!("{label}.service"));
    fs::write(&timer_path, timer).unwrap();
    fs::write(&service_path, service).unwrap();
    verify_unit_file(&timer_path, false);
    verify_unit_file(&service_path, false);
    verify_unit_file(&timer_path, true);
    verify_unit_file(&service_path, true);
}

#[test]
fn read_only_program_outside_home_gets_full_derived_sandbox() {
    let registry = test_registry();
    let unit = render_unit(
        ServiceFormat::Systemd,
        "every 5 minutes\n  read file \"/etc/hosts\" as hosts\n",
        Some(json!({
            "version": 1,
            "deny_privileged": true,
            "host": {
                "capabilities": ["filesystem.read"],
                "filesystem": { "read": ["/etc/hosts"] }
            },
            "applets": {}
        })),
        &registry,
        HardeningMode::Derived,
        "com.example.readonly",
    );

    assert_lines(&unit, NO_PRIVILEGE_DIRECTIVES);
    assert_lines(
        &unit,
        &[
            "PrivateNetwork=yes",
            "RestrictAddressFamilies=AF_UNIX",
            "ProtectSystem=strict",
            "ProtectHome=yes",
        ],
    );
    assert_lines(&unit, FULL_DERIVED_DEFAULTS);
    assert!(!unit.contains("ReadWritePaths="), "{unit}");
}

#[test]
fn read_only_program_touching_home_uses_protect_home_read_only() {
    let registry = test_registry();

    // Policy explicitly grants reading a home path.
    let with_policy = render_unit(
        ServiceFormat::Systemd,
        "every 5 minutes\n  reader\n",
        Some(json!({
            "version": 1,
            "deny_privileged": true,
            "applets": {
                "reader": {
                    "capabilities": ["filesystem.read"],
                    "filesystem": { "read": ["/home/example/notes.txt"] }
                }
            }
        })),
        &registry,
        HardeningMode::Derived,
        "com.example.home-reader-policy",
    );
    assert_lines(&with_policy, NO_PRIVILEGE_DIRECTIVES);
    assert_lines(
        &with_policy,
        &[
            "PrivateNetwork=yes",
            "RestrictAddressFamilies=AF_UNIX",
            "ProtectSystem=strict",
            "ProtectHome=read-only",
        ],
    );
    assert_lines(&with_policy, FULL_DERIVED_DEFAULTS);
    assert!(!with_policy.contains("ReadWritePaths="), "{with_policy}");

    // Without a policy, a filesystem.read applet has unresolved read paths, so
    // ProtectHome stays read-only rather than blocking home access.
    let without_policy = render_unit(
        ServiceFormat::Systemd,
        "every 5 minutes\n  reader\n",
        None,
        &registry,
        HardeningMode::Derived,
        "com.example.home-reader-plan",
    );
    assert_lines(&without_policy, NO_PRIVILEGE_DIRECTIVES);
    assert_lines(
        &without_policy,
        &[
            "PrivateNetwork=yes",
            "RestrictAddressFamilies=AF_UNIX",
            "ProtectSystem=strict",
            "ProtectHome=read-only",
        ],
    );
    assert_lines(&without_policy, FULL_DERIVED_DEFAULTS);
    assert!(
        !without_policy.contains("ReadWritePaths="),
        "{without_policy}"
    );
}

#[test]
fn file_write_program_scopes_read_write_paths_and_protect_home() {
    let registry = test_registry();
    let outside_home_dir = tempdir().unwrap();
    let write_root = outside_home_dir.path().join("state");
    fs::create_dir(&write_root).unwrap();
    let canonical_root = fs::canonicalize(&write_root).unwrap();

    let with_policy = render_unit(
        ServiceFormat::Systemd,
        "every 5 minutes\n  writer\n",
        Some(json!({
            "version": 1,
            "deny_privileged": true,
            "applets": {
                "writer": {
                    "capabilities": ["filesystem.write"],
                    "filesystem": { "write": [write_root.display().to_string()] }
                }
            }
        })),
        &registry,
        HardeningMode::Derived,
        "com.example.writer",
    );
    assert_lines(&with_policy, NO_PRIVILEGE_DIRECTIVES);
    assert_lines(
        &with_policy,
        &[
            "PrivateNetwork=yes",
            "RestrictAddressFamilies=AF_UNIX",
            "ProtectSystem=strict",
            "ProtectHome=yes",
        ],
    );
    assert!(
        has_line(
            &with_policy,
            &format!("ReadWritePaths=\"{}\"", canonical_root.display())
        ),
        "{with_policy}"
    );
    assert_lines(&with_policy, FULL_DERIVED_DEFAULTS);

    // Home write path switches ProtectHome to read-only so ReadWritePaths can punch through.
    let home_writer = render_unit(
        ServiceFormat::Systemd,
        "every 5 minutes\n  writer\n",
        Some(json!({
            "version": 1,
            "deny_privileged": true,
            "applets": {
                "writer": {
                    "capabilities": ["filesystem.write"],
                    "filesystem": { "write": ["/home/example/output"] }
                }
            }
        })),
        &registry,
        HardeningMode::Derived,
        "com.example.home-writer",
    );
    assert_lines(
        &home_writer,
        &[
            "ProtectSystem=strict",
            "ProtectHome=read-only",
            "ReadWritePaths=\"/home/example/output\"",
        ],
    );

    // Static save path without a policy derives ProtectSystem=strict and ReadWritePaths=.
    let canonical_dir = fs::canonicalize(outside_home_dir.path()).unwrap();
    let save_target = canonical_dir.join("report.json");
    let from_plan = render_unit(
        ServiceFormat::Systemd,
        &format!(
            "every 5 minutes\n  then encode \"body\" as json\n  then save to \"{}\"\n",
            save_target.display()
        ),
        None,
        &registry,
        HardeningMode::Derived,
        "com.example.plan-writer",
    );
    assert_lines(&from_plan, NO_PRIVILEGE_DIRECTIVES);
    assert_lines(
        &from_plan,
        &[
            "PrivateNetwork=yes",
            "RestrictAddressFamilies=AF_UNIX",
            "ProtectSystem=strict",
            "ProtectHome=yes",
        ],
    );
    assert!(
        has_line(
            &from_plan,
            &format!("ReadWritePaths=\"{}\"", save_target.display())
        ),
        "{from_plan}"
    );
    assert_lines(&from_plan, FULL_DERIVED_DEFAULTS);
}

#[test]
fn network_program_allows_ip_address_families_without_private_network() {
    let registry = test_registry();

    let with_policy = render_unit(
        ServiceFormat::Systemd,
        "every 5 minutes\n  fetcher\n",
        Some(json!({
            "version": 1,
            "deny_privileged": true,
            "applets": {
                "fetcher": {
                    "capabilities": ["network.connect"],
                    "network": true
                }
            }
        })),
        &registry,
        HardeningMode::Derived,
        "com.example.network-policy",
    );
    assert!(!with_policy.contains("PrivateNetwork="), "{with_policy}");
    assert_lines(&with_policy, NO_PRIVILEGE_DIRECTIVES);
    assert_lines(
        &with_policy,
        &[
            "RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6",
            "ProtectSystem=strict",
            "ProtectHome=yes",
        ],
    );
    assert_lines(&with_policy, FULL_DERIVED_DEFAULTS);

    let from_plan = render_unit(
        ServiceFormat::Systemd,
        "every 5 minutes\n  fetcher\n",
        None,
        &registry,
        HardeningMode::Derived,
        "com.example.network-plan",
    );
    assert!(!from_plan.contains("PrivateNetwork="), "{from_plan}");
    assert_lines(&from_plan, NO_PRIVILEGE_DIRECTIVES);
    assert_lines(
        &from_plan,
        &[
            "RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6",
            "ProtectSystem=strict",
            "ProtectHome=yes",
        ],
    );
    assert_lines(&from_plan, FULL_DERIVED_DEFAULTS);
}

#[test]
fn process_only_program_gets_strict_sandbox_without_network_or_writes() {
    let registry = test_registry();
    let unit = render_unit(
        ServiceFormat::Systemd,
        "every 5 minutes\n  runner\n",
        Some(json!({
            "version": 1,
            "deny_privileged": true,
            "applets": {
                "runner": {
                    "capabilities": ["process.exec"]
                }
            }
        })),
        &registry,
        HardeningMode::Derived,
        "com.example.process-only",
    );

    assert_lines(&unit, NO_PRIVILEGE_DIRECTIVES);
    assert_lines(
        &unit,
        &[
            "PrivateNetwork=yes",
            "RestrictAddressFamilies=AF_UNIX",
            "ProtectSystem=strict",
            "ProtectHome=yes",
        ],
    );
    assert_lines(&unit, FULL_DERIVED_DEFAULTS);
    assert!(!unit.contains("ReadWritePaths="), "{unit}");

    // Same derivation holds from the effect plan alone.
    let from_plan = render_unit(
        ServiceFormat::Systemd,
        "every 5 minutes\n  runner\n",
        None,
        &registry,
        HardeningMode::Derived,
        "com.example.process-only-plan",
    );
    assert_lines(&from_plan, NO_PRIVILEGE_DIRECTIVES);
    assert_lines(
        &from_plan,
        &[
            "PrivateNetwork=yes",
            "RestrictAddressFamilies=AF_UNIX",
            "ProtectSystem=strict",
            "ProtectHome=yes",
        ],
    );
    assert_lines(&from_plan, FULL_DERIVED_DEFAULTS);
    assert!(!from_plan.contains("ReadWritePaths="), "{from_plan}");
}

#[test]
fn undeclared_step_degrades_to_baseline_and_names_the_step() {
    let registry = test_registry();
    let unit = render_unit(
        ServiceFormat::Systemd,
        "every 5 minutes\n  run \"/opt/unlisted-tool\"\n",
        Some(json!({
            "version": 1,
            "deny_privileged": true,
            "applets": {}
        })),
        &registry,
        HardeningMode::Derived,
        "com.example.undeclared",
    );

    assert!(
        unit.contains("# baseline forced by: line 2: /opt/unlisted-tool has no declared effects\n"),
        "{unit}"
    );
    assert_lines(&unit, BASELINE_DIRECTIVES);
    for omitted in [
        "NoNewPrivileges=",
        "CapabilityBoundingSet=",
        "RestrictSUIDSGID=",
        "PrivateNetwork=",
        "RestrictAddressFamilies=",
        "ProtectSystem=",
        "ReadWritePaths=",
        "ProtectHome=",
    ] {
        assert!(
            !unit.contains(omitted),
            "unexpected `{omitted}` in:\n{unit}"
        );
    }
}

#[test]
fn privileged_program_without_deny_privileged_omits_privilege_restrictions() {
    let registry = test_registry();
    let unit = render_unit(
        ServiceFormat::Systemd,
        "every 5 minutes\n  elevate\n",
        Some(json!({
            "version": 1,
            "deny_privileged": false,
            "applets": {
                "elevate": {
                    "capabilities": ["process.exec"]
                }
            }
        })),
        &registry,
        HardeningMode::Derived,
        "com.example.privileged",
    );

    for omitted in [
        "NoNewPrivileges=",
        "CapabilityBoundingSet=",
        "RestrictSUIDSGID=",
    ] {
        assert!(
            !unit.contains(omitted),
            "unexpected `{omitted}` in:\n{unit}"
        );
    }
    assert_lines(&unit, FULL_DERIVED_DEFAULTS);
}

#[test]
fn generated_units_pass_systemd_analyze_verify_when_available() {
    if !systemd_analyze_available() {
        eprintln!("skipping: systemd-analyze is not available");
        return;
    }

    let registry = test_registry();
    let data_dir = tempdir().unwrap();
    let write_root = data_dir.path().join("data");
    fs::create_dir(&write_root).unwrap();

    let readonly = render_unit(
        ServiceFormat::Systemd,
        "every 5 minutes\n  read file \"/etc/hosts\" as hosts\n",
        Some(json!({
            "version": 1,
            "deny_privileged": true,
            "host": {
                "capabilities": ["filesystem.read"],
                "filesystem": { "read": ["/etc/hosts"] }
            },
            "applets": {}
        })),
        &registry,
        HardeningMode::Derived,
        "com.example.readonly",
    );
    verify_rendered_service("com.example.readonly", &readonly);

    let writer = render_unit(
        ServiceFormat::Systemd,
        "every 5 minutes\n  writer\n",
        Some(json!({
            "version": 1,
            "deny_privileged": true,
            "applets": {
                "writer": {
                    "capabilities": ["filesystem.write"],
                    "filesystem": { "write": [write_root.display().to_string()] }
                }
            }
        })),
        &registry,
        HardeningMode::Derived,
        "com.example.writer",
    );
    verify_rendered_service("com.example.writer", &writer);

    let network = render_unit(
        ServiceFormat::Systemd,
        "every 5 minutes\n  fetcher\n",
        Some(json!({
            "version": 1,
            "deny_privileged": true,
            "applets": {
                "fetcher": {
                    "capabilities": ["network.connect"],
                    "network": true
                }
            }
        })),
        &registry,
        HardeningMode::Derived,
        "com.example.network",
    );
    verify_rendered_service("com.example.network", &network);

    let process = render_unit(
        ServiceFormat::Systemd,
        "every 5 minutes\n  runner\n",
        Some(json!({
            "version": 1,
            "deny_privileged": true,
            "applets": {
                "runner": {
                    "capabilities": ["process.exec"]
                }
            }
        })),
        &registry,
        HardeningMode::Derived,
        "com.example.process",
    );
    verify_rendered_service("com.example.process", &process);

    let timer = render_unit(
        ServiceFormat::SystemdTimer,
        "on schedule \"30 9 * * 1-5\"\n  runner\n",
        Some(json!({
            "version": 1,
            "deny_privileged": true,
            "applets": {
                "runner": {
                    "capabilities": ["process.exec"]
                }
            }
        })),
        &registry,
        HardeningMode::Derived,
        "com.example.timer",
    );
    verify_rendered_timer_pair("com.example.timer", &timer);
}
