//! Tests for issue #321: validated drop-in install profiles, staged validation,
//! atomic install with idempotency, symlink/traversal refusal, omarchy-dev-link
//! sudoers flow, and manifest contract validation.

use flow::applets::execute_in_cwd;
use flow::ast::{Connection, StepKind, Value as AstValue};
use flow::contracts::{effect_category, AppletBackend};
use flow::manifest::Registry;
use flow::privilege::dropin::{
    install_dropin_with_options, profile_for_path, reload_action_argv, sha256_hex, Failure,
    Rollback, DROPIN_PROFILES,
};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use tempfile::tempdir;

fn args_map(value: Value) -> Map<String, Value> {
    value.as_object().cloned().expect("args must be an object")
}

fn ast_to_json(value: &AstValue) -> Value {
    match value {
        AstValue::String(text) => Value::String(text.clone()),
        AstValue::Integer(number) => Value::Number((*number).into()),
        AstValue::Number(number) => Value::Number(number.clone()),
        AstValue::Bool(flag) => Value::Bool(*flag),
        AstValue::List(items) => Value::Array(items.iter().map(ast_to_json).collect()),
        AstValue::Record(fields) => Value::Object(
            fields
                .iter()
                .map(|(key, item)| (key.clone(), ast_to_json(item)))
                .collect(),
        ),
        AstValue::Null => Value::Null,
        AstValue::Reference(reference) => {
            panic!("example values must be literals, found reference {reference:?}")
        }
    }
}

#[cfg(unix)]
fn write_executable_script(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn builtin_dropin_profiles_cover_all_expected_directories() {
    let names: Vec<&str> = DROPIN_PROFILES.iter().map(|item| item.name).collect();
    assert_eq!(
        names,
        vec![
            "sudoers.d",
            "sshd_config.d",
            "sysctl.d",
            "udev/rules.d",
            "systemd/system",
            "netplan",
        ]
    );

    let sudoers = profile_for_path(Path::new("/etc/sudoers.d/omarchy-dev-link")).unwrap();
    assert_eq!(sudoers.name, "sudoers.d");
    assert_eq!(sudoers.validate_argv, ["visudo", "-cf"]);
    assert!(sudoers.validate_appends_path);
    assert!(sudoers.reload_commands.is_empty());
    assert_eq!(sudoers.default_mode, Some("0440"));
    assert!(sudoers.forbid_dots_in_name);

    let sshd = profile_for_path(Path::new("/etc/ssh/sshd_config.d/50-local.conf")).unwrap();
    assert_eq!(sshd.name, "sshd_config.d");
    assert_eq!(sshd.validate_argv, ["sshd", "-t", "-f"]);
    assert!(sshd.validate_appends_path);
    assert_eq!(sshd.reload_commands, [&["systemctl", "reload", "ssh"][..]]);
    assert_eq!(sshd.default_mode, Some("0644"));

    let sysctl = profile_for_path(Path::new("/etc/sysctl.d/99-tuning.conf")).unwrap();
    assert_eq!(sysctl.name, "sysctl.d");
    assert!(sysctl.validate_argv.is_empty());
    assert_eq!(sysctl.reload_commands, [&["sysctl", "--system"][..]]);
    assert_eq!(sysctl.default_mode, Some("0644"));

    let udev = profile_for_path(Path::new("/etc/udev/rules.d/60-device.rules")).unwrap();
    assert_eq!(udev.name, "udev/rules.d");
    assert_eq!(udev.validate_argv, ["udevadm", "verify"]);
    assert!(udev.validate_appends_path);
    assert_eq!(
        udev.reload_commands,
        [
            &["udevadm", "control", "--reload"][..],
            &["udevadm", "trigger"][..],
        ]
    );

    let systemd_unit = profile_for_path(Path::new("/etc/systemd/system/demo.service")).unwrap();
    assert_eq!(systemd_unit.name, "systemd/system");
    assert_eq!(systemd_unit.validate_argv, ["systemd-analyze", "verify"]);
    assert!(systemd_unit.validate_appends_path);
    assert_eq!(
        systemd_unit.reload_commands,
        [&["systemctl", "daemon-reload"][..]]
    );

    let systemd_override = profile_for_path(Path::new(
        "/etc/systemd/system/demo.service.d/override.conf",
    ))
    .unwrap();
    assert_eq!(systemd_override.name, "systemd/system");

    let netplan = profile_for_path(Path::new("/etc/netplan/01-netcfg.yaml")).unwrap();
    assert_eq!(netplan.name, "netplan");
    assert_eq!(netplan.validate_argv, ["netplan", "generate"]);
    assert!(!netplan.validate_appends_path);
    assert_eq!(netplan.default_mode, Some("0600"));

    // Relative fixture path matches as well.
    let relative = profile_for_path(Path::new("sysctl.d/99-example.conf")).unwrap();
    assert_eq!(relative.name, "sysctl.d");

    // Non-matching directories must not match.
    assert!(profile_for_path(Path::new("/tmp/not-sudoers.d/file")).is_none());
    assert!(profile_for_path(Path::new("/etc/sudoers.d/nested/file")).is_none());
    assert!(profile_for_path(Path::new("plain.conf")).is_none());

    // Named reload actions resolve cleanly.
    assert_eq!(reload_action_argv("none"), Some(Vec::new()));
    assert_eq!(
        reload_action_argv("daemon-reload"),
        Some(vec![vec!["systemctl".into(), "daemon-reload".into()]])
    );
    assert_eq!(
        reload_action_argv("udev-reload"),
        Some(vec![
            vec!["udevadm".into(), "control".into(), "--reload".into()],
            vec!["udevadm".into(), "trigger".into()],
        ])
    );
    assert!(reload_action_argv("does-not-exist").is_none());
}

#[test]
fn dry_run_and_rollback_disabled_options_behave_as_specified() {
    let dir = tempdir().unwrap();
    let target = dir.path().join("99-test.conf");
    fs::write(&target, b"old\n").unwrap();
    let old_hash = sha256_hex(b"old\n");

    let dry = install_dropin_with_options(
        &target,
        b"new\n",
        true,
        true,
        |_| panic!("dry_run must not validate"),
        |_, _| panic!("dry_run must not install"),
        || panic!("dry_run must not reload"),
    );
    assert!(dry.changed);
    assert!(!dry.validated);
    assert!(!dry.reloaded);
    assert!(dry.failure.is_none());
    assert_eq!(dry.previous_sha256.as_deref(), Some(old_hash.as_str()));
    assert_eq!(fs::read(&target).unwrap(), b"old\n");

    let no_rollback = install_dropin_with_options(
        &target,
        b"new\n",
        false,
        false,
        |_| Ok(()),
        |replacement, dest| match replacement {
            flow::privilege::dropin::Replacement::Staged(staged) => {
                fs::rename(staged, dest).map_err(|error| error.to_string())
            }
            flow::privilege::dropin::Replacement::Remove => {
                fs::remove_file(dest).map_err(|error| error.to_string())
            }
        },
        || Err("reload boom".to_string()),
    );
    assert_eq!(
        no_rollback.failure,
        Some(Failure::Reload {
            message: "reload boom".to_string(),
            rollback: Rollback::Skipped,
        })
    );
    assert!(no_rollback.changed && no_rollback.validated && !no_rollback.reloaded);
    assert_eq!(fs::read(&target).unwrap(), b"new\n");
}

#[cfg(unix)]
#[test]
fn staged_validation_install_and_idempotency_with_fake_validator_and_reload() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempdir().unwrap();
    let sudoers_dir = dir.path().join("etc/sudoers.d");
    fs::create_dir_all(&sudoers_dir).unwrap();
    let target = sudoers_dir.join("omarchy-dev-link");
    let validate_log = dir.path().join("validate.log");
    let reload_log = dir.path().join("reload.log");

    // Fake visudo: logs the staged path, accepts lines starting with "Defaults:" or "dev ",
    // rejects anything else with an error message on stderr.
    let validator = dir.path().join("fake-visudo.sh");
    write_executable_script(
        &validator,
        &format!(
            "#!/bin/sh\n\
             set -eu\n\
             echo \"$2\" >> \"{}\"\n\
             if grep -q 'INVALID' \"$2\"; then\n\
               echo \"parse error near INVALID\" >&2\n\
               exit 1\n\
             fi\n\
             exit 0\n",
            validate_log.display()
        ),
    );
    let reloader = dir.path().join("fake-reload.sh");
    write_executable_script(
        &reloader,
        &format!(
            "#!/bin/sh\necho reloaded >> \"{}\"\nexit 0\n",
            reload_log.display()
        ),
    );

    // 1. Valid omarchy-dev-link sudoers drop-in installs atomically with default mode 0440.
    let valid_content = "Defaults:dev !requiretty\n";
    let first = execute_in_cwd(
        "system.install_dropin",
        &args_map(json!({
            "path": target.to_string_lossy(),
            "content": valid_content,
            "validate": [validator.to_string_lossy(), "-cf"],
            "reload": [reloader.to_string_lossy()],
        })),
        b"",
        dir.path(),
    )
    .unwrap();
    assert_eq!(first["changed"], true);
    assert_eq!(first["validated"], true);
    assert_eq!(first["reloaded"], true);
    assert_eq!(first["profile"], "sudoers.d");
    assert_eq!(first["mode"], "0440");
    assert!(first["previous_sha256"].is_null());
    assert_eq!(first["sha256"], sha256_hex(valid_content.as_bytes()));
    assert_eq!(fs::read_to_string(&target).unwrap(), valid_content);
    let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o440);

    let logged_staged = fs::read_to_string(&validate_log).unwrap();
    let staged_path = Path::new(logged_staged.trim());
    assert_eq!(staged_path.parent(), Some(sudoers_dir.as_path()));
    let staged_name = staged_path.file_name().unwrap().to_string_lossy();
    assert!(staged_name.contains('.'));
    assert!(!staged_name.ends_with('~'));
    assert!(!staged_path.exists(), "staged file must be cleaned up");
    assert_eq!(
        fs::read_to_string(&reload_log).unwrap().lines().count(),
        1,
        "reload must run exactly once"
    );

    // 2. Second run with identical content is idempotent: no validate, no reload.
    let second = execute_in_cwd(
        "system.install_dropin",
        &args_map(json!({
            "path": target.to_string_lossy(),
            "content": valid_content,
            "validate": [validator.to_string_lossy(), "-cf"],
            "reload": [reloader.to_string_lossy()],
        })),
        b"",
        dir.path(),
    )
    .unwrap();
    assert_eq!(second["changed"], false);
    assert_eq!(second["validated"], false);
    assert_eq!(second["reloaded"], false);
    assert_eq!(
        second["previous_sha256"],
        sha256_hex(valid_content.as_bytes())
    );
    assert_eq!(
        fs::read_to_string(&validate_log).unwrap().lines().count(),
        1,
        "idempotent run must not re-validate"
    );
    assert_eq!(
        fs::read_to_string(&reload_log).unwrap().lines().count(),
        1,
        "idempotent run must not reload again"
    );

    // 3. Invalid sudoers content refuses install and leaves the destination untouched.
    let err = execute_in_cwd(
        "system.install_dropin",
        &args_map(json!({
            "path": target.to_string_lossy(),
            "content": "INVALID sudoers line\n",
            "validate": [validator.to_string_lossy(), "-cf"],
            "reload": [reloader.to_string_lossy()],
        })),
        b"",
        dir.path(),
    )
    .unwrap_err();
    assert_eq!(err.code, "validation_failed");
    assert!(err.message.contains("refusing to install an invalid"));
    assert!(err.message.contains("parse error near INVALID"));
    assert_eq!(fs::read_to_string(&target).unwrap(), valid_content);
    assert_eq!(
        fs::read_to_string(&reload_log).unwrap().lines().count(),
        1,
        "failed validation must not run reload"
    );
}

#[cfg(unix)]
#[test]
fn refuses_symlink_targets_symlink_sources_and_parent_traversal() {
    let dir = tempdir().unwrap();
    let real_target = dir.path().join("real.conf");
    fs::write(&real_target, b"original\n").unwrap();
    let link_target = dir.path().join("link.conf");
    std::os::unix::fs::symlink(&real_target, &link_target).unwrap();

    let target_err = execute_in_cwd(
        "system.install_dropin",
        &args_map(json!({
            "path": link_target.to_string_lossy(),
            "content": "new\n",
            "validate": [],
            "reload": [],
        })),
        b"",
        dir.path(),
    )
    .unwrap_err();
    assert_eq!(target_err.code, "invalid_request");
    assert!(target_err.message.contains("symlink"));
    assert_eq!(fs::read_to_string(&real_target).unwrap(), "original\n");

    let link_source = dir.path().join("source-link.conf");
    std::os::unix::fs::symlink(&real_target, &link_source).unwrap();
    let dest = dir.path().join("dest.conf");
    let source_err = execute_in_cwd(
        "system.install_dropin",
        &args_map(json!({
            "path": dest.to_string_lossy(),
            "source": link_source.to_string_lossy(),
            "validate": [],
            "reload": [],
        })),
        b"",
        dir.path(),
    )
    .unwrap_err();
    assert_eq!(source_err.code, "invalid_request");
    assert!(source_err.message.contains("symlink"));
    assert!(!dest.exists());

    for bad_path in ["../escape.conf", "sysctl.d/../../etc/passwd", "a\\..\\b"] {
        let err = execute_in_cwd(
            "system.install_dropin",
            &args_map(json!({
                "path": bad_path,
                "content": "x\n",
                "validate": [],
                "reload": [],
            })),
            b"",
            dir.path(),
        )
        .unwrap_err();
        assert_eq!(err.code, "invalid_request");
        assert!(err.message.contains("traversal"), "{err}");
    }
}

#[test]
fn manifest_validates_and_dry_run_example_matches_expected_output() {
    let manifest_path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests/core.system_install_dropin.json");
    let source = fs::read_to_string(&manifest_path).unwrap();
    let raw: Value = serde_json::from_str(&source).unwrap();

    let registry = Registry::from_sources(&[source]).expect("manifest must validate");
    let manifests = registry.manifests().unwrap();
    assert_eq!(manifests.len(), 1);
    let manifest = &manifests[0];
    assert_eq!(manifest.name, "system.install_dropin");
    assert_eq!(manifest.execution_backend(), AppletBackend::InProcess);
    assert!(!manifest.phrases.is_empty());

    let contract = manifest.execution_contract().unwrap();
    for effect in &contract.effects {
        assert_ne!(
            effect_category(effect),
            "undeclared",
            "effect {effect:?} must be placed in EXPLICIT_EFFECTS or a prefix rule"
        );
    }

    let param_keys: BTreeSet<&str> = raw["parameters"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    let port_keys: BTreeSet<&str> = raw["contract"]["ports"]["inputs"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(param_keys, port_keys);
    for (name, spec) in raw["parameters"].as_object().unwrap() {
        let desc = spec["description"].as_str().unwrap_or_default();
        assert!(
            !desc.trim().is_empty(),
            "parameter {name} must have a description"
        );
        assert_ne!(
            spec["type"].as_str(),
            Some("text"),
            "parameter {name} must use \"string\", not \"text\""
        );
    }

    let mut expected_output_schema = raw["contract"]["output"].clone();
    expected_output_schema
        .as_object_mut()
        .unwrap()
        .remove("encoding");
    assert_eq!(
        raw["contract"]["ports"]["outputs"]["value"]["schema"],
        expected_output_schema
    );

    assert_eq!(manifest.examples.len(), 1);
    let example = &manifest.examples[0];
    let parsed = flow::parser::parse(&example.program).expect("example must parse");
    let [step] = parsed.steps.as_slice() else {
        panic!("expected a single step in manifest example");
    };
    let StepKind::Invoke {
        call,
        connection: Connection::Start,
    } = &step.kind
    else {
        panic!("expected direct invocation in manifest example");
    };
    let resolved = registry.resolve_call(call).unwrap();
    assert_eq!(resolved.name, manifest.name);
    resolved.validate(call).expect("example must validate");

    let args: Map<String, Value> = call
        .parameters
        .iter()
        .map(|(key, value)| (key.clone(), ast_to_json(value)))
        .collect();
    assert_eq!(args.get("dry_run"), Some(&Value::Bool(true)));
    let temp = tempdir().unwrap();
    let actual = execute_in_cwd(&call.operation, &args, b"", temp.path()).unwrap();
    assert_eq!(actual, example.expected_output);
}
