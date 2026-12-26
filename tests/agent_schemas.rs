//! Conformance: the published JSON Schemas in `docs/schemas/` accept the output
//! the real `execute` binary prints, and reject damaged documents. The checker
//! implements only the keywords these schemas use: type, const, enum, required,
//! properties, additionalProperties (false), items, minimum, maximum, oneOf.

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

#[path = "common/staged_helpers.rs"]
mod staged_helpers;

/// The cargo-built model helper, staged as a private single-link copy: the
/// trusted-executable gate refuses the hardlinked `target/` original.
fn helper() -> &'static std::path::Path {
    staged_helpers::execute_model()
}

fn project() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn load_schema(relative: &str) -> Value {
    let text = std::fs::read_to_string(project().join(relative))
        .unwrap_or_else(|error| panic!("reading {relative}: {error}"));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("parsing {relative}: {error}"))
}

fn matches_type(instance: &Value, kind: &str) -> bool {
    match kind {
        "object" => instance.is_object(),
        "array" => instance.is_array(),
        "string" => instance.is_string(),
        "integer" => instance.is_i64() || instance.is_u64(),
        "number" => instance.is_number(),
        "boolean" => instance.is_boolean(),
        "null" => instance.is_null(),
        _ => false,
    }
}

fn matches_pattern(pattern: &str, text: &str) -> bool {
    match pattern {
        "^[0-9a-f]{64}$" => {
            text.len() == 64
                && text
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        }
        r"^[a-z][a-z0-9_]*(\.[a-z0-9_]+)+$" => {
            let mut parts = text.split('.');
            let Some(first) = parts.next() else {
                return false;
            };
            let is_ident_byte = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_';
            let mut first_bytes = first.bytes();
            if !first_bytes.next().is_some_and(|b| b.is_ascii_lowercase())
                || !first_bytes.all(is_ident_byte)
            {
                return false;
            }
            let mut saw_dot_segment = false;
            for part in parts {
                saw_dot_segment = true;
                if part.is_empty() || !part.bytes().all(is_ident_byte) {
                    return false;
                }
            }
            saw_dot_segment
        }
        other => panic!("unsupported schema pattern: {other}"),
    }
}

/// Collect every violation, so a failure names all of them at once.
fn violations(schema: &Value, instance: &Value, path: &str, errors: &mut Vec<String>) {
    violations_inner(schema, schema, instance, path, errors);
}

fn violations_inner(
    root: &Value,
    schema: &Value,
    instance: &Value,
    path: &str,
    errors: &mut Vec<String>,
) {
    if let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
        let target = root
            .pointer(reference.strip_prefix('#').expect("local schema reference"))
            .expect("valid schema reference");
        violations_inner(root, target, instance, path, errors);
    }
    if let Some(branches) = schema.get("allOf").and_then(Value::as_array) {
        for branch in branches {
            violations_inner(root, branch, instance, path, errors);
        }
    }
    if let Some(condition) = schema.get("if") {
        let mut conditional_errors = Vec::new();
        violations_inner(root, condition, instance, path, &mut conditional_errors);
        if conditional_errors.is_empty() {
            if let Some(then) = schema.get("then") {
                violations_inner(root, then, instance, path, errors);
            }
        } else if let Some(otherwise) = schema.get("else") {
            violations_inner(root, otherwise, instance, path, errors);
        }
    }
    if let Some(branches) = schema.get("anyOf").and_then(Value::as_array) {
        if !branches.iter().any(|branch| {
            let mut e = Vec::new();
            violations_inner(root, branch, instance, path, &mut e);
            e.is_empty()
        }) {
            errors.push(format!("{path}: no anyOf branch matches"));
        }
    }
    if let Some(pattern) = schema.get("pattern").and_then(Value::as_str) {
        if instance
            .as_str()
            .is_some_and(|text| !matches_pattern(pattern, text))
        {
            errors.push(format!("{path}: does not match pattern {pattern}"));
        }
    }

    if let Some(branches) = schema.get("oneOf").and_then(Value::as_array) {
        let matching = branches
            .iter()
            .filter(|branch| {
                let mut branch_errors = Vec::new();
                violations_inner(root, branch, instance, path, &mut branch_errors);
                branch_errors.is_empty()
            })
            .count();
        if matching != 1 {
            errors.push(format!(
                "{path}: matches {matching} oneOf branches, expected exactly 1"
            ));
        }
    }
    if let Some(constant) = schema.get("const") {
        if constant != instance {
            errors.push(format!("{path}: expected {constant}"));
        }
    }
    if let Some(options) = schema.get("enum").and_then(Value::as_array) {
        if !options.contains(instance) {
            errors.push(format!("{path}: {instance} is not an allowed value"));
        }
    }
    if let Some(kind) = schema.get("type") {
        let kinds: Vec<&str> = match kind {
            Value::String(name) => vec![name.as_str()],
            Value::Array(names) => names.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        if !kinds.iter().any(|name| matches_type(instance, name)) {
            errors.push(format!("{path}: expected type {kind}"));
            return;
        }
    }
    if let (Some(minimum), Some(number)) = (
        schema.get("minimum").and_then(Value::as_f64),
        instance.as_f64(),
    ) {
        if number < minimum {
            errors.push(format!("{path}: {number} is below {minimum}"));
        }
    }
    if let (Some(maximum), Some(number)) = (
        schema.get("maximum").and_then(Value::as_f64),
        instance.as_f64(),
    ) {
        if number > maximum {
            errors.push(format!("{path}: {number} is above {maximum}"));
        }
    }
    match instance {
        Value::Object(map) => {
            for name in schema
                .get("required")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(name) = name.as_str() {
                    if !map.contains_key(name) {
                        errors.push(format!("{path}: missing required property {name}"));
                    }
                }
            }
            let properties = schema.get("properties").and_then(Value::as_object);
            let closed = schema.get("additionalProperties") == Some(&Value::Bool(false));
            for (key, value) in map {
                match properties.and_then(|known| known.get(key)) {
                    Some(sub) => {
                        violations_inner(root, sub, value, &format!("{path}/{key}"), errors)
                    }
                    None if closed => errors.push(format!("{path}: unexpected property {key}")),
                    None => {
                        if let Some(sub) =
                            schema.get("additionalProperties").filter(|s| s.is_object())
                        {
                            violations_inner(root, sub, value, &format!("{path}/{key}"), errors);
                        }
                    }
                }
            }
        }
        Value::Array(items) => {
            if let Some(item_schema) = schema.get("items") {
                for (index, item) in items.iter().enumerate() {
                    violations_inner(root, item_schema, item, &format!("{path}/{index}"), errors);
                }
            }
        }
        _ => {}
    }
}

fn assert_conforms(schema_file: &str, instance: &Value) {
    let schema = load_schema(schema_file);
    let mut errors = Vec::new();
    violations(&schema, instance, "", &mut errors);
    assert!(
        errors.is_empty(),
        "{schema_file} rejected real output: {errors:#?}\n{instance:#}"
    );
}

fn assert_rejects(schema_file: &str, damaged: &Value) {
    let schema = load_schema(schema_file);
    let mut errors = Vec::new();
    violations(&schema, damaged, "", &mut errors);
    assert!(
        !errors.is_empty(),
        "{schema_file} accepted a damaged document: {damaged:#}"
    );
}

// --- real CLI runs -----------------------------------------------------------

fn write_manifests(directory: &Path) -> PathBuf {
    let manifests = directory.join("manifests");
    std::fs::create_dir_all(&manifests).unwrap();
    let applets = [
        json!({"name": "ok.helper", "binary": helper(), "accepts_stdin": false, "parameters": {}, "arguments": [{"literal": "--version"}]}),
        json!({"name": "fail.helper", "binary": helper(), "accepts_stdin": false, "parameters": {}, "arguments": [{"literal": "--nope"}]}),
        json!({"name": "plain.helper", "binary": helper(), "accepts_stdin": false, "parameters": {"text": {"type": "string"}},
               "arguments": [{"literal": "--version"}, {"when_present": "text", "append": [{"literal": "--text"}, {"parameter": "text"}]}]}),
        json!({"name": "net.helper", "binary": helper(), "accepts_stdin": false, "parameters": {}, "arguments": [{"literal": "--version"}],
               "contract": {"version": 1, "backend": "command", "lifecycle": {"kind": "oneshot"},
                            "capabilities": ["network.loopback"], "effects": ["network.loopback"]}}),
        json!({"name": "cd", "binary": "cd", "builtin": "cd", "parameters": {"path": {"type": "string", "required": true}},
               "arguments": [{"parameter": "path"}]}),
    ];
    for applet in applets {
        let name = applet["name"].as_str().unwrap().to_owned();
        std::fs::write(manifests.join(format!("{name}.json")), applet.to_string()).unwrap();
    }
    manifests
}

fn run_execute(directory: &Path, arguments: &[&str]) -> Output {
    let manifests = write_manifests(directory);
    let mut command = Command::new(env!("CARGO_BIN_EXE_execute"));
    command.args(arguments);
    if !arguments.contains(&"checkpoint") {
        command.arg("--manifest-dir").arg(&manifests);
    }
    command
        .current_dir(directory)
        .env_remove("EXECUTE_MODELS_OFFLINE")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for variable in [
        "LD_PRELOAD",
        "LD_AUDIT",
        "LD_LIBRARY_PATH",
        "DYLD_INSERT_LIBRARIES",
        "DYLD_LIBRARY_PATH",
        "DYLD_FRAMEWORK_PATH",
        "DYLD_FALLBACK_LIBRARY_PATH",
        "DYLD_IMAGE_SUFFIX",
    ] {
        command.env_remove(variable);
    }
    if arguments.contains(&"--what-if") || arguments.contains(&"--confirm") {
        #[cfg(unix)]
        command.env("XDG_STATE_HOME", directory.join("what-if-state"));
        #[cfg(windows)]
        command.env("LOCALAPPDATA", directory.join("what-if-local-app-data"));
    }
    command.output().expect("start execute")
}

fn last_json_line(stderr: &[u8]) -> Value {
    let text = String::from_utf8(stderr.to_vec()).unwrap();
    let last = text.lines().last().expect("stderr has a final line");
    serde_json::from_str(last).expect("final stderr line is JSON")
}

// --- schemas -----------------------------------------------------------------

#[test]
fn error_schema_accepts_real_structured_errors_and_rejects_damage() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("fail.program"), "run fail.helper\n").unwrap();
    let command_failure = run_execute(directory.path(), &["fail.program", "--json-errors"]);
    let command_object = last_json_line(&command_failure.stderr);
    assert_conforms("docs/schemas/error.v1.schema.json", &command_object);

    std::fs::write(directory.path().join("bad.program"), "then then then\n").unwrap();
    let parse_failure = run_execute(directory.path(), &["bad.program", "--json-errors"]);
    let parse_object = last_json_line(&parse_failure.stderr);
    assert_conforms("docs/schemas/error.v1.schema.json", &parse_object);

    let mut unknown_code = command_object.clone();
    unknown_code["code"] = json!("made_up_code");
    assert_rejects("docs/schemas/error.v1.schema.json", &unknown_code);
    let mut extra = command_object.clone();
    extra["extra"] = json!(true);
    assert_rejects("docs/schemas/error.v1.schema.json", &extra);
    let mut missing = command_object;
    missing.as_object_mut().unwrap().remove("exit_code");
    assert_rejects("docs/schemas/error.v1.schema.json", &missing);
}

#[test]
fn checkpoint_status_schema_accepts_completed_and_failed_checkpoints() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("ok.program"), "run ok.helper\n").unwrap();
    std::fs::write(directory.path().join("fail.program"), "run fail.helper\n").unwrap();
    let ok_checkpoint = directory.path().join("ok-ckpt");
    let fail_checkpoint = directory.path().join("fail-ckpt");
    let ok_text = ok_checkpoint.to_string_lossy().into_owned();
    let fail_text = fail_checkpoint.to_string_lossy().into_owned();
    assert!(
        run_execute(directory.path(), &["ok.program", "--checkpoint", &ok_text])
            .status
            .success()
    );
    assert!(!run_execute(
        directory.path(),
        &["fail.program", "--checkpoint", &fail_text]
    )
    .status
    .success());

    for checkpoint in [&ok_text, &fail_text] {
        let output = run_execute(
            directory.path(),
            &["checkpoint", "status", checkpoint, "--json"],
        );
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let object: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_conforms("docs/schemas/checkpoint-status.v1.schema.json", &object);
        let mut verified = object.clone();
        verified["journal"]["checksum_verified"] = json!(true);
        assert_rejects("docs/schemas/checkpoint-status.v1.schema.json", &verified);
        let mut action = object;
        action["resume_action"] = json!("resume_anything");
        assert_rejects("docs/schemas/checkpoint-status.v1.schema.json", &action);
    }
}

#[test]
fn explain_schema_accepts_a_rich_plan_and_rejects_damage() {
    let directory = tempfile::tempdir().unwrap();
    let source = "define a program named inner\n  run net.helper\n\
accept target as text\n\
use folder \"sub\"\n\
run net.helper and environment {\"PATH\": \"/tmp/bin\"}\n\
run plain.helper\n\
run plain.helper\n\
then save to \"out.txt\"\n\
then append to \"../../escape.txt\"\n\
run program inner\n";
    std::fs::write(directory.path().join("plan.program"), source).unwrap();
    let output = run_execute(directory.path(), &["explain", "plan.program", "--json"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let object: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_conforms("docs/schemas/explain.v2.schema.json", &object);

    for (field, value) in [
        ("program_stdout", json!(true)),
        ("binding", json!(7)),
        ("environment_path_only", json!("yes")),
        ("status_binding", json!(7)),
        ("enforcement", json!("unchecked")),
    ] {
        let mut damaged = object.clone();
        damaged["steps"][0][field] = value;
        assert_rejects("docs/schemas/explain.v2.schema.json", &damaged);
    }
    let invoke_index = object["steps"]
        .as_array()
        .unwrap()
        .iter()
        .position(|row| row["kind"] == "invoke")
        .unwrap();
    let mut optional_review_fields = object.clone();
    optional_review_fields["steps"][invoke_index]["resolved_path_inferred"] = json!(true);
    assert_conforms(
        "docs/schemas/explain.v2.schema.json",
        &optional_review_fields,
    );
    let mut false_path_inference = optional_review_fields.clone();
    false_path_inference["steps"][invoke_index]["resolved_path_inferred"] = json!(false);
    assert_rejects("docs/schemas/explain.v2.schema.json", &false_path_inference);
    let mut templates = object.clone();
    templates["steps"][invoke_index]["argv"] = json!([
        {"ref":"later"},
        {"sensitive":true,"hmac_sha256":"a".repeat(64)},
        {"json_parameter":{"record":{"items":[{"ref":"later"}]}}},
        {"json_arguments":{"text":{"ref":"later"}}},
        {"prefix":"--file=","value":{"ref":"later"}},
        {"unresolved_applet":"missing","parameters":{"text":{"ref":"later"}}}
    ]);
    assert_conforms("docs/schemas/explain.v2.schema.json", &templates);
    let mut bad_marker = templates.clone();
    bad_marker["steps"][invoke_index]["argv"][1]["hmac_sha256"] = json!("bad");
    assert_rejects("docs/schemas/explain.v2.schema.json", &bad_marker);
    let mut null_argv = object.clone();
    null_argv["steps"][invoke_index]["argv"] = Value::Null;
    assert_rejects("docs/schemas/explain.v2.schema.json", &null_argv);
    let mut malformed_argv = object.clone();
    malformed_argv["steps"][invoke_index]["argv"] = json!([{"ref": 7}]);
    assert_rejects("docs/schemas/explain.v2.schema.json", &malformed_argv);
    let mut damaged = object.clone();
    damaged["execution_mode"] = json!("unchecked");
    assert_rejects("docs/schemas/explain.v2.schema.json", &damaged);

    let mut without_undeclared = object.clone();
    without_undeclared["steps"][0]
        .as_object_mut()
        .unwrap()
        .remove("undeclared");
    assert_rejects("docs/schemas/explain.v2.schema.json", &without_undeclared);
    let mut unknown_effect_type = object.clone();
    unknown_effect_type["summary"]["effects_declared"] = json!("yes");
    assert_rejects("docs/schemas/explain.v2.schema.json", &unknown_effect_type);
    let mut extra_summary = object;
    extra_summary["summary"]["surprise"] = json!(1);
    assert_rejects("docs/schemas/explain.v2.schema.json", &extra_summary);
}

#[test]
fn published_check_schema_accepts_real_check_output() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("ok.program"), "run ok.helper\n").unwrap();
    let output = run_execute(directory.path(), &["check", "ok.program", "--json"]);
    let object: Value = serde_json::from_slice(&output.stdout).expect("check --json object");
    assert_conforms("docs/check-result.schema.json", &object);
}

#[test]
fn every_explainable_example_matches_the_published_schema() {
    fn visit(dir: &Path, files: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                visit(&path, files);
            } else if path.extension().is_some_and(|ext| ext == "program") {
                files.push(path);
            }
        }
    }
    let mut files = Vec::new();
    visit(&project().join("examples"), &mut files);
    files.sort();
    let schema = load_schema("docs/schemas/explain.v2.schema.json");
    let mut explained = 0;
    let mut skipped = Vec::new();
    for path in files {
        let output = Command::new(env!("CARGO_BIN_EXE_execute"))
            .arg("explain")
            .arg(&path)
            .arg("--json")
            .arg("--manifest-dir")
            .arg(project().join("manifests"))
            .current_dir(project())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        if !output.status.success() {
            let error = String::from_utf8_lossy(&output.stderr);
            // Screen, graph and stream programs have a separate CLI surface.
            // This module caller also requires a separately installed manifest.
            let unsupported_kind = error.contains("explain --json applies only to finite programs");
            let external_module = path.ends_with("examples/modules/caller.program")
                && error.contains("unknown applet \"examples.records.report\"");
            assert!(
                unsupported_kind || external_module,
                "{} failed to explain: {error}",
                path.display()
            );
            skipped.push(path);
            continue;
        }
        let value: Value = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let mut errors = Vec::new();
        violations(&schema, &value, "", &mut errors);
        assert!(errors.is_empty(), "{}: {errors:#?}", path.display());
        explained += 1;
    }
    assert!(
        explained >= 100,
        "only {explained} examples explained; {} could not be explained",
        skipped.len()
    );
    eprintln!(
        "validated {explained} explain plans; {} examples produced no plan",
        skipped.len()
    );
}

#[test]
fn legacy_v1_consumer_accepts_opt_in_explain_output() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("plan.program"),
        "accept name as text\nrun \"printf\" with arguments [name]\nrun plain.helper with text name\nrun plain.helper with text \"literal\"\n").unwrap();
    let output = run_execute(
        directory.path(),
        &[
            "explain",
            "plan.program",
            "--json",
            "--explain-version",
            "1",
            "--input",
            "name=alice",
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let plan: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(plan["protocol"], "execute.explain/1");
    assert!(plan["steps"]
        .as_array()
        .unwrap()
        .iter()
        .all(|step| step.get("parameters").is_none()));
    assert!(plan["steps"][0]["argv"].is_null());
    assert!(plan["steps"][1]["argv"].is_null());
    assert_eq!(
        plan["steps"][2]["argv"],
        json!(["--version", "--text", "literal"])
    );
    assert_conforms("docs/schemas/explain.v1.schema.json", &plan);

    let mut optional_review_fields = plan.clone();
    optional_review_fields["steps"][0]["resolved_path_inferred"] = json!(true);
    assert_conforms(
        "docs/schemas/explain.v1.schema.json",
        &optional_review_fields,
    );
    let mut false_path_inference = optional_review_fields.clone();
    false_path_inference["steps"][0]["resolved_path_inferred"] = json!(false);
    assert_rejects("docs/schemas/explain.v1.schema.json", &false_path_inference);
    for (field, value) in [
        ("environment_path_only", json!("yes")),
        ("status_binding", json!(7)),
    ] {
        let mut damaged = plan.clone();
        damaged["steps"][0][field] = value;
        assert_rejects("docs/schemas/explain.v1.schema.json", &damaged);
    }
}

#[test]
fn what_if_explain_plans_match_schemas_and_keep_path_hmac_in_settings() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("plan.program"), "run plain.helper\n").unwrap();

    for (version, schema) in [
        ("2", "docs/schemas/explain.v2.schema.json"),
        ("1", "docs/schemas/explain.v1.schema.json"),
    ] {
        let output = run_execute(
            directory.path(),
            &["plan.program", "--what-if", "--explain-version", version],
        );
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        let plan = &report["plan"];
        assert_eq!(plan["protocol"], format!("execute.explain/{version}"));
        assert_conforms(schema, plan);
        let invocation = plan["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|step| step["kind"] == "invoke")
            .expect("what-if plan includes a native invocation");
        assert!(invocation.get("effective_path_hmac_sha256").is_none());
        let executable = report["settings"]["executables"]
            .as_object()
            .unwrap()
            .values()
            .next()
            .expect("what-if settings include the native executable identity");
        let path_hmac = executable["effective_path_hmac_sha256"].as_str().unwrap();
        assert_eq!(path_hmac.len(), 64);
        assert!(
            path_hmac
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
            "PATH token must be lowercase SHA-256 hex"
        );
    }
}

#[cfg(unix)]
#[test]
fn v1_schema_accepts_only_a_true_resolved_path_inference_marker() {
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir().unwrap();
    let bin = directory.path().join("fakebin");
    std::fs::create_dir(&bin).unwrap();
    let tool = bin.join("schema-inferred-tool");
    std::fs::write(&tool, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
    let canonical_bin = std::fs::canonicalize(&bin).unwrap();
    let path_literal = serde_json::to_string(&canonical_bin.to_string_lossy()).unwrap();
    std::fs::write(
        directory.path().join("plan.program"),
        format!(
            "run \"printf\" with arguments [\"%s\", {path_literal}] as newpath\n\
             use environment {{\"PATH\": newpath}}\n\
             run \"schema-inferred-tool\" with arguments []\n"
        ),
    )
    .unwrap();
    let output = run_execute(
        directory.path(),
        &[
            "explain",
            "plan.program",
            "--json",
            "--explain-version",
            "1",
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let plan: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_conforms("docs/schemas/explain.v1.schema.json", &plan);
    let invocation = plan["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|step| step["binary"] == "schema-inferred-tool")
        .unwrap();
    assert_eq!(
        invocation["resolved_path_inferred"],
        true,
        "{plan}\nsource: {}",
        std::fs::read_to_string(directory.path().join("plan.program")).unwrap()
    );

    let mut false_marker = plan.clone();
    let invocation = false_marker["steps"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|step| step["binary"] == "schema-inferred-tool")
        .unwrap();
    invocation["resolved_path_inferred"] = json!(false);
    assert_rejects("docs/schemas/explain.v1.schema.json", &false_marker);
}
