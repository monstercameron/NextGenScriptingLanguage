//! Integration tests for issue #318: `exec.require`, workflow-scoped `PATH`
//! overlays, PATH-digest cache invalidation, and manifest contract validation.

use flow::applets::{execute_in_cwd, AppletErrorKind};
use flow::manifest::Registry;
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

fn args(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

fn write_executable(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, b"fixture").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    path
}

fn mutate_dir_and_wait_for_mtime(dir: &Path, action: impl FnOnce()) {
    let before = fs::metadata(dir).and_then(|meta| meta.modified()).ok();
    action();
    for attempt in 0..200 {
        if attempt > 0 {
            let sentinel = dir.join(format!(".issue-318-tick-{attempt}"));
            let _ = fs::write(&sentinel, b"");
            let _ = fs::remove_file(&sentinel);
        }
        let after = fs::metadata(dir).and_then(|meta| meta.modified()).ok();
        if before.is_some() && after != before {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

fn manifest_path(file: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("manifests")
        .join(file)
}

#[test]
fn exec_require_all_found_returns_ok_and_resolved_paths() {
    let dir = tempfile::tempdir().unwrap();
    let alpha = write_executable(dir.path(), "alpha.exe");
    let beta = write_executable(dir.path(), "beta.exe");
    let result = execute_in_cwd(
        "exec.require",
        &args(json!({
            "names": ["alpha.exe", "beta.exe"],
            "path": dir.path(),
        })),
        &[],
        dir.path(),
    )
    .unwrap();
    assert_eq!(
        result,
        json!({
            "ok": true,
            "found": {
                "alpha.exe": alpha.to_string_lossy(),
                "beta.exe": beta.to_string_lossy(),
            },
            "missing": [],
        })
    );
}

#[test]
fn exec_require_partial_missing_fails_by_default_and_supports_fail_if_missing_false() {
    let dir = tempfile::tempdir().unwrap();
    let alpha = write_executable(dir.path(), "alpha.exe");
    let err = execute_in_cwd(
        "exec.require",
        &args(json!({
            "names": ["alpha.exe", "missing-tool-a", "missing-tool-b"],
            "path": dir.path(),
        })),
        &[],
        dir.path(),
    )
    .unwrap_err();
    assert_eq!(err.code, "missing_executables");
    assert_eq!(err.kind, AppletErrorKind::Absence);
    assert_eq!(err.exit_status(), 1);
    assert!(err.message.contains("missing-tool-a"), "{}", err.message);
    assert!(err.message.contains("missing-tool-b"), "{}", err.message);

    let soft = execute_in_cwd(
        "exec.require",
        &args(json!({
            "names": ["alpha.exe", "missing-tool-a", "missing-tool-b"],
            "path": dir.path(),
            "fail_if_missing": false,
        })),
        &[],
        dir.path(),
    )
    .unwrap();
    assert_eq!(
        soft,
        json!({
            "ok": false,
            "found": {
                "alpha.exe": alpha.to_string_lossy(),
            },
            "missing": ["missing-tool-a", "missing-tool-b"],
        })
    );
}

#[test]
fn exec_require_honors_custom_path_override_and_rejects_relative_entries() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let tool_a = write_executable(dir_a.path(), "tool.exe");
    let tool_b = write_executable(dir_b.path(), "tool.exe");

    let from_a = execute_in_cwd(
        "exec.require",
        &args(json!({"names": ["tool.exe"], "path": dir_a.path()})),
        &[],
        dir_a.path(),
    )
    .unwrap();
    assert_eq!(from_a["found"]["tool.exe"], json!(tool_a.to_string_lossy()));

    let from_b = execute_in_cwd(
        "exec.require",
        &args(json!({"names": ["tool.exe"], "path": dir_b.path()})),
        &[],
        dir_a.path(),
    )
    .unwrap();
    assert_eq!(from_b["found"]["tool.exe"], json!(tool_b.to_string_lossy()));

    for relative in ["", ".", "bin"] {
        let skipped = execute_in_cwd(
            "exec.require",
            &args(json!({
                "names": ["tool.exe"],
                "path": relative,
                "fail_if_missing": false,
            })),
            &[],
            dir_a.path(),
        )
        .unwrap();
        assert_eq!(
            skipped,
            json!({"ok": false, "found": {}, "missing": ["tool.exe"]}),
            "relative entry {relative:?} must be ignored"
        );
    }

    let mixed = std::env::join_paths([Path::new("."), dir_b.path()]).unwrap();
    let from_mixed = execute_in_cwd(
        "exec.require",
        &args(json!({
            "names": ["tool.exe"],
            "path": mixed.to_string_lossy(),
        })),
        &[],
        dir_a.path(),
    )
    .unwrap();
    assert_eq!(
        from_mixed["found"]["tool.exe"],
        json!(tool_b.to_string_lossy())
    );
}

#[test]
fn exec_require_refuses_separators_and_invalid_arguments() {
    let dir = tempfile::tempdir().unwrap();
    for bad in [
        json!({}),
        json!({"names": []}),
        json!({"names": ["./tool.exe"]}),
        json!({"names": ["sub/tool.exe"]}),
        json!({"names": ["tool.exe"], "path": 42}),
        json!({"names": ["tool.exe"], "fail_if_missing": "yes"}),
    ] {
        assert!(
            execute_in_cwd("exec.require", &args(bad.clone()), &[], dir.path()).is_err(),
            "expected error for {bad}"
        );
    }
}

#[test]
fn exec_require_and_which_invalidate_cache_when_directory_changes() {
    let dir = tempfile::tempdir().unwrap();

    let missing_require = execute_in_cwd(
        "exec.require",
        &args(json!({
            "names": ["late-tool.exe"],
            "path": dir.path(),
            "fail_if_missing": false,
        })),
        &[],
        dir.path(),
    )
    .unwrap();
    assert_eq!(missing_require["ok"], json!(false));

    let missing_which = execute_in_cwd(
        "exec.which",
        &args(json!({"name": "late-tool.exe", "path": dir.path()})),
        &[],
        dir.path(),
    )
    .unwrap();
    assert_eq!(missing_which["found"], json!(false));

    let mut installed = PathBuf::new();
    mutate_dir_and_wait_for_mtime(dir.path(), || {
        installed = write_executable(dir.path(), "late-tool.exe");
    });

    let found_require = execute_in_cwd(
        "exec.require",
        &args(json!({
            "names": ["late-tool.exe"],
            "path": dir.path(),
        })),
        &[],
        dir.path(),
    )
    .unwrap();
    assert_eq!(found_require["ok"], json!(true));
    assert_eq!(
        found_require["found"]["late-tool.exe"],
        json!(installed.to_string_lossy())
    );

    let found_which = execute_in_cwd(
        "exec.which",
        &args(json!({"name": "late-tool.exe", "path": dir.path()})),
        &[],
        dir.path(),
    )
    .unwrap();
    assert_eq!(found_which["found"], json!(true));
    assert_eq!(found_which["path"], json!(installed.to_string_lossy()));
}

#[test]
fn exec_which_and_exec_require_manifests_are_valid_and_consistent() {
    let which_raw = fs::read_to_string(manifest_path("core.exec_which.json")).unwrap();
    let require_raw = fs::read_to_string(manifest_path("core.exec_require.json")).unwrap();

    // Validate both manifests through the repository's own manifest registry.
    let registry = Registry::from_sources(&[which_raw.clone(), require_raw.clone()]).unwrap();
    assert!(registry.resolve("exec.which").is_ok());
    assert!(registry.resolve("exec.require").is_ok());

    for (expected_name, raw) in [("exec.which", &which_raw), ("exec.require", &require_raw)] {
        let value: Value = serde_json::from_str(raw).unwrap();
        assert_eq!(value["name"], json!(expected_name));
        let params: BTreeSet<_> = value["parameters"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        let inputs: BTreeSet<_> = value["contract"]["ports"]["inputs"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        assert_eq!(
            params, inputs,
            "{expected_name}: parameters and contract.ports.inputs must match"
        );
        let mut expected_output_schema = value["contract"]["output"].clone();
        expected_output_schema
            .as_object_mut()
            .unwrap()
            .remove("encoding");
        assert_eq!(
            value["contract"]["ports"]["outputs"]["value"]["schema"], expected_output_schema,
            "{expected_name}: contract.ports.outputs.value.schema must match contract.output"
        );
        assert_eq!(
            value["contract"]["capabilities"],
            json!(["filesystem.read"])
        );
        assert_eq!(value["contract"]["effects"], json!(["filesystem.read"]));
    }
}
