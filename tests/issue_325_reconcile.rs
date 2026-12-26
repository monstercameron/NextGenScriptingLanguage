//! Integration tests for GitHub issue #325: desired-state reconciliation
//! contract (observe, diff, apply only the difference, verify), contract
//! loader validation, structured `ReconcilePreview`, `preview: true` dry-run
//! support across `fs.ensure_*` and `conf.*`, and reference reconcilers.

use flow::applets::{execute_in_cwd, AppletError};
use flow::contracts::reconcile::{
    preview, preview_file_content, preview_systemd_unit, reconcile, reconcile_file_content,
    reconcile_systemd_unit, state_digest, systemd_unit_actions, Operations, Outcome, Phase,
    ReconcilePreview, SystemdUnitDesired, SystemdUnitState,
};
use flow::contracts::{validate_reconciler_contracts, AppletContract};
use serde_json::{json, Map, Value};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

fn args(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

fn run_applet(operation: &str, arguments: Value, cwd: &Path) -> Result<Value, AppletError> {
    execute_in_cwd(operation, &args(arguments), &[], cwd)
}

fn reconciler_contract(
    observe: &str,
    diff: Option<&str>,
    apply: &str,
    verify: Option<&str>,
    effects: &[&str],
) -> AppletContract {
    let mut rec = json!({
        "observe": observe,
        "apply": apply,
        "state": {
            "type": "record",
            "encoding": "json",
            "fields": {"mode": {"type": "text"}},
            "required": ["mode"]
        }
    });
    if let Some(d) = diff {
        rec["diff"] = json!(d);
    }
    if let Some(v) = verify {
        rec["verify"] = json!(v);
    }
    serde_json::from_value(json!({
        "version": 1,
        "capabilities": effects,
        "effects": effects,
        "output": {
            "type": "record",
            "encoding": "json",
            "fields": {"mode": {"type": "text"}},
            "required": ["mode"]
        },
        "reconciler": rec
    }))
    .unwrap()
}

fn plain_contract(effects: &[&str]) -> AppletContract {
    serde_json::from_value(json!({
        "version": 1,
        "capabilities": effects,
        "effects": effects,
    }))
    .unwrap()
}

#[test]
fn observe_diff_apply_verify_cycle_and_idempotent_second_run() {
    let state = RefCell::new(json!({"enabled": false, "label": "demo"}));
    let log = RefCell::new(Vec::<String>::new());
    let desired = json!({"enabled": true});

    let run = || {
        reconcile(
            &desired,
            Operations {
                observe: Box::new(|| {
                    log.borrow_mut().push("observe".into());
                    Ok(state.borrow().clone())
                }),
                diff: Some(Box::new(|wanted, seen| {
                    log.borrow_mut().push("diff".into());
                    if wanted["enabled"] == seen["enabled"] {
                        Ok(json!({}))
                    } else {
                        Ok(json!({"enabled": wanted["enabled"]}))
                    }
                })),
                apply: Box::new(|delta| {
                    log.borrow_mut().push(format!("apply:{delta}"));
                    state.borrow_mut()["enabled"] = delta["enabled"].clone();
                    Ok(())
                }),
                verify: Some(Box::new(|_wanted| {
                    log.borrow_mut().push("verify".into());
                    Ok(state.borrow().clone())
                })),
            },
        )
    };

    let first = run();
    assert_eq!(
        first,
        Outcome::Changed {
            diff: json!({"enabled": true}),
            observed: json!({"enabled": true, "label": "demo"}),
        }
    );
    assert_eq!(
        *log.borrow(),
        vec![
            "observe",
            "diff",
            r#"apply:{"enabled":true}"#,
            "verify",
            "diff"
        ]
    );

    log.borrow_mut().clear();
    let second = run();
    assert_eq!(
        second,
        Outcome::Unchanged {
            observed: json!({"enabled": true, "label": "demo"}),
        }
    );
    assert_eq!(*log.borrow(), vec!["observe", "diff"]);
}

#[test]
fn preview_struct_digests_and_outcome_conversion() {
    let desired_a = json!({"b": 2, "a": 1});
    let desired_b = json!({"a": 1, "b": 2});
    assert_eq!(state_digest(&desired_a), state_digest(&desired_b));

    let current = RefCell::new(json!({"a": 0, "b": 2}));
    let apply_called = RefCell::new(false);
    let plan: ReconcilePreview = preview(
        &desired_a,
        Operations {
            observe: Box::new(|| Ok(current.borrow().clone())),
            diff: None,
            apply: Box::new(|_| {
                *apply_called.borrow_mut() = true;
                Ok(())
            }),
            verify: None,
        },
    )
    .unwrap();
    assert!(!*apply_called.borrow());
    assert!(plan.would_change);
    assert_eq!(plan.diff, json!({"a": 1}));
    assert_ne!(plan.current_digest, plan.desired_digest);
    assert!(!plan.verification_passed);

    let unchanged_preview = Outcome::Unchanged {
        observed: desired_a.clone(),
    }
    .to_preview(&desired_a, &desired_b);
    assert!(!unchanged_preview.would_change);
    assert!(unchanged_preview.diff.is_null());
    assert_eq!(
        unchanged_preview.current_digest,
        unchanged_preview.desired_digest
    );
    assert!(unchanged_preview.verification_passed);

    let failed_verify = Outcome::VerificationFailed {
        desired: desired_a.clone(),
        observed: json!({"a": 0, "b": 2}),
        remaining_diff: json!({"a": 1}),
    }
    .to_preview(&desired_a, &json!({"a": 0, "b": 2}));
    assert!(failed_verify.would_change);
    assert_eq!(failed_verify.diff, json!({"a": 1}));
    assert!(!failed_verify.verification_passed);

    let apply_err = Outcome::Failed {
        phase: Phase::Apply,
        message: "boom".into(),
    }
    .to_preview(&desired_a, &json!({"a": 0, "b": 2}));
    assert!(apply_err.would_change);
    assert!(!apply_err.verification_passed);
}

#[test]
fn contract_loader_rejects_self_reference_cycles_and_bad_stage_metadata() {
    // Direct self-reference in each stage role must be refused.
    for (label, contract) in [
        (
            "observe",
            reconciler_contract("svc.self", None, "svc.apply", None, &["filesystem.write"]),
        ),
        (
            "diff",
            reconciler_contract(
                "svc.observe",
                Some("svc.self"),
                "svc.apply",
                None,
                &["filesystem.write"],
            ),
        ),
        (
            "apply",
            reconciler_contract("svc.observe", None, "svc.self", None, &["filesystem.write"]),
        ),
        (
            "verify",
            reconciler_contract(
                "svc.observe",
                None,
                "svc.apply",
                Some("svc.self"),
                &["filesystem.write"],
            ),
        ),
    ] {
        let mut map = BTreeMap::new();
        map.insert("svc.self".to_owned(), contract);
        let err = validate_reconciler_contracts(&map).unwrap_err();
        let chain = format!("{err:#}");
        assert!(
            chain.contains("must not name the applet itself"),
            "{label} self-reference should fail cleanly, got: {chain}"
        );
    }

    // Two-node cycle between reconcilers must be refused.
    let mut cycle = BTreeMap::new();
    cycle.insert(
        "svc.a".to_owned(),
        reconciler_contract("svc.obs_a", None, "svc.b", None, &["filesystem.write"]),
    );
    cycle.insert(
        "svc.b".to_owned(),
        reconciler_contract("svc.obs_b", None, "svc.a", None, &["filesystem.write"]),
    );
    let err = validate_reconciler_contracts(&cycle).unwrap_err();
    assert!(
        err.to_string().contains("cycle"),
        "expected cycle diagnostic, got: {err}"
    );

    // Three-node cycle across reconcilers must be refused.
    let mut cycle3 = BTreeMap::new();
    cycle3.insert(
        "svc.one".to_owned(),
        reconciler_contract("svc.obs", None, "svc.two", None, &["filesystem.write"]),
    );
    cycle3.insert(
        "svc.two".to_owned(),
        reconciler_contract("svc.obs", None, "svc.three", None, &["filesystem.write"]),
    );
    cycle3.insert(
        "svc.three".to_owned(),
        reconciler_contract("svc.obs", None, "svc.one", None, &["filesystem.write"]),
    );
    let err = validate_reconciler_contracts(&cycle3).unwrap_err();
    assert!(
        err.to_string().contains("cycle"),
        "expected 3-node cycle diagnostic, got: {err}"
    );

    // Mutating observe stage must be refused.
    let mut mutating_obs = BTreeMap::new();
    mutating_obs.insert("svc.obs".to_owned(), plain_contract(&["filesystem.write"]));
    mutating_obs.insert(
        "svc.apply".to_owned(),
        plain_contract(&["filesystem.write"]),
    );
    mutating_obs.insert(
        "svc.rec".to_owned(),
        reconciler_contract("svc.obs", None, "svc.apply", None, &["filesystem.write"]),
    );
    let err = validate_reconciler_contracts(&mutating_obs).unwrap_err();
    assert!(
        err.to_string().contains("read-only"),
        "expected read-only diagnostic, got: {err}"
    );

    // Valid acyclic graph with read-only observe/diff/verify passes.
    let mut valid = BTreeMap::new();
    valid.insert("svc.obs".to_owned(), plain_contract(&["filesystem.read"]));
    valid.insert("svc.diff".to_owned(), plain_contract(&[]));
    valid.insert(
        "svc.apply".to_owned(),
        plain_contract(&["filesystem.write"]),
    );
    valid.insert(
        "svc.rec".to_owned(),
        reconciler_contract(
            "svc.obs",
            Some("svc.diff"),
            "svc.apply",
            Some("svc.obs"),
            &["filesystem.write"],
        ),
    );
    validate_reconciler_contracts(&valid).unwrap();

    // observe == apply must be refused.
    let mut same_obs_apply = BTreeMap::new();
    same_obs_apply.insert(
        "svc.rec".to_owned(),
        reconciler_contract("svc.same", None, "svc.same", None, &["filesystem.write"]),
    );
    let err = validate_reconciler_contracts(&same_obs_apply).unwrap_err();
    let chain = format!("{err:#}");
    assert!(
        chain.contains("observe and apply must not name the same applet"),
        "unexpected message: {chain}"
    );
}

#[test]
fn ensure_file_preview_leaves_filesystem_untouched_and_reports_diff() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.conf");

    // Missing file preview: nothing created.
    let plan = run_applet(
        "fs.ensure_file",
        json!({"path": "app.conf", "content": "a=1\n", "preview": true}),
        dir.path(),
    )
    .unwrap();
    assert_eq!(plan["changed"], true);
    assert_eq!(plan["preview"], true);
    assert_eq!(plan["mode_applied"], false);
    assert!(plan["diff"].as_str().unwrap().contains("+a=1\n"));
    assert!(!path.exists());
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);

    // Real apply (no preview key): legacy response shape preserved.
    let applied = run_applet(
        "fs.ensure_file",
        json!({"path": "app.conf", "content": "a=1\n"}),
        dir.path(),
    )
    .unwrap();
    assert_eq!(applied["changed"], true);
    assert!(applied.get("preview").is_none());
    assert!(applied.get("diff").is_none());
    assert_eq!(fs::read_to_string(&path).unwrap(), "a=1\n");

    // Idempotent second apply returns changed: false.
    let second = run_applet(
        "fs.ensure_file",
        json!({"path": "app.conf", "content": "a=1\n"}),
        dir.path(),
    )
    .unwrap();
    assert_eq!(second["changed"], false);

    // Converged preview reports empty diff.
    let converged = run_applet(
        "fs.ensure_file",
        json!({"path": "app.conf", "content": "a=1\n", "preview": true}),
        dir.path(),
    )
    .unwrap();
    assert_eq!(converged["changed"], false);
    assert_eq!(converged["preview"], true);
    assert_eq!(converged["diff"], "");

    // Modifying preview does not change disk bytes.
    let modified = run_applet(
        "fs.ensure_file",
        json!({"path": "app.conf", "content": "a=2\n", "preview": true}),
        dir.path(),
    )
    .unwrap();
    assert_eq!(modified["changed"], true);
    let diff = modified["diff"].as_str().unwrap();
    assert!(diff.contains("-a=1\n") && diff.contains("+a=2\n"), "{diff}");
    assert_eq!(fs::read_to_string(&path).unwrap(), "a=1\n");
}

#[test]
fn ensure_dir_preview_leaves_directory_untouched_and_reports_diff() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("nested/config");

    let plan = run_applet(
        "fs.ensure_dir",
        json!({"path": "nested/config", "mode": "0750", "preview": true}),
        dir.path(),
    )
    .unwrap();
    assert_eq!(plan["changed"], true);
    assert_eq!(plan["preview"], true);
    assert_eq!(plan["mode_applied"], false);
    let diff = plan["diff"].as_str().unwrap();
    assert!(diff.contains("+directory nested/config\n"), "{diff}");
    assert!(diff.contains("+mode 0750\n"), "{diff}");
    assert!(!target.exists());

    // Real apply preserves legacy output.
    let applied = run_applet(
        "fs.ensure_dir",
        json!({"path": "nested/config"}),
        dir.path(),
    )
    .unwrap();
    assert_eq!(applied["changed"], true);
    assert!(applied.get("preview").is_none());
    assert!(target.is_dir());

    // Idempotent second apply.
    let second = run_applet(
        "fs.ensure_dir",
        json!({"path": "nested/config"}),
        dir.path(),
    )
    .unwrap();
    assert_eq!(second["changed"], false);

    // Converged preview.
    let converged = run_applet(
        "fs.ensure_dir",
        json!({"path": "nested/config", "preview": true}),
        dir.path(),
    )
    .unwrap();
    assert_eq!(converged["changed"], false);
    assert_eq!(converged["diff"], "");
}

#[cfg(unix)]
#[test]
fn ensure_symlink_preview_leaves_links_untouched_and_reports_diff() {
    let dir = tempfile::tempdir().unwrap();
    let link = dir.path().join("current");

    // Missing symlink preview creates nothing.
    let plan = run_applet(
        "fs.ensure_symlink",
        json!({"path": "current", "target": "v1", "preview": true}),
        dir.path(),
    )
    .unwrap();
    assert_eq!(plan["changed"], true);
    assert_eq!(plan["preview"], true);
    assert_eq!(plan["previous"], "");
    assert_eq!(plan["target"], "v1");
    assert!(plan["diff"].as_str().unwrap().contains("+symlink -> v1\n"));
    assert!(fs::symlink_metadata(&link).is_err());

    // Real create preserves legacy response.
    let created = run_applet(
        "fs.ensure_symlink",
        json!({"path": "current", "target": "v1"}),
        dir.path(),
    )
    .unwrap();
    assert_eq!(created["changed"], true);
    assert!(created.get("preview").is_none());
    assert_eq!(fs::read_link(&link).unwrap(), Path::new("v1"));

    // Preview retarget leaves link pointing at v1.
    let retarget_plan = run_applet(
        "fs.ensure_symlink",
        json!({"path": "current", "target": "v2", "preview": true}),
        dir.path(),
    )
    .unwrap();
    assert_eq!(retarget_plan["changed"], true);
    assert_eq!(retarget_plan["previous"], "v1");
    assert_eq!(retarget_plan["target"], "v2");
    let diff = retarget_plan["diff"].as_str().unwrap();
    assert!(
        diff.contains("-symlink -> v1\n") && diff.contains("+symlink -> v2\n"),
        "{diff}"
    );
    assert_eq!(fs::read_link(&link).unwrap(), Path::new("v1"));

    // Converged preview reports no change.
    let converged = run_applet(
        "fs.ensure_symlink",
        json!({"path": "current", "target": "v1", "preview": true}),
        dir.path(),
    )
    .unwrap();
    assert_eq!(converged["changed"], false);
    assert_eq!(converged["diff"], "");

    // Idempotent second apply.
    let second = run_applet(
        "fs.ensure_symlink",
        json!({"path": "current", "target": "v1"}),
        dir.path(),
    )
    .unwrap();
    assert_eq!(second["changed"], false);
}

#[test]
fn conf_applets_support_preview_without_mutating_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.ini");
    let initial = "[app]\nport = 80\nhost = localhost\n";
    fs::write(&path, initial).unwrap();

    // conf.set preview
    let set_plan = run_applet(
        "conf.set",
        json!({"path": "settings.ini", "section": "app", "key": "port", "value": "8080", "dialect": "ini", "preview": true}),
        dir.path(),
    )
    .unwrap();
    assert_eq!(set_plan["changed"], true);
    assert_eq!(set_plan["preview"], true);
    let diff = set_plan["diff"].as_str().unwrap();
    assert!(
        diff.contains("-port = 80\n") && diff.contains("+port = 8080\n"),
        "{diff}"
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), initial);

    // conf.ensure_block preview
    let block_plan = run_applet(
        "conf.ensure_block",
        json!({"path": "settings.ini", "id": "managed", "content": "debug = true\n", "preview": true}),
        dir.path(),
    )
    .unwrap();
    assert_eq!(block_plan["changed"], true);
    assert_eq!(block_plan["preview"], true);
    assert!(block_plan["diff"]
        .as_str()
        .unwrap()
        .contains("+debug = true\n"));
    assert_eq!(fs::read_to_string(&path).unwrap(), initial);

    // conf.ensure_line_near preview
    let near_plan = run_applet(
        "conf.ensure_line_near",
        json!({"path": "settings.ini", "line": "tls = true", "anchor": "host = localhost", "position": "after", "preview": true}),
        dir.path(),
    )
    .unwrap();
    assert_eq!(near_plan["changed"], true);
    assert_eq!(near_plan["preview"], true);
    assert!(near_plan["diff"]
        .as_str()
        .unwrap()
        .contains("+tls = true\n"));
    assert_eq!(fs::read_to_string(&path).unwrap(), initial);

    // conf.remove_matching preview
    let remove_plan = run_applet(
        "conf.remove_matching",
        json!({"path": "settings.ini", "line": "host = localhost", "preview": true}),
        dir.path(),
    )
    .unwrap();
    assert_eq!(remove_plan["changed"], true);
    assert_eq!(remove_plan["preview"], true);
    assert!(remove_plan["diff"]
        .as_str()
        .unwrap()
        .contains("-host = localhost\n"));
    assert_eq!(fs::read_to_string(&path).unwrap(), initial);

    // conf.remove_block preview on absent block reports unchanged.
    let rm_block = run_applet(
        "conf.remove_block",
        json!({"path": "settings.ini", "id": "missing", "preview": true}),
        dir.path(),
    )
    .unwrap();
    assert_eq!(rm_block["changed"], false);
    assert_eq!(rm_block["preview"], true);
    assert_eq!(rm_block["diff"], "");

    // Apply conf.set without preview keeps legacy output shape.
    let applied = run_applet(
        "conf.set",
        json!({"path": "settings.ini", "section": "app", "key": "port", "value": "8080", "dialect": "ini"}),
        dir.path(),
    )
    .unwrap();
    assert_eq!(applied["changed"], true);
    assert!(applied.get("preview").is_none());
    assert!(applied.get("diff").is_none());
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "[app]\nport = 8080\nhost = localhost\n"
    );
}

#[test]
fn reference_file_content_reconciler_previews_applies_and_converges() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("etc/example.conf");

    let desired = "enabled=true\nmode=fast\n";
    let before = preview_file_content(&path, desired).unwrap();
    assert!(before.would_change);
    assert!(!before.verification_passed);
    assert_ne!(before.current_digest, before.desired_digest);
    assert!(before.diff["unified_diff"]
        .as_str()
        .unwrap()
        .contains("+enabled=true\n"));
    assert!(!path.exists());

    let first = reconcile_file_content(&path, desired);
    assert!(matches!(first, Outcome::Changed { .. }), "{first:?}");
    assert_eq!(fs::read_to_string(&path).unwrap(), desired);

    let after = preview_file_content(&path, desired).unwrap();
    assert!(!after.would_change);
    assert!(after.verification_passed);
    assert!(after.diff.is_null());
    assert_eq!(after.current_digest, after.desired_digest);

    let second = reconcile_file_content(&path, desired);
    assert!(matches!(second, Outcome::Unchanged { .. }), "{second:?}");

    // Empty file creation is detected as a real change.
    let empty_path = dir.path().join("empty.conf");
    let empty_preview = preview_file_content(&empty_path, "").unwrap();
    assert!(empty_preview.would_change);
    assert!(matches!(
        reconcile_file_content(&empty_path, ""),
        Outcome::Changed { .. }
    ));
    assert!(matches!(
        reconcile_file_content(&empty_path, ""),
        Outcome::Unchanged { .. }
    ));
}

#[test]
fn reference_systemd_unit_reconciler_plans_applies_and_verifies() {
    let unit = SystemdUnitDesired {
        unit: "demo.service".to_owned(),
        enabled: Some("enabled".to_owned()),
        active: Some("active".to_owned()),
    };
    let state = RefCell::new(SystemdUnitState {
        unit: "demo.service".to_owned(),
        enabled: "disabled".to_owned(),
        active: "inactive".to_owned(),
    });
    let applied = RefCell::new(Vec::<Vec<String>>::new());

    assert_eq!(
        systemd_unit_actions(&unit, &state.borrow()),
        vec!["enable", "start"]
    );

    let plan = preview_systemd_unit(&unit, || Ok(state.borrow().clone())).unwrap();
    assert!(plan.would_change);
    assert!(!plan.verification_passed);
    assert_eq!(plan.diff["actions"], json!(["enable", "start"]));
    assert!(applied.borrow().is_empty());

    let first = reconcile_systemd_unit(
        &unit,
        || Ok(state.borrow().clone()),
        |_unit_name, actions| {
            applied.borrow_mut().push(actions.to_vec());
            let mut s = state.borrow_mut();
            for action in actions {
                match action.as_str() {
                    "enable" => s.enabled = "enabled".to_owned(),
                    "disable" => s.enabled = "disabled".to_owned(),
                    "mask" => s.enabled = "masked".to_owned(),
                    "start" => s.active = "active".to_owned(),
                    "stop" => s.active = "inactive".to_owned(),
                    _ => {}
                }
            }
            Ok(())
        },
    );
    assert!(matches!(first, Outcome::Changed { .. }), "{first:?}");
    assert_eq!(*applied.borrow(), vec![vec!["enable", "start"]]);

    let second = reconcile_systemd_unit(
        &unit,
        || Ok(state.borrow().clone()),
        |_unit_name, actions| {
            applied.borrow_mut().push(actions.to_vec());
            Ok(())
        },
    );
    assert!(matches!(second, Outcome::Unchanged { .. }), "{second:?}");
    assert_eq!(applied.borrow().len(), 1);

    // Stop happens before disable when moving back to disabled/inactive.
    let stop_desired = SystemdUnitDesired {
        unit: "demo.service".to_owned(),
        enabled: Some("disabled".to_owned()),
        active: Some("inactive".to_owned()),
    };
    assert_eq!(
        systemd_unit_actions(&stop_desired, &state.borrow()),
        vec!["stop", "disable"]
    );

    // Partial desired state ignores unspecified fields.
    let enabled_only = SystemdUnitDesired {
        unit: "demo.service".to_owned(),
        enabled: Some("enabled".to_owned()),
        active: None,
    };
    state.borrow_mut().active = "inactive".to_owned();
    let partial = reconcile_systemd_unit(
        &enabled_only,
        || Ok(state.borrow().clone()),
        |_unit_name, _actions| panic!("apply must not run when partial state already matches"),
    );
    assert!(matches!(partial, Outcome::Unchanged { .. }), "{partial:?}");

    // Apply that succeeds without converging triggers VerificationFailed.
    let broken = reconcile_systemd_unit(
        &unit,
        || Ok(state.borrow().clone()),
        |_unit_name, _actions| Ok(()),
    );
    assert!(
        matches!(broken, Outcome::VerificationFailed { .. }),
        "{broken:?}"
    );
}
