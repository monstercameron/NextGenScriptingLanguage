//! End-to-end verification suite for GitHub issue #247
//! (Rubric: raise Composability to 8/10).
//!
//! Covers:
//! - Reusable `define a program named` definitions with typed `accept` inputs,
//!   caller argument validation, private binding/cwd isolation, and output +
//!   status propagation.
//! - Multi-file `run program file "callee.program"` composition via
//!   `flow::program_files::parse_file` + runtime execution with isolated private
//!   bindings, cwd restoration, location defaults, cycle/restriction checks, and
//!   capability-policy containment.
//! - `produce` output declarations (`text`, `integer`, `boolean`,
//!   `list of text`, `json`, `none`, `one of [...]`, `matching "..."`) via the
//!   parser, `flow::agent::help::describe`, and `program_backend` runtime output
//!   validation.
//! - Program modules (`flow::modules` export, lockfile verification, `schema_path`
//!   propagation, interface drift detection, and relock).
//! - Typed graph composition (`#[cfg(feature = "graph")]`), including wiring a
//!   finite `.program` module node between in-process applets and rejecting
//!   incompatible schemas and cycles.

use flow::agent::help::{describe, render_program_help, PROTOCOL};
use flow::ast::OutputType as AstOutputType;
use flow::capabilities::{CapabilityPolicy, CAPABILITY_POLICY_VERSION};
use flow::contracts::OutputType as ContractOutputType;
use flow::manifest::Registry;
use flow::modules::{
    check_module_interface_drift, export_program_module, load_program_module_package,
    relock_module_package, ModuleExportOptions, MODULE_INTERFACE_DRIFT_CODE,
};
use flow::parser;
use flow::program_files::{display_key, parse_file, program_directory, Access};
use flow::runtime::{run, RunOptions};
use serde_json::{json, Value as JsonValue};
use std::fs;
use std::path::Path;
use tempfile::TempDir;

fn run_source(
    source: &str,
    registry: &Registry,
    cwd: &Path,
) -> anyhow::Result<flow::runtime::RunResult> {
    let program = parser::parse(source)?;
    run(&program, registry, &RunOptions::new(cwd.to_path_buf()))
}

fn write_module_applet_fixture(
    root: &Path,
    applet_name: &str,
    program_file: &str,
    program_source: &str,
    contract_output: JsonValue,
) -> Registry {
    let applets = root.join("applets");
    fs::create_dir_all(&applets).unwrap();
    fs::write(applets.join(program_file), program_source).unwrap();
    let manifest_file = format!("{applet_name}.json");
    let manifest = json!({
        "name": applet_name,
        "binary": "@program-module",
        "accepts_stdin": false,
        "parameters": {},
        "arguments": [],
        "contract": {
            "version": 1,
            "backend": "program_module",
            "program": {
                "source": program_file,
                "entry": "entry",
                "interface_version": 1,
                "allow_unpinned": true
            },
            "lifecycle": { "kind": "oneshot" },
            "output": contract_output
        }
    });
    fs::write(
        applets.join(manifest_file),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
    Registry::load(&applets).unwrap()
}

#[test]
fn reusable_program_typed_accept_validates_caller_args_and_propagates_output() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("caller.txt"), "root-marker").unwrap();
    let nested = dir.path().join("sub");
    fs::create_dir_all(&nested).unwrap();
    fs::write(nested.join("inner.txt"), "nested-marker").unwrap();

    let registry = Registry::default();

    // Valid typed call with default value, nested helper call, private binding
    // isolation, cwd restoration, and explicit output propagation.
    let valid = r#"
define a program named format_record
  accept label as text
  accept count as integer
  accept active as boolean
  accept tag as text with default "default-tag"
  use folder "sub"
  read "inner.txt" as private_inner
  then encode {"label": label, "count": count, "active": active, "tag": tag, "inner": private_inner} as json

define a program named outer_wrapper
  accept name as text
  use value "must-not-leak" as outer_secret
  run program format_record with label name and count 3 and active true as formatted
  use value formatted

run program outer_wrapper with name "compose" as propagated
read "caller.txt" as caller_seen
then encode {"propagated": propagated, "caller_seen": caller_seen} as json
"#;
    let res = run_source(valid, &registry, dir.path()).unwrap();
    let outer_json: JsonValue = serde_json::from_slice(&res.output).unwrap();
    assert_eq!(outer_json["caller_seen"], "root-marker");
    let inner_json: JsonValue =
        serde_json::from_str(outer_json["propagated"].as_str().unwrap()).unwrap();
    assert_eq!(inner_json["label"], "compose");
    assert_eq!(inner_json["count"], 3);
    assert_eq!(inner_json["active"], true);
    assert_eq!(inner_json["tag"], "default-tag");
    assert_eq!(inner_json["inner"], "nested-marker");
    assert!(!res.binding_types.contains_key("private_inner"));
    assert!(!res.binding_types.contains_key("outer_secret"));
    assert_eq!(res.binding_types.get("propagated"), Some(&"string"));

    // Explicit `exit with status` inside a reusable program propagates status
    // to the caller's `and keep status as` binding without ending the caller.
    let status_prog = r#"
define a program named check_flag
  accept flag as boolean
  if flag is true
    use value "enabled"
    exit with status 0
  otherwise
    use value "disabled"
    exit with status 7

run program check_flag with flag false as text_out and keep status as code
then encode {"text": text_out, "code": code} as json
"#;
    let status_res = run_source(status_prog, &registry, dir.path()).unwrap();
    let status_json: JsonValue = serde_json::from_slice(&status_res.output).unwrap();
    assert_eq!(status_json, json!({"text": "disabled", "code": 7}));

    // Caller argument validation: wrong type, missing required input, unknown
    // input name, and recursion must all fail before effects.
    let wrong_type = r#"
define a program named need_int
  accept count as integer
  then encode count as json

run program need_int with count "not-an-integer"
"#;
    assert!(
        run_source(wrong_type, &registry, dir.path()).is_err(),
        "wrong argument type must be rejected"
    );

    let missing_required = r#"
define a program named need_label
  accept label as text
  use value label

run program need_label
"#;
    assert!(
        run_source(missing_required, &registry, dir.path()).is_err(),
        "missing required input must be rejected"
    );

    let unknown_input = r#"
define a program named take_one
  accept label as text
  use value label

run program take_one with label "ok" and extra "nope"
"#;
    assert!(
        run_source(unknown_input, &registry, dir.path()).is_err(),
        "unknown input parameter must be rejected"
    );

    let recursive = r#"
define a program named loop_self
  run program loop_self

run program loop_self
"#;
    assert!(
        parser::parse(recursive).is_err(),
        "recursive program call must be rejected"
    );
}

#[test]
fn run_program_file_executes_with_isolated_bindings_and_cwd_containment() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let sub = root.join("sub");
    let nested = sub.join("nested");
    fs::create_dir_all(&nested).unwrap();
    fs::write(root.join("caller.txt"), "caller-ok").unwrap();
    fs::write(nested.join("inside.txt"), "callee-ok").unwrap();

    let callee_path = sub.join("callee.program");
    fs::write(
        &callee_path,
        r#"
accept label as text
accept here as text from program directory
accept self_path as text from program path
use folder "sub/nested"
read "inside.txt" as callee_private
then encode {"label": label, "inside": callee_private, "dir": here, "path": self_path} as json
"#,
    )
    .unwrap();

    let main_path = root.join("main.program");
    fs::write(
        &main_path,
        r#"
run program file "sub/callee.program" with label "multi-file" as callee_out
read "caller.txt" as caller_text
then encode {"callee": callee_out, "caller": caller_text} as json
"#,
    )
    .unwrap();

    let registry = Registry::default();
    // Without `Access`, file calls must be refused because reads cannot be authorized.
    let no_access = parse_file(&main_path, None).unwrap_err();
    assert!(
        format!("{no_access:#}").contains("capability policy"),
        "{no_access:#}"
    );

    let access = Access {
        registry: &registry,
        cwd: root,
    };
    let program = parse_file(&main_path, Some(access)).unwrap();
    let canonical_sub = fs::canonicalize(&sub).unwrap();
    let canonical_callee = fs::canonicalize(&callee_path).unwrap();
    let main_dir = program_directory(&main_path).unwrap();
    let file_key = program
        .definitions
        .keys()
        .find(|key| key.starts_with("file:"))
        .expect("resolved file call key");
    assert_eq!(
        display_key(file_key, Some(&main_dir)),
        "file:sub/callee.program"
    );

    let result = run(&program, &registry, &RunOptions::new(root.to_path_buf())).unwrap();
    let outer: JsonValue = serde_json::from_slice(&result.output).unwrap();
    assert_eq!(outer["caller"], "caller-ok");
    let inner: JsonValue = serde_json::from_str(outer["callee"].as_str().unwrap()).unwrap();
    assert_eq!(inner["label"], "multi-file");
    assert_eq!(inner["inside"], "callee-ok");
    assert!(
        inner["dir"]
            .as_str()
            .unwrap()
            .ends_with(canonical_sub.file_name().unwrap().to_str().unwrap()),
        "expected callee program directory, got {}",
        inner["dir"]
    );
    assert!(
        inner["path"]
            .as_str()
            .unwrap()
            .ends_with(canonical_callee.file_name().unwrap().to_str().unwrap()),
        "expected callee program path, got {}",
        inner["path"]
    );
    assert!(
        !result.binding_types.contains_key("callee_private"),
        "private callee binding must not leak into caller"
    );

    // Cycle detection across program files.
    let a = root.join("a.program");
    let b = root.join("b.program");
    fs::write(&a, "run program file \"b.program\"\n").unwrap();
    fs::write(&b, "run program file \"a.program\"\n").unwrap();
    let cycle_err = parse_file(&a, Some(access)).unwrap_err();
    assert!(
        format!("{cycle_err:#}").contains("cycle"),
        "expected cycle error, got: {cycle_err:#}"
    );

    // Called files cannot declare triggers, local definitions, or ambient env/arg sources.
    let trigger_callee = root.join("bad_trigger.program");
    fs::write(&trigger_callee, "every 10 seconds\n  use value \"x\"\n").unwrap();
    let trigger_caller = root.join("call_trigger.program");
    fs::write(
        &trigger_caller,
        "run program file \"bad_trigger.program\"\n",
    )
    .unwrap();
    let trigger_err = parse_file(&trigger_caller, Some(access)).unwrap_err();
    assert!(
        format!("{trigger_err:#}").contains("trigger"),
        "{trigger_err:#}"
    );

    let define_callee = root.join("bad_define.program");
    fs::write(
        &define_callee,
        "define a program named helper\n  use value \"x\"\n",
    )
    .unwrap();
    let define_caller = root.join("call_define.program");
    fs::write(&define_caller, "run program file \"bad_define.program\"\n").unwrap();
    let define_err = parse_file(&define_caller, Some(access)).unwrap_err();
    assert!(
        format!("{define_err:#}").contains("cannot define programs"),
        "{define_err:#}"
    );

    let env_callee = root.join("bad_env.program");
    fs::write(
        &env_callee,
        "accept token as text from environment \"SECRET_TOKEN\"\nuse value token\n",
    )
    .unwrap();
    let env_caller = root.join("call_env.program");
    fs::write(&env_caller, "run program file \"bad_env.program\"\n").unwrap();
    let env_err = parse_file(&env_caller, Some(access)).unwrap_err();
    assert!(
        format!("{env_err:#}").contains("passed explicitly"),
        "{env_err:#}"
    );

    // Working-directory / capability-policy containment: authorize reads only in `allowed/`.
    let allowed = root.join("allowed");
    let outside = root.join("outside");
    fs::create_dir_all(&allowed).unwrap();
    fs::create_dir_all(&outside).unwrap();
    let allowed_callee = allowed.join("ok.program");
    let outside_callee = outside.join("secret.program");
    fs::write(&allowed_callee, "use value \"inside-allowed\"\n").unwrap();
    fs::write(&outside_callee, "use value \"TOP_SECRET_LEAK_GUARD\"\n").unwrap();

    let confined_ok = allowed.join("main_ok.program");
    fs::write(&confined_ok, "run program file \"ok.program\"\n").unwrap();
    let confined_escape = allowed.join("main_escape.program");
    fs::write(
        &confined_escape,
        "run program file \"../outside/secret.program\"\n",
    )
    .unwrap();

    let canonical_allowed = fs::canonicalize(&allowed).unwrap();
    let policy_json = json!({
        "version": CAPABILITY_POLICY_VERSION,
        "host": {
            "capabilities": ["filesystem.read"],
            "filesystem": {
                "read": [canonical_allowed]
            }
        },
        "applets": {}
    })
    .to_string();
    let policy = CapabilityPolicy::from_json(&policy_json).unwrap();
    let confined_registry = Registry::default();
    confined_registry.set_host_state(Some(policy));
    let confined_access = Access {
        registry: &confined_registry,
        cwd: &allowed,
    };

    let ok_program = parse_file(&confined_ok, Some(confined_access)).unwrap();
    let ok_res = run(
        &ok_program,
        &confined_registry,
        &RunOptions::new(allowed.clone()),
    )
    .unwrap();
    assert_eq!(ok_res.output, b"inside-allowed");

    let escape_err = parse_file(&confined_escape, Some(confined_access)).unwrap_err();
    let escape_msg = format!("{escape_err:#}");
    assert!(
        escape_msg.contains("capability policy"),
        "expected capability policy refusal, got: {escape_msg}"
    );
    assert!(
        !escape_msg.contains("TOP_SECRET_LEAK_GUARD"),
        "error message must never quote callee file contents"
    );
}

#[test]
fn produce_declarations_parse_and_surface_in_help_describe() {
    let cases = [
        (
            "produce text\nuse value \"hi\"\n",
            AstOutputType::Text,
            "text",
        ),
        (
            "produce integer\nuse value \"42\"\n",
            AstOutputType::Integer,
            "integer",
        ),
        (
            "produce boolean\nuse value \"true\"\n",
            AstOutputType::Boolean,
            "boolean",
        ),
        (
            "produce list of text\nthen encode [\"a\", \"b\"] as json\n",
            AstOutputType::TextList,
            "list of text",
        ),
        (
            "produce json\nthen encode {\"k\": 1} as json\n",
            AstOutputType::Json,
            "json",
        ),
        (
            "produce none\nuse value \"\"\n",
            AstOutputType::None,
            "none",
        ),
    ];

    for (source, expected_kind, expected_label) in cases {
        let program = parser::parse(source).unwrap();
        let output = program.output.as_ref().expect("parsed produce declaration");
        assert_eq!(output.kind, expected_kind);
        assert_eq!(output.kind.label(), expected_label);
        assert_eq!(output.line, 1);

        let help = describe(&program, "sample.program");
        assert_eq!(help["protocol"], PROTOCOL);
        assert_eq!(help["output"]["type"], expected_label);
        assert_eq!(help["output"]["line"], 1);
        assert!(help["output"].get("choices").is_none());
        assert!(help["output"].get("schema").is_none());
    }

    // `produce text one of [...] described as "..."`
    let choices_src = "produce text one of [\"ok\", \"degraded\"] described as \"Health status\"\nuse value \"ok\"\n";
    let choices_prog = parser::parse(choices_src).unwrap();
    let choices_out = choices_prog.output.as_ref().unwrap();
    assert_eq!(
        choices_out.choices.as_deref(),
        Some(&["ok".to_owned(), "degraded".to_owned()][..])
    );
    assert_eq!(choices_out.description.as_deref(), Some("Health status"));
    let choices_help = describe(&choices_prog, "health.program");
    assert_eq!(choices_help["output"]["choices"], json!(["ok", "degraded"]));
    assert_eq!(choices_help["output"]["description"], "Health status");
    let rendered_choices = render_program_help(&choices_prog, "health.program");
    assert!(
        rendered_choices.contains("Output: text  one of [\"ok\", \"degraded\"]"),
        "{rendered_choices}"
    );

    // `produce json matching "..." described as "..."`
    let schema_src = "produce json matching \"schemas/report.json\" described as \"Structured report\"\nthen encode {\"ok\": true} as json\n";
    let schema_prog = parser::parse(schema_src).unwrap();
    let schema_out = schema_prog.output.as_ref().unwrap();
    assert_eq!(
        schema_out.schema_path.as_deref(),
        Some("schemas/report.json")
    );
    let schema_help = describe(&schema_prog, "report.program");
    assert_eq!(schema_help["output"]["schema"], "schemas/report.json");
    assert_eq!(schema_help["output"]["description"], "Structured report");
    let rendered_schema = render_program_help(&schema_prog, "report.program");
    assert!(
        rendered_schema.contains("Output: json  matching \"schemas/report.json\""),
        "{rendered_schema}"
    );

    // Invalid `produce` forms fail closed at parse time.
    for invalid in [
        "produce text\nproduce integer\nuse value \"1\"\n",
        "use value \"1\"\nproduce text\n",
        "produce integer one of [\"1\"]\nuse value \"1\"\n",
        "produce text matching \"schemas/a.json\"\nuse value \"a\"\n",
        "produce text one of []\nuse value \"a\"\n",
        "produce list of integer\nthen encode [1] as json\n",
    ] {
        assert!(
            parser::parse(invalid).is_err(),
            "expected parse error for: {invalid:?}"
        );
    }
}

#[test]
fn program_backend_validates_declared_produce_outputs_at_runtime() {
    let cases = [
        (
            "int_ok",
            "produce integer\ndefine a program named entry\n  use value \"42\"\n",
            json!({"type": "integer", "encoding": "json"}),
            Ok(b"42".as_slice()),
        ),
        (
            "int_bad",
            "produce integer\ndefine a program named entry\n  use value \"not-a-number\"\n",
            json!({"type": "integer", "encoding": "json"}),
            Err("output_type_mismatch: program declares produce integer but its final value is text"),
        ),
        (
            "bool_ok",
            "produce boolean\ndefine a program named entry\n  use value \"true\"\n",
            json!({"type": "boolean", "encoding": "json"}),
            Ok(b"true".as_slice()),
        ),
        (
            "bool_bad",
            "produce boolean\ndefine a program named entry\n  use value \"yes\"\n",
            json!({"type": "boolean", "encoding": "json"}),
            Err("output_type_mismatch: program declares produce boolean but its final value is text"),
        ),
        (
            "text_list_ok",
            "produce list of text\ndefine a program named entry\n  then encode [\"ok\", \"degraded\"] as json\n",
            json!({"type": "list", "encoding": "json", "items": {"type": "text"}}),
            Ok(b"[\"ok\",\"degraded\"]".as_slice()),
        ),
        (
            "text_list_bad",
            "produce list of text\ndefine a program named entry\n  then encode {\"a\": 1} as json\n",
            json!({"type": "list", "encoding": "json", "items": {"type": "text"}}),
            Err("output_type_mismatch: program declares produce list of text but its final value is json"),
        ),
        (
            "json_ok",
            "produce json\ndefine a program named entry\n  then encode {\"ok\": true} as json\n",
            json!({"type": "json", "encoding": "json"}),
            Ok(b"{\"ok\":true}".as_slice()),
        ),
        (
            "json_bad",
            "produce json\ndefine a program named entry\n  use value \"not-json\"\n",
            json!({"type": "json", "encoding": "json"}),
            Err("output_type_mismatch: program declares produce json but its final value is text"),
        ),
        (
            "none_ok",
            "produce none\ndefine a program named entry\n  use value \"\"\n",
            json!({"type": "bytes", "encoding": "raw"}),
            Ok(b"".as_slice()),
        ),
        (
            "none_bad",
            "produce none\ndefine a program named entry\n  use value \"42\"\n",
            json!({"type": "bytes", "encoding": "raw"}),
            Err("output_type_mismatch: program declares produce none but its final value is integer"),
        ),
        (
            "choice_ok",
            "produce text one of [\"ok\", \"degraded\"]\ndefine a program named entry\n  use value \"ok\"\n",
            json!({"type": "text", "encoding": "raw"}),
            Ok(b"ok".as_slice()),
        ),
        (
            "choice_bad",
            "produce text one of [\"ok\", \"degraded\"]\ndefine a program named entry\n  use value \"failed\"\n",
            json!({"type": "text", "encoding": "raw"}),
            Err("output_choice_mismatch: program declares produce text one of \"ok\", \"degraded\" but its final value is \"failed\""),
        ),
    ];

    for (name, module_source, contract_output, expected) in cases {
        let dir = TempDir::new().unwrap();
        let applet_name = format!("test.{name}");
        let registry = write_module_applet_fixture(
            dir.path(),
            &applet_name,
            "mod.program",
            module_source,
            contract_output,
        );
        let caller = format!("run {applet_name}\n");
        let outcome = run_source(&caller, &registry, dir.path());
        match expected {
            Ok(bytes) => {
                let res = outcome.unwrap_or_else(|err| panic!("case {name} failed: {err:#}"));
                assert_eq!(res.output, bytes, "case {name}");
            }
            Err(needle) => {
                let err = outcome
                    .err()
                    .unwrap_or_else(|| panic!("case {name} should fail"));
                let msg = format!("{err:#}");
                assert!(
                    msg.contains(needle),
                    "case {name}: expected {needle:?} in {msg:?}"
                );
            }
        }
    }
}

#[test]
fn program_module_export_lock_schema_propagation_and_drift_detection() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let schemas_dir = root.join("schemas");
    fs::create_dir_all(&schemas_dir).unwrap();
    let schema_file = schemas_dir.join("payload.json");
    let schema_json = json!({
        "type": "record",
        "fields": {
            "name": { "type": "text" }
        },
        "required": ["name"]
    });
    fs::write(
        &schema_file,
        serde_json::to_vec_pretty(&schema_json).unwrap(),
    )
    .unwrap();

    let module_path = root.join("mod.program");
    let original_source = r#"produce json
define a program named greet
  accept payload as json matching "schemas/payload.json"
  then encode payload as json
"#;
    fs::write(&module_path, original_source).unwrap();

    let empty_registry = Registry::from_sources(&[] as &[&str]).unwrap();
    let options = ModuleExportOptions {
        root_dir: Some(root.to_path_buf()),
        package_name: Some("example.greet".into()),
        version: "1.0.0".into(),
        entry: Some("greet".into()),
        export_name: None,
        applet_name: Some("example.greet".into()),
        output_override: None,
        manifest_path: None,
        lock_path: None,
        applet_manifest_path: None,
    };
    let artifacts = export_program_module(&module_path, &options, &empty_registry).unwrap();
    assert!(artifacts.manifest_path.is_file());
    assert!(artifacts.lock_path.is_file());
    assert!(artifacts.applet_manifest_path.is_file());

    // Lockfile verification and schema_path propagation.
    let loaded =
        load_program_module_package(&artifacts.manifest_path, root, Some(&artifacts.lock_path))
            .unwrap();
    let export = &loaded.manifest.exports["greet"];
    assert_eq!(export.inputs.len(), 1);
    assert_eq!(
        export.inputs[0].schema_path.as_deref(),
        Some("schemas/payload.json")
    );
    let input_schemas = loaded.input_schemas("greet").unwrap();
    assert_eq!(input_schemas["payload"].kind, ContractOutputType::Record);
    assert_eq!(input_schemas["payload"].required, vec!["name".to_owned()]);

    let applet_manifest: JsonValue =
        serde_json::from_slice(&fs::read(&artifacts.applet_manifest_path).unwrap()).unwrap();
    assert_eq!(
        applet_manifest["parameters"]["payload"]["schema"]["required"],
        json!(["name"])
    );
    assert_eq!(
        applet_manifest["parameters"]["payload"]["schema"]["fields"]["name"]["type"],
        "string"
    );

    // Execute the exported, locked module applet end-to-end.
    let exported_registry = Registry::load(&artifacts.applet_manifest_path).unwrap();
    let call_src =
        "run example.greet with payload {\"name\": \"Ada\"} as reply\nthen encode reply as json\n";
    let res = run_source(call_src, &exported_registry, root).unwrap();
    let reply: JsonValue = serde_json::from_slice(&res.output).unwrap();
    assert_eq!(reply, json!({"name": "Ada"}));

    // Fresh export has zero drift.
    assert!(check_module_interface_drift(root).unwrap().is_empty());

    // Interface drift: change `produce` type and input type/`schema_path`.
    let drifted_source = r#"produce integer
define a program named greet
  accept payload as integer
  then encode payload as json
"#;
    fs::write(&module_path, drifted_source).unwrap();
    let drifts = check_module_interface_drift(root).unwrap();
    assert!(!drifts.is_empty());
    assert!(drifts
        .iter()
        .all(|drift| drift.code == MODULE_INTERFACE_DRIFT_CODE));
    let fields: Vec<&str> = drifts.iter().map(|drift| drift.field.as_str()).collect();
    assert!(fields.contains(&"source_sha256"), "{fields:?}");
    assert!(fields.contains(&"lock.source_sha256"), "{fields:?}");
    assert!(fields.contains(&"output.type"), "{fields:?}");
    assert!(fields.contains(&"inputs.payload.type"), "{fields:?}");
    assert!(fields.contains(&"inputs.payload.schema_path"), "{fields:?}");

    // Lockfile verification refuses tampered source bytes.
    assert!(load_program_module_package(
        &artifacts.manifest_path,
        root,
        Some(&artifacts.lock_path)
    )
    .is_err());

    // Restore source and mutate the copied package schema to verify schema drift.
    fs::write(&module_path, original_source).unwrap();
    let copied_schema = root.join("package/schemas/payload.json");
    let modified_schema = json!({
        "type": "record",
        "fields": {
            "name": { "type": "text" },
            "role": { "type": "text" }
        },
        "required": ["name"]
    });
    fs::write(
        &copied_schema,
        serde_json::to_vec_pretty(&modified_schema).unwrap(),
    )
    .unwrap();
    let schema_drifts = check_module_interface_drift(root).unwrap();
    assert!(
        schema_drifts
            .iter()
            .any(|drift| drift.field == "inputs.payload.schema_path"),
        "{schema_drifts:?}"
    );

    // Restore copied schema, make a comment-only edit, then verify relock clears drift
    // while the previously pinned applet manifest stays fail-closed.
    fs::write(
        &copied_schema,
        serde_json::to_vec_pretty(&schema_json).unwrap(),
    )
    .unwrap();
    fs::write(&module_path, format!("{original_source}# comment edit\n")).unwrap();
    assert!(!check_module_interface_drift(root).unwrap().is_empty());
    let report = relock_module_package(root).unwrap();
    assert!(report.manifest_updated);
    assert!(report.lock_updated);
    assert!(check_module_interface_drift(root).unwrap().is_empty());
    assert!(load_program_module_package(
        &artifacts.manifest_path,
        root,
        Some(&artifacts.lock_path)
    )
    .is_ok());
    assert!(
        run_source(call_src, &exported_registry, root).is_err(),
        "applet manifest with pinned manifest/lock hashes must reject relocked package until re-exported"
    );
}

#[cfg(feature = "graph")]
#[test]
fn graph_composition_wires_typed_ports_and_rejects_mismatches() {
    use flow::ast::Value;
    use flow::graph::{self, PortRef, PortValue};
    use std::collections::BTreeMap;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    let dir = TempDir::new().unwrap();
    let applets = dir.path().join("applets");
    fs::create_dir_all(&applets).unwrap();
    fs::write(
        applets.join("core.text_upper.json"),
        include_str!("../manifests/core.text_upper.json"),
    )
    .unwrap();
    fs::write(
        applets.join("core.text_lower.json"),
        include_str!("../manifests/core.text_lower.json"),
    )
    .unwrap();
    fs::write(
        applets.join("core.text_join.json"),
        include_str!("../manifests/core.text_join.json"),
    )
    .unwrap();

    // Finite `.program` module node with typed single input/output ports.
    fs::write(
        applets.join("wrap.program"),
        "produce text\ndefine a program named wrap\n  accept text as text\n  then encode text as json\n",
    )
    .unwrap();
    let wrap_manifest = json!({
        "name": "test.wrap_module",
        "binary": "@program-module",
        "accepts_stdin": false,
        "parameters": {
            "text": { "type": "string", "required": true }
        },
        "arguments": [],
        "contract": {
            "version": 1,
            "backend": "program_module",
            "program": {
                "source": "wrap.program",
                "entry": "wrap",
                "interface_version": 1,
                "allow_unpinned": true
            },
            "lifecycle": { "kind": "oneshot" },
            "output": { "type": "text", "encoding": "json" },
            "ports": {
                "inputs": {
                    "text": {
                        "schema": { "type": "text" },
                        "delivery": "single"
                    }
                },
                "outputs": {
                    "value": {
                        "schema": { "type": "text" },
                        "delivery": "single"
                    }
                }
            }
        }
    });
    fs::write(
        applets.join("wrap_module.json"),
        serde_json::to_vec_pretty(&wrap_manifest).unwrap(),
    )
    .unwrap();

    let registry = Registry::load(&applets).unwrap();
    let plan = graph::parse(
        r#"graph compose_with_module
  run text.upper with text "Hello Graph" as upper
  run test.wrap_module as wrapped
  run text.lower as lower
  bind upper.value to wrapped.text with capacity 1 lossless
  bind wrapped.value to lower.text with capacity 1 lossless
end graph
"#,
        &registry,
    )
    .unwrap();
    plan.validate_with_registry(&registry).unwrap();

    let run_result = graph::run(
        plan,
        &registry,
        &RunOptions::new(dir.path().to_path_buf()),
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    let lower_output = run_result
        .outputs
        .iter()
        .find(|event| event.port == PortRef::new("lower", "value"))
        .expect("expected lower.value terminal output");
    assert_eq!(
        lower_output.payload,
        PortValue::Value(Value::String("hello graph".into()))
    );

    // Schema mismatch: `text` output cannot feed `list of text` input.
    let mismatch = graph::parse(
        r#"graph bad_schema
  run text.upper with text "hi" as upper
  run text.join as joined
  bind upper.value to joined.parts with capacity 1 lossless
end graph
"#,
        &registry,
    )
    .unwrap_err();
    assert!(
        format!("{mismatch:#}").contains("port_schema_mismatch"),
        "{mismatch:#}"
    );

    // Feedback cycles without an explicit seed are rejected during preflight.
    let cycle = graph::parse(
        r#"graph bad_cycle
  run text.upper as a
  run text.lower as b
  bind a.value to b.text with capacity 1 lossless
  bind b.value to a.text with capacity 1 lossless
end graph
"#,
        &registry,
    )
    .unwrap_err();
    assert!(
        format!("{cycle:#}").contains("graph_cycle_requires_seed"),
        "{cycle:#}"
    );

    // Verify graph plan carries no unresolved inputs when run with top-level inputs.
    let parameterized = graph::parse(
        r#"accept message as text
graph param_graph
  run text.upper with text message as upper
end graph
"#,
        &registry,
    )
    .unwrap();
    let resolved = parameterized
        .with_input_values(
            &BTreeMap::from([("message".to_owned(), Value::String("typed".into()))]),
            true,
        )
        .unwrap();
    let mut param_options = RunOptions::new(dir.path().to_path_buf());
    param_options
        .inputs
        .insert("message".to_owned(), Value::String("typed".into()));
    let param_res = graph::run(
        resolved,
        &registry,
        &param_options,
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    let upper_out = param_res
        .outputs
        .iter()
        .find(|event| event.port == PortRef::new("upper", "value"))
        .expect("expected upper.value output");
    assert_eq!(
        upper_out.payload,
        PortValue::Value(Value::String("TYPED".into()))
    );
}
