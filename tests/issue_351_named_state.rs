//! Integration tests for issue #351: named state namespaces, scopes,
//! glob flag listing/clearing, value deletion, symlink refusal, private file
//! modes, concurrency correctness, and manifest contracts.

use flow::applets::{execute_in_cwd, AppletErrorKind};
use flow::contracts::effect_category;
use flow::manifest::Registry;
use flow::named_state::{self, StateError, StateScope, DEFAULT_NAMESPACE, MAX_NAMESPACE_BYTES};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

const STATE_MANIFESTS: &[(&str, &str)] = &[
    ("core.state_flag_set.json", "state.flag_set"),
    ("core.state_flag_clear.json", "state.flag_clear"),
    ("core.state_flag_is_set.json", "state.flag_is_set"),
    ("core.state_flag_list.json", "state.flag_list"),
    ("core.state_toggle.json", "state.toggle"),
    ("core.state_value_load.json", "state.value_load"),
    ("core.state_value_store.json", "state.value_store"),
    ("core.state_delete.json", "state.delete"),
    ("core.state_debounce.json", "state.debounce"),
];

fn args(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

fn manifest_path(file: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("manifests")
        .join(file)
}

fn call_state(cwd: &Path, op: &str, arguments: Value) -> Value {
    execute_in_cwd(op, &args(arguments), &[], cwd)
        .unwrap_or_else(|error| panic!("{op} failed unexpectedly: {error}"))
}

#[test]
fn namespace_validation_accepts_safe_identifiers_and_rejects_traversal() {
    for valid in ["execute", "omarchy", "my.app_1-beta", "A", "a0", "x-y.z_9"] {
        assert!(
            named_state::validate_namespace(valid).is_ok(),
            "expected valid namespace {valid:?}"
        );
    }

    let max_ok = "a".repeat(MAX_NAMESPACE_BYTES);
    assert!(named_state::validate_namespace(&max_ok).is_ok());

    let too_long = "a".repeat(MAX_NAMESPACE_BYTES + 1);
    let invalid = [
        "",
        "../escape",
        "a/../b",
        "a..b",
        "/abs",
        "a/b",
        "a\\b",
        ".hidden",
        "-leading-dash",
        "_leading-underscore",
        "bad\0ns",
        "has space",
        "caf\u{e9}",
        "CON",
        "nul.txt",
        too_long.as_str(),
    ];
    for ns in invalid {
        let error = named_state::validate_namespace(ns)
            .expect_err(&format!("expected namespace {ns:?} to be rejected"));
        assert!(
            matches!(error, StateError::InvalidInput(_)),
            "expected InvalidInput for {ns:?}, got {error:?}"
        );
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }
}

#[test]
fn resolve_state_dir_handles_override_default_and_scopes() {
    let base = tempfile::tempdir().unwrap();

    assert_eq!(
        named_state::resolve_state_dir(Some(base.path()), StateScope::User, None).unwrap(),
        base.path().join(DEFAULT_NAMESPACE)
    );
    assert_eq!(
        named_state::resolve_state_dir(Some(base.path()), StateScope::User, Some("omarchy"))
            .unwrap(),
        base.path().join("omarchy")
    );
    assert_eq!(
        named_state::resolve_state_dir(Some(base.path()), StateScope::System, Some("omarchy"))
            .unwrap(),
        base.path().join("omarchy")
    );

    // Reject empty base directory and invalid namespaces before resolving.
    assert!(matches!(
        named_state::resolve_state_dir(Some(Path::new("")), StateScope::User, Some("omarchy")),
        Err(StateError::InvalidInput(_))
    ));
    assert!(matches!(
        named_state::resolve_state_dir(Some(base.path()), StateScope::User, Some("../escape")),
        Err(StateError::InvalidInput(_))
    ));

    // Scope parsing.
    assert_eq!(StateScope::parse("user").unwrap(), StateScope::User);
    assert_eq!(StateScope::parse("system").unwrap(), StateScope::System);
    assert!(matches!(
        StateScope::parse("global"),
        Err(StateError::InvalidInput(_))
    ));

    // Combining dir override with system scope is refused by the applet.
    let err = execute_in_cwd(
        "state.flag_set",
        &args(json!({
            "dir": base.path(),
            "scope": "system",
            "name": "flag-a"
        })),
        &[],
        base.path(),
    )
    .expect_err("dir + scope=system must be rejected");
    assert_eq!(err.code, "invalid_request");
    assert_eq!(err.kind, AppletErrorKind::Permanent);
}

#[cfg(unix)]
#[test]
fn resolve_state_dir_user_and_system_paths_on_unix() {
    assert_eq!(
        named_state::resolve_state_dir(None, StateScope::System, None).unwrap(),
        PathBuf::from("/var/lib").join(DEFAULT_NAMESPACE)
    );
    assert_eq!(
        named_state::resolve_state_dir(None, StateScope::System, Some("omarchy")).unwrap(),
        PathBuf::from("/var/lib/omarchy")
    );

    let user_dir =
        named_state::resolve_state_dir(None, StateScope::User, Some("omarchy-test")).unwrap();
    let expected_root = match std::env::var_os("XDG_STATE_HOME") {
        Some(path) if Path::new(&path).is_absolute() => PathBuf::from(path),
        _ => PathBuf::from(std::env::var_os("HOME").expect("HOME set on unix"))
            .join(".local")
            .join("state"),
    };
    assert_eq!(user_dir, expected_root.join("omarchy-test"));
}

#[test]
fn namespace_isolates_state_under_dir_override() {
    let dir = tempfile::tempdir().unwrap();
    call_state(
        dir.path(),
        "state.flag_set",
        json!({"dir": dir.path(), "namespace": "ns-a", "name": "ready"}),
    );
    assert_eq!(
        call_state(
            dir.path(),
            "state.flag_is_set",
            json!({"dir": dir.path(), "namespace": "ns-a", "name": "ready"})
        ),
        json!(true)
    );
    assert_eq!(
        call_state(
            dir.path(),
            "state.flag_is_set",
            json!({"dir": dir.path(), "namespace": "ns-b", "name": "ready"})
        ),
        json!(false)
    );
    assert!(dir
        .path()
        .join("ns-a")
        .join("flags")
        .join("ready")
        .is_file());
    assert!(!dir.path().join("ns-b").exists());

    // Invalid namespace rejected via applet as well.
    for bad in ["../escape", "/abs", ""] {
        let err = execute_in_cwd(
            "state.flag_set",
            &args(json!({"dir": dir.path(), "namespace": bad, "name": "ok"})),
            &[],
            dir.path(),
        )
        .expect_err(&format!("expected invalid namespace {bad:?}"));
        assert_eq!(err.code, "invalid_request");
        assert_eq!(err.kind, AppletErrorKind::Permanent);
    }
}

#[test]
fn flag_list_filters_with_glob_ignores_non_flags_and_clears_matching() {
    let dir = tempfile::tempdir().unwrap();
    let ns_dir = dir.path().join("omarchy");

    // Listing a missing state directory returns empty and creates nothing.
    assert_eq!(
        call_state(
            dir.path(),
            "state.flag_list",
            json!({"dir": dir.path(), "namespace": "omarchy"})
        ),
        json!({"flags": [], "cleared": false})
    );
    assert!(!ns_dir.exists());

    for flag in [
        "restart-waybar-required",
        "restart-hyprland-required",
        "reboot-required",
        "flag-1",
        "flag-2",
        "flag-10",
        "hypr/blur",
    ] {
        call_state(
            dir.path(),
            "state.flag_set",
            json!({"dir": dir.path(), "namespace": "omarchy", "name": flag}),
        );
    }
    // Non-flag files (tilde temp/lock marker, invalid name with space) must be ignored.
    fs::write(ns_dir.join("flags").join(".stray~123.0.tmp"), b"tmp").unwrap();
    fs::write(ns_dir.join("flags").join("not a flag"), b"junk").unwrap();

    let all = call_state(
        dir.path(),
        "state.flag_list",
        json!({"dir": dir.path(), "namespace": "omarchy"}),
    );
    assert_eq!(
        all,
        json!({
            "flags": [
                "flag-1",
                "flag-10",
                "flag-2",
                "hypr/blur",
                "reboot-required",
                "restart-hyprland-required",
                "restart-waybar-required"
            ],
            "cleared": false
        })
    );

    let restarts = call_state(
        dir.path(),
        "state.flag_list",
        json!({"dir": dir.path(), "namespace": "omarchy", "pattern": "restart-*-required"}),
    );
    assert_eq!(
        restarts,
        json!({
            "flags": ["restart-hyprland-required", "restart-waybar-required"],
            "cleared": false
        })
    );

    let single_char = call_state(
        dir.path(),
        "state.flag_list",
        json!({"dir": dir.path(), "namespace": "omarchy", "pattern": "flag-?"}),
    );
    assert_eq!(
        single_char,
        json!({"flags": ["flag-1", "flag-2"], "cleared": false})
    );

    let cleared = call_state(
        dir.path(),
        "state.flag_list",
        json!({
            "dir": dir.path(),
            "namespace": "omarchy",
            "pattern": "restart-*",
            "clear": true
        }),
    );
    assert_eq!(
        cleared,
        json!({
            "flags": ["restart-hyprland-required", "restart-waybar-required"],
            "cleared": true
        })
    );

    // Clearing again reports empty.
    let cleared_again = call_state(
        dir.path(),
        "state.flag_list",
        json!({
            "dir": dir.path(),
            "namespace": "omarchy",
            "pattern": "restart-*",
            "clear": true
        }),
    );
    assert_eq!(cleared_again, json!({"flags": [], "cleared": true}));

    // Unmatched flags remain set.
    let remaining = named_state::list_flags(&ns_dir, None).unwrap();
    assert_eq!(
        remaining,
        vec![
            "flag-1",
            "flag-10",
            "flag-2",
            "hypr/blur",
            "reboot-required"
        ]
    );

    // Invalid patterns are rejected.
    for bad in ["", "/abs", "../escape", "a/../b", "bad name"] {
        let err = execute_in_cwd(
            "state.flag_list",
            &args(json!({"dir": dir.path(), "namespace": "omarchy", "pattern": bad})),
            &[],
            dir.path(),
        )
        .expect_err(&format!("expected invalid pattern {bad:?}"));
        assert_eq!(err.code, "invalid_request");
        assert_eq!(err.kind, AppletErrorKind::Permanent);
    }
}

#[test]
fn state_delete_removes_present_value_and_reports_absent() {
    let dir = tempfile::tempdir().unwrap();
    let ns_dir = dir.path().join("app");

    // Absent value in non-existent directory creates nothing and returns false.
    assert_eq!(
        call_state(
            dir.path(),
            "state.delete",
            json!({"dir": dir.path(), "namespace": "app", "name": "token"})
        ),
        json!({"deleted": false})
    );
    assert!(!ns_dir.exists());

    call_state(
        dir.path(),
        "state.value_store",
        json!({"dir": dir.path(), "namespace": "app", "name": "session/token", "value": "abc"}),
    );
    assert_eq!(
        call_state(
            dir.path(),
            "state.value_load",
            json!({"dir": dir.path(), "namespace": "app", "name": "session/token"})
        ),
        json!({"found": true, "value": "abc"})
    );

    assert_eq!(
        call_state(
            dir.path(),
            "state.delete",
            json!({"dir": dir.path(), "namespace": "app", "name": "session/token"})
        ),
        json!({"deleted": true})
    );
    assert_eq!(
        call_state(
            dir.path(),
            "state.delete",
            json!({"dir": dir.path(), "namespace": "app", "name": "session/token"})
        ),
        json!({"deleted": false})
    );
    assert_eq!(
        call_state(
            dir.path(),
            "state.value_load",
            json!({"dir": dir.path(), "namespace": "app", "name": "session/token"})
        ),
        json!({"found": false, "value": null})
    );
}

#[cfg(unix)]
#[test]
fn unix_symlinks_are_refused_across_all_state_operations() {
    use std::os::unix::fs::symlink;

    let base = tempfile::tempdir().unwrap();
    let target_dir = base.path().join("target");
    fs::create_dir(&target_dir).unwrap();
    let linked_state = base.path().join("linked-state");
    symlink(&target_dir, &linked_state).unwrap();

    // Symlinked state directory is refused across flag_set, flag_list, toggle, value_store, delete.
    for (op, arguments) in [
        ("state.flag_set", json!({"dir": linked_state, "name": "f"})),
        ("state.flag_list", json!({"dir": linked_state})),
        ("state.toggle", json!({"dir": linked_state, "name": "f"})),
        (
            "state.value_store",
            json!({"dir": linked_state, "name": "k", "value": "v"}),
        ),
        ("state.delete", json!({"dir": linked_state, "name": "k"})),
    ] {
        let err = execute_in_cwd(op, &args(arguments), &[], base.path())
            .expect_err(&format!("{op} must refuse symlinked state dir"));
        assert_eq!(err.kind, AppletErrorKind::Permanent, "{op}: {err}");
    }
    assert!(fs::read_dir(&target_dir).unwrap().next().is_none());

    // Symlinked entries inside real flags/ and values/ directories are also refused.
    let real_state = base.path().join("real-state");
    fs::create_dir_all(real_state.join("flags")).unwrap();
    fs::create_dir_all(real_state.join("values")).unwrap();
    let victim = base.path().join("victim");
    fs::write(&victim, b"do-not-touch").unwrap();

    symlink(&victim, real_state.join("flags").join("evil-flag")).unwrap();
    symlink(&victim, real_state.join("values").join("evil-value")).unwrap();

    assert!(matches!(
        named_state::list_flags(&real_state, None),
        Err(StateError::PermissionDenied(_))
    ));
    assert!(matches!(
        named_state::clear_flags_matching(&real_state, "evil-*"),
        Err(StateError::PermissionDenied(_))
    ));
    assert!(matches!(
        named_state::delete_value(&real_state, "evil-value"),
        Err(StateError::PermissionDenied(_))
    ));
    assert_eq!(
        named_state::flag_set(&real_state, "evil-flag")
            .unwrap_err()
            .kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(
        named_state::flag_toggle(&real_state, "evil-flag")
            .unwrap_err()
            .kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(
        named_state::value_write(&real_state, "evil-value", "overwrite")
            .unwrap_err()
            .kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(fs::read(&victim).unwrap(), b"do-not-touch");
}

#[cfg(unix)]
#[test]
fn unix_created_state_files_and_dirs_have_private_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let base = tempfile::tempdir().unwrap();
    let dir = base.path().join("state");

    call_state(
        base.path(),
        "state.flag_set",
        json!({"dir": dir, "name": "private/flag"}),
    );
    call_state(
        base.path(),
        "state.value_store",
        json!({"dir": dir, "name": "private/val", "value": "secret"}),
    );
    call_state(
        base.path(),
        "state.debounce",
        json!({"dir": dir, "name": "private/deb", "window_ms": 1000}),
    );

    for rel_dir in ["flags/private", "values/private", "debounce/private"] {
        let mode = fs::metadata(dir.join(rel_dir))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o077,
            0,
            "directory {rel_dir} must be owner-only, got {:o}",
            mode & 0o777
        );
    }
    for rel_file in [
        "flags/private/flag",
        "values/private/val",
        "debounce/private/deb",
    ] {
        let mode = fs::metadata(dir.join(rel_file))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o077,
            0,
            "file {rel_file} must be owner-only (0600), got {:o}",
            mode & 0o777
        );
    }
}

#[test]
fn concurrent_applet_toggle_and_debounce_are_atomic() {
    for callers in [50_usize, 51] {
        let dir = tempfile::tempdir().unwrap();
        let barrier = Arc::new(Barrier::new(callers));
        let handles: Vec<_> = (0..callers)
            .map(|_| {
                let state_dir = dir.path().to_path_buf();
                let barrier = Arc::clone(&barrier);
                thread::spawn(move || {
                    barrier.wait();
                    execute_in_cwd(
                        "state.toggle",
                        &args(json!({"dir": state_dir, "name": "hypr/blur"})),
                        &[],
                        &state_dir,
                    )
                    .unwrap()
                    .as_bool()
                    .unwrap()
                })
            })
            .collect();
        let set_count = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .filter(|enabled| *enabled)
            .count();
        assert_eq!(
            set_count,
            callers.div_ceil(2),
            "{callers} concurrent toggles"
        );
        assert_eq!(
            call_state(
                dir.path(),
                "state.flag_is_set",
                json!({"dir": dir.path(), "name": "hypr/blur"})
            ),
            json!(callers % 2 == 1)
        );
    }

    // 50 concurrent state.debounce calls inside one window allow exactly one.
    let dir = tempfile::tempdir().unwrap();
    let callers = 50_usize;
    let barrier = Arc::new(Barrier::new(callers));
    let handles: Vec<_> = (0..callers)
        .map(|_| {
            let state_dir = dir.path().to_path_buf();
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                barrier.wait();
                execute_in_cwd(
                    "state.debounce",
                    &args(json!({
                        "dir": state_dir,
                        "name": "volume/mute",
                        "window_ms": Duration::from_secs(60).as_millis() as u64
                    })),
                    &[],
                    &state_dir,
                )
                .unwrap()
                .as_bool()
                .unwrap()
            })
        })
        .collect();
    let allowed = handles
        .into_iter()
        .map(|handle| handle.join().unwrap())
        .filter(|ok| *ok)
        .count();
    assert_eq!(allowed, 1);
}

#[test]
fn all_state_manifests_validate_and_match_contract_conventions() {
    for (file, expected_name) in STATE_MANIFESTS {
        let raw = fs::read_to_string(manifest_path(file)).unwrap();
        let registry = Registry::from_sources(&[raw.clone()])
            .unwrap_or_else(|error| panic!("{file} failed Registry::from_sources: {error:#}"));
        assert!(
            registry.resolve(expected_name).is_ok(),
            "{file} should resolve as {expected_name}"
        );

        let value: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(value["name"], json!(expected_name), "{file}");

        let params = value["parameters"].as_object().unwrap();
        let inputs = value["contract"]["ports"]["inputs"].as_object().unwrap();

        let param_keys: BTreeSet<_> = params.keys().cloned().collect();
        let input_keys: BTreeSet<_> = inputs.keys().cloned().collect();
        assert_eq!(param_keys, input_keys, "{file}: parameters != ports.inputs");

        assert_eq!(params["namespace"]["type"], json!("string"), "{file}");
        assert_eq!(
            params["namespace"].get("required").and_then(Value::as_bool),
            None,
            "{file}: namespace must be optional"
        );
        assert_eq!(params["scope"]["type"], json!("string"), "{file}");
        assert_eq!(
            params["scope"]["enum"],
            json!(["user", "system"]),
            "{file}: scope enum"
        );
        assert_eq!(
            inputs["scope"]["schema"]["enum"],
            json!(["user", "system"]),
            "{file}: scope input port enum"
        );

        for (key, spec) in params {
            assert!(
                spec["description"]
                    .as_str()
                    .is_some_and(|text| !text.trim().is_empty()),
                "{file}: parameter {key} must have a description"
            );
        }

        let mut expected_output_schema = value["contract"]["output"].clone();
        expected_output_schema
            .as_object_mut()
            .unwrap()
            .remove("encoding");
        assert_eq!(
            value["contract"]["ports"]["outputs"]["value"]["schema"], expected_output_schema,
            "{file}: output schema mismatch"
        );

        for effect in value["contract"]["effects"].as_array().unwrap() {
            let eff = effect.as_str().unwrap();
            assert_ne!(
                effect_category(eff),
                "undeclared",
                "{file}: effect {eff:?} is undeclared"
            );
        }

        assert!(
            value["phrases"]
                .as_array()
                .is_some_and(|phrases| !phrases.is_empty()),
            "{file}: phrases must be non-empty"
        );

        if matches!(*expected_name, "state.flag_list" | "state.delete") {
            let examples = value["examples"].as_array().expect("examples array");
            assert_eq!(
                examples.len(),
                1,
                "{file}: expected 1 deterministic example"
            );
        }
    }
}
