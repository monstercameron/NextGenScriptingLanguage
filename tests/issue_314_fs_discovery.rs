use flow::applets::{
    execute_in_cwd, execute_with_context, AppletError, AppletErrorKind, ExecutionBudgetExceeded,
    ExecutionContext,
};
use flow::manifest::Registry;
use serde_json::{json, Map, Value};
use std::cell::Cell;
use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn args(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

fn call(operation: &str, value: Value, cwd: &Path) -> Result<Value, AppletError> {
    execute_in_cwd(operation, &args(value), b"", cwd)
}

fn unix_ms(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(after) => i64::try_from(after.as_millis()).expect("unix ms fits in i64"),
        Err(before) => -i64::try_from(before.duration().as_millis()).expect("unix ms fits in i64"),
    }
}

#[test]
fn registry_loads_and_validates_all_three_fs_discovery_manifests() {
    let manifests_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");
    let registry = Registry::load(&manifests_dir).expect("load manifests directory");

    for (name, expected_inputs) in [
        ("fs.stat", vec!["follow", "follow_symlinks", "path"]),
        (
            "fs.list",
            vec!["include_hidden", "kind", "max_entries", "path"],
        ),
        (
            "fs.find",
            vec![
                "extension",
                "follow_symlinks",
                "include_hidden",
                "kind",
                "max_depth",
                "max_entries",
                "max_size",
                "min_size",
                "name_glob",
                "newer_than_unix_ms",
                "path",
            ],
        ),
    ] {
        let manifest = registry
            .resolve(name)
            .unwrap_or_else(|error| panic!("resolve {name}: {error}"));
        let contract = manifest
            .execution_contract()
            .unwrap_or_else(|| panic!("{name} must declare a contract"));
        let ports = contract
            .ports
            .as_ref()
            .unwrap_or_else(|| panic!("{name} must declare contract ports"));
        let mut actual_inputs: Vec<&str> = ports.inputs.keys().map(String::as_str).collect();
        actual_inputs.sort_unstable();
        assert_eq!(actual_inputs, expected_inputs, "input ports for {name}");
        assert!(
            ports.outputs.contains_key("value"),
            "{name} must declare output port 'value'"
        );
    }
}

#[test]
fn fs_stat_reports_extended_metadata_fields_and_absent_nulls() {
    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("sample.txt");
    fs::write(&file, b"hello world").expect("write file");

    let info = call("fs.stat", json!({ "path": "sample.txt" }), dir.path()).expect("stat file");
    assert_eq!(info["type"], "file");
    assert_eq!(info["size"], 11);
    assert!(info["mtime_ns"].is_i64(), "{info}");
    assert!(info["atime_unix_ms"].is_i64(), "{info}");
    assert!(info["symlink_target"].is_null(), "{info}");
    assert_eq!(info["mode"].is_u64(), cfg!(unix), "{info}");
    assert_eq!(info["read_only"].is_boolean(), cfg!(windows), "{info}");
    assert_eq!(info["ctime_unix_ms"].is_i64(), cfg!(unix), "{info}");
    assert_eq!(info["uid"].is_u64(), cfg!(unix), "{info}");
    assert_eq!(info["gid"].is_u64(), cfg!(unix), "{info}");
    assert_eq!(info["nlink"].is_u64(), cfg!(unix), "{info}");
    assert_eq!(info["device"].is_u64(), cfg!(unix), "{info}");
    assert_eq!(info["inode"].is_u64(), cfg!(unix), "{info}");

    let absent = call("fs.stat", json!({ "path": "does-not-exist" }), dir.path())
        .expect("stat missing path");
    assert_eq!(
        absent,
        json!({
            "type": "absent",
            "size": null,
            "mode": null,
            "read_only": null,
            "mtime_ns": null,
            "atime_unix_ms": null,
            "ctime_unix_ms": null,
            "uid": null,
            "gid": null,
            "nlink": null,
            "device": null,
            "inode": null,
            "symlink_target": null
        })
    );

    let conflict = call(
        "fs.stat",
        json!({ "path": "sample.txt", "follow": true, "follow_symlinks": false }),
        dir.path(),
    )
    .expect_err("passing both follow and follow_symlinks must fail");
    assert_eq!(conflict.code, "invalid_request");
}

#[cfg(unix)]
#[test]
fn fs_stat_reports_symlink_target_only_when_not_following() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().expect("tempdir");
    let target = dir.path().join("target.txt");
    fs::write(&target, b"abc").expect("write target");
    let link = dir.path().join("link");
    symlink("target.txt", &link).expect("create symlink");

    let unfollowed = call(
        "fs.stat",
        json!({ "path": "link", "follow_symlinks": false }),
        dir.path(),
    )
    .expect("stat symlink without following");
    assert_eq!(unfollowed["type"], "symlink");
    assert_eq!(unfollowed["symlink_target"], "target.txt");

    let followed = call(
        "fs.stat",
        json!({ "path": "link", "follow_symlinks": true }),
        dir.path(),
    )
    .expect("stat symlink following target");
    assert_eq!(followed["type"], "file");
    assert_eq!(followed["size"], 3);
    assert!(followed["symlink_target"].is_null(), "{followed}");

    let dangling = dir.path().join("dangling");
    symlink("nowhere.txt", &dangling).expect("create dangling symlink");
    let dangling_unfollowed =
        call("fs.stat", json!({ "path": "dangling" }), dir.path()).expect("stat dangling");
    assert_eq!(dangling_unfollowed["type"], "symlink");
    assert_eq!(dangling_unfollowed["symlink_target"], "nowhere.txt");

    let dangling_followed = call(
        "fs.stat",
        json!({ "path": "dangling", "follow_symlinks": true }),
        dir.path(),
    )
    .expect("stat dangling with follow_symlinks");
    assert_eq!(dangling_followed["type"], "absent");
    assert!(dangling_followed["symlink_target"].is_null());
}

#[test]
fn fs_list_sorts_filters_hidden_and_kind_and_truncates() {
    let dir = tempfile::tempdir().expect("tempdir");
    fs::write(dir.path().join("charlie.txt"), b"333").expect("write charlie");
    fs::write(dir.path().join("alpha.txt"), b"1").expect("write alpha");
    fs::write(dir.path().join(".hidden"), b"h").expect("write hidden");
    fs::create_dir(dir.path().join("beta_dir")).expect("create beta_dir");
    fs::write(dir.path().join("beta_dir").join("nested.txt"), b"n").expect("write nested");

    #[cfg(unix)]
    std::os::unix::fs::symlink("alpha.txt", dir.path().join("delta_link")).expect("create symlink");

    let default_list = call("fs.list", json!({ "path": "." }), dir.path()).expect("fs.list");
    assert_eq!(default_list["truncated"], false);
    let names: Vec<&str> = default_list["entries"]
        .as_array()
        .expect("entries array")
        .iter()
        .map(|entry| entry["name"].as_str().expect("name string"))
        .collect();
    let expected = if cfg!(unix) {
        vec!["alpha.txt", "beta_dir", "charlie.txt", "delta_link"]
    } else {
        vec!["alpha.txt", "beta_dir", "charlie.txt"]
    };
    assert_eq!(names, expected);

    for entry in default_list["entries"].as_array().expect("entries array") {
        assert!(entry["path"].is_string(), "{entry}");
        assert!(entry["kind"].is_string(), "{entry}");
        assert!(entry["size"].is_u64(), "{entry}");
        assert!(entry["mtime_unix_ms"].is_i64(), "{entry}");
        assert_eq!(entry["mode"].is_u64(), cfg!(unix), "{entry}");
    }

    let with_hidden = call(
        "fs.list",
        json!({ "path": ".", "include_hidden": true }),
        dir.path(),
    )
    .expect("fs.list include_hidden");
    assert_eq!(with_hidden["entries"][0]["name"], ".hidden");

    let files_only = call(
        "fs.list",
        json!({ "path": ".", "kind": "file" }),
        dir.path(),
    )
    .expect("fs.list files only");
    let file_names: Vec<&str> = files_only["entries"]
        .as_array()
        .expect("entries array")
        .iter()
        .map(|entry| entry["name"].as_str().expect("name string"))
        .collect();
    assert_eq!(file_names, vec!["alpha.txt", "charlie.txt"]);

    let dirs_only = call("fs.list", json!({ "path": ".", "kind": "dir" }), dir.path())
        .expect("fs.list dirs only");
    assert_eq!(dirs_only["entries"].as_array().expect("array").len(), 1);
    assert_eq!(dirs_only["entries"][0]["name"], "beta_dir");
    assert_eq!(dirs_only["entries"][0]["kind"], "dir");

    #[cfg(unix)]
    {
        let links_only = call(
            "fs.list",
            json!({ "path": ".", "kind": "symlink" }),
            dir.path(),
        )
        .expect("fs.list symlinks only");
        assert_eq!(links_only["entries"].as_array().expect("array").len(), 1);
        assert_eq!(links_only["entries"][0]["name"], "delta_link");
        assert_eq!(links_only["entries"][0]["kind"], "symlink");
    }

    let truncated = call(
        "fs.list",
        json!({ "path": ".", "max_entries": 2 }),
        dir.path(),
    )
    .expect("fs.list truncated");
    assert_eq!(truncated["truncated"], true);
    let truncated_names: Vec<&str> = truncated["entries"]
        .as_array()
        .expect("entries array")
        .iter()
        .map(|entry| entry["name"].as_str().expect("name string"))
        .collect();
    assert_eq!(truncated_names, vec!["alpha.txt", "beta_dir"]);

    let zero = call(
        "fs.list",
        json!({ "path": ".", "max_entries": 0 }),
        dir.path(),
    )
    .expect("fs.list max_entries 0");
    assert_eq!(zero["truncated"], true);
    assert_eq!(zero["entries"], json!([]));

    let empty = dir.path().join("empty");
    fs::create_dir(&empty).expect("create empty");
    let empty_zero = call(
        "fs.list",
        json!({ "path": "empty", "max_entries": 0 }),
        dir.path(),
    )
    .expect("fs.list empty dir max_entries 0");
    assert_eq!(empty_zero["truncated"], false);
    assert_eq!(empty_zero["entries"], json!([]));
}

#[test]
fn fs_find_filters_by_depth_size_mtime_glob_extension_kind_and_truncates() {
    let dir = tempfile::tempdir().expect("tempdir");
    let sub = dir.path().join("sub");
    let deep = sub.join("deep");
    let hidden_dir = dir.path().join(".secret");
    fs::create_dir_all(&deep).expect("create deep dirs");
    fs::create_dir_all(&hidden_dir).expect("create hidden dir");

    fs::write(dir.path().join("root.rs"), b"12345").expect("write root.rs");
    fs::write(dir.path().join("small.txt"), b"x").expect("write small.txt");
    fs::write(sub.join("mid.rs"), b"1234567890").expect("write mid.rs");
    fs::write(sub.join("item2.log"), b"1234").expect("write item2.log");
    fs::write(deep.join("leaf.rs"), b"123456789012345").expect("write leaf.rs");
    fs::write(hidden_dir.join("hidden.rs"), b"secret").expect("write hidden.rs");

    // Depth limits.
    let d0 = call(
        "fs.find",
        json!({ "path": ".", "max_depth": 0 }),
        dir.path(),
    )
    .expect("fs.find max_depth 0");
    assert_eq!(d0["entries"], json!([]));
    assert_eq!(d0["truncated"], false);

    let d1 = call(
        "fs.find",
        json!({ "path": ".", "max_depth": 1, "kind": "file" }),
        dir.path(),
    )
    .expect("fs.find max_depth 1");
    let d1_names: Vec<&str> = d1["entries"]
        .as_array()
        .expect("array")
        .iter()
        .map(|entry| entry["name"].as_str().expect("name"))
        .collect();
    assert_eq!(d1_names, vec!["root.rs", "small.txt"]);

    // Extension filter (with and without leading dot) hides dotfiles by default.
    for ext in ["rs", ".rs"] {
        let rs_files = call(
            "fs.find",
            json!({ "path": ".", "extension": ext }),
            dir.path(),
        )
        .expect("fs.find extension");
        let names: Vec<&str> = rs_files["entries"]
            .as_array()
            .expect("array")
            .iter()
            .map(|entry| entry["name"].as_str().expect("name"))
            .collect();
        assert_eq!(names, vec!["root.rs", "leaf.rs", "mid.rs"]);
        assert_eq!(rs_files["truncated"], false);
    }

    // include_hidden descends into hidden directories.
    let rs_with_hidden = call(
        "fs.find",
        json!({ "path": ".", "extension": "rs", "include_hidden": true }),
        dir.path(),
    )
    .expect("fs.find include_hidden");
    let hidden_names: Vec<&str> = rs_with_hidden["entries"]
        .as_array()
        .expect("array")
        .iter()
        .map(|entry| entry["name"].as_str().expect("name"))
        .collect();
    assert!(hidden_names.contains(&"hidden.rs"), "{hidden_names:?}");

    // name_glob wildcard & character set.
    let glob_hits = call(
        "fs.find",
        json!({ "path": ".", "name_glob": "item[0-9].log" }),
        dir.path(),
    )
    .expect("fs.find name_glob");
    assert_eq!(glob_hits["entries"].as_array().expect("array").len(), 1);
    assert_eq!(glob_hits["entries"][0]["name"], "item2.log");

    // Size bounds.
    let sized = call(
        "fs.find",
        json!({ "path": ".", "kind": "file", "min_size": 5, "max_size": 10 }),
        dir.path(),
    )
    .expect("fs.find size bounds");
    let sized_names: Vec<&str> = sized["entries"]
        .as_array()
        .expect("array")
        .iter()
        .map(|entry| entry["name"].as_str().expect("name"))
        .collect();
    assert_eq!(sized_names, vec!["root.rs", "mid.rs"]);

    // mtime threshold filter.
    let now_ms = unix_ms(SystemTime::now());
    let recent = call(
        "fs.find",
        json!({
            "path": ".",
            "kind": "file",
            "newer_than_unix_ms": now_ms - 60_000
        }),
        dir.path(),
    )
    .expect("fs.find recent");
    assert!(
        recent["entries"].as_array().expect("array").len() >= 5,
        "{recent}"
    );
    let future = call(
        "fs.find",
        json!({
            "path": ".",
            "kind": "file",
            "newer_than_unix_ms": now_ms + Duration::from_secs(3600).as_millis() as i64
        }),
        dir.path(),
    )
    .expect("fs.find future");
    assert_eq!(future["entries"], json!([]));

    // Exact path sorting check.
    let all = call("fs.find", json!({ "path": "." }), dir.path()).expect("fs.find all");
    let paths: Vec<&str> = all["entries"]
        .as_array()
        .expect("array")
        .iter()
        .map(|entry| entry["path"].as_str().expect("path"))
        .collect();
    let mut sorted_paths = paths.clone();
    sorted_paths.sort_unstable();
    assert_eq!(paths, sorted_paths);

    // Truncation.
    let limited = call(
        "fs.find",
        json!({ "path": ".", "kind": "file", "max_entries": 2 }),
        dir.path(),
    )
    .expect("fs.find limited");
    assert_eq!(limited["entries"].as_array().expect("array").len(), 2);
    assert_eq!(limited["truncated"], true);

    // Invalid name_glob rejected.
    assert!(call(
        "fs.find",
        json!({ "path": ".", "name_glob": "a/b" }),
        dir.path()
    )
    .is_err());
    assert!(call(
        "fs.find",
        json!({ "path": ".", "name_glob": "[unterm" }),
        dir.path()
    )
    .is_err());
}

#[cfg(unix)]
#[test]
fn fs_find_handles_symlink_cycles_and_dangling_links_safely() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().expect("tempdir");
    let sub = dir.path().join("sub");
    fs::create_dir(&sub).expect("create sub");
    fs::write(sub.join("real.txt"), b"ok").expect("write real.txt");
    symlink(dir.path(), sub.join("loop_to_root")).expect("create cycle symlink");
    symlink(dir.path().join("missing-target"), sub.join("dangling"))
        .expect("create dangling symlink");

    let unfollowed = call("fs.find", json!({ "path": "." }), dir.path())
        .expect("fs.find without following symlinks");
    let symlinks: Vec<&str> = unfollowed["entries"]
        .as_array()
        .expect("array")
        .iter()
        .filter(|entry| entry["kind"] == "symlink")
        .map(|entry| entry["name"].as_str().expect("name"))
        .collect();
    assert_eq!(symlinks, vec!["dangling", "loop_to_root"]);

    let followed = call(
        "fs.find",
        json!({ "path": ".", "follow_symlinks": true }),
        dir.path(),
    )
    .expect("fs.find with follow_symlinks cycle protection");
    assert_eq!(followed["truncated"], false);
    let file_names: Vec<&str> = followed["entries"]
        .as_array()
        .expect("array")
        .iter()
        .filter(|entry| entry["kind"] == "file")
        .map(|entry| entry["name"].as_str().expect("name"))
        .collect();
    assert_eq!(file_names, vec!["real.txt"]);
}

#[test]
fn fs_find_observes_cooperative_cancellation() {
    let dir = tempfile::tempdir().expect("tempdir");
    for index in 0..300 {
        fs::write(dir.path().join(format!("file_{index:04}.txt")), b"data").expect("write file");
    }

    let checks = Cell::new(0usize);
    let checkpoint = || {
        let count = checks.get() + 1;
        checks.set(count);
        if count >= 4 {
            Err(ExecutionBudgetExceeded::Cancelled)
        } else {
            Ok(())
        }
    };
    let context = ExecutionContext::new(&checkpoint);
    let error = execute_with_context(
        "fs.find",
        &args(json!({ "path": "." })),
        b"",
        dir.path(),
        &context,
    )
    .expect_err("cancelled fs.find must return an error");
    assert_eq!(error.kind, AppletErrorKind::Cancelled);
    assert_eq!(error.code, "cancelled");
}
