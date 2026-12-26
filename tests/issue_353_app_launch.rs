//! #353: Comprehensive tests for `app.launch`, `app.stop`, and `app.list`
//! applets and manifests: deterministic `dry_run` planning, allow-listed unit
//! property validation, unit name derivation/sanitization, `uwsm` backend argv
//! construction, `raw` listing fixture parsing, hostile input rejection, and
//! full manifest contract/example validation.

use flow::applets::execute_in_cwd;
use flow::ast::{Connection, StepKind, Value as AstValue};
use flow::contracts::{effect_category, AppletBackend};
use flow::manifest::Registry;
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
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

#[test]
fn app_launch_dry_run_builds_deterministic_systemd_run_argv() {
    let dir = tempdir().unwrap();
    let result = call(
        "app.launch",
        json!({
            "argv": ["spotify", "--no-zygote", "--"],
            "unit_name": "app-spotify-1",
            "description": "Spotify",
            "slice": "app.slice",
            "collect": true,
            "scope": true,
            "output": "journal",
            "backend": "auto",
            "working_directory": "/home/user",
            "environment": {
                "MOZ_ENABLE_WAYLAND": "1",
                "DISPLAY": ":0"
            },
            "properties": {
                "MemoryMax": "4G",
                "CPUWeight": "100"
            },
            "dry_run": true
        }),
        dir.path(),
    )
    .unwrap();

    assert_eq!(result["outcome"], "planned");
    assert_eq!(result["unit"], "app-spotify-1.scope");
    assert_eq!(result["slice"], "app.slice");
    assert_eq!(result["backend"], "systemd-run");
    assert_eq!(result["scope"], true);
    assert_eq!(result["collect"], true);
    assert_eq!(result["output"], "journal");
    assert_eq!(result["privileged"], false);
    assert_eq!(result["dry_run"], true);
    assert_eq!(result["started"], false);
    assert_eq!(result["pid"], Value::Null);
    assert_eq!(
        result["argv"],
        json!([
            "systemd-run",
            "--user",
            "--scope",
            "--quiet",
            "--collect",
            "--unit=app-spotify-1.scope",
            "--slice=app.slice",
            "--description=Spotify",
            "--working-directory=/home/user",
            "--property=StandardOutput=journal",
            "--property=StandardError=journal",
            "--property=CPUWeight=100",
            "--property=MemoryMax=4G",
            "--setenv=DISPLAY=:0",
            "--setenv=MOZ_ENABLE_WAYLAND=1",
            "--",
            "spotify",
            "--no-zygote",
            "--"
        ])
    );
}

#[test]
fn app_launch_dry_run_supports_uwsm_backend_and_derives_unit_name() {
    let dir = tempdir().unwrap();
    let result = call(
        "app.launch",
        json!({
            "argv": ["/usr/bin/Brave Browser", "--new-window"],
            "scope": false,
            "backend": "uwsm",
            "dry_run": true
        }),
        dir.path(),
    )
    .unwrap();

    assert_eq!(result["outcome"], "planned");
    assert_eq!(result["unit"], "app-brave-browser.scope");
    assert_eq!(result["backend"], "uwsm");
    assert_eq!(result["scope"], false);
    assert_eq!(result["collect"], true);
    assert_eq!(result["output"], "null");
    assert_eq!(result["privileged"], false);
    assert_eq!(
        result["argv"],
        json!([
            "systemd-run",
            "--user",
            "--quiet",
            "--collect",
            "--unit=app-brave-browser.scope",
            "--slice=app.slice",
            "--property=StandardOutput=null",
            "--property=StandardError=null",
            "--",
            "uwsm-app",
            "--",
            "/usr/bin/Brave Browser",
            "--new-window"
        ])
    );
}

#[test]
fn app_launch_property_override_replaces_default_output_flags() {
    let dir = tempdir().unwrap();
    let result = call(
        "app.launch",
        json!({
            "argv": ["foot"],
            "output": "null",
            "properties": {
                "StandardOutput": "journal",
                "StandardError": "inherit"
            },
            "dry_run": true
        }),
        dir.path(),
    )
    .unwrap();

    let argv = result["argv"].as_array().unwrap();
    let stdout_flags: Vec<_> = argv
        .iter()
        .filter(|item| {
            item.as_str()
                .is_some_and(|s| s.starts_with("--property=StandardOutput="))
        })
        .collect();
    let stderr_flags: Vec<_> = argv
        .iter()
        .filter(|item| {
            item.as_str()
                .is_some_and(|s| s.starts_with("--property=StandardError="))
        })
        .collect();
    assert_eq!(
        stdout_flags,
        vec![&json!("--property=StandardOutput=journal")]
    );
    assert_eq!(
        stderr_flags,
        vec![&json!("--property=StandardError=inherit")]
    );
}

#[test]
fn app_launch_rejects_disallowed_properties_and_hostile_inputs() {
    let dir = tempdir().unwrap();

    for bad_prop in [
        "User",
        "Group",
        "ExecStart",
        "RootDirectory",
        "AmbientCapabilities",
        "DynamicUser",
        "NotARealProperty",
    ] {
        let mut props = Map::new();
        props.insert(bad_prop.to_owned(), Value::String("evil".to_owned()));
        let err = call(
            "app.launch",
            json!({
                "argv": ["true"],
                "properties": props,
                "dry_run": true
            }),
            dir.path(),
        )
        .unwrap_err();
        assert_eq!(
            err.code, "invalid_request",
            "property {bad_prop} must be rejected, got {err:?}"
        );
    }

    let cases = [
        json!({"argv": [], "dry_run": true}),
        json!({"argv": [""], "dry_run": true}),
        json!({"argv": ["bad\0arg"], "dry_run": true}),
        json!({"argv": ["true"], "unit_name": "../escape", "dry_run": true}),
        json!({"argv": ["true"], "unit_name": "app.service", "dry_run": true}),
        json!({"argv": ["true"], "unit_name": "app.scope.scope", "dry_run": true}),
        json!({"argv": ["true"], "slice": "app.scope", "dry_run": true}),
        json!({"argv": ["true"], "slice": "-bad.slice", "dry_run": true}),
        json!({"argv": ["true"], "output": "file", "dry_run": true}),
        json!({"argv": ["true"], "backend": "exec", "dry_run": true}),
        json!({"argv": ["true"], "working_directory": "relative/dir", "dry_run": true}),
        json!({"argv": ["true"], "environment": {"BAD-KEY": "1"}, "dry_run": true}),
        json!({"argv": ["true"], "environment": {"OK": "a\nb"}, "dry_run": true}),
        json!({"argv": ["true"], "description": "line1\nline2", "dry_run": true}),
        json!({"argv": ["true"], "properties": {"StandardOutput": "file:/tmp/out"}, "dry_run": true}),
        json!({"argv": ["true"], "properties": {"MemoryMax": "1G\nUser=root"}, "dry_run": true}),
    ];
    for case in cases {
        let err = call("app.launch", case.clone(), dir.path()).unwrap_err();
        assert_eq!(
            err.code, "invalid_request",
            "case {case} must fail with invalid_request, got {err:?}"
        );
    }
}

#[test]
fn app_stop_and_app_list_dry_run_and_raw_fixture_parsing() {
    let dir = tempdir().unwrap();

    let stop = call(
        "app.stop",
        json!({"unit": "app-spotify-1.scope", "dry_run": true}),
        dir.path(),
    )
    .unwrap();
    assert_eq!(stop["outcome"], "planned");
    assert_eq!(stop["unit"], "app-spotify-1.scope");
    assert_eq!(stop["scope"], "user");
    assert_eq!(stop["privileged"], false);
    assert_eq!(stop["dry_run"], true);
    assert_eq!(stop["stopped"], false);
    assert_eq!(
        stop["argv"],
        json!(["systemctl", "--user", "stop", "--", "app-spotify-1.scope"])
    );

    assert_eq!(
        call(
            "app.stop",
            json!({"unit": "--help", "dry_run": true}),
            dir.path()
        )
        .unwrap_err()
        .code,
        "invalid_request"
    );

    let list_plan = call("app.list", json!({"dry_run": true}), dir.path()).unwrap();
    assert_eq!(list_plan["outcome"], "planned");
    assert_eq!(list_plan["pattern"], "app-*.scope");
    assert_eq!(list_plan["count"], 0);
    assert_eq!(list_plan["units"], json!([]));
    assert_eq!(
        list_plan["argv"],
        json!([
            "systemctl",
            "--user",
            "list-units",
            "--type=scope",
            "--all",
            "--plain",
            "--no-legend",
            "--no-pager",
            "--",
            "app-*.scope"
        ])
    );

    let raw = "\
UNIT LOAD ACTIVE SUB DESCRIPTION
● app-spotify-1.scope loaded active running Spotify
app-browser-2.scope loaded inactive dead Browser Window
2 loaded units listed.
";
    let list_raw = call(
        "app.list",
        json!({"pattern": "app-*.scope", "raw": raw, "dry_run": true}),
        dir.path(),
    )
    .unwrap();
    assert_eq!(list_raw["outcome"], "ok");
    assert_eq!(list_raw["count"], 2);
    assert_eq!(
        list_raw["units"],
        json!([
            {
                "unit": "app-spotify-1.scope",
                "load": "loaded",
                "active": "active",
                "sub": "running",
                "description": "Spotify"
            },
            {
                "unit": "app-browser-2.scope",
                "load": "loaded",
                "active": "inactive",
                "sub": "dead",
                "description": "Browser Window"
            }
        ])
    );

    assert_eq!(
        call(
            "app.list",
            json!({"pattern": "--user", "dry_run": true}),
            dir.path()
        )
        .unwrap_err()
        .code,
        "invalid_request"
    );
}

#[test]
fn app_launch_stop_list_manifests_validate_and_examples_execute() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");
    let files = [
        "core.app_launch.json",
        "core.app_stop.json",
        "core.app_list.json",
    ];
    let sources: Vec<String> = files
        .iter()
        .map(|file| fs::read_to_string(manifest_dir.join(file)).unwrap())
        .collect();
    let registry = Registry::from_sources(&sources).expect("app manifests must validate");
    assert_eq!(registry.manifests().unwrap().len(), 3);

    // Check phrase uniqueness across all manifests in manifests/*.json.
    let mut seen_keys = BTreeSet::new();
    for entry in fs::read_dir(&manifest_dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let doc: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let name = doc["name"].as_str().unwrap();
        assert!(
            seen_keys.insert(name.to_owned()),
            "duplicate manifest name {name:?}"
        );
        if let Some(phrases) = doc["phrases"].as_array() {
            for phrase in phrases {
                let text = phrase.as_str().unwrap();
                assert!(!text.trim().is_empty(), "{}: empty phrase", path.display());
                assert!(
                    seen_keys.insert(text.to_owned()),
                    "duplicate manifest phrase {text:?} in {}",
                    path.display()
                );
            }
        }
    }

    for file in files {
        let raw_doc: Value =
            serde_json::from_str(&fs::read_to_string(manifest_dir.join(file)).unwrap()).unwrap();
        let output = raw_doc["contract"]["output"].clone();
        let mut output_sans_encoding = output.clone();
        output_sans_encoding
            .as_object_mut()
            .unwrap()
            .remove("encoding");
        assert_eq!(
            output_sans_encoding, raw_doc["contract"]["ports"]["outputs"]["value"]["schema"],
            "{file}: contract.output (sans encoding) must match ports.outputs.value.schema"
        );
        for (param_name, spec) in raw_doc["parameters"].as_object().unwrap() {
            assert_ne!(
                spec["type"].as_str(),
                Some("text"),
                "{file}: parameter {param_name} must use \"string\", not \"text\""
            );
            assert!(
                spec["description"]
                    .as_str()
                    .is_some_and(|d| !d.trim().is_empty()),
                "{file}: parameter {param_name} must have a non-empty description"
            );
        }
    }

    for manifest in registry.manifests().unwrap() {
        assert_eq!(manifest.execution_backend(), AppletBackend::InProcess);
        let contract = manifest.execution_contract().unwrap();
        for effect in &contract.effects {
            assert_ne!(
                effect_category(effect),
                "undeclared",
                "{}: effect {effect:?} must be placed in EXPLICIT_EFFECTS",
                manifest.name
            );
            assert!(
                contract.capabilities.contains(effect),
                "{}: effect {effect:?} must be in capabilities",
                manifest.name
            );
        }
        assert!(!manifest.phrases.is_empty(), "{}", manifest.name);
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
