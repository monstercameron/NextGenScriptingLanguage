use flow::ast::InputType;
use flow::contracts::OutputType;
use flow::manifest::Registry;
use flow::modules::{
    check_module_interface_drift, export_program_module, generate_program_module_manifest,
    load_program_module_package, modules_cli_with_output, ModuleExportOptions, ProgramModuleInput,
    ProgramModuleInputType, ProgramModulePackageManifest, MODULE_INTERFACE_DRIFT_CODE,
};
use flow::parser::parse;
use sha2::{Digest, Sha256};
use std::fs;
use std::path::Path;
use tempfile::tempdir;

fn hosts_schema_json() -> serde_json::Value {
    serde_json::json!({
        "type": "record",
        "fields": {
            "hosts": {
                "type": "list",
                "items": {
                    "type": "text"
                }
            },
            "timeout_seconds": {
                "type": "integer"
            }
        },
        "required": ["hosts"]
    })
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn write_file(path: &Path, contents: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
}

#[test]
fn parses_json_input_matching_schema_and_rejects_invalid_forms() {
    let source = concat!(
        "accept hosts as json matching \"schemas/hosts.json\" described as \"Hosts to check\"\n",
        "then encode hosts as json\n",
    );
    let program = parse(source).unwrap();
    assert_eq!(program.inputs.len(), 1);
    let input = &program.inputs[0];
    assert_eq!(input.name, "hosts");
    assert_eq!(input.kind, InputType::Json);
    assert_eq!(input.schema_path.as_deref(), Some("schemas/hosts.json"));
    assert_eq!(input.description.as_deref(), Some("Hosts to check"));

    for bad in [
        "accept name as text matching \"schemas/name.json\"\nuse value name\n",
        "accept hosts as json matching \"\"\nthen encode hosts as json\n",
        "accept hosts as json matching \"schemas/a\\u0000b.json\"\nthen encode hosts as json\n",
    ] {
        assert!(parse(bad).is_err(), "expected parse error for:\n{bad}");
    }
}

#[test]
fn unannotated_json_module_input_remains_backwards_compatible() {
    let raw_input = serde_json::json!({
        "name": "payload",
        "type": "json",
        "required": true
    });
    let parsed: ProgramModuleInput = serde_json::from_value(raw_input).unwrap();
    assert_eq!(parsed.name, "payload");
    assert_eq!(parsed.kind, ProgramModuleInputType::Json);
    assert!(parsed.required);
    assert_eq!(parsed.schema_path, None);

    let serialized = serde_json::to_value(&parsed).unwrap();
    assert!(
        serialized.get("schema_path").is_none(),
        "schema_path should be omitted when None: {serialized}"
    );

    let temp = tempdir().unwrap();
    let source_path = temp.path().join("echo.program");
    let source = concat!(
        "define a program named echo\n",
        "  accept payload as json\n",
        "  then encode payload as json\n",
    );
    write_file(&source_path, source.as_bytes());
    let registry = Registry::from_sources(&[] as &[&str]).unwrap();
    let artifacts = export_program_module(
        &source_path,
        &ModuleExportOptions {
            root_dir: Some(temp.path().to_path_buf()),
            package_name: Some("examples.echo".into()),
            version: "1.0.0".into(),
            entry: Some("echo".into()),
            ..ModuleExportOptions::default()
        },
        &registry,
    )
    .unwrap();

    let mut out = Vec::new();
    modules_cli_with_output(
        &[
            "inspect".into(),
            artifacts.manifest_path.to_string_lossy().into_owned(),
            "--root".into(),
            temp.path().to_string_lossy().into_owned(),
            "--lock".into(),
            artifacts.lock_path.to_string_lossy().into_owned(),
        ],
        &mut out,
    )
    .unwrap();
    let inspect: serde_json::Value = serde_json::from_slice(&out).unwrap();
    let export = &inspect["exports"][0];
    assert!(export["inputs"][0].get("schema_path").is_none());
    assert!(export.get("input_schemas").is_none());
    assert!(check_module_interface_drift(temp.path())
        .unwrap()
        .is_empty());
}

#[test]
fn module_export_copies_validates_and_inspects_typed_json_schema() {
    let temp = tempdir().unwrap();
    let root = temp.path().join("modroot");
    let schema_src = root.join("schemas/hosts.json");
    let schema_bytes = serde_json::to_vec_pretty(&hosts_schema_json()).unwrap();
    write_file(&schema_src, &schema_bytes);

    let source_path = root.join("check_hosts.program");
    let source = concat!(
        "define a program named check_hosts\n",
        "  accept hosts as json matching \"schemas/hosts.json\" described as \"Hosts to check\"\n",
        "  then encode hosts as json\n",
    );
    write_file(&source_path, source.as_bytes());

    let registry = Registry::from_sources(&[] as &[&str]).unwrap();
    let artifacts = export_program_module(
        &source_path,
        &ModuleExportOptions {
            root_dir: Some(root.clone()),
            package_name: Some("ops.hosts".into()),
            version: "0.2.0".into(),
            entry: Some("check_hosts".into()),
            ..ModuleExportOptions::default()
        },
        &registry,
    )
    .unwrap();

    // Schema file was copied alongside package/program.modules.json.
    let copied_schema = root.join("package/schemas/hosts.json");
    assert_eq!(fs::read(&copied_schema).unwrap(), schema_bytes);

    // Package manifest records schema_path cleanly.
    let manifest: ProgramModulePackageManifest =
        serde_json::from_slice(&fs::read(&artifacts.manifest_path).unwrap()).unwrap();
    let input = &manifest.exports["check_hosts"].inputs[0];
    assert_eq!(input.name, "hosts");
    assert_eq!(input.kind, ProgramModuleInputType::Json);
    assert_eq!(input.schema_path.as_deref(), Some("schemas/hosts.json"));

    // Package loads with lock verification and exposes validated ValueSchema.
    let loaded =
        load_program_module_package(&artifacts.manifest_path, &root, Some(&artifacts.lock_path))
            .unwrap();
    let schemas = loaded.input_schemas("check_hosts").unwrap();
    assert_eq!(schemas["hosts"].kind, OutputType::Record);
    assert_eq!(schemas["hosts"].required, vec!["hosts".to_owned()]);
    assert_eq!(schemas["hosts"].fields["hosts"].kind, OutputType::List);

    // Generated applet manifest carries a valid ParameterSchema projection.
    let applet_json: serde_json::Value =
        serde_json::from_slice(&fs::read(&artifacts.applet_manifest_path).unwrap()).unwrap();
    let param_schema = &applet_json["parameters"]["hosts"]["schema"];
    assert_eq!(param_schema["type"], "record");
    assert_eq!(param_schema["fields"]["hosts"]["type"], "list");
    assert_eq!(param_schema["fields"]["hosts"]["items"]["type"], "string");
    assert_eq!(param_schema["fields"]["timeout_seconds"]["type"], "integer");
    assert_eq!(param_schema["required"], serde_json::json!(["hosts"]));
    let applet_registry = Registry::load(&artifacts.applet_manifest_path).unwrap();
    assert!(applet_registry.resolve("ops.hosts.check_hosts").is_ok());

    // `modules inspect` embeds both schema_path and parsed input_schemas.
    let mut out = Vec::new();
    modules_cli_with_output(
        &[
            "inspect".into(),
            artifacts.manifest_path.to_string_lossy().into_owned(),
            "--root".into(),
            root.to_string_lossy().into_owned(),
            "--lock".into(),
            artifacts.lock_path.to_string_lossy().into_owned(),
        ],
        &mut out,
    )
    .unwrap();
    let inspect: serde_json::Value = serde_json::from_slice(&out).unwrap();
    let export = &inspect["exports"][0];
    assert_eq!(export["inputs"][0]["schema_path"], "schemas/hosts.json");
    assert_eq!(export["input_schemas"]["hosts"]["type"], "record");
    assert_eq!(
        export["input_schemas"]["hosts"]["required"],
        serde_json::json!(["hosts"])
    );

    // No interface drift right after export.
    assert!(check_module_interface_drift(&root).unwrap().is_empty());
}

#[test]
fn export_in_same_directory_keeps_schema_intact() {
    let temp = tempdir().unwrap();
    let root = temp.path().join("pkg");
    let schema_path = root.join("schemas/hosts.json");
    let schema_bytes = serde_json::to_vec_pretty(&hosts_schema_json()).unwrap();
    write_file(&schema_path, &schema_bytes);

    let source_path = root.join("hosts.program");
    let source = concat!(
        "define a program named check_hosts\n",
        "  accept hosts as json matching \"schemas/hosts.json\"\n",
        "  then encode hosts as json\n",
    );
    write_file(&source_path, source.as_bytes());

    let registry = Registry::from_sources(&[] as &[&str]).unwrap();
    let artifacts = export_program_module(
        &source_path,
        &ModuleExportOptions {
            root_dir: Some(root.clone()),
            package_name: Some("ops.inline".into()),
            version: "1.0.0".into(),
            entry: Some("check_hosts".into()),
            manifest_path: Some(root.join("program.modules.json")),
            lock_path: Some(root.join("program.modules.lock.json")),
            ..ModuleExportOptions::default()
        },
        &registry,
    )
    .unwrap();

    assert_eq!(fs::read(&schema_path).unwrap(), schema_bytes);
    assert!(load_program_module_package(
        &artifacts.manifest_path,
        &root,
        Some(&artifacts.lock_path)
    )
    .is_ok());
    assert!(check_module_interface_drift(&root).unwrap().is_empty());
}

#[test]
fn export_and_generate_reject_missing_invalid_and_escaping_schemas() {
    let temp = tempdir().unwrap();
    let root = temp.path().join("modroot");
    let outside = temp.path().join("outside.json");
    write_file(&outside, &serde_json::to_vec(&hosts_schema_json()).unwrap());
    let registry = Registry::from_sources(&[] as &[&str]).unwrap();

    let cases = [
        ("missing", "schemas/missing.json", None),
        ("escape", "../outside.json", None),
        ("absolute", outside.to_str().unwrap(), None),
        ("backslash", "schemas\\hosts.json", None),
        ("invalid_json", "schemas/bad.json", Some("{not json")),
        (
            "invalid_schema",
            "schemas/bad_schema.json",
            Some(r#"{"type":"record","fields":{},"required":["missing"]}"#),
        ),
    ];

    for (label, schema_ref, bad_contents) in cases {
        let case_root = root.join(label);
        fs::create_dir_all(&case_root).unwrap();
        if let Some(contents) = bad_contents {
            write_file(&case_root.join(schema_ref), contents.as_bytes());
        }
        let source_path = case_root.join("tool.program");
        let source = format!(
            "define a program named run_tool\n  accept hosts as json matching {}\n  then encode hosts as json\n",
            serde_json::to_string(schema_ref).unwrap()
        );
        write_file(&source_path, source.as_bytes());

        let result = export_program_module(
            &source_path,
            &ModuleExportOptions {
                root_dir: Some(case_root.clone()),
                package_name: Some("ops.bad".into()),
                version: "1.0.0".into(),
                entry: Some("run_tool".into()),
                ..ModuleExportOptions::default()
            },
            &registry,
        );
        assert!(result.is_err(), "expected export failure for case {label}");
        assert!(
            !case_root.join("package/program.modules.json").exists(),
            "failed export for {label} should not leave a manifest behind"
        );

        let gen = generate_program_module_manifest(
            &source_path,
            &case_root,
            "ops.bad",
            "1.0.0",
            "run_tool",
        );
        assert!(gen.is_err(), "expected generate failure for case {label}");
    }
}

#[cfg(unix)]
#[test]
fn export_and_loader_reject_symlinked_schemas() {
    use std::os::unix::fs::symlink;

    let temp = tempdir().unwrap();
    let root = temp.path().join("modroot");
    let target = temp.path().join("real.json");
    write_file(&target, &serde_json::to_vec(&hosts_schema_json()).unwrap());
    fs::create_dir_all(root.join("schemas")).unwrap();
    symlink(&target, root.join("schemas/hosts.json")).unwrap();

    let source_path = root.join("hosts.program");
    let source = concat!(
        "define a program named check_hosts\n",
        "  accept hosts as json matching \"schemas/hosts.json\"\n",
        "  then encode hosts as json\n",
    );
    write_file(&source_path, source.as_bytes());

    let registry = Registry::from_sources(&[] as &[&str]).unwrap();
    let error = export_program_module(
        &source_path,
        &ModuleExportOptions {
            root_dir: Some(root.clone()),
            package_name: Some("ops.sym".into()),
            version: "1.0.0".into(),
            entry: Some("check_hosts".into()),
            ..ModuleExportOptions::default()
        },
        &registry,
    )
    .unwrap_err();
    let message = format!("{error:#}");
    assert!(
        message.contains("symbolic link") || message.contains("outside allowed module root"),
        "{message}"
    );

    // Also refuse symlinked schema destinations inside package/.
    let clean_root = temp.path().join("clean");
    write_file(
        &clean_root.join("schemas/hosts.json"),
        &serde_json::to_vec(&hosts_schema_json()).unwrap(),
    );
    let clean_source = clean_root.join("hosts.program");
    write_file(&clean_source, source.as_bytes());
    fs::create_dir_all(clean_root.join("package")).unwrap();
    let fake_dir = temp.path().join("fake_schemas");
    fs::create_dir_all(&fake_dir).unwrap();
    symlink(&fake_dir, clean_root.join("package/schemas")).unwrap();

    let dest_err = export_program_module(
        &clean_source,
        &ModuleExportOptions {
            root_dir: Some(clean_root),
            package_name: Some("ops.symdest".into()),
            version: "1.0.0".into(),
            entry: Some("check_hosts".into()),
            ..ModuleExportOptions::default()
        },
        &registry,
    )
    .unwrap_err();
    assert!(
        format!("{dest_err:#}").contains("symbolic link"),
        "{dest_err:#}"
    );
}

#[test]
fn package_loader_rejects_schema_path_mismatch_and_non_json_schema_path() {
    let temp = tempdir().unwrap();
    let root = temp.path().join("modroot");
    let schema_bytes = serde_json::to_vec_pretty(&hosts_schema_json()).unwrap();
    write_file(&root.join("schemas/hosts.json"), &schema_bytes);

    let source_path = root.join("hosts.program");
    let source = concat!(
        "define a program named check_hosts\n",
        "  accept hosts as json matching \"schemas/hosts.json\"\n",
        "  then encode hosts as json\n",
    );
    write_file(&source_path, source.as_bytes());

    let registry = Registry::from_sources(&[] as &[&str]).unwrap();
    let artifacts = export_program_module(
        &source_path,
        &ModuleExportOptions {
            root_dir: Some(root.clone()),
            package_name: Some("ops.mismatch".into()),
            version: "1.0.0".into(),
            entry: Some("check_hosts".into()),
            ..ModuleExportOptions::default()
        },
        &registry,
    )
    .unwrap();

    let original_manifest: ProgramModulePackageManifest =
        serde_json::from_slice(&fs::read(&artifacts.manifest_path).unwrap()).unwrap();

    // Dropping schema_path from manifest fails validation against source.
    let mut dropped = original_manifest.clone();
    dropped.exports.get_mut("check_hosts").unwrap().inputs[0].schema_path = None;
    write_file(
        &artifacts.manifest_path,
        &serde_json::to_vec_pretty(&dropped).unwrap(),
    );
    assert!(load_program_module_package(&artifacts.manifest_path, &root, None).is_err());

    // Putting schema_path on a non-json input is rejected.
    let mut non_json = original_manifest.clone();
    non_json.exports.get_mut("check_hosts").unwrap().inputs[0].kind = ProgramModuleInputType::Text;
    write_file(
        &artifacts.manifest_path,
        &serde_json::to_vec_pretty(&non_json).unwrap(),
    );
    let err = load_program_module_package(&artifacts.manifest_path, &root, None).unwrap_err();
    assert!(
        format!("{err:#}").contains("only to json inputs"),
        "{err:#}"
    );

    // Manifest schema_path escaping with `..` is rejected.
    let mut escaped = original_manifest;
    escaped.exports.get_mut("check_hosts").unwrap().inputs[0].schema_path =
        Some("../schemas/hosts.json".into());
    write_file(
        &artifacts.manifest_path,
        &serde_json::to_vec_pretty(&escaped).unwrap(),
    );
    let err = load_program_module_package(&artifacts.manifest_path, &root, None).unwrap_err();
    assert!(format!("{err:#}").contains("without `..`"), "{err:#}");
}

#[test]
fn drift_check_detects_schema_path_and_schema_content_changes() {
    let temp = tempdir().unwrap();
    let root = temp.path().join("modroot");
    let schema_src = root.join("schemas/hosts.json");
    write_file(
        &schema_src,
        &serde_json::to_vec_pretty(&hosts_schema_json()).unwrap(),
    );

    let source_path = root.join("hosts.program");
    let source = concat!(
        "define a program named check_hosts\n",
        "  accept hosts as json matching \"schemas/hosts.json\"\n",
        "  then encode hosts as json\n",
    );
    write_file(&source_path, source.as_bytes());

    let registry = Registry::from_sources(&[] as &[&str]).unwrap();
    let artifacts = export_program_module(
        &source_path,
        &ModuleExportOptions {
            root_dir: Some(root.clone()),
            package_name: Some("ops.drift".into()),
            version: "1.0.0".into(),
            entry: Some("check_hosts".into()),
            ..ModuleExportOptions::default()
        },
        &registry,
    )
    .unwrap();

    // Editing the source schema without re-exporting reports schema_path drift.
    let mut edited_schema = hosts_schema_json();
    edited_schema["fields"]["region"] = serde_json::json!({ "type": "text" });
    write_file(
        &schema_src,
        &serde_json::to_vec_pretty(&edited_schema).unwrap(),
    );
    let drifts = check_module_interface_drift(&root).unwrap();
    assert!(
        drifts.iter().any(|drift| {
            drift.code == MODULE_INTERFACE_DRIFT_CODE
                && drift.field == "inputs.hosts.schema_path"
                && drift.message.contains("differs from source schema")
        }),
        "expected copied-vs-source schema drift, got {drifts:?}"
    );

    // Changing schema_path in source also reports inputs.hosts.schema_path drift.
    write_file(
        &schema_src,
        &serde_json::to_vec_pretty(&hosts_schema_json()).unwrap(),
    );
    let alt_source = concat!(
        "define a program named check_hosts\n",
        "  accept hosts as json matching \"schemas/other.json\"\n",
        "  then encode hosts as json\n",
    );
    write_file(&source_path, alt_source.as_bytes());
    let mut manifest: ProgramModulePackageManifest =
        serde_json::from_slice(&fs::read(&artifacts.manifest_path).unwrap()).unwrap();
    manifest.source_sha256 = sha256_hex(alt_source.as_bytes());
    write_file(
        &artifacts.manifest_path,
        &serde_json::to_vec_pretty(&manifest).unwrap(),
    );
    let drifts = check_module_interface_drift(&root).unwrap();
    assert!(
        drifts.iter().any(|drift| {
            drift.code == MODULE_INTERFACE_DRIFT_CODE && drift.field == "inputs.hosts.schema_path"
        }),
        "expected schema_path declaration drift, got {drifts:?}"
    );
}
