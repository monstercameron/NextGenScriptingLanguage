//! #326: Comprehensive tests for the typed systemd applets (`systemd.unit_state`,
//! `systemd.ensure`, `systemd.reload`, `systemd.try_restart`, `systemd.reset_failed`,
//! `systemd.daemon_reload`, `systemd.list_failed`, `systemd.list_timers`), fixture
//! decoding, desired-state idempotency, hostile unit name rejection, and manifest
//! validation (including compatibility with the 6 existing `systemd.user.*` manifests).

use flow::applets::execute_in_cwd;
use flow::ast::{Connection, StepKind, Value as AstValue};
use flow::contracts::{effect_category, AppletBackend};
use flow::manifest::Registry;
use serde_json::{json, Map, Value};
use std::fs;
use std::path::Path;
use tempfile::tempdir;

fn args_map(value: Value) -> Map<String, Value> {
    value.as_object().cloned().expect("args must be an object")
}

fn call(op: &str, args: Value, cwd: &Path) -> Result<Value, flow::applets::AppletError> {
    execute_in_cwd(op, &args_map(args), b"", cwd)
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

const ACTIVE_FIXTURE: &str = "\
Id=nginx.service
LoadState=loaded
ActiveState=active
SubState=running
UnitFileState=enabled
Result=success
MainPID=1234
ExecMainStatus=0
ActiveEnterTimestamp=Sun 2026-10-18 12:00:00 UTC
NeedDaemonReload=no
";

const INACTIVE_FIXTURE: &str = "\
Id=backup.service
LoadState=loaded
ActiveState=inactive
SubState=dead
UnitFileState=disabled
Result=success
MainPID=0
ExecMainStatus=0
ActiveEnterTimestamp=
NeedDaemonReload=no
";

const FAILED_FIXTURE: &str = "\
Id=worker.service
LoadState=loaded
ActiveState=failed
SubState=failed
UnitFileState=enabled
Result=exit-code
MainPID=0
ExecMainStatus=1
ActiveEnterTimestamp=Sun 2026-10-18 11:00:00 UTC
NeedDaemonReload=no
";

const MASKED_FIXTURE: &str = "\
Id=bluetooth.service
LoadState=masked
ActiveState=inactive
SubState=dead
UnitFileState=masked
Result=success
MainPID=0
ExecMainStatus=0
NeedDaemonReload=no
";

const MISSING_FIXTURE: &str = "\
Id=does-not-exist.service
LoadState=not-found
ActiveState=inactive
SubState=dead
UnitFileState=
Result=success
MainPID=0
ExecMainStatus=0
NeedDaemonReload=no
";

#[test]
fn unit_state_decodes_distinct_outcomes_for_active_inactive_failed_masked_and_missing() {
    let dir = tempdir().unwrap();

    let active = call(
        "systemd.unit_state",
        json!({"unit": "nginx.service", "scope": "system", "raw": ACTIVE_FIXTURE}),
        dir.path(),
    )
    .unwrap();
    assert_eq!(active["outcome"], "active");
    assert_eq!(active["scope"], "system");
    assert_eq!(active["privileged"], true);
    assert_eq!(active["load"], "loaded");
    assert_eq!(active["active"], "active");
    assert_eq!(active["sub"], "running");
    assert_eq!(active["enabled"], "enabled");
    assert_eq!(active["result"], "success");
    assert_eq!(active["main_pid"], 1234);
    assert_eq!(active["exec_main_status"], 0);
    assert_eq!(active["since"], "Sun 2026-10-18 12:00:00 UTC");
    assert_eq!(active["need_daemon_reload"], false);
    assert_eq!(active["argv"][0], "systemctl");
    assert_eq!(active["argv"][1], "show");
    assert!(active["argv"].as_array().unwrap().contains(&json!("--")));

    let inactive = call(
        "systemd.unit_state",
        json!({"unit": "backup.service", "raw": INACTIVE_FIXTURE}),
        dir.path(),
    )
    .unwrap();
    assert_eq!(inactive["outcome"], "inactive");
    assert_eq!(inactive["scope"], "user");
    assert_eq!(inactive["privileged"], false);
    assert_eq!(inactive["main_pid"], Value::Null);
    assert_eq!(inactive["since"], Value::Null);
    assert_eq!(inactive["argv"][1], "--user");

    let failed = call(
        "systemd.unit_state",
        json!({"unit": "worker.service", "raw": FAILED_FIXTURE}),
        dir.path(),
    )
    .unwrap();
    assert_eq!(failed["outcome"], "failed");
    assert_eq!(failed["active"], "failed");
    assert_eq!(failed["sub"], "failed");
    assert_eq!(failed["result"], "exit-code");
    assert_eq!(failed["exec_main_status"], 1);
    assert_eq!(failed["main_pid"], Value::Null);

    let masked = call(
        "systemd.unit_state",
        json!({"unit": "bluetooth.service", "raw": MASKED_FIXTURE}),
        dir.path(),
    )
    .unwrap();
    assert_eq!(masked["outcome"], "masked");
    assert_eq!(masked["load"], "masked");
    assert_eq!(masked["enabled"], "masked");

    let masked_runtime = call(
        "systemd.unit_state",
        json!({
            "unit": "cups.service",
            "raw": "Id=cups.service\nLoadState=loaded\nActiveState=inactive\nSubState=dead\nUnitFileState=masked-runtime\n"
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(masked_runtime["outcome"], "masked");

    let missing = call(
        "systemd.unit_state",
        json!({"unit": "does-not-exist.service", "raw": MISSING_FIXTURE}),
        dir.path(),
    )
    .unwrap();
    assert_eq!(missing["outcome"], "not_found");
    assert_eq!(missing["load"], "not-found");
    assert_eq!(missing["enabled"], Value::Null);

    let empty = call(
        "systemd.unit_state",
        json!({"unit": "empty.service", "raw": ""}),
        dir.path(),
    )
    .unwrap();
    assert_eq!(empty["outcome"], "not_found");

    // Distinctness across all 5 core outcomes.
    let outcomes = [
        active["outcome"].as_str().unwrap(),
        inactive["outcome"].as_str().unwrap(),
        failed["outcome"].as_str().unwrap(),
        masked["outcome"].as_str().unwrap(),
        missing["outcome"].as_str().unwrap(),
    ];
    let unique: std::collections::BTreeSet<_> = outcomes.iter().copied().collect();
    assert_eq!(unique.len(), 5, "outcomes must be distinct: {outcomes:?}");

    let dry_run = call(
        "systemd.unit_state",
        json!({"unit": "nginx.service", "scope": "user", "dry_run": true}),
        dir.path(),
    )
    .unwrap();
    assert_eq!(dry_run["outcome"], "planned");
    assert_eq!(dry_run["dry_run"], true);
}

#[test]
fn ensure_is_idempotent_and_orders_daemon_reload_stop_unmask_and_start() {
    let dir = tempdir().unwrap();

    // Already in desired state -> changed: false, no actions.
    let idempotent = call(
        "systemd.ensure",
        json!({
            "unit": "nginx.service",
            "scope": "system",
            "enabled": "enabled",
            "active": "active",
            "raw": ACTIVE_FIXTURE
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(idempotent["outcome"], "unchanged");
    assert_eq!(idempotent["changed"], false);
    assert_eq!(idempotent["privileged"], true);
    assert_eq!(idempotent["actions"], json!([]));
    assert_eq!(idempotent["commands"], json!([]));
    assert_eq!(idempotent["before"], idempotent["after"]);

    // Masked already and desired masked + inactive -> changed: false.
    let masked_noop = call(
        "systemd.ensure",
        json!({
            "unit": "bluetooth.service",
            "enabled": "masked",
            "active": "inactive",
            "raw": MASKED_FIXTURE
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(masked_noop["outcome"], "unchanged");
    assert_eq!(masked_noop["changed"], false);

    // Disabled + inactive -> enable then start.
    let enable_start = call(
        "systemd.ensure",
        json!({
            "unit": "backup.service",
            "scope": "user",
            "enabled": "enabled",
            "active": "active",
            "raw": INACTIVE_FIXTURE
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(enable_start["outcome"], "planned");
    assert_eq!(enable_start["changed"], true);
    assert_eq!(enable_start["dry_run"], true);
    assert_eq!(enable_start["actions"], json!(["enable", "start"]));
    assert_eq!(enable_start["after"]["outcome"], "active");
    assert_eq!(enable_start["after"]["enabled"], "enabled");
    assert_eq!(
        enable_start["commands"],
        json!([
            ["systemctl", "--user", "enable", "--", "backup.service"],
            ["systemctl", "--user", "start", "--", "backup.service"]
        ])
    );

    // Masked -> enabled + active => unmask, enable, start.
    let unmask_start = call(
        "systemd.ensure",
        json!({
            "unit": "bluetooth.service",
            "enabled": "enabled",
            "active": "active",
            "raw": MASKED_FIXTURE
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(
        unmask_start["actions"],
        json!(["unmask", "enable", "start"])
    );
    assert_eq!(unmask_start["after"]["outcome"], "active");
    assert_eq!(unmask_start["after"]["load"], "loaded");

    // Masked -> disabled => unmask only.
    let unmask_only = call(
        "systemd.ensure",
        json!({
            "unit": "bluetooth.service",
            "enabled": "disabled",
            "active": "unchanged",
            "raw": MASKED_FIXTURE
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(unmask_only["actions"], json!(["unmask"]));
    assert_eq!(unmask_only["after"]["outcome"], "inactive");
    assert_eq!(unmask_only["after"]["enabled"], "disabled");

    // Active + enabled -> masked + inactive => stop BEFORE mask.
    let stop_mask = call(
        "systemd.ensure",
        json!({
            "unit": "nginx.service",
            "scope": "system",
            "enabled": "masked",
            "active": "inactive",
            "raw": ACTIVE_FIXTURE
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(stop_mask["actions"], json!(["stop", "mask"]));
    assert_eq!(stop_mask["after"]["outcome"], "masked");
    assert_eq!(stop_mask["after"]["active"], "inactive");
    assert_eq!(
        stop_mask["commands"],
        json!([
            ["systemctl", "stop", "--", "nginx.service"],
            ["systemctl", "mask", "--", "nginx.service"]
        ])
    );

    // NeedDaemonReload=yes triggers daemon-reload first even if state otherwise matches.
    let reload_raw = "\
Id=app.service
LoadState=loaded
ActiveState=active
SubState=running
UnitFileState=enabled
NeedDaemonReload=yes
";
    let reload_only = call(
        "systemd.ensure",
        json!({
            "unit": "app.service",
            "scope": "user",
            "enabled": "enabled",
            "active": "active",
            "raw": reload_raw
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(reload_only["changed"], true);
    assert_eq!(reload_only["actions"], json!(["daemon_reload"]));
    assert_eq!(
        reload_only["commands"],
        json!([["systemctl", "--user", "daemon-reload"]])
    );
    assert_eq!(reload_only["after"]["need_daemon_reload"], false);

    // Refuses combining raw fixture with dry_run: false.
    let err = call(
        "systemd.ensure",
        json!({
            "unit": "app.service",
            "raw": reload_raw,
            "dry_run": false
        }),
        dir.path(),
    )
    .unwrap_err();
    assert_eq!(err.code, "invalid_request");

    // Refuses unknown desired states.
    assert!(call(
        "systemd.ensure",
        json!({"unit": "app.service", "enabled": "bogus", "dry_run": true}),
        dir.path(),
    )
    .is_err());
    assert!(call(
        "systemd.ensure",
        json!({"unit": "app.service", "active": "restarting", "dry_run": true}),
        dir.path(),
    )
    .is_err());
}

#[test]
fn list_failed_and_list_timers_parse_table_and_plain_outputs() {
    let dir = tempdir().unwrap();

    let failed_table = "\
  UNIT                    LOAD   ACTIVE SUB    DESCRIPTION
● nginx.service           loaded failed failed A high performance web server
● backup.service          loaded failed failed Nightly backup job

LOAD   = Reflects whether the unit definition was properly loaded.
ACTIVE = The high-level unit activation state, i.e. generalization of SUB.
SUB    = The low-level unit activation state, values depend on unit type.
2 loaded units listed.
To show all installed unit files use 'systemctl list-unit-files'.
";
    let failed = call(
        "systemd.list_failed",
        json!({"scope": "system", "raw": failed_table}),
        dir.path(),
    )
    .unwrap();
    assert_eq!(failed["outcome"], "ok");
    assert_eq!(failed["privileged"], true);
    assert_eq!(failed["count"], 2);
    assert_eq!(failed["units"][0]["unit"], "nginx.service");
    assert_eq!(
        failed["units"][0]["description"],
        "A high performance web server"
    );
    assert_eq!(failed["units"][1]["unit"], "backup.service");

    let empty_failed = call(
        "systemd.list_failed",
        json!({"raw": "0 loaded units listed.\n"}),
        dir.path(),
    )
    .unwrap();
    assert_eq!(empty_failed["count"], 0);
    assert_eq!(empty_failed["units"], json!([]));

    let timers_table = "\
NEXT                        LEFT          LAST                        PASSED   UNIT                  ACTIVATES
Mon 2026-10-19 00:00:00 UTC 5h 12min left Sun 2026-10-18 00:00:00 UTC 18h ago  logrotate.timer       logrotate.service
-                           -             -                           -        snapper-cleanup.timer snapper-cleanup.service
n/a                         n/a           Sun 2026-10-18 12:00:00 UTC 6h ago   fstrim.timer          fstrim.service

3 timers listed.
Pass --all to see loaded but inactive timers, too.
";
    let timers = call(
        "systemd.list_timers",
        json!({"scope": "system", "all": true, "raw": timers_table}),
        dir.path(),
    )
    .unwrap();
    assert_eq!(timers["outcome"], "ok");
    assert_eq!(timers["privileged"], true);
    assert_eq!(timers["all"], true);
    assert_eq!(timers["count"], 3);
    assert!(timers["argv"].as_array().unwrap().contains(&json!("--all")));
    assert_eq!(timers["timers"][0]["unit"], "logrotate.timer");
    assert_eq!(timers["timers"][0]["activates"], "logrotate.service");
    assert_eq!(timers["timers"][0]["next"], "Mon 2026-10-19 00:00:00 UTC");
    assert_eq!(timers["timers"][0]["left"], "5h 12min left");
    assert_eq!(timers["timers"][0]["last"], "Sun 2026-10-18 00:00:00 UTC");
    assert_eq!(timers["timers"][0]["passed"], "18h ago");
    assert_eq!(timers["timers"][1]["unit"], "snapper-cleanup.timer");
    assert_eq!(timers["timers"][1]["next"], Value::Null);
    assert_eq!(timers["timers"][1]["left"], Value::Null);
    assert_eq!(timers["timers"][2]["unit"], "fstrim.timer");
    assert_eq!(timers["timers"][2]["next"], Value::Null);
    assert_eq!(timers["timers"][2]["last"], "Sun 2026-10-18 12:00:00 UTC");

    let timers_no_legend = "\
Mon 2026-10-19 00:00:00 UTC 2 days left Sun 2026-10-12 00:00:00 UTC 5 days ago backup.timer backup.service
";
    let parsed_plain = call(
        "systemd.list_timers",
        json!({"scope": "user", "raw": timers_no_legend}),
        dir.path(),
    )
    .unwrap();
    assert_eq!(parsed_plain["count"], 1);
    assert_eq!(parsed_plain["timers"][0]["unit"], "backup.timer");
    assert_eq!(parsed_plain["timers"][0]["left"], "2 days left");
    assert_eq!(parsed_plain["timers"][0]["passed"], "5 days ago");
}

#[test]
fn simple_control_verbs_build_exact_scoped_argv_in_dry_run() {
    let dir = tempdir().unwrap();

    let reload = call(
        "systemd.reload",
        json!({"unit": "nginx.service", "scope": "system", "dry_run": true}),
        dir.path(),
    )
    .unwrap();
    assert_eq!(
        reload["argv"],
        json!(["systemctl", "reload", "--", "nginx.service"])
    );
    assert_eq!(reload["privileged"], true);

    let try_restart = call(
        "systemd.try_restart",
        json!({"unit": "waybar.service", "scope": "user", "dry_run": true}),
        dir.path(),
    )
    .unwrap();
    assert_eq!(
        try_restart["argv"],
        json!(["systemctl", "--user", "try-restart", "--", "waybar.service"])
    );
    assert_eq!(try_restart["privileged"], false);

    let reset_one = call(
        "systemd.reset_failed",
        json!({"unit": "backup.service", "scope": "user", "dry_run": true}),
        dir.path(),
    )
    .unwrap();
    assert_eq!(
        reset_one["argv"],
        json!([
            "systemctl",
            "--user",
            "reset-failed",
            "--",
            "backup.service"
        ])
    );

    let reset_all = call(
        "systemd.reset_failed",
        json!({"scope": "system", "dry_run": true}),
        dir.path(),
    )
    .unwrap();
    assert_eq!(reset_all["unit"], Value::Null);
    assert_eq!(reset_all["argv"], json!(["systemctl", "reset-failed"]));

    let daemon_reload = call(
        "systemd.daemon_reload",
        json!({"scope": "user", "dry_run": true}),
        dir.path(),
    )
    .unwrap();
    assert_eq!(
        daemon_reload["argv"],
        json!(["systemctl", "--user", "daemon-reload"])
    );
}

#[test]
fn rejects_hostile_unit_names_and_accepts_valid_systemd_names() {
    let dir = tempdir().unwrap();
    let long_name = format!("{}.service", "a".repeat(250));
    let hostile = [
        "",
        "--help",
        "-f",
        "--user",
        ".service",
        "../etc/passwd",
        "foo/bar.service",
        "foo\\bar.service",
        "foo.service\nbar",
        "foo.service\0",
        "foo bar.service",
        "foo;id.service",
        "$(id).service",
        "`id`.service",
        "foo|bar.service",
        "foo.service.",
        "foo..bar.service",
        "@bar.service",
        "foo@a@b.service",
        "foo@",
        long_name.as_str(),
    ];

    for bad in hostile {
        for op in [
            "systemd.unit_state",
            "systemd.ensure",
            "systemd.reload",
            "systemd.try_restart",
            "systemd.reset_failed",
        ] {
            let err = call(op, json!({"unit": bad, "dry_run": true}), dir.path()).unwrap_err();
            assert_eq!(
                err.code, "invalid_request",
                "{op} must reject hostile unit {bad:?}, got {err:?}"
            );
        }
    }

    for good in [
        "nginx.service",
        "getty@tty1.service",
        "org.gnome.SettingsDaemon.service",
        "app-my_tool:1.scope",
        "fstrim.timer",
        "nginx",
    ] {
        let res = call(
            "systemd.unit_state",
            json!({"unit": good, "dry_run": true}),
            dir.path(),
        )
        .unwrap();
        assert_eq!(res["unit"], good);
    }
}

#[test]
fn all_eight_manifests_and_existing_user_manifests_validate_and_examples_execute() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");
    let new_files = [
        "core.systemd_unit_state.json",
        "core.systemd_ensure.json",
        "core.systemd_reload.json",
        "core.systemd_try_restart.json",
        "core.systemd_reset_failed.json",
        "core.systemd_daemon_reload.json",
        "core.systemd_list_failed.json",
        "core.systemd_list_timers.json",
    ];
    let existing_files = [
        "core.systemd_user_disable.json",
        "core.systemd_user_enable.json",
        "core.systemd_user_is_active.json",
        "core.systemd_user_restart.json",
        "core.systemd_user_start.json",
        "core.systemd_user_stop.json",
    ];

    let all_sources: Vec<String> = new_files
        .iter()
        .chain(existing_files.iter())
        .map(|file| fs::read_to_string(manifest_dir.join(file)).unwrap())
        .collect();
    let registry =
        Registry::from_sources(&all_sources).expect("all 14 systemd manifests must validate");
    assert_eq!(registry.manifests().unwrap().len(), 14);

    let new_sources: Vec<String> = new_files
        .iter()
        .map(|file| fs::read_to_string(manifest_dir.join(file)).unwrap())
        .collect();
    let new_registry = Registry::from_sources(&new_sources).unwrap();
    for manifest in new_registry.manifests().unwrap() {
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
        assert!(!manifest.phrases.is_empty(), "{}", manifest.name);
        for (param_name, spec) in manifest.contract()["parameters_schema"]["properties"]
            .as_object()
            .unwrap()
        {
            assert!(
                spec["description"]
                    .as_str()
                    .is_some_and(|d| !d.trim().is_empty()),
                "{}.{param_name} must have a non-empty description",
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
