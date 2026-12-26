//! #334: Tests for the Ubuntu/Debian apt, dpkg, and snap package applets (`apt.ensure`,
//! `apt.policy`, `apt.autoremove`, `dpkg.list`, `snap.list`, `snap.ensure`, `snap.refresh_plan`),
//! `/var/lib/dpkg/status` and `/var/lib/apt/extended_states` fixture readers, lock timeouts
//! (`/var/lib/dpkg/lock-frontend`, `/var/lib/apt/lists/lock`), `conffile_policy` options, and
//! manifest contract validation.

use flow::applets::{
    execute_in_cwd, execute_with_context, ExecutionBudgetExceeded, ExecutionContext,
};
use flow::ast::{Connection, StepKind, Value as AstValue};
use flow::contracts::{effect_category, AppletBackend};
use flow::manifest::Registry;
use flow::packages::arch::{LockWaitError, LockWaitOutcome};
use flow::packages::{self as deb, Conffile, SnapSpec};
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

fn write_dpkg_fixture(root: &Path, status: &str, extended_states: Option<&str>) {
    let dpkg_dir = root.join("var/lib/dpkg");
    fs::create_dir_all(&dpkg_dir).unwrap();
    fs::write(dpkg_dir.join("status"), status).unwrap();
    if let Some(ext) = extended_states {
        let apt_dir = root.join("var/lib/apt");
        fs::create_dir_all(&apt_dir).unwrap();
        fs::write(apt_dir.join("extended_states"), ext).unwrap();
    }
}

const CLEAN_DPKG_STATUS: &str = concat!(
    "Package: curl\n",
    "Status: install ok installed\n",
    "Priority: optional\n",
    "Section: web\n",
    "Architecture: amd64\n",
    "Version: 8.5.0-2ubuntu10.4\n",
    "Depends: libc6 (>= 2.34), libcurl4t64 (= 8.5.0-2ubuntu10.4)\n",
    "Description: command line tool for transferring data with URL syntax\n",
    " curl is a command line tool.\n",
    "\n",
    "Package: git\n",
    "Status: hold ok installed\n",
    "Priority: optional\n",
    "Section: vcs\n",
    "Architecture: amd64\n",
    "Version: 1:2.43.0-1ubuntu7.1\n",
    "Depends: libc6 (>= 2.34), libcurl4t64\n",
    "Description: fast, scalable, distributed revision control system\n",
    "\n",
    "Package: libc6\n",
    "Status: install ok installed\n",
    "Priority: required\n",
    "Section: libs\n",
    "Architecture: amd64\n",
    "Version: 2.39-0ubuntu8.3\n",
    "Description: GNU C Library: Shared libraries\n",
    "\n",
    "Package: libcurl4t64\n",
    "Status: install ok installed\n",
    "Priority: optional\n",
    "Section: libs\n",
    "Architecture: amd64\n",
    "Version: 8.5.0-2ubuntu10.4\n",
    "Depends: libc6 (>= 2.34)\n",
    "Description: easy-to-use client-side URL transfer library\n",
    "\n",
    "Package: libunused-top\n",
    "Status: install ok installed\n",
    "Priority: optional\n",
    "Section: libs\n",
    "Architecture: amd64\n",
    "Version: 1.0-1\n",
    "Depends: libunused-leaf (>= 1.0)\n",
    "Description: unused library depending on leaf\n",
    "\n",
    "Package: libunused-leaf\n",
    "Status: install ok installed\n",
    "Priority: optional\n",
    "Section: libs\n",
    "Architecture: amd64\n",
    "Version: 1.2-1\n",
    "Description: unused leaf library\n",
    "\n",
    "Package: oldconf\n",
    "Status: deinstall ok config-files\n",
    "Priority: optional\n",
    "Section: utils\n",
    "Architecture: amd64\n",
    "Version: 0.9-2\n",
    "Conffiles:\n",
    " /etc/oldconf.conf 0123456789abcdef\n",
    "Description: removed package with leftover config\n",
);

const CLEAN_EXTENDED_STATES: &str = concat!(
    "Package: libcurl4t64\n",
    "Architecture: amd64\n",
    "Auto-Installed: 1\n",
    "\n",
    "Package: libunused-top\n",
    "Architecture: amd64\n",
    "Auto-Installed: 1\n",
    "\n",
    "Package: libunused-leaf\n",
    "Architecture: amd64\n",
    "Auto-Installed: 1\n",
    "\n",
    "Package: libc6\n",
    "Architecture: amd64\n",
    "Auto-Installed: 1\n",
);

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
fn dpkg_list_reads_fixture_status_and_raw_query() {
    let dir = tempdir().unwrap();
    write_dpkg_fixture(dir.path(), CLEAN_DPKG_STATUS, Some(CLEAN_EXTENDED_STATES));
    let root = dir.path().to_str().unwrap();

    let all = call("dpkg.list", json!({ "root": root }), dir.path()).unwrap();
    assert_eq!(all["count"], 7);
    assert_eq!(all["needs_configure"], json!([]));
    assert_eq!(
        all["argv"],
        json!([
            "dpkg-query",
            "-W",
            "-f=${Package}\\t${Architecture}\\t${Status}\\t${Version}\\n"
        ])
    );

    let git = all["packages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "git")
        .unwrap();
    assert_eq!(git["held"], true);
    assert_eq!(git["state"], "installed");
    assert_eq!(git["auto_installed"], false);

    let libcurl = all["packages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "libcurl4t64")
        .unwrap();
    assert_eq!(libcurl["auto_installed"], true);

    let installed_only = call(
        "dpkg.list",
        json!({ "root": root, "installed_only": true }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(installed_only["count"], 6);

    let filtered = call(
        "dpkg.list",
        json!({ "root": root, "packages": ["curl", "oldconf"] }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(filtered["count"], 2);
    assert_eq!(filtered["packages"][1]["state"], "config-files");

    let raw = call(
        "dpkg.list",
        json!({
            "raw": "curl\tamd64\tinstall ok installed\t8.5.0-2ubuntu10.4\nbroken\tamd64\tinstall ok half-configured\t1.0-1\n"
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(raw["count"], 2);
    assert_eq!(raw["needs_configure"], json!(["broken"]));

    assert!(call("dpkg.list", json!({}), dir.path()).is_err());
    assert!(call("dpkg.list", json!({ "root": root, "raw": "" }), dir.path()).is_err());
}

#[test]
fn apt_ensure_supports_conffile_policies_idempotency_and_held_outcomes() {
    let dir = tempdir().unwrap();
    write_dpkg_fixture(dir.path(), CLEAN_DPKG_STATUS, Some(CLEAN_EXTENDED_STATES));
    let root = dir.path().to_str().unwrap();

    assert_eq!(Conffile::parse("keep_old"), Some(Conffile::KeepOld));
    assert_eq!(Conffile::parse("install_new"), Some(Conffile::KeepNew));
    assert_eq!(Conffile::parse("keep_new"), Some(Conffile::KeepNew));
    assert_eq!(Conffile::KeepOld.dpkg_flag(), "--force-confold");
    assert_eq!(Conffile::KeepNew.dpkg_flag(), "--force-confnew");

    // Already installed -> changed: false, no install_argv.
    let ok = call(
        "apt.ensure",
        json!({ "packages": ["curl", "git"], "root": root }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(ok["outcome"], "ok");
    assert_eq!(ok["changed"], false);
    assert_eq!(ok["to_install"], json!([]));
    assert_eq!(ok["already"], json!(["curl", "git"]));
    assert_eq!(ok["install_argv"], Value::Null);
    assert_eq!(ok["simulate_argv"], Value::Null);

    // install_new policy emits --force-confnew.
    let plan_new = call(
        "apt.ensure",
        json!({
            "packages": ["curl", "jq", "oldconf"],
            "root": root,
            "conffile_policy": "install_new",
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(plan_new["outcome"], "planned");
    assert_eq!(plan_new["conffile_policy"], "install_new");
    assert_eq!(plan_new["to_install"], json!(["jq", "oldconf"]));
    assert_eq!(plan_new["already"], json!(["curl"]));
    assert_eq!(plan_new["changed"], true);
    assert!(plan_new["install_argv"]
        .as_array()
        .unwrap()
        .contains(&json!("Dpkg::Options::=--force-confnew")));

    // Held package requested at another version -> outcome: held.
    let held = call(
        "apt.ensure",
        json!({
            "packages": ["git=1:2.45.0-1"],
            "root": root,
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(held["outcome"], "held");
    assert_eq!(held["changed"], false);

    // Interrupted dpkg state in fixture root -> dpkg_configure_needed.
    let broken_dir = tempdir().unwrap();
    write_dpkg_fixture(
        broken_dir.path(),
        "Package: nginx\nStatus: install ok half-configured\nArchitecture: amd64\nVersion: 1.24.0-2\n",
        None,
    );
    let broken = call(
        "apt.ensure",
        json!({
            "packages": ["curl"],
            "root": broken_dir.path().to_str().unwrap(),
        }),
        broken_dir.path(),
    )
    .unwrap();
    assert_eq!(broken["outcome"], "dpkg_configure_needed");
    assert_eq!(broken["needs_configure"], json!(["nginx"]));
    assert_eq!(
        broken["configure_argv"],
        json!(["dpkg", "--configure", "-a"])
    );
    assert_eq!(broken["changed"], false);
}

#[test]
fn apt_ensure_parses_simulate_plan_and_typed_apt_failures() {
    let dir = tempdir().unwrap();

    let sim_removal = concat!(
        "Reading package lists...\n",
        "Building dependency tree...\n",
        "Reading state information...\n",
        "The following packages will be REMOVED:\n",
        "  conflictpkg\n",
        "The following NEW packages will be installed:\n",
        "  jq\n",
        "0 upgraded, 1 newly installed, 1 to remove and 0 not upgraded.\n",
        "Remv conflictpkg [1.0-1]\n",
        "Inst jq (1.7.1-3build1 Ubuntu:24.04/noble [amd64])\n",
        "Conf jq (1.7.1-3build1 Ubuntu:24.04/noble [amd64])\n",
    );
    let refused = call(
        "apt.ensure",
        json!({
            "packages": ["jq"],
            "simulate_raw": sim_removal,
            "conffile_policy": "keep_old",
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(refused["outcome"], "removal_refused");
    assert_eq!(refused["removals"], json!(["conflictpkg"]));
    assert_eq!(refused["changed"], false);
    assert_eq!(refused["plan"].as_array().unwrap().len(), 3);

    let allowed = call(
        "apt.ensure",
        json!({
            "packages": ["jq"],
            "simulate_raw": sim_removal,
            "allow_removals": true,
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(allowed["outcome"], "planned");
    assert_eq!(allowed["changed"], true);

    let locked = call(
        "apt.ensure",
        json!({
            "packages": ["jq"],
            "simulate_raw": "E: Could not get lock /var/lib/dpkg/lock-frontend. It is held by process 42 (unattended-upgrade)\n",
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(locked["outcome"], "lock_timeout");
    assert_eq!(locked["changed"], false);

    let interrupted = call(
        "apt.ensure",
        json!({
            "packages": ["jq"],
            "simulate_raw": "E: dpkg was interrupted, you must manually run 'sudo dpkg --configure -a' to correct the problem.\n",
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(interrupted["outcome"], "dpkg_configure_needed");
    assert_eq!(
        interrupted["configure_argv"],
        json!(["dpkg", "--configure", "-a"])
    );

    let unknown = call(
        "apt.ensure",
        json!({
            "packages": ["nosuchpkg"],
            "simulate_raw": "E: Unable to locate package nosuchpkg\n",
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(unknown["outcome"], "unknown_package");
    assert_eq!(unknown["changed"], false);

    // Live execution without dry_run is refused in-process.
    assert!(call(
        "apt.ensure",
        json!({ "packages": ["jq"], "dry_run": false }),
        dir.path()
    )
    .is_err());
}

#[test]
fn apt_locks_wait_timeout_and_observe_cancellation() {
    let dir = tempdir().unwrap();
    let dpkg_lock = dir.path().join("lock-frontend");
    let lists_lock = dir.path().join("lists-lock");
    fs::write(&dpkg_lock, "").unwrap();
    fs::write(&lists_lock, "").unwrap();

    // Multi-lock timeout returns lock_timeout naming the held lock.
    let timeout = call(
        "apt.ensure",
        json!({
            "packages": ["jq"],
            "lock_paths": [dpkg_lock, lists_lock],
            "lock_timeout_ms": 40,
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(timeout["outcome"], "lock_timeout");
    assert_eq!(timeout["changed"], false);
    assert_eq!(timeout["lock_path"], dpkg_lock.display().to_string());
    assert!(timeout["waited_ms"].as_u64().unwrap() >= 30);

    // Removing only the first lock still blocks on the second lock.
    fs::remove_file(&dpkg_lock).unwrap();
    let second_timeout = call(
        "apt.autoremove",
        json!({
            "raw": "0 upgraded, 0 newly installed, 0 to remove and 0 not upgraded.\n",
            "lock_paths": [dpkg_lock, lists_lock],
            "lock_timeout_ms": 0,
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(second_timeout["outcome"], "lock_timeout");
    assert_eq!(
        second_timeout["lock_path"],
        lists_lock.display().to_string()
    );

    // Clearing remaining lock before deadline succeeds.
    let remover = lists_lock.clone();
    let handle = thread::spawn(move || {
        thread::sleep(Duration::from_millis(35));
        let _ = fs::remove_file(remover);
    });
    let outcome = deb::wait_for_apt_locks(
        &[dpkg_lock.as_path(), lists_lock.as_path()],
        2_000,
        Duration::from_millis(15),
        || Ok::<(), ()>(()),
    )
    .unwrap();
    handle.join().unwrap();
    assert!(matches!(outcome, LockWaitOutcome::Acquired { .. }));

    // Cooperative cancellation interrupts waiting promptly.
    fs::write(&dpkg_lock, "").unwrap();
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
        "apt.ensure",
        &args_map(json!({
            "packages": ["jq"],
            "lock_path": dpkg_lock,
            "lock_timeout_ms": 5_000,
        })),
        b"",
        dir.path(),
        &ctx,
    )
    .unwrap_err();
    assert_eq!(err.code, "cancelled");

    let direct_err = deb::wait_for_apt_locks(
        &[dpkg_lock.as_path()],
        5_000,
        Duration::from_millis(10),
        || Err("stop"),
    );
    assert!(matches!(direct_err, Err(LockWaitError::Checkpoint("stop"))));
}

#[test]
fn apt_policy_parses_versions_pins_phased_updates_and_missing() {
    let dir = tempdir().unwrap();
    let raw = concat!(
        "curl:\n",
        "  Installed: 8.5.0-2ubuntu10.3\n",
        "  Candidate: 8.5.0-2ubuntu10.4\n",
        "  Version table:\n",
        "     8.5.0-2ubuntu10.4 500 (phased 40%)\n",
        "        500 http://archive.ubuntu.com/ubuntu noble-updates/main amd64 Packages\n",
        "        500 http://security.ubuntu.com/ubuntu noble-security/main amd64 Packages\n",
        " *** 8.5.0-2ubuntu10.3 500\n",
        "        500 http://archive.ubuntu.com/ubuntu noble/main amd64 Packages\n",
        "        100 /var/lib/dpkg/status\n",
        "openssh-server:\n",
        "  Installed: (none)\n",
        "  Candidate: 1:9.6p1-3ubuntu13.5\n",
        "  Package pin: 1:9.6p1-3ubuntu13.5\n",
        "  Version table:\n",
        "     1:9.6p1-3ubuntu13.5 990\n",
        "        500 http://archive.ubuntu.com/ubuntu noble-updates/main amd64 Packages\n",
        "N: Unable to locate package nosuchpkg\n",
    );
    let parsed = call(
        "apt.policy",
        json!({ "packages": ["curl", "openssh-server", "nosuchpkg"], "raw": raw }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(parsed["count"], 2);
    assert_eq!(parsed["missing"], json!(["nosuchpkg"]));
    assert_eq!(
        parsed["argv"],
        json!([
            "apt-cache",
            "policy",
            "--",
            "curl",
            "openssh-server",
            "nosuchpkg"
        ])
    );
    assert_eq!(parsed["entries"][0]["versions"][0]["priority"], 500);
    assert_eq!(
        parsed["entries"][0]["versions"][0]["sources"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(parsed["entries"][0]["versions"][1]["installed"], true);
    assert_eq!(parsed["entries"][1]["installed"], Value::Null);
    assert_eq!(parsed["entries"][1]["pin"], "1:9.6p1-3ubuntu13.5");
}

#[test]
fn apt_autoremove_handles_fixture_root_and_simulate_raw() {
    let dir = tempdir().unwrap();
    write_dpkg_fixture(dir.path(), CLEAN_DPKG_STATUS, Some(CLEAN_EXTENDED_STATES));
    let root = dir.path().to_str().unwrap();

    // Fixed-point computation finds libunused-top and libunused-leaf while keeping required libc6
    // and depended-on libcurl4t64.
    let from_root = call(
        "apt.autoremove",
        json!({ "root": root, "purge": true }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(from_root["outcome"], "planned");
    assert_eq!(
        from_root["packages"],
        json!(["libunused-leaf", "libunused-top"])
    );
    assert_eq!(from_root["count"], 2);
    assert_eq!(
        from_root["simulate_argv"],
        json!(["apt-get", "autoremove", "--simulate", "--purge", "-y"])
    );
    assert_eq!(
        from_root["autoremove_argv"],
        json!([
            "apt-get",
            "-o",
            "DPkg::Lock::Timeout=0",
            "autoremove",
            "--purge",
            "-y"
        ])
    );

    let from_raw = call(
        "apt.autoremove",
        json!({
            "raw": "Reading package lists...\n0 upgraded, 0 newly installed, 1 to remove and 0 not upgraded.\nPurg libold1 [1.0-1]\n",
            "purge": true,
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(from_raw["outcome"], "planned");
    assert_eq!(from_raw["packages"], json!(["libold1"]));
    assert_eq!(from_raw["plan"][0]["action"], "remove");

    let empty = call(
        "apt.autoremove",
        json!({ "raw": "0 upgraded, 0 newly installed, 0 to remove and 0 not upgraded.\n" }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(empty["outcome"], "ok");
    assert_eq!(empty["changed"], false);
    assert_eq!(empty["autoremove_argv"], Value::Null);
}

#[test]
fn snap_list_ensure_and_refresh_plan_cover_ubuntu_fixtures() {
    let dir = tempdir().unwrap();
    let list_raw = concat!(
        "Name               Version          Rev    Tracking       Publisher   Notes\n",
        "bare               1.0              5      latest/stable  canonical✓  base\n",
        "firefox            125.0.2-1        4173   latest/stable  mozilla✓    -\n",
        "lxd                5.21.1-f287d43   27948  5.21/stable    canonical✓  disabled,held\n",
        "code               1.89.0           158    latest/stable  vscode✓     classic\n",
    );
    let listed = call("snap.list", json!({ "raw": list_raw }), dir.path()).unwrap();
    assert_eq!(listed["count"], 4);
    assert_eq!(listed["argv"], json!(["snap", "list", "--color=never"]));
    assert_eq!(listed["snaps"][1]["notes"], json!([]));
    assert_eq!(listed["snaps"][2]["notes"], json!(["disabled", "held"]));
    assert_eq!(listed["snaps"][3]["notes"], json!(["classic"]));

    let none_installed = call(
        "snap.list",
        json!({ "raw": "No snaps are installed yet. Try 'snap install hello-world'.\n" }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(none_installed["count"], 0);

    let ensured = call(
        "snap.ensure",
        json!({
            "present": ["firefox", "jq"],
            "absent": ["lxd", "vlc"],
            "raw": list_raw,
            "channel": "latest/stable",
            "classic": true,
            "purge": true,
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(ensured["outcome"], "planned");
    assert_eq!(ensured["to_install"], json!(["jq"]));
    assert_eq!(ensured["to_remove"], json!(["lxd"]));
    assert_eq!(ensured["already"], json!(["firefox", "vlc"]));
    assert_eq!(
        ensured["install_argvs"],
        json!([[
            "snap",
            "install",
            "--channel=latest/stable",
            "--classic",
            "--",
            "jq"
        ]])
    );
    assert_eq!(
        ensured["remove_argvs"],
        json!([["snap", "remove", "--purge", "--", "lxd"]])
    );

    let idempotent = call(
        "snap.ensure",
        json!({
            "present": ["firefox"],
            "absent": ["vlc"],
            "installed": ["firefox"],
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(idempotent["outcome"], "ok");
    assert_eq!(idempotent["changed"], false);

    // Reject hostile snap names and channels.
    assert!(SnapSpec::parse("--classic").is_err());
    assert!(SnapSpec::parse("foo--bar").is_err());
    assert!(call(
        "snap.ensure",
        json!({ "present": ["jq"], "channel": "latest/../edge" }),
        dir.path()
    )
    .is_err());
    assert!(call(
        "snap.ensure",
        json!({ "present": ["jq"], "absent": ["jq"] }),
        dir.path()
    )
    .is_err());

    let refresh_raw = concat!(
        "Name     Version    Rev    Size   Publisher   Notes\n",
        "firefox  126.0-1    4259   268MB  mozilla✓    -\n",
        "code     1.89.1     159    315MB  vscode✓     classic\n",
    );
    let plan = call(
        "snap.refresh_plan",
        json!({ "raw": refresh_raw }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(plan["count"], 2);
    assert_eq!(plan["up_to_date"], false);
    assert_eq!(plan["updates"][0]["size"], "268MB");
    assert_eq!(plan["updates"][1]["notes"], json!(["classic"]));
    assert_eq!(
        plan["argv"],
        json!(["snap", "refresh", "--list", "--color=never"])
    );

    let up_to_date = call(
        "snap.refresh_plan",
        json!({ "raw": "All snaps up to date.\n" }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(up_to_date["count"], 0);
    assert_eq!(up_to_date["up_to_date"], true);
}

#[test]
fn all_seven_ubuntu_manifests_validate_and_examples_execute() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");
    let names = [
        "core.apt_ensure.json",
        "core.apt_policy.json",
        "core.apt_autoremove.json",
        "core.dpkg_list.json",
        "core.snap_list.json",
        "core.snap_ensure.json",
        "core.snap_refresh_plan.json",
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
        assert!(
            !manifest.phrases.is_empty(),
            "{}: phrases required",
            manifest.name
        );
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
