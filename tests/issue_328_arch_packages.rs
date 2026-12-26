//! #328: Comprehensive tests for the Arch package applets (`pkg.ensure`, `pkg.list`, `pkg.owner`,
//! `pkg.info`, `pkg.upgrade_plan`, `pkg.set_load`, `pkg.sync_set`), pacman local DB fixture
//! readers, `db.lck` lock wait / `lock_timeout` outcomes, and manifest contract validation.

use flow::applets::{
    execute_in_cwd, execute_with_context, ExecutionBudgetExceeded, ExecutionContext,
};
use flow::ast::{Connection, StepKind, Value as AstValue};
use flow::contracts::{effect_category, AppletBackend};
use flow::manifest::Registry;
use flow::packages::arch::{self, LockWaitError, LockWaitOutcome};
use serde_json::{json, Map, Value};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use tempfile::tempdir;

fn args_map(value: Value) -> Map<String, Value> {
    value.as_object().cloned().expect("args must be an object")
}

fn call(op: &str, args: Value, cwd: &Path) -> Result<Value, flow::applets::AppletError> {
    let map = args_map(args);
    execute_in_cwd(op, &map, b"", cwd)
}

fn write_pkg(root: &Path, dir_name: &str, desc: &str, files: Option<&str>) {
    let dir = root.join("var/lib/pacman/local").join(dir_name);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("desc"), desc).unwrap();
    if let Some(files) = files {
        fs::write(dir.join("files"), files).unwrap();
    }
}

fn build_fixture_root() -> tempfile::TempDir {
    let dir = tempdir().unwrap();
    let root = dir.path();

    write_pkg(
        root,
        "coreutils-9.4-1",
        concat!(
            "%NAME%\ncoreutils\n\n",
            "%VERSION%\n9.4-1\n\n",
            "%DESC%\nThe basic file, shell and text manipulation utilities\n\n",
            "%ARCH%\nx86_64\n\n",
            "%REPOSITORY%\ncore\n\n",
            "%DEPENDS%\nglibc>=2.38\nlibacl\nlibprov\n\n",
        ),
        Some(concat!(
            "%FILES%\n",
            "usr/\n",
            "usr/bin/\n",
            "usr/bin/ls\n",
            "usr/bin/cat\n",
        )),
    );

    write_pkg(
        root,
        "git-2.43.0-1",
        concat!(
            "%NAME%\ngit\n\n",
            "%VERSION%\n2.43.0-1\n\n",
            "%DESC%\nthe fast distributed version control system\n\n",
            "%ARCH%\nx86_64\n\n",
            "%DEPENDS%\ncurl\nzlib\n\n",
        ),
        Some("%FILES%\nusr/bin/git\n"),
    );

    write_pkg(
        root,
        "curl-8.5.0-1",
        concat!(
            "%NAME%\ncurl\n\n",
            "%VERSION%\n8.5.0-1\n\n",
            "%REASON%\n1\n\n",
            "%DEPENDS%\nzlib\n\n",
        ),
        Some("%FILES%\nusr/bin/curl\n"),
    );

    write_pkg(
        root,
        "glibc-2.39-1",
        "%NAME%\nglibc\n\n%VERSION%\n2.39-1\n\n%REASON%\n1\n\n",
        None,
    );

    write_pkg(
        root,
        "libacl-2.3.1-3",
        "%NAME%\nlibacl\n\n%VERSION%\n2.3.1-3\n\n%REASON%\n1\n\n",
        None,
    );

    write_pkg(
        root,
        "libreal-1.0-1",
        "%NAME%\nlibreal\n\n%VERSION%\n1.0-1\n\n%REASON%\n1\n\n%PROVIDES%\nlibprov=1.0\n\n",
        None,
    );

    write_pkg(
        root,
        "zlib-1.3.1-1",
        "%NAME%\nzlib\n\n%VERSION%\n1.3.1-1\n\n%REASON%\n1\n\n",
        None,
    );

    write_pkg(
        root,
        "orphan-lib-0.9-1",
        "%NAME%\norphan-lib\n\n%VERSION%\n0.9-1\n\n%REASON%\n1\n\n",
        Some("%FILES%\nusr/lib/liborphan.so\n"),
    );

    dir
}

fn names_of(list: &Value) -> Vec<&str> {
    list.as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["name"].as_str().unwrap())
        .collect()
}

fn ast_to_json(value: &AstValue) -> Value {
    match value {
        AstValue::String(s) => Value::String(s.clone()),
        AstValue::Integer(n) => json!(n),
        AstValue::Number(n) => Value::Number(n.clone()),
        AstValue::Bool(b) => Value::Bool(*b),
        AstValue::Null => Value::Null,
        AstValue::List(items) => Value::Array(items.iter().map(ast_to_json).collect()),
        AstValue::Record(fields) => {
            let mut map = Map::new();
            for (k, v) in fields {
                map.insert(k.clone(), ast_to_json(v));
            }
            Value::Object(map)
        }
        AstValue::Reference(reference) => {
            panic!("example values must be literals, found reference {reference:?}")
        }
    }
}

#[test]
fn pkg_list_reads_fixture_db_for_all_explicit_and_orphans() {
    let fixture = build_fixture_root();
    let root = fixture.path().to_str().unwrap();

    let all = call("pkg.list", json!({ "root": root }), fixture.path()).unwrap();
    assert_eq!(all["scope"], "all");
    assert_eq!(all["argv"], json!(["pacman", "-Q"]));
    assert_eq!(all["count"], 8);
    assert_eq!(
        names_of(&all["packages"]),
        vec![
            "coreutils",
            "curl",
            "git",
            "glibc",
            "libacl",
            "libreal",
            "orphan-lib",
            "zlib",
        ]
    );

    let explicit = call(
        "pkg.list",
        json!({ "root": root, "explicit": true }),
        fixture.path(),
    )
    .unwrap();
    assert_eq!(explicit["scope"], "explicit");
    assert_eq!(explicit["argv"], json!(["pacman", "-Qe"]));
    assert_eq!(names_of(&explicit["packages"]), vec!["coreutils", "git"]);

    let orphans = call(
        "pkg.list",
        json!({ "root": root, "orphans": true }),
        fixture.path(),
    )
    .unwrap();
    assert_eq!(orphans["scope"], "orphans");
    assert_eq!(orphans["argv"], json!(["pacman", "-Qtdq"]));
    assert_eq!(names_of(&orphans["packages"]), vec!["orphan-lib"]);
}

#[test]
fn pkg_list_parses_raw_output_and_refuses_conflicts() {
    let cwd = tempdir().unwrap();
    let parsed = call(
        "pkg.list",
        json!({ "raw": "curl 8.5.0-1\nlinux-zen 6.8.1-1\n", "explicit": true }),
        cwd.path(),
    )
    .unwrap();
    assert_eq!(parsed["scope"], "explicit");
    assert_eq!(parsed["count"], 2);
    assert_eq!(parsed["packages"][0]["version"], "8.5.0-1");

    let orphans = call(
        "pkg.list",
        json!({ "raw": "libpng\nzlib\n", "orphans": true }),
        cwd.path(),
    )
    .unwrap();
    assert_eq!(orphans["scope"], "orphans");
    assert_eq!(
        orphans["packages"][0],
        json!({ "name": "libpng", "version": null })
    );
    assert_eq!(orphans["count"], 2);

    assert!(call(
        "pkg.list",
        json!({ "explicit": true, "orphans": true, "raw": "" }),
        cwd.path()
    )
    .is_err());
    assert!(call("pkg.list", json!({}), cwd.path()).is_err());
    assert!(call("pkg.list", json!({ "raw": "bad line extra\n" }), cwd.path()).is_err());
}

#[test]
fn pkg_owner_reads_fixture_files_and_parses_raw_output() {
    let fixture = build_fixture_root();
    let root = fixture.path().to_str().unwrap();

    let owned = call(
        "pkg.owner",
        json!({ "root": root, "path": "/usr/bin/ls" }),
        fixture.path(),
    )
    .unwrap();
    assert_eq!(
        owned,
        json!({
            "owned": true,
            "path": "/usr/bin/ls",
            "name": "coreutils",
            "version": "9.4-1",
            "argv": ["pacman", "-Qo", "--", "/usr/bin/ls"],
        })
    );

    let dir_owned = call(
        "pkg.owner",
        json!({ "root": root, "path": "/usr/bin" }),
        fixture.path(),
    )
    .unwrap();
    assert_eq!(dir_owned["owned"], true);
    assert_eq!(dir_owned["name"], "coreutils");

    let missing = call(
        "pkg.owner",
        json!({ "root": root, "path": "/usr/bin/does-not-exist" }),
        fixture.path(),
    )
    .unwrap();
    assert_eq!(missing["owned"], false);
    assert_eq!(missing["name"], Value::Null);
    assert_eq!(missing["version"], Value::Null);

    let raw_owned = call(
        "pkg.owner",
        json!({ "raw": "/opt/a is owned by b/file is owned by demo 1.2-3\n" }),
        fixture.path(),
    )
    .unwrap();
    assert_eq!(raw_owned["owned"], true);
    assert_eq!(raw_owned["path"], "/opt/a is owned by b/file");
    assert_eq!(raw_owned["name"], "demo");
    assert_eq!(raw_owned["version"], "1.2-3");

    let raw_empty = call("pkg.owner", json!({ "raw": "" }), fixture.path()).unwrap();
    assert_eq!(raw_empty["owned"], false);

    assert!(call(
        "pkg.owner",
        json!({ "root": root, "path": "relative/path" }),
        fixture.path()
    )
    .is_err());
}

#[test]
fn pkg_info_reads_fixture_desc_and_parses_qi_si_output() {
    let fixture = build_fixture_root();
    let root = fixture.path().to_str().unwrap();

    let found = call(
        "pkg.info",
        json!({ "root": root, "name": "coreutils" }),
        fixture.path(),
    )
    .unwrap();
    assert_eq!(found["found"], true);
    assert_eq!(found["name"], "coreutils");
    assert_eq!(found["version"], "9.4-1");
    assert_eq!(found["repository"], "core");
    assert_eq!(found["install_reason"], "explicit");
    assert_eq!(
        found["depends"],
        json!(["glibc>=2.38", "libacl", "libprov"])
    );
    assert_eq!(found["argv"], json!(["pacman", "-Qi", "--", "coreutils"]));

    let dep = call(
        "pkg.info",
        json!({ "root": root, "name": "curl" }),
        fixture.path(),
    )
    .unwrap();
    assert_eq!(dep["install_reason"], "dependency");

    let absent = call(
        "pkg.info",
        json!({ "root": root, "name": "nonexistent" }),
        fixture.path(),
    )
    .unwrap();
    assert_eq!(absent["found"], false);
    assert_eq!(absent["name"], Value::Null);
    assert_eq!(absent["depends"], json!([]));

    let qi = concat!(
        "Name            : neovim\n",
        "Version         : 0.10.0-1\n",
        "Description     : Fork of Vim aiming to improve user experience\n",
        "URL             : https://neovim.io\n",
        "Depends On      : libuv  lua51-lpeg\n",
        "                  tree-sitter  unibilium\n",
        "Required By     : None\n",
        "Install Reason  : Explicitly installed\n",
    );
    let parsed = call(
        "pkg.info",
        json!({ "name": "neovim", "raw": qi }),
        fixture.path(),
    )
    .unwrap();
    assert_eq!(parsed["found"], true);
    assert_eq!(parsed["url"], "https://neovim.io");
    assert_eq!(
        parsed["depends"],
        json!(["libuv", "lua51-lpeg", "tree-sitter", "unibilium"])
    );
    assert_eq!(parsed["required_by"], json!([]));

    // Mismatched name vs raw output is rejected.
    assert!(call(
        "pkg.info",
        json!({ "name": "curl", "raw": qi }),
        fixture.path()
    )
    .is_err());
}

#[test]
fn pkg_upgrade_plan_parses_checkupdates_and_computes_vercmp_plan() {
    let cwd = tempdir().unwrap();

    let raw = "linux-zen 6.8.2-1 -> 6.8.10-1\nopenssh 9.6p1-1 -> 9.7p1-1 [ignored]\n";
    let parsed = call(
        "pkg.upgrade_plan",
        json!({
            "raw": raw,
            "overwrite": ["/usr/share/omarchy/*"],
        }),
        cwd.path(),
    )
    .unwrap();
    assert_eq!(parsed["count"], 2);
    assert_eq!(parsed["ignored_count"], 1);
    assert_eq!(
        parsed["argv"],
        json!(["pacman", "-Syu", "--overwrite", "/usr/share/omarchy/*"])
    );

    let computed = call(
        "pkg.upgrade_plan",
        json!({
            "installed": ["linux-zen 6.8.2-1", "curl 8.5.0-1", "epoch-pkg 9.0-1"],
            "available": ["linux-zen 6.8.10-1", "curl 8.5.0-1", "epoch-pkg 1:1.0-1", "new-pkg 1.0-1"],
            "ignored": ["epoch-pkg"],
            "downgrade": true,
        }),
        cwd.path(),
    )
    .unwrap();
    assert_eq!(computed["count"], 2);
    assert_eq!(computed["ignored_count"], 1);
    assert_eq!(computed["argv"], json!(["pacman", "-Syyuu"]));
    assert_eq!(computed["upgrades"][0]["name"], "epoch-pkg");
    assert_eq!(computed["upgrades"][0]["ignored"], true);
    assert_eq!(computed["upgrades"][1]["name"], "linux-zen");
    assert_eq!(computed["upgrades"][1]["ignored"], false);

    assert!(call("pkg.upgrade_plan", json!({}), cwd.path()).is_err());
}

#[test]
fn pkg_set_load_reads_file_and_inline_text() {
    let dir = tempdir().unwrap();
    let set_file = dir.path().join("omarchy-base.packages");
    fs::write(
        &set_file,
        "# Base packages\nbase\n\nlinux-zen\n  neovim\n# comment\ngit\n",
    )
    .unwrap();

    let from_rel = call(
        "pkg.set_load",
        json!({ "path": "omarchy-base.packages" }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(
        from_rel["packages"],
        json!(["base", "linux-zen", "neovim", "git"])
    );
    assert_eq!(from_rel["count"], 4);
    assert_eq!(from_rel["path"], set_file.display().to_string());

    let from_text = call(
        "pkg.set_load",
        json!({ "text": "# only comments\n\n" }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(from_text["packages"], json!([]));
    assert_eq!(from_text["count"], 0);
    assert_eq!(from_text["path"], Value::Null);

    assert!(call(
        "pkg.set_load",
        json!({ "text": "base\nBAD NAME\n" }),
        dir.path()
    )
    .is_err());
    assert!(call(
        "pkg.set_load",
        json!({ "path": "omarchy-base.packages", "text": "git" }),
        dir.path()
    )
    .is_err());
}

#[test]
fn pkg_ensure_plans_and_verifies_against_fixture_root() {
    let fixture = build_fixture_root();
    let root = fixture.path().to_str().unwrap();

    let planned = call(
        "pkg.ensure",
        json!({
            "present": ["git", "neovim"],
            "absent": ["orphan-lib", "not-installed"],
            "root": root,
            "remove_mode": "cascade_no_save",
        }),
        fixture.path(),
    )
    .unwrap();
    assert_eq!(planned["outcome"], "planned");
    assert_eq!(planned["to_install"], json!(["neovim"]));
    assert_eq!(planned["to_remove"], json!(["orphan-lib"]));
    assert_eq!(planned["already"], json!(["git", "not-installed"]));
    assert_eq!(
        planned["install_argv"],
        json!(["pacman", "-S", "--needed", "--noconfirm", "--", "neovim"])
    );
    assert_eq!(
        planned["remove_argv"],
        json!(["pacman", "-Rns", "--noconfirm", "--", "orphan-lib"])
    );
    assert_eq!(planned["changed"], true);
    assert_eq!(planned["verified"], false);

    // Verified success with post_installed.
    let ok = call(
        "pkg.ensure",
        json!({
            "present": ["git", "neovim"],
            "absent": ["orphan-lib"],
            "installed": ["git", "orphan-lib"],
            "post_installed": ["git", "neovim"],
            "dry_run": false,
        }),
        fixture.path(),
    )
    .unwrap();
    assert_eq!(ok["outcome"], "ok");
    assert_eq!(ok["installed"], json!(["neovim"]));
    assert_eq!(ok["removed"], json!(["orphan-lib"]));
    assert_eq!(ok["failed"], json!([]));
    assert_eq!(ok["changed"], true);
    assert_eq!(ok["verified"], true);

    // Partial failure when post-check -Q misses an install and still sees a removed package.
    let partial = call(
        "pkg.ensure",
        json!({
            "present": ["neovim"],
            "absent": ["orphan-lib"],
            "installed": ["orphan-lib"],
            "post_installed": ["orphan-lib"],
            "dry_run": false,
        }),
        fixture.path(),
    )
    .unwrap();
    assert_eq!(partial["outcome"], "partial");
    assert_eq!(partial["failed"], json!(["neovim", "orphan-lib"]));
    assert_eq!(partial["changed"], false);

    // Conflicting present + absent refused.
    assert!(call(
        "pkg.ensure",
        json!({ "present": ["git"], "absent": ["git"], "installed": [] }),
        fixture.path()
    )
    .is_err());

    // Live execution without post_installed is refused in-process.
    assert!(call(
        "pkg.ensure",
        json!({ "present": ["git"], "dry_run": false }),
        fixture.path()
    )
    .is_err());
}

#[test]
fn pkg_sync_set_computes_delta_against_fixture_root_and_respects_remove_extra() {
    let fixture = build_fixture_root();
    let root = fixture.path().to_str().unwrap();
    let set_file = fixture.path().join("omarchy-base.packages");
    fs::write(&set_file, "# base\ncoreutils\nneovim\n").unwrap();

    let delta = call(
        "pkg.sync_set",
        json!({
            "path": "omarchy-base.packages",
            "root": root,
            "explicit_only": true,
        }),
        fixture.path(),
    )
    .unwrap();
    assert_eq!(delta["outcome"], "changes_needed");
    assert_eq!(delta["desired"], json!(["coreutils", "neovim"]));
    assert_eq!(delta["install"], json!(["neovim"]));
    assert_eq!(delta["extra"], json!(["git"]));
    assert_eq!(delta["remove"], json!([]));
    assert_eq!(
        delta["install_argv"],
        json!(["pacman", "-S", "--needed", "--noconfirm", "--", "neovim"])
    );
    assert_eq!(delta["remove_argv"], Value::Null);

    let with_remove = call(
        "pkg.sync_set",
        json!({
            "path": "omarchy-base.packages",
            "root": root,
            "explicit_only": true,
            "remove_extra": true,
            "remove_mode": "cascade",
        }),
        fixture.path(),
    )
    .unwrap();
    assert_eq!(with_remove["remove"], json!(["git"]));
    assert_eq!(
        with_remove["remove_argv"],
        json!(["pacman", "-Rs", "--noconfirm", "--", "git"])
    );

    let synced = call(
        "pkg.sync_set",
        json!({
            "packages": ["coreutils", "git"],
            "root": root,
            "explicit_only": true,
        }),
        fixture.path(),
    )
    .unwrap();
    assert_eq!(synced["outcome"], "in_sync");
    assert_eq!(synced["changed"], false);
    assert_eq!(synced["install_argv"], Value::Null);
    assert_eq!(synced["remove_argv"], Value::Null);
}

#[test]
fn db_lock_wait_times_out_clears_and_observes_cancellation() {
    let dir = tempdir().unwrap();
    let lock_path = dir.path().join("db.lck");
    fs::write(&lock_path, "").unwrap();

    // Immediate timeout on pkg.ensure.
    let ensure_timeout = call(
        "pkg.ensure",
        json!({
            "present": ["git"],
            "installed": [],
            "lock_path": lock_path,
            "lock_timeout_ms": 0,
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(ensure_timeout["outcome"], "lock_timeout");
    assert_eq!(ensure_timeout["changed"], false);
    assert_eq!(ensure_timeout["lock_path"], lock_path.display().to_string());

    // Bounded timeout on pkg.sync_set.
    let sync_timeout = call(
        "pkg.sync_set",
        json!({
            "text": "git\n",
            "installed": [],
            "lock_path": lock_path,
            "lock_timeout_ms": 40,
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(sync_timeout["outcome"], "lock_timeout");
    assert_eq!(sync_timeout["changed"], false);
    assert!(sync_timeout["waited_ms"].as_u64().unwrap() >= 30);

    // Lock cleared before timeout succeeds.
    let remover_path = lock_path.clone();
    let handle = thread::spawn(move || {
        thread::sleep(Duration::from_millis(40));
        let _ = fs::remove_file(remover_path);
    });
    let outcome = arch::wait_for_db_lock(&lock_path, 2_000, Duration::from_millis(15), || {
        Ok::<(), ()>(())
    })
    .unwrap();
    handle.join().unwrap();
    assert!(matches!(outcome, LockWaitOutcome::Acquired { .. }));

    // Cooperative cancellation interrupts waiting promptly.
    fs::write(&lock_path, "").unwrap();
    let checks = Arc::new(AtomicUsize::new(0));
    let checks_cb = Arc::clone(&checks);
    let cancel_cb = move || {
        if checks_cb.fetch_add(1, Ordering::Relaxed) >= 2 {
            Err(ExecutionBudgetExceeded::Cancelled)
        } else {
            Ok(())
        }
    };
    let ctx = ExecutionContext::new(&cancel_cb);
    let err = execute_with_context(
        "pkg.ensure",
        &args_map(json!({
            "present": ["git"],
            "installed": [],
            "lock_path": lock_path,
            "lock_timeout_ms": 5_000,
        })),
        b"",
        dir.path(),
        &ctx,
    )
    .unwrap_err();
    assert_eq!(err.code, "cancelled");

    let direct_err =
        arch::wait_for_db_lock(&lock_path, 5_000, Duration::from_millis(10), || Err("stop"));
    assert!(matches!(direct_err, Err(LockWaitError::Checkpoint("stop"))));
}

#[test]
fn all_seven_manifests_validate_and_examples_execute() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");
    let names = [
        "core.pkg_ensure.json",
        "core.pkg_list.json",
        "core.pkg_owner.json",
        "core.pkg_info.json",
        "core.pkg_upgrade_plan.json",
        "core.pkg_set_load.json",
        "core.pkg_sync_set.json",
    ];
    let sources: Vec<String> = names
        .iter()
        .map(|file| fs::read_to_string(manifest_dir.join(file)).unwrap())
        .collect();
    let registry = Registry::from_sources(&sources).expect("all 7 manifests must validate");
    let manifests = registry.manifests().unwrap();
    assert_eq!(manifests.len(), 7);

    for manifest in manifests {
        assert_eq!(manifest.execution_backend(), AppletBackend::InProcess);
        let contract = manifest.execution_contract().unwrap();
        for effect in &contract.effects {
            assert_ne!(
                effect_category(effect),
                "undeclared",
                "{}: effect {effect:?} must be placed in EXPLICIT_EFFECTS",
                manifest.name
            );
        }
        assert_eq!(manifest.examples.len(), 1, "{}", manifest.name);
        let example = &manifest.examples[0];
        let parsed = flow::parser::parse(&example.program)
            .unwrap_or_else(|e| panic!("{}: example failed to parse: {e:#}", manifest.name));
        let [step] = parsed.steps.as_slice() else {
            panic!("{}: expected single step in example", manifest.name);
        };
        let StepKind::Invoke {
            call: invocation,
            connection: Connection::Start,
        } = &step.kind
        else {
            panic!("{}: expected direct invocation", manifest.name);
        };
        let resolved = registry.resolve_call(invocation).unwrap();
        assert_eq!(resolved.name, manifest.name);
        resolved
            .validate(invocation)
            .unwrap_or_else(|e| panic!("{}: example failed validation: {e:#}", manifest.name));
        let args: Map<String, Value> = invocation
            .parameters
            .iter()
            .map(|(k, v)| (k.clone(), ast_to_json(v)))
            .collect();
        let temp = tempdir().unwrap();
        let actual = execute_in_cwd(&invocation.operation, &args, b"", temp.path()).unwrap();
        assert_eq!(actual, example.expected_output, "{}", manifest.name);
    }
}
