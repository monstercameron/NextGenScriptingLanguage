use flow::contracts::{OutputEncoding, OutputSchema, OutputType, ValueSchema};
use flow::modules::{
    load_program_module, load_program_module_package, ModuleLifecycle, ProgramModule,
    ProgramModuleDependency, ProgramModuleExport, ProgramModuleInput, ProgramModuleInputType,
    ProgramModulePackageManifest, ProgramModuleSession, PROGRAM_MODULE_INTERFACE_VERSION,
    PROGRAM_MODULE_PACKAGE_FORMAT,
};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::tempdir;

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn text_output() -> OutputSchema {
    OutputSchema {
        kind: OutputType::Text,
        encoding: OutputEncoding::Json,
        items: None,
        fields: BTreeMap::new(),
        required: Vec::new(),
        enum_values: None,
        same_as_parameter: None,
        enum_from_parameter: Default::default(),
        trim_final_lf: false,
    }
}

fn record_output() -> OutputSchema {
    OutputSchema {
        kind: OutputType::Record,
        encoding: OutputEncoding::Json,
        items: None,
        fields: BTreeMap::from([(
            "name".into(),
            ValueSchema {
                min_items: None,
                scalar_only: false,
                additional_properties: None,
                min_properties: None,
                max_properties: None,
                nonempty: false,
                kind: OutputType::Text,
                nullable: false,
                items: None,
                fields: BTreeMap::new(),
                required: Vec::new(),
                enum_values: None,
                single_line: false,
                minimum: None,
                pattern: None,
            },
        )]),
        required: vec!["name".into()],
        enum_values: None,
        same_as_parameter: None,
        enum_from_parameter: Default::default(),
        trim_final_lf: false,
    }
}

fn write_package(dir: &Path, source: &str, name: &str, version: &str) -> (PathBuf, Vec<u8>) {
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(dir.join("src/library.program"), source).unwrap();
    let manifest = ProgramModulePackageManifest {
        format_version: PROGRAM_MODULE_PACKAGE_FORMAT,
        name: name.into(),
        version: version.into(),
        interface_version: PROGRAM_MODULE_INTERFACE_VERSION,
        source: PathBuf::from("src/library.program"),
        source_sha256: digest(source.as_bytes()),
        exports: BTreeMap::from([(
            "describe".into(),
            ProgramModuleExport {
                entry: "describe".into(),
                interface_version: PROGRAM_MODULE_INTERFACE_VERSION,
                inputs: vec![ProgramModuleInput {
                    name: "payload".into(),
                    kind: ProgramModuleInputType::Json,
                    required: true,
                }],
                output: record_output(),
                outcomes: Vec::new(),
                result_envelope: false,
                lifecycle: ModuleLifecycle::OneShot,
                capabilities: Vec::new(),
                effects: Vec::new(),
                ports: None,
            },
        )]),
        dependencies: BTreeMap::new(),
    };
    let path = dir.join("program.modules.json");
    let bytes = serde_json::to_vec_pretty(&manifest).unwrap();
    fs::write(&path, &bytes).unwrap();
    (path, bytes)
}

fn write_direct_applet_manifest(dir: &Path, name: &str, program: serde_json::Value) {
    let manifest = serde_json::json!({
        "name": name,
        "binary": "@program-module",
        "accepts_stdin": false,
        "parameters": {},
        "arguments": [],
        "contract": {
            "version": 1,
            "backend": "program_module",
            "program": program,
            "lifecycle": { "kind": "oneshot" },
            "output": serde_json::to_value(text_output()).unwrap()
        }
    });
    fs::write(
        dir.join(format!("{name}.json")),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
}

#[test]
fn parent_dir_escape_attempts_fail_closed_lexically() {
    let temp = tempdir().unwrap();
    let root = temp.path().join("module-root");
    let applets = root.join("applets");
    let libs = root.join("libs");
    fs::create_dir_all(&applets).unwrap();
    fs::create_dir_all(&libs).unwrap();

    let source = "define a program named entry\n  then encode \"ok\" as json\n";
    let outside = temp.path().join("outside.program");
    fs::write(&outside, source).unwrap();
    let inside = libs.join("mod.program");
    fs::write(&inside, source).unwrap();
    let pin = digest(source.as_bytes());

    let root_applet = root.join("applet.json");
    fs::write(&root_applet, "{}").unwrap();
    let nested_applet = applets.join("applet.json");
    fs::write(&nested_applet, "{}").unwrap();

    // Legitimate sibling-relative path inside the module root continues to load.
    let ok = load_program_module(
        &ProgramModule {
            source: PathBuf::from("../libs/mod.program"),
            entry: "entry".into(),
            interface_version: PROGRAM_MODULE_INTERFACE_VERSION,
            source_sha256: Some(pin.clone()),
            allow_unpinned: false,
            package_manifest: None,
            package_lock: None,
            package_manifest_sha256: None,
            package_lock_sha256: None,
        },
        &nested_applet,
        &root,
    )
    .unwrap();
    assert_eq!(ok.source_sha256, pin);

    // Every escape attempt fails closed lexically before filesystem canonicalization,
    // including nonexistent targets and bounce-out-and-back paths.
    for (manifest, escape) in [
        (&root_applet, "../outside.program"),
        (&root_applet, "../does-not-exist.program"),
        (&nested_applet, "../../outside.program"),
        (&nested_applet, "sub/../../../outside.program"),
        (&nested_applet, "../../module-root/libs/mod.program"),
    ] {
        let error = load_program_module(
            &ProgramModule {
                source: PathBuf::from(escape),
                entry: "entry".into(),
                interface_version: PROGRAM_MODULE_INTERFACE_VERSION,
                source_sha256: Some(pin.clone()),
                allow_unpinned: false,
                package_manifest: None,
                package_lock: None,
                package_manifest_sha256: None,
                package_lock_sha256: None,
            },
            manifest,
            &root,
        )
        .unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("escapes allowed module root"),
            "escape {escape:?} gave unexpected error: {message}"
        );
    }

    // Dependency manifest paths that escape the module root also fail closed.
    let (pkg_path, _) = write_package(
        &root.join("pkg"),
        "define a program named describe\n  accept payload as json\n  then encode payload as json\n",
        "example.pkg",
        "1.0.0",
    );
    let (outside_pkg, outside_bytes) = write_package(
        &temp.path().join("outside-pkg"),
        "define a program named describe\n  accept payload as json\n  then encode payload as json\n",
        "example.outside",
        "1.0.0",
    );
    let mut pkg: ProgramModulePackageManifest =
        serde_json::from_slice(&fs::read(&pkg_path).unwrap()).unwrap();
    pkg.dependencies.insert(
        "esc".into(),
        ProgramModuleDependency {
            manifest: PathBuf::from("../../outside-pkg/program.modules.json"),
            source_sha256: digest(
                b"define a program named describe\n  accept payload as json\n  then encode payload as json\n",
            ),
            manifest_sha256: digest(&outside_bytes),
            version: "^1.0.0".into(),
            interface_min: 1,
            interface_max_exclusive: 2,
        },
    );
    fs::write(&pkg_path, serde_json::to_vec_pretty(&pkg).unwrap()).unwrap();
    let _ = outside_pkg;
    let error = load_program_module_package(&pkg_path, &root, None).unwrap_err();
    assert!(
        format!("{error:#}").contains("escapes allowed module root"),
        "{error:#}"
    );
}

#[test]
fn direct_source_sha256_tampering_is_refused_at_runtime() {
    let temp = tempdir().unwrap();
    let catalog = temp.path().join("catalog");
    fs::create_dir_all(&catalog).unwrap();
    let source = "define a program named entry\n  then encode \"trusted\" as json\n";
    let source_path = catalog.join("helper.program");
    fs::write(&source_path, source).unwrap();
    let pin = digest(source.as_bytes());
    let cwd = fs::canonicalize(temp.path()).unwrap();
    let caller = flow::parser::parse("run test.pinned as out\nthen encode out as json\n").unwrap();
    let options = flow::runtime::RunOptions {
        max_output_bytes: 1024 * 1024,
        ..flow::runtime::RunOptions::new(cwd)
    };

    // Unpinned direct-source module is refused by default at preflight/runtime.
    write_direct_applet_manifest(
        &catalog,
        "test.pinned",
        serde_json::json!({
            "source": "helper.program",
            "entry": "entry",
            "interface_version": 1
        }),
    );
    let registry = flow::manifest::Registry::load(&catalog).unwrap();
    let error = format!(
        "{:#}",
        ProgramModuleSession::preload_program(&caller, &registry).unwrap_err()
    );
    assert!(error.contains("unpinned"), "{error}");

    // Matching source_sha256 runs cleanly.
    write_direct_applet_manifest(
        &catalog,
        "test.pinned",
        serde_json::json!({
            "source": "helper.program",
            "entry": "entry",
            "interface_version": 1,
            "source_sha256": pin
        }),
    );
    let registry = flow::manifest::Registry::load(&catalog).unwrap();
    let result = flow::runtime::run(&caller, &registry, &options).unwrap();
    assert_eq!(result.output, br#""trusted""#);

    // Tampering with the source bytes makes runtime refuse with a hash mismatch.
    fs::write(
        &source_path,
        "define a program named entry\n  then encode \"tampered\" as json\n",
    )
    .unwrap();
    let error = format!(
        "{:#}",
        flow::runtime::run(&caller, &registry, &options)
            .err()
            .expect("expected runtime pinning failure")
    );
    assert!(
        error.contains("hash mismatch") && error.contains("source_sha256"),
        "{error}"
    );
}

#[test]
fn package_manifest_sha256_and_lock_sha256_verify_and_refuse_tampering() {
    // Validation rejects direct-source usage and malformed digests.
    let direct: ProgramModule = serde_json::from_value(serde_json::json!({
        "source": "src/library.program",
        "entry": "describe",
        "interface_version": 1,
        "package_manifest_sha256": "a".repeat(64)
    }))
    .unwrap();
    assert!(format!("{:#}", direct.validate().unwrap_err()).contains("requires package_manifest"));

    let malformed: ProgramModule = serde_json::from_value(serde_json::json!({
        "source": "src/library.program",
        "entry": "describe",
        "interface_version": 1,
        "package_manifest": "program.modules.json",
        "package_lock": "program.modules.lock.json",
        "package_manifest_sha256": "not-hex"
    }))
    .unwrap();
    assert!(format!("{:#}", malformed.validate().unwrap_err())
        .contains("package_manifest_sha256 must be a 64-character"));

    let temp = tempdir().unwrap();
    let root = temp.path().join("catalog");
    let pkg_dir = root.join("pkg");
    let source = "define a program named describe\n  accept payload as json\n  then encode payload as json\n";
    let (manifest_path, manifest_bytes) =
        write_package(&pkg_dir, source, "example.pinned", "1.0.0");
    let loaded = load_program_module_package(&manifest_path, &root, None).unwrap();
    let lock_path = pkg_dir.join("program.modules.lock.json");
    let lock_bytes = serde_json::to_vec_pretty(&loaded.lock_snapshot(&root).unwrap()).unwrap();
    fs::write(&lock_path, &lock_bytes).unwrap();

    let source_pin = digest(source.as_bytes());
    let manifest_pin = digest(&manifest_bytes);
    let lock_pin = digest(&lock_bytes);

    let applet_manifest = serde_json::json!({
        "name": "test.pkg",
        "binary": "@program-module",
        "accepts_stdin": false,
        "parameters": { "payload": { "type": "json", "required": true } },
        "arguments": [],
        "contract": {
            "version": 1,
            "backend": "program_module",
            "program": {
                "source": "pkg/src/library.program",
                "entry": "describe",
                "interface_version": 1,
                "source_sha256": source_pin,
                "package_manifest": "pkg/program.modules.json",
                "package_lock": "pkg/program.modules.lock.json",
                "package_manifest_sha256": manifest_pin,
                "package_lock_sha256": lock_pin
            },
            "lifecycle": { "kind": "oneshot" },
            "output": serde_json::to_value(record_output()).unwrap()
        }
    });
    fs::write(
        root.join("test.pkg.json"),
        serde_json::to_vec_pretty(&applet_manifest).unwrap(),
    )
    .unwrap();

    let registry = flow::manifest::Registry::load(&root).unwrap();
    let caller = flow::parser::parse(
        "run test.pkg with payload {\"name\":\"ok\"} as out\nthen encode out as json\n",
    )
    .unwrap();
    let options = flow::runtime::RunOptions {
        max_output_bytes: 1024 * 1024,
        ..flow::runtime::RunOptions::new(fs::canonicalize(temp.path()).unwrap())
    };

    // Exact manifest, lock, and source pins run cleanly.
    let result = flow::runtime::run(&caller, &registry, &options).unwrap();
    assert_eq!(result.output, br#"{"name":"ok"}"#);

    // Even a whitespace edit to program.modules.json is caught by package_manifest_sha256.
    let mut tampered_manifest = manifest_bytes.clone();
    tampered_manifest.push(b'\n');
    fs::write(&manifest_path, &tampered_manifest).unwrap();
    let error = format!(
        "{:#}",
        flow::runtime::run(&caller, &registry, &options)
            .err()
            .expect("expected runtime pinning failure")
    );
    assert!(
        error.contains("package_manifest_sha256") && error.contains("hash mismatch"),
        "{error}"
    );
    fs::write(&manifest_path, &manifest_bytes).unwrap();

    // Tampering with program.modules.lock.json is caught by package_lock_sha256.
    let mut tampered_lock = lock_bytes.clone();
    tampered_lock.push(b'\n');
    fs::write(&lock_path, &tampered_lock).unwrap();
    let error = format!(
        "{:#}",
        flow::runtime::run(&caller, &registry, &options)
            .err()
            .expect("expected runtime pinning failure")
    );
    assert!(
        error.contains("package_lock_sha256") && error.contains("hash mismatch"),
        "{error}"
    );
    fs::write(&lock_path, &lock_bytes).unwrap();

    // Restoring both files passes again.
    let result = flow::runtime::run(&caller, &registry, &options).unwrap();
    assert_eq!(result.output, br#"{"name":"ok"}"#);

    // Mismatched inline source_sha256 in package mode is also refused.
    let wrong_source_ref = ProgramModule {
        source: PathBuf::from("pkg/src/library.program"),
        entry: "describe".into(),
        interface_version: PROGRAM_MODULE_INTERFACE_VERSION,
        source_sha256: Some("0".repeat(64)),
        allow_unpinned: false,
        package_manifest: Some(PathBuf::from("pkg/program.modules.json")),
        package_lock: Some(PathBuf::from("pkg/program.modules.lock.json")),
        package_manifest_sha256: Some(manifest_pin),
        package_lock_sha256: Some(lock_pin),
    };
    let error = format!(
        "{:#}",
        load_program_module(&wrong_source_ref, &root.join("test.pkg.json"), &root).unwrap_err()
    );
    assert!(
        error.contains("source_sha256") && error.contains("hash mismatch"),
        "{error}"
    );
}

#[test]
fn overly_broad_module_roots_are_refused() {
    let err = load_program_module_package(Path::new("/nonexistent.json"), Path::new("/"), None)
        .unwrap_err()
        .to_string();
    assert!(err.contains("filesystem root"), "{err}");

    let temp_dir = std::env::temp_dir();
    let err = load_program_module_package(&temp_dir.join("nonexistent.json"), &temp_dir, None)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("temporary directory") || err.contains("top-level directory"),
        "{err}"
    );

    if let Some(home) = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
    {
        let err = load_program_module_package(&home.join("nonexistent.json"), &home, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("home directory"), "{err}");

        if let Some(parent) = home.parent() {
            let err = load_program_module_package(&parent.join("nonexistent.json"), parent, None)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("home parent directory") || err.contains("top-level directory"),
                "{err}"
            );
        }
    }
}
