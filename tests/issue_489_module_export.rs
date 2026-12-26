//! Issue #489: module authoring helpers (`init`, `export`, `relock`, `check`)
//! and CLI dispatcher `modules_cli`.

use flow::manifest::Registry;
use flow::modules::{
    check_module_interface_drift, export_program_module, init_module_package,
    load_program_module_package, modules_cli_with_output, relock_module_package,
    ModuleExportOptions, ModuleInitOptions, ModuleLifecycle, ProgramModuleDependency,
    ProgramModuleInput, ProgramModuleInputType, ProgramModulePackageManifest, ProgramModuleSession,
    MODULE_INTERFACE_DRIFT_CODE, MODULE_PACKAGE_DIR, MODULE_PACKAGE_LOCK_FILE,
    MODULE_PACKAGE_MANIFEST_FILE, PROGRAM_MODULE_INTERFACE_VERSION,
};
use flow::parser;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::PathBuf;
use tempfile::tempdir;

const THREE_LINE_PROGRAM: &str =
    "define a program named echo_record\n  accept payload as json\n  then encode payload as json\n";

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn empty_registry() -> Registry {
    Registry::from_sources(&[] as &[&str]).unwrap()
}

fn command_manifest_json(name: &str, capabilities: &[&str], effects: &[&str]) -> String {
    json!({
        "name": name,
        "binary": "true",
        "accepts_stdin": false,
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

fn run_cli(args: &[&str]) -> (anyhow::Result<()>, String) {
    let owned = args.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    let mut out = Vec::new();
    let result = modules_cli_with_output(&owned, &mut out);
    (result, String::from_utf8(out).unwrap())
}

#[test]
fn init_scaffolds_minimal_package_and_loads_into_registry() {
    let temp = tempdir().unwrap();
    let artifacts = init_module_package(
        temp.path(),
        "examples.greeter",
        &ModuleInitOptions {
            version: "1.0.0".into(),
            ..ModuleInitOptions::default()
        },
    )
    .unwrap();

    assert_eq!(artifacts.package_name, "examples.greeter");
    assert_eq!(artifacts.version, "1.0.0");
    assert_eq!(artifacts.entry, "greeter");
    assert_eq!(artifacts.export_name, "greeter");
    assert_eq!(artifacts.applet_name, "examples.greeter.greeter");
    assert!(artifacts.source_path.is_file());
    assert!(artifacts.manifest_path.is_file());
    assert!(artifacts.lock_path.is_file());
    assert!(artifacts.applet_manifest_path.is_file());
    assert!(artifacts.capabilities.is_empty());
    assert!(artifacts.effects.is_empty());

    let loaded_pkg = load_program_module_package(
        &artifacts.manifest_path,
        temp.path(),
        Some(&artifacts.lock_path),
    )
    .unwrap();
    assert_eq!(loaded_pkg.manifest.name, "examples.greeter");
    let export = loaded_pkg.export("greeter").unwrap();
    assert_eq!(export.export.lifecycle, ModuleLifecycle::OneShot);
    assert_eq!(
        export.export.inputs,
        vec![ProgramModuleInput {
            name: "payload".into(),
            kind: ProgramModuleInputType::Json,
            required: true,
        }]
    );

    let registry = Registry::load(temp.path()).unwrap();
    let manifest = registry.resolve(&artifacts.applet_name).unwrap();
    let contract = manifest.execution_contract().unwrap();
    let program_ref = contract.program.as_ref().unwrap();
    assert_eq!(
        program_ref.source_sha256.as_deref(),
        Some(artifacts.source_sha256.as_str())
    );
    assert_eq!(
        program_ref.package_manifest_sha256.as_deref(),
        Some(artifacts.manifest_sha256.as_str())
    );
    assert_eq!(
        program_ref.package_lock_sha256.as_deref(),
        Some(artifacts.lock_sha256.as_str())
    );

    let caller = parser::parse(
        "accept payload as json\nrun examples.greeter.greeter with payload payload as out\nthen encode out as json\n",
    )
    .unwrap();
    ProgramModuleSession::preload_program(&caller, &registry).unwrap();

    let drifts = check_module_interface_drift(temp.path()).unwrap();
    assert!(drifts.is_empty(), "unexpected drift: {drifts:?}");
}

#[test]
fn init_reuses_existing_program_and_skips_caller_program() {
    let temp = tempdir().unwrap();
    let records_path = temp.path().join("records.program");
    fs::write(&records_path, THREE_LINE_PROGRAM).unwrap();
    let caller_source =
        "# execute-modules: .\naccept payload as json\nrun examples.records.report with payload payload as report\nthen encode report as json\n";
    fs::write(temp.path().join("caller.program"), caller_source).unwrap();

    let artifacts = init_module_package(
        temp.path(),
        "examples.records",
        &ModuleInitOptions {
            version: "1.0.0".into(),
            entry: None,
            export_name: Some("report".into()),
            applet_name: Some("examples.records.report".into()),
        },
    )
    .unwrap();

    assert_eq!(
        fs::read_to_string(&records_path).unwrap(),
        THREE_LINE_PROGRAM
    );
    assert_eq!(artifacts.entry, "echo_record");
    assert_eq!(artifacts.export_name, "report");
    assert_eq!(artifacts.applet_name, "examples.records.report");

    let registry = Registry::load(temp.path()).unwrap();
    let caller = parser::parse(caller_source).unwrap();
    ProgramModuleSession::preload_program(&caller, &registry).unwrap();
    assert!(check_module_interface_drift(temp.path())
        .unwrap()
        .is_empty());
}

#[test]
fn export_three_line_program_round_trips_into_loadable_registry_module() {
    let temp = tempdir().unwrap();
    let source_path = temp.path().join("records.program");
    fs::write(&source_path, THREE_LINE_PROGRAM).unwrap();

    let options = ModuleExportOptions {
        root_dir: Some(temp.path().to_path_buf()),
        package_name: Some("examples.records".into()),
        version: "1.0.0".into(),
        entry: None,
        export_name: None,
        applet_name: Some("examples.records.report".into()),
        ..ModuleExportOptions::default()
    };
    let first = export_program_module(&source_path, &options, &empty_registry()).unwrap();
    assert_eq!(first.entry, "echo_record");
    assert_eq!(first.export_name, "report");
    assert_eq!(first.applet_name, "examples.records.report");

    let manifest_bytes = fs::read(&first.manifest_path).unwrap();
    let lock_bytes = fs::read(&first.lock_path).unwrap();
    let applet_bytes = fs::read(&first.applet_manifest_path).unwrap();

    assert_eq!(
        first.source_sha256,
        sha256_hex(THREE_LINE_PROGRAM.as_bytes())
    );
    assert_eq!(first.manifest_sha256, sha256_hex(&manifest_bytes));
    assert_eq!(first.lock_sha256, sha256_hex(&lock_bytes));

    // Exporting again is byte-for-byte deterministic.
    let second = export_program_module(&source_path, &options, &empty_registry()).unwrap();
    assert_eq!(first, second);
    assert_eq!(fs::read(&second.manifest_path).unwrap(), manifest_bytes);
    assert_eq!(fs::read(&second.lock_path).unwrap(), lock_bytes);
    assert_eq!(
        fs::read(&second.applet_manifest_path).unwrap(),
        applet_bytes
    );

    // Load through both the package loader and the applet Registry.
    let loaded =
        load_program_module_package(&first.manifest_path, temp.path(), Some(&first.lock_path))
            .unwrap();
    assert_eq!(loaded.manifest.source, PathBuf::from("../records.program"));
    loaded.export("report").unwrap();

    let registry = Registry::load(temp.path()).unwrap();
    let caller = parser::parse(
        "accept payload as json\nrun examples.records.report with payload payload as report\nthen encode report as json\n",
    )
    .unwrap();
    ProgramModuleSession::preload_program(&caller, &registry).unwrap();
    assert!(check_module_interface_drift(temp.path())
        .unwrap()
        .is_empty());
}

#[test]
fn export_derives_capabilities_and_effects_from_called_applets() {
    let temp = tempdir().unwrap();
    let source = concat!(
        "define a program named sync_data\n",
        "  accept target as text\n",
        "  run fetcher\n",
        "  then writer\n",
    );
    let source_path = temp.path().join("sync.program");
    fs::write(&source_path, source).unwrap();

    let registry = Registry::from_sources(&[
        command_manifest_json("fetcher", &["fs.read", "net.http"], &["fs.read"]),
        command_manifest_json("writer", &["fs.write"], &["fs.write"]),
    ])
    .unwrap();

    let artifacts = export_program_module(
        &source_path,
        &ModuleExportOptions {
            package_name: Some("examples.sync".into()),
            version: "1.0.0".into(),
            entry: Some("sync_data".into()),
            ..ModuleExportOptions::default()
        },
        &registry,
    )
    .unwrap();

    assert_eq!(
        artifacts.capabilities,
        vec!["fs.read", "fs.write", "net.http"]
    );
    assert_eq!(artifacts.effects, vec!["fs.read", "fs.write"]);

    let manifest_json: Value =
        serde_json::from_slice(&fs::read(&artifacts.manifest_path).unwrap()).unwrap();
    assert_eq!(
        manifest_json["exports"]["sync_data"]["capabilities"],
        json!(["fs.read", "fs.write", "net.http"])
    );
    assert_eq!(
        manifest_json["exports"]["sync_data"]["effects"],
        json!(["fs.read", "fs.write"])
    );

    let applet_json: Value =
        serde_json::from_slice(&fs::read(&artifacts.applet_manifest_path).unwrap()).unwrap();
    assert_eq!(
        applet_json["contract"]["capabilities"],
        json!(["fs.read", "fs.write", "net.http"])
    );
    assert_eq!(
        applet_json["contract"]["effects"],
        json!(["fs.read", "fs.write"])
    );

    // Exporting with a registry missing a called applet fails closed.
    let err = export_program_module(
        &source_path,
        &ModuleExportOptions {
            package_name: Some("examples.sync".into()),
            version: "1.0.0".into(),
            entry: Some("sync_data".into()),
            ..ModuleExportOptions::default()
        },
        &empty_registry(),
    )
    .unwrap_err();
    assert!(
        format!("{err:#}").contains("fetcher"),
        "expected missing applet error, got: {err:#}"
    );
}

#[test]
fn export_derives_input_types_and_optional_flags() {
    let temp = tempdir().unwrap();
    let source = concat!(
        "define a program named process\n",
        "  accept name as text\n",
        "  accept count as integer with default 3\n",
        "  accept enabled as boolean with default true\n",
        "  accept tags as list of text\n",
        "  accept payload as json\n",
        "  then encode payload as json\n",
    );
    let source_path = temp.path().join("process.program");
    fs::write(&source_path, source).unwrap();

    let artifacts = export_program_module(
        &source_path,
        &ModuleExportOptions {
            package_name: Some("examples.inputs".into()),
            version: "1.2.3".into(),
            ..ModuleExportOptions::default()
        },
        &empty_registry(),
    )
    .unwrap();

    let loaded = load_program_module_package(
        &artifacts.manifest_path,
        temp.path(),
        Some(&artifacts.lock_path),
    )
    .unwrap();
    let export = loaded.export("process").unwrap();
    assert_eq!(
        export.export.inputs,
        vec![
            ProgramModuleInput {
                name: "name".into(),
                kind: ProgramModuleInputType::Text,
                required: true,
            },
            ProgramModuleInput {
                name: "count".into(),
                kind: ProgramModuleInputType::Integer,
                required: false,
            },
            ProgramModuleInput {
                name: "enabled".into(),
                kind: ProgramModuleInputType::Boolean,
                required: false,
            },
            ProgramModuleInput {
                name: "tags".into(),
                kind: ProgramModuleInputType::TextList,
                required: true,
            },
            ProgramModuleInput {
                name: "payload".into(),
                kind: ProgramModuleInputType::Json,
                required: true,
            },
        ]
    );
}

#[test]
fn relock_recomputes_root_and_dependency_digests_atomically() {
    let temp = tempdir().unwrap();
    let dep_dir = temp.path().join("deps").join("helper");
    fs::create_dir_all(&dep_dir).unwrap();
    let dep_source_path = dep_dir.join("helper.program");
    let dep_source =
        "define a program named greet\n  accept who as text\n  then encode who as json\n";
    fs::write(&dep_source_path, dep_source).unwrap();
    let dep_artifacts = export_program_module(
        &dep_source_path,
        &ModuleExportOptions {
            root_dir: Some(dep_dir.clone()),
            package_name: Some("examples.helper".into()),
            version: "1.0.0".into(),
            ..ModuleExportOptions::default()
        },
        &empty_registry(),
    )
    .unwrap();

    let root_source_path = temp.path().join("app.program");
    fs::write(&root_source_path, THREE_LINE_PROGRAM).unwrap();
    let root_artifacts = export_program_module(
        &root_source_path,
        &ModuleExportOptions {
            root_dir: Some(temp.path().to_path_buf()),
            package_name: Some("examples.app".into()),
            version: "1.0.0".into(),
            ..ModuleExportOptions::default()
        },
        &empty_registry(),
    )
    .unwrap();

    // Wire the local dependency into the root package manifest.
    let mut root_manifest: ProgramModulePackageManifest =
        serde_json::from_slice(&fs::read(&root_artifacts.manifest_path).unwrap()).unwrap();
    root_manifest.dependencies.insert(
        "helper".into(),
        ProgramModuleDependency {
            manifest: PathBuf::from("../deps/helper/package/program.modules.json"),
            source_sha256: dep_artifacts.source_sha256.clone(),
            manifest_sha256: dep_artifacts.manifest_sha256.clone(),
            version: "^1.0.0".into(),
            interface_min: PROGRAM_MODULE_INTERFACE_VERSION,
            interface_max_exclusive: PROGRAM_MODULE_INTERFACE_VERSION + 1,
        },
    );
    fs::write(
        &root_artifacts.manifest_path,
        format!(
            "{}\n",
            serde_json::to_string_pretty(&root_manifest).unwrap()
        ),
    )
    .unwrap();

    // Edit both dependency and root sources without changing `accept` signatures.
    let updated_dep = format!("{dep_source}# helper updated\n");
    let updated_root = format!("{THREE_LINE_PROGRAM}# root updated\n");
    fs::write(&dep_source_path, &updated_dep).unwrap();
    fs::write(&root_source_path, &updated_root).unwrap();

    // Drift is detected before relock.
    let drifts = check_module_interface_drift(temp.path()).unwrap();
    assert!(drifts
        .iter()
        .any(|d| d.code == MODULE_INTERFACE_DRIFT_CODE && d.field == "source_sha256"));
    assert!(drifts
        .iter()
        .any(|d| d.code == MODULE_INTERFACE_DRIFT_CODE
            && d.field == "dependencies.helper.source_sha256"));

    // Relock via the nested `package/` directory updates both manifests and lockfile.
    let report = relock_module_package(&temp.path().join(MODULE_PACKAGE_DIR)).unwrap();
    assert!(report.manifest_updated);
    assert!(report.lock_updated);
    assert_eq!(report.packages, 2);
    assert!(report.changes.iter().any(|c| c.field == "source_sha256"));
    assert!(report
        .changes
        .iter()
        .any(|c| c.field == "dependencies.helper.source_sha256"));
    assert!(report
        .changes
        .iter()
        .any(|c| c.field == "dependencies.helper.manifest_sha256"));

    // Package + lock now verify cleanly and drift is cleared.
    load_program_module_package(
        &root_artifacts.manifest_path,
        temp.path(),
        Some(&root_artifacts.lock_path),
    )
    .unwrap();
    assert!(check_module_interface_drift(temp.path())
        .unwrap()
        .is_empty());

    // Second relock is a no-op.
    let second = relock_module_package(temp.path()).unwrap();
    assert!(!second.manifest_updated);
    assert!(!second.lock_updated);
    assert!(second.changes.is_empty());
}

#[test]
fn check_detects_module_interface_drift_on_accept_type_change() {
    let temp = tempdir().unwrap();
    let source_path = temp.path().join("records.program");
    fs::write(&source_path, THREE_LINE_PROGRAM).unwrap();
    export_program_module(
        &source_path,
        &ModuleExportOptions {
            package_name: Some("examples.records".into()),
            version: "1.0.0".into(),
            ..ModuleExportOptions::default()
        },
        &empty_registry(),
    )
    .unwrap();
    assert!(check_module_interface_drift(temp.path())
        .unwrap()
        .is_empty());

    // Change `accept payload as json` -> `accept payload as text` without relocking.
    fs::write(
        &source_path,
        "define a program named echo_record\n  accept payload as text\n  then encode payload as json\n",
    )
    .unwrap();

    let drifts = check_module_interface_drift(temp.path()).unwrap();
    assert!(drifts.iter().all(|d| d.code == MODULE_INTERFACE_DRIFT_CODE));
    assert!(drifts.iter().any(|d| d.field == "source_sha256"));
    assert!(drifts
        .iter()
        .any(|d| d.field == "inputs.payload.type" && d.line == 2));
    assert!(drifts.iter().any(|d| d.field == "lock.source_sha256"));
}

#[test]
fn check_detects_source_only_drift_and_clears_after_relock() {
    let temp = tempdir().unwrap();
    let source_path = temp.path().join("records.program");
    fs::write(&source_path, THREE_LINE_PROGRAM).unwrap();
    export_program_module(
        &source_path,
        &ModuleExportOptions {
            package_name: Some("examples.records".into()),
            version: "1.0.0".into(),
            ..ModuleExportOptions::default()
        },
        &empty_registry(),
    )
    .unwrap();

    fs::write(&source_path, format!("{THREE_LINE_PROGRAM}# comment\n")).unwrap();
    let drifts = check_module_interface_drift(temp.path()).unwrap();
    assert!(drifts.iter().any(|d| d.field == "source_sha256"));
    assert!(drifts.iter().any(|d| d.field == "lock.source_sha256"));
    assert!(!drifts.iter().any(|d| d.field.starts_with("inputs.")));

    relock_module_package(temp.path()).unwrap();
    assert!(check_module_interface_drift(temp.path())
        .unwrap()
        .is_empty());
}

#[test]
fn check_detects_missing_extra_inputs_and_manifest_tampering() {
    let temp = tempdir().unwrap();
    let source_path = temp.path().join("records.program");
    fs::write(&source_path, THREE_LINE_PROGRAM).unwrap();
    let artifacts = export_program_module(
        &source_path,
        &ModuleExportOptions {
            package_name: Some("examples.records".into()),
            version: "1.0.0".into(),
            ..ModuleExportOptions::default()
        },
        &empty_registry(),
    )
    .unwrap();

    // Replace `payload` with `item` in source.
    fs::write(
        &source_path,
        "define a program named echo_record\n  accept item as json\n  then encode item as json\n",
    )
    .unwrap();
    let drifts = check_module_interface_drift(temp.path()).unwrap();
    assert!(drifts.iter().any(|d| d.field == "inputs.payload"));
    assert!(drifts.iter().any(|d| d.field == "inputs.item"));

    // Restore source and tamper directly with package manifest.
    fs::write(&source_path, THREE_LINE_PROGRAM).unwrap();
    let mut manifest: Value =
        serde_json::from_slice(&fs::read(&artifacts.manifest_path).unwrap()).unwrap();
    manifest["exports"]["echo_record"]["inputs"][0]["type"] = json!("text");
    fs::write(
        &artifacts.manifest_path,
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
    let drifts = check_module_interface_drift(temp.path()).unwrap();
    assert!(drifts.iter().any(|d| d.field == "inputs.payload.type"));
    assert!(drifts.iter().any(|d| d.field == "lock.manifest_sha256"));
}

#[test]
fn modules_cli_dispatches_all_authoring_and_validation_commands() {
    let temp = tempdir().unwrap();
    let root = temp.path().to_str().unwrap();

    let (help_res, help_out) = run_cli(&["--help"]);
    help_res.unwrap();
    for cmd in [
        "init", "export", "relock", "check", "inspect", "verify", "lock",
    ] {
        assert!(help_out.contains(cmd), "help missing {cmd}: {help_out}");
    }

    let (init_res, init_out) =
        run_cli(&["init", root, "--name", "examples.cli", "--version", "0.2.0"]);
    init_res.unwrap();
    let init_json: Value = serde_json::from_str(&init_out).unwrap();
    assert_eq!(init_json["ok"], true);
    assert_eq!(init_json["command"], "init");

    let source_path = init_json["artifacts"]["source_path"].as_str().unwrap();
    let (export_res, export_out) = run_cli(&[
        "export",
        source_path,
        "--name",
        "examples.cli",
        "--version",
        "0.2.0",
        "--as",
        "examples.cli.echo",
    ]);
    export_res.unwrap();
    let export_json: Value = serde_json::from_str(&export_out).unwrap();
    assert_eq!(export_json["ok"], true);
    assert_eq!(export_json["artifacts"]["export_name"], "echo");

    let (check_ok_res, check_ok_out) = run_cli(&["check", root]);
    check_ok_res.unwrap();
    let check_ok_json: Value = serde_json::from_str(&check_ok_out).unwrap();
    assert_eq!(check_ok_json["ok"], true);

    let manifest_path = temp
        .path()
        .join(MODULE_PACKAGE_DIR)
        .join(MODULE_PACKAGE_MANIFEST_FILE);
    let lock_path = temp
        .path()
        .join(MODULE_PACKAGE_DIR)
        .join(MODULE_PACKAGE_LOCK_FILE);

    let (inspect_res, inspect_out) = run_cli(&[
        "inspect",
        manifest_path.to_str().unwrap(),
        "--root",
        root,
        "--lock",
        lock_path.to_str().unwrap(),
    ]);
    inspect_res.unwrap();
    let inspect_json: Value = serde_json::from_str(&inspect_out).unwrap();
    assert_eq!(inspect_json["validation"], "package_and_lock");

    let (verify_res, verify_out) = run_cli(&[
        "verify",
        manifest_path.to_str().unwrap(),
        "--root",
        root,
        "--lock",
        lock_path.to_str().unwrap(),
    ]);
    verify_res.unwrap();
    let verify_json: Value = serde_json::from_str(&verify_out).unwrap();
    assert_eq!(verify_json["ok"], true);

    let alt_lock = temp.path().join("alt.lock.json");
    let (lock_res, lock_out) = run_cli(&[
        "lock",
        manifest_path.to_str().unwrap(),
        "--root",
        root,
        "--output",
        alt_lock.to_str().unwrap(),
    ]);
    lock_res.unwrap();
    let lock_json: Value = serde_json::from_str(&lock_out).unwrap();
    assert_eq!(lock_json["ok"], true);
    assert!(alt_lock.is_file());

    // Introduce an `accept` type drift and confirm `check` reports `module.interface.drift` and fails.
    fs::write(
        source_path,
        "define a program named cli\n  accept payload as text\n  then encode payload as json\n",
    )
    .unwrap();
    let (drift_res, drift_out) = run_cli(&["check", root]);
    let drift_err = format!("{:#}", drift_res.unwrap_err());
    assert!(drift_err.contains(MODULE_INTERFACE_DRIFT_CODE));
    let drift_json: Value = serde_json::from_str(&drift_out).unwrap();
    assert_eq!(drift_json["ok"], false);
    assert!(drift_json["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .any(|d| d["code"] == MODULE_INTERFACE_DRIFT_CODE && d["field"] == "inputs.payload.type"));

    // Restore `accept` signature with a comment and relock via CLI.
    fs::write(
        source_path,
        "define a program named cli\n  accept payload as json\n  then encode payload as json\n# relock me\n",
    )
    .unwrap();
    let (relock_res, relock_out) = run_cli(&["relock", root]);
    relock_res.unwrap();
    let relock_json: Value = serde_json::from_str(&relock_out).unwrap();
    assert_eq!(relock_json["ok"], true);
    assert_eq!(relock_json["manifest_updated"], true);
    assert_eq!(relock_json["lock_updated"], true);

    let (recheck_res, _) = run_cli(&["check", root]);
    recheck_res.unwrap();
}
