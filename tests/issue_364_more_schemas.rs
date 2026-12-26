//! Issue #364, second slice: the published schemas for `execute.doctor/1`,
//! `execute.what_if/2`, `execute.elevated_applet/1` and `execute.migrate-scan/1`
//! accept the output the library builds and reject damage. Each output comes from a
//! public library function: `flow::doctor::run_checks` and `render_json` over a fake
//! `Environment`, `flow::agent::what_if::fingerprint` and `report` over a plan from
//! `flow::agent::explain::explain_json`, `flow::privilege::elevated::encode_request`,
//! and `flow::migrate_scan::scan` and `render_json` over a temporary home directory.
//! The checker is the one `tests/issue_364_protocol_schemas.rs` uses.
//! The what-if test needs `agent-advisory`, because its module is gated on it; the
//! other three need no feature.

#![cfg(feature = "agent-advisory")]

use flow::doctor::{DirState, Environment, FileKind, Platform};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

const DOCTOR: &str = "docs/schemas/doctor.v1.schema.json";
const WHAT_IF: &str = "docs/schemas/what-if.v2.schema.json";
const WHAT_IF_V1: &str = "docs/schemas/what-if.v1.schema.json";
const ELEVATED: &str = "docs/schemas/elevated-applet.v1.schema.json";
const MIGRATE: &str = "docs/schemas/migrate-scan.v1.schema.json";
const APPLET: &str = "docs/schemas/applet.v1.schema.json";
const APPLET_MATCHES: &str = "docs/schemas/applet-matches.v1.schema.json";
const APPLET_SEARCH: &str = "docs/schemas/applet-search.v1.schema.json";
const APPLETS: &str = "docs/schemas/applets.v1.schema.json";
const APPLETS_DISCOVERY: &str = "docs/schemas/applets-discovery.v1.schema.json";
const ATTACH: &str = "docs/schemas/attach.v1.schema.json";
const DAEMON: &str = "docs/schemas/daemon.v1.schema.json";
const GRAPH: &str = "docs/schemas/graph.v1.schema.json";
const GRAPH_RUN: &str = "docs/schemas/graph-run.v1.schema.json";
const HELP: &str = "docs/schemas/help.v1.schema.json";
const LIVE: &str = "docs/schemas/live.v1.schema.json";
const MODEL: &str = "docs/schemas/model.v1.schema.json";
const MODULES: &str = "docs/schemas/modules.v1.schema.json";
const PANIC: &str = "docs/schemas/panic.v1.schema.json";
const RECORD: &str = "docs/schemas/record.v1.schema.json";
const REPAIR: &str = "docs/schemas/repair.v1.schema.json";
const RUN_PARTS: &str = "docs/schemas/run-parts.v1.schema.json";
const SHOW_RUN: &str = "docs/schemas/show-run.v1.schema.json";
const TEST_RUNNER: &str = "docs/schemas/test.v1.schema.json";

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

fn violations(schema: &Value, instance: &Value, path: &str, errors: &mut Vec<String>) {
    if let Some(branches) = schema.get("oneOf").and_then(Value::as_array) {
        let matching = branches
            .iter()
            .filter(|branch| {
                let mut branch_errors = Vec::new();
                violations(branch, instance, path, &mut branch_errors);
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
                    Some(sub) => violations(sub, value, &format!("{path}/{key}"), errors),
                    None if closed => errors.push(format!("{path}: unexpected property {key}")),
                    None => {
                        if let Some(sub) =
                            schema.get("additionalProperties").filter(|s| s.is_object())
                        {
                            violations(sub, value, &format!("{path}/{key}"), errors);
                        }
                    }
                }
            }
        }
        Value::Array(items) => {
            if let Some(item_schema) = schema.get("items") {
                for (index, item) in items.iter().enumerate() {
                    violations(item_schema, item, &format!("{path}/{index}"), errors);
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

/// A machine for `flow::doctor::run_checks`: a Linux install under `/opt/execute`, with
/// a desktop session when `complete` is true and a broken one otherwise.
struct Machine {
    vars: BTreeMap<String, String>,
    files: BTreeSet<PathBuf>,
    dirs: BTreeSet<PathBuf>,
}

impl Machine {
    fn install(complete: bool) -> Self {
        let bin = PathBuf::from("/opt/execute/bin");
        let mut machine = Machine {
            vars: BTreeMap::new(),
            files: BTreeSet::new(),
            dirs: BTreeSet::from([
                PathBuf::from("/opt/execute/share/execute/manifests"),
                PathBuf::from("/run/user/1000"),
            ]),
        };
        let vars: &[(&str, &str)] = if complete {
            &[
                ("HOME", "/home/u"),
                ("XDG_RUNTIME_DIR", "/run/user/1000"),
                ("HYPRLAND_INSTANCE_SIGNATURE", "abc"),
                ("WAYLAND_DISPLAY", "wayland-1"),
            ]
        } else {
            &[("HYPRLAND_INSTANCE_SIGNATURE", "abc")]
        };
        for (key, value) in vars {
            machine.vars.insert((*key).to_owned(), (*value).to_owned());
        }
        machine.files.insert(bin.join("execute-applet"));
        if complete {
            machine.files.insert(bin.join("execute-model"));
        }
        machine
    }
}

impl Environment for Machine {
    fn platform(&self) -> Platform {
        Platform::Linux
    }

    fn build_version(&self) -> &str {
        "0.9.0"
    }

    fn env_var(&self, name: &str) -> Option<String> {
        self.vars.get(name).cloned()
    }

    fn current_exe(&self) -> Option<PathBuf> {
        Some(PathBuf::from("/opt/execute/bin/execute"))
    }

    fn file_kind(&self, path: &Path) -> Result<FileKind, String> {
        if self.dirs.contains(path) {
            Ok(FileKind::Directory)
        } else if self.files.contains(path) {
            Ok(FileKind::File)
        } else {
            Ok(FileKind::Missing)
        }
    }

    fn dir_state(&self, _path: &Path) -> DirState {
        DirState::Writable
    }

    fn list_names(&self, _dir: &Path) -> Result<Vec<String>, String> {
        Ok(vec!["awk.json".to_owned()])
    }

    fn helper_version(&self, helper: &Path) -> Result<String, String> {
        let name = helper
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        Ok(format!("{name} 0.9.0"))
    }

    fn find_on_path(&self, _binary: &str) -> Option<PathBuf> {
        None
    }

    fn bundled_manifest_files(&self) -> Result<Vec<String>, String> {
        Ok(vec!["awk.json".to_owned()])
    }

    fn bundled_manifest_digests(&self) -> Result<Vec<(String, String)>, String> {
        Ok(vec![("awk.json".to_owned(), "0".repeat(64))])
    }

    fn file_digest(&self, _path: &Path) -> Result<String, String> {
        Ok("0".repeat(64))
    }

    fn helper_trust(&self, _helper: &Path, _name: &str) -> Result<(), String> {
        Ok(())
    }

    fn current_uid(&self) -> Option<u32> {
        Some(1000)
    }

    fn unix_owner_and_mode(&self, _path: &Path) -> Result<(u32, u32), String> {
        Ok((1000, 0o700))
    }
}

#[test]
fn doctor_schema_accepts_check_reports_and_rejects_damage() {
    let healthy =
        flow::doctor::render_json(&flow::doctor::run_checks(&Machine::install(true)), "0.9.0");
    assert_conforms(DOCTOR, &healthy);
    assert_eq!(healthy["protocol"], "execute.doctor/1");
    let problems: Vec<Value> = healthy["checks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|check| check["status"] == "fail")
        .cloned()
        .collect();
    let names: Vec<&str> = problems
        .iter()
        .map(|check| check["id"].as_str().unwrap_or("?"))
        .collect();
    assert!(names.is_empty(), "failing ids: {}", names.join(" "));

    let broken =
        flow::doctor::render_json(&flow::doctor::run_checks(&Machine::install(false)), "0.9.0");
    assert_conforms(DOCTOR, &broken);
    assert_eq!(broken["ok"], false);
    let statuses: BTreeSet<&str> = broken["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|check| check["status"].as_str().unwrap())
        .collect();
    assert!(
        statuses.contains("fail") && statuses.contains("skipped"),
        "{statuses:?}"
    );

    let mut missing = broken.clone();
    missing.as_object_mut().unwrap().remove("counts");
    assert_rejects(DOCTOR, &missing);
    let mut extra = broken.clone();
    extra["surprise"] = json!(true);
    assert_rejects(DOCTOR, &extra);
    let mut status = broken.clone();
    status["checks"][0]["status"] = json!("maybe");
    assert_rejects(DOCTOR, &status);
    let mut id = broken.clone();
    id["checks"][0]["id"] = json!("helpers.other");
    assert_rejects(DOCTOR, &id);
    let mut remedy = healthy;
    remedy["checks"][0]["remedy"] = json!(7);
    assert_rejects(DOCTOR, &remedy);
}

#[cfg(feature = "agent-advisory")]
#[test]
fn what_if_schema_accepts_report_and_rejects_damage() {
    let program =
        flow::parser::parse("accept name as text with default \"x\"\nuse value name\n").unwrap();
    let registry = flow::manifest::Registry::default();
    let plan = flow::agent::explain::explain_json(&program, &registry, "what-if.program").unwrap();
    let directory = tempfile::tempdir().unwrap();
    let inputs = BTreeMap::from([(
        "name".to_owned(),
        flow::ast::Value::String("alice".to_owned()),
    )]);
    let context = flow::agent::what_if::RunSettings {
        declarations: &program.inputs,
        inputs: &inputs,
        cwd: directory.path(),
        capability_policy: None,
        data_flow_policy: None,
        manifest_dir: None,
        manifest_catalog: None,
        max_loop_iterations: flow::runtime::DEFAULT_MAX_LOOP_ITERATIONS,
        loop_budget_scope: flow::runtime::LoopBudgetScope::PerLoop,
    };
    let (fingerprint, settings) = flow::agent::what_if::fingerprint(&plan, &context).unwrap();
    let report = flow::agent::what_if::report("what-if.program", &fingerprint, plan, settings);
    assert_conforms(WHAT_IF, &report);
    assert_eq!(report["protocol"], "execute.what_if/2");
    assert_eq!(report["settings"]["inputs"][0]["name"], "name");

    let mut legacy = report.clone();
    legacy["protocol"] = json!("execute.what_if/1");
    assert_rejects(WHAT_IF, &legacy);
    let mut without_fingerprint = report.clone();
    without_fingerprint
        .as_object_mut()
        .unwrap()
        .remove("fingerprint");
    assert_rejects(WHAT_IF, &without_fingerprint);
    let mut extra_setting = report.clone();
    extra_setting["settings"]["surprise"] = json!(true);
    assert_rejects(WHAT_IF, &extra_setting);
    let mut budget = report.clone();
    budget["settings"]["loop_budget_scope"] = json!("sometimes");
    assert_rejects(WHAT_IF, &budget);
    let mut source = report;
    source["settings"]["inputs"][0]["source"] = json!("stdin");
    assert_rejects(WHAT_IF, &source);
}

#[test]
fn elevated_applet_schema_accepts_encoded_request_and_rejects_damage() {
    let arguments: Map<String, Value> = Map::from_iter([("path".to_owned(), json!("/etc/hosts"))]);
    let request = flow::privilege::elevated::ElevatedRequest::new("copy_file", arguments).unwrap();
    let bytes = flow::privilege::elevated::encode_request(&request).unwrap();
    let object: Value = serde_json::from_slice(&bytes).unwrap();
    assert_conforms(ELEVATED, &object);
    assert_eq!(object["protocol"], "execute.elevated_applet/1");
    assert_eq!(object["applet"], "copy_file");

    let mut wrong_protocol = object.clone();
    wrong_protocol["protocol"] = json!("execute.elevated_applet/2");
    assert_rejects(ELEVATED, &wrong_protocol);
    let mut wrong_version = object.clone();
    wrong_version["version"] = json!(2);
    assert_rejects(ELEVATED, &wrong_version);
    let mut without_arguments = object.clone();
    without_arguments
        .as_object_mut()
        .unwrap()
        .remove("arguments");
    assert_rejects(ELEVATED, &without_arguments);
    let mut extra = object.clone();
    extra["surprise"] = json!(true);
    assert_rejects(ELEVATED, &extra);
    let mut applet = object;
    applet["applet"] = json!(7);
    assert_rejects(ELEVATED, &applet);
}

#[test]
fn migrate_scan_schema_accepts_scan_report_and_rejects_damage() {
    let home = tempfile::tempdir().unwrap();
    let local_bin = home.path().join(".local").join("bin");
    fs::create_dir_all(&local_bin).unwrap();
    fs::write(
        local_bin.join("tidy"),
        "#!/bin/sh\ntrap 'rm -f /tmp/tidy.lock' EXIT\necho tidy\n",
    )
    .unwrap();
    let hooks = home.path().join(".config").join("omarchy").join("hooks");
    fs::create_dir_all(hooks.join("theme-set.d")).unwrap();
    fs::write(hooks.join("theme-set"), "#!/bin/sh\necho set\n").unwrap();
    fs::write(
        hooks.join("theme-set.d").join("notes.txt"),
        "not a script\n",
    )
    .unwrap();

    let report = flow::migrate_scan::scan(home.path()).unwrap();
    let value = flow::migrate_scan::render_json(&report);
    assert_conforms(MIGRATE, &value);
    assert_eq!(value["protocol"], "execute.migrate-scan/1");
    assert_eq!(value["totals"]["entries"], 3);
    let kinds: BTreeSet<&str> = value["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, BTreeSet::from(["hook", "hook_d", "local_bin"]));

    let mut verdict = value.clone();
    verdict["entries"][0]["verdict"] = json!("maybe");
    assert_rejects(MIGRATE, &verdict);
    let mut kind = value.clone();
    kind["entries"][0]["kind"] = json!("hook_x");
    assert_rejects(MIGRATE, &kind);
    let mut without_reason = value.clone();
    without_reason["entries"][0]
        .as_object_mut()
        .unwrap()
        .remove("reason");
    assert_rejects(MIGRATE, &without_reason);
    let mut finding = value.clone();
    finding["findings"] = json!([{"kind": "guess", "path": "x", "detail": "y"}]);
    assert_rejects(MIGRATE, &finding);
    let mut totals = value.clone();
    totals["totals"]["surprise"] = json!(1);
    assert_rejects(MIGRATE, &totals);
    let mut category = value;
    category["entries"][0]["features"] = json!([
        {"name": "trap", "category": "teleport", "need": "none"}
    ]);
    assert_rejects(MIGRATE, &category);
}

#[test]
fn applet_family_schemas_accept_real_and_representative_outputs_and_reject_damage() {
    let contract = json!({
        "name": "fs.list",
        "description": "List directory entries",
        "phrases": ["list files"],
        "backend": "native_process",
        "binary": "ls",
        "builtin": null,
        "parameters_schema": {
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": {},
            "required": [],
            "additionalProperties": false
        },
        "argv_template": [],
        "io": {
            "stdin": "not_accepted",
            "stdout": "bytes",
            "output_schema": null
        },
        "execution": {
            "shell_expansion": false,
            "availability": "not_checked",
            "sandbox": "not_enforced",
            "cacheable": true,
            "uncertain_on_failure": false,
            "effect": "native_command"
        }
    });

    let single = json!({
        "protocol": "execute.applet/1",
        "validation": "manifest_static",
        "applet": contract.clone(),
    });
    assert_conforms(APPLET, &single);
    let mut bad_single = single;
    bad_single["validation"] = json!("runtime");
    assert_rejects(APPLET, &bad_single);

    let catalog = json!({
        "protocol": "execute.applets/1",
        "validation": "manifest_static",
        "applets": [contract],
    });
    assert_conforms(APPLETS, &catalog);
    let mut bad_catalog = catalog;
    bad_catalog["applets"] = json!("none");
    assert_rejects(APPLETS, &bad_catalog);

    let discovery = json!({
        "protocol": "execute.applets-discovery/1",
        "validation": "path_metadata_only",
        "commands": [{
            "name": "ls",
            "path": "/usr/bin/ls",
            "path_index": 0,
            "contract_status": "unknown_without_manifest"
        }]
    });
    assert_conforms(APPLETS_DISCOVERY, &discovery);
    let mut bad_discovery = discovery;
    bad_discovery["commands"][0]["contract_status"] = json!("trusted");
    assert_rejects(APPLETS_DISCOVERY, &bad_discovery);

    let search = json!({
        "protocol": "execute.applet-search/1",
        "query": "list",
        "results": [{
            "name": "fs.list",
            "score": 1.25,
            "signature": "fs.list  List directory entries",
            "description": "List directory entries"
        }]
    });
    assert_conforms(APPLET_SEARCH, &search);
    let mut bad_search = search;
    bad_search["results"][0]["score"] = json!(-1);
    assert_rejects(APPLET_SEARCH, &bad_search);

    let matches = json!({
        "protocol": "execute.applet-matches/1",
        "validation": "declared_contracts",
        "matches": [{
            "source": {"applet": "a", "port": "out", "schema": {"kind": "text"}, "delivery": "single"},
            "target": {"applet": "b", "port": "in", "schema": {"kind": "text"}, "delivery": "single"},
            "compatible": true,
            "score": 100,
            "source_matches_request": true,
            "target_matches_request": true,
            "issues": [],
            "suggested_converters": [{
                "applet": "conv",
                "input_port": "in",
                "output_port": "out",
                "outcome": "contracts_match",
                "score": 10
            }]
        }]
    });
    assert_conforms(APPLET_MATCHES, &matches);
    let mut bad_matches = matches;
    bad_matches["matches"][0]["suggested_converters"][0]["outcome"] = json!("maybe");
    assert_rejects(APPLET_MATCHES, &bad_matches);
}

#[test]
fn attach_daemon_and_live_schemas_accept_variants_and_reject_damage() {
    let attach_status = json!({
        "protocol": "execute.attach/1",
        "socket": "/run/user/1000/live.sock",
        "revision": 3,
        "runtime": {"status": "paused"}
    });
    assert_conforms(ATTACH, &attach_status);
    let attach_control = json!({
        "protocol": "execute.attach/1",
        "socket": "/run/user/1000/live.sock",
        "action": "pause",
        "revision_before": 3,
        "applied": true,
        "response": {"ok": true}
    });
    assert_conforms(ATTACH, &attach_control);
    let mut bad_attach = attach_control;
    bad_attach["action"] = json!("explode");
    assert_rejects(ATTACH, &bad_attach);

    let daemon_ping = json!({"protocol": "execute.daemon/1", "op": "ping"});
    assert_conforms(DAEMON, &daemon_ping);
    let daemon_run = json!({
        "protocol": "execute.daemon/1",
        "op": "run",
        "accept_daemon_context": true,
        "execute_version": "0.9.0",
        "binary_sha256": "0".repeat(64),
        "binary_metadata": {"size": 1024},
        "argv": ["run", "a.program"],
        "cwd": "/tmp",
        "env": [["HOME", "/home/u"]],
        "umask": 18,
        "limits": []
    });
    assert_conforms(DAEMON, &daemon_run);
    let daemon_stopped = json!({
        "ok": true,
        "protocol": "execute.daemon/1",
        "running": false,
        "socket": "/tmp/d.sock",
        "reason": null
    });
    assert_conforms(DAEMON, &daemon_stopped);
    let daemon_running = json!({
        "ok": true,
        "protocol": "execute.daemon/1",
        "running": true,
        "pid": 42,
        "uptime_ms": 100,
        "requests_served": 1,
        "runs": 0,
        "max_runs": 4,
        "execute_version": "0.9.0",
        "binary_sha256": "0".repeat(64),
        "binary_replaced": false,
        "started_unix_ms": 1000
    });
    assert_conforms(DAEMON, &daemon_running);
    let daemon_stop_reply = json!({
        "ok": true,
        "protocol": "execute.daemon/1",
        "stopping": true
    });
    assert_conforms(DAEMON, &daemon_stop_reply);
    let mut bad_daemon = daemon_ping;
    bad_daemon["op"] = json!("restart");
    assert_rejects(DAEMON, &bad_daemon);

    let live_ready = json!({
        "ok": true,
        "event": "ready",
        "protocol": "execute.live/1",
        "socket": "/tmp/live.sock",
        "pid": 42
    });
    assert_conforms(LIVE, &live_ready);
    let live_schema = json!({
        "ok": true,
        "protocol": "execute.live/1",
        "execute_version": "0.9.0",
        "commands": {},
        "value_sources": ["--json JSON"],
        "inspection": "execute inspect FILE",
        "declared_inputs": "top-level accept declarations",
        "state": {},
        "read_only": ["/runtime", "/events"],
        "runtime_fields": ["status"],
        "authorization": {},
        "capability_policy_scope": "grants applet capabilities only",
        "semantics": {},
        "limits": {},
        "supported": ["finite"]
    });
    assert_conforms(LIVE, &live_schema);
    let mut bad_live = live_ready;
    bad_live["pid"] = json!(0);
    assert_rejects(LIVE, &bad_live);
}

#[test]
fn graph_help_model_modules_panic_and_what_if_v1_schemas_validate() {
    let graph = json!({
        "protocol": "execute.graph/1",
        "validation": "static",
        "interface": {
            "protocol": "execute.inspect/1",
            "validation": "static",
            "inputs": [],
            "missing_inputs": [],
            "inputs_complete": true
        },
        "graph": {"nodes": []}
    });
    assert_conforms(GRAPH, &graph);
    let mut bad_graph = graph;
    bad_graph["interface"]["protocol"] = json!("execute.wrong/1");
    assert_rejects(GRAPH, &bad_graph);

    let graph_run = json!({
        "protocol": "execute.graph-run/1",
        "generation": 1,
        "revision": 1,
        "dropped_messages": 0,
        "launched_processes": 2,
        "outputs": [{
            "port": {"node": "out", "port": "value"},
            "generation": 1,
            "revision": 1,
            "sequence": 1,
            "sensitivity": ["public"],
            "payload": {"kind": "value", "value": "ok"}
        }]
    });
    assert_conforms(GRAPH_RUN, &graph_run);
    let mut bad_graph_run = graph_run;
    bad_graph_run["outputs"][0]["payload"]["kind"] = json!("stream");
    assert_rejects(GRAPH_RUN, &bad_graph_run);

    let program = flow::parser::parse("accept name as text with default \"world\"\n").unwrap();
    let help = flow::agent::help::describe(&program, "demo.program");
    assert_conforms(HELP, &help);
    let mut bad_help = help;
    bad_help["inputs"][0]["type"] = json!("float");
    assert_rejects(HELP, &bad_help);

    let model = json!({
        "protocol": "execute.model/1",
        "provider": "jev",
        "model": "jev-1",
        "kind": "classify",
        "transport": "fixture",
        "usage": {"input_tokens": 10, "output_tokens": 2, "total_tokens": 12},
        "label": "yes",
        "confidence_percent": 91,
        "accepted": true,
        "act": true,
        "reason": "accepted"
    });
    assert_conforms(MODEL, &model);
    let mut bad_model = model;
    bad_model["protocol"] = json!("execute.model/2");
    assert_rejects(MODEL, &bad_model);

    let modules_inspect = json!({
        "protocol": "execute.modules/1",
        "validation": "package",
        "name": "demo",
        "version": "1.0.0",
        "interface_version": 1,
        "manifest": "module.json",
        "source": "demo.program",
        "manifest_sha256": "0".repeat(64),
        "source_sha256": "1".repeat(64),
        "dependencies": [],
        "exports": [{
            "name": "greet",
            "entry": "demo.program",
            "interface_version": 1,
            "inputs": [],
            "output": null,
            "outcomes": [],
            "result_envelope": null,
            "lifecycle": null,
            "capabilities": [],
            "effects": [],
            "source_sha256": "1".repeat(64)
        }]
    });
    assert_conforms(MODULES, &modules_inspect);
    let modules_verify = json!({
        "protocol": "execute.modules/1",
        "ok": true,
        "validation": "package_and_lock",
        "name": "demo",
        "version": "1.0.0",
        "packages": 1,
        "lock": "module.lock"
    });
    assert_conforms(MODULES, &modules_verify);
    let modules_lock = json!({
        "protocol": "execute.modules/1",
        "ok": true,
        "created": "module.lock",
        "packages": 1
    });
    assert_conforms(MODULES, &modules_lock);
    let mut bad_modules = modules_lock;
    bad_modules["packages"] = json!(-1);
    assert_rejects(MODULES, &bad_modules);

    let panic_doc = json!({
        "protocol": "execute.panic/1",
        "host": "cli",
        "thread": "main",
        "action": "unwind",
        "step": null,
        "line": null,
        "rust_location": {"file": "src/main.rs", "line": 1, "column": 1},
        "message": "internal interpreter panic; payload withheld"
    });
    assert_conforms(PANIC, &panic_doc);
    let mut bad_panic = panic_doc;
    bad_panic["message"] = json!("leaked secret payload");
    assert_rejects(PANIC, &bad_panic);

    let what_if_v1 = json!({
        "protocol": "execute.what_if/1",
        "program": "demo.program",
        "fingerprint": "0".repeat(64),
        "plan": {"protocol": "execute.explain/1", "steps": []},
        "settings": {
            "inputs": [],
            "cwd": "/tmp",
            "executables": {},
            "capability_policy": null,
            "data_flow_policy": null,
            "manifests": [],
            "max_loop_iterations": 100,
            "loop_budget_scope": "per_loop",
            "version": "0.9.0"
        }
    });
    assert_conforms(WHAT_IF_V1, &what_if_v1);
    let mut bad_what_if_v1 = what_if_v1;
    bad_what_if_v1["plan"]["protocol"] = json!("execute.explain/2");
    assert_rejects(WHAT_IF_V1, &bad_what_if_v1);
}

#[test]
fn record_repair_run_parts_show_run_and_test_schemas_validate() {
    let record_doc = json!({
        "protocol": "execute.record/1",
        "finished": true,
        "record_id": "rec-1",
        "program": {"file": "program.execute", "sha256": "0".repeat(64)},
        "plan": {"sha256": "1".repeat(64), "text": "plan"},
        "inputs": {},
        "started_unix_ms": 1000,
        "wall_ms": 5,
        "steps": 1,
        "result": {"ok": true, "exit_status": 0, "error": null, "output": null},
        "terminal": null,
        "truncated": false,
        "policy": {"execution_mode": "enforced", "capability_policy": {}, "data_flow_policy": {}},
        "invocation": {},
        "decisions": [],
        "decision_count": 0,
        "decisions_truncated": false,
        "audit_head": "2".repeat(64),
        "audit_mac": null,
        "audit_seal_version": 2,
        "limits": {
            "loop_iterations_max": 1000,
            "loop_iterations_scope": "per_loop",
            "blob_bytes_max": 65536,
            "blob_bytes_used": 0,
            "stderr_tail_bytes": 4096
        },
        "redaction": {"declared_secret_names": [], "structural_redaction": true},
        "provenance": {"manifests_sha256": null, "cwd": "/tmp", "executables": {}},
        "record_mac": null,
        "record_seal_version": 1
    });
    assert_conforms(RECORD, &record_doc);
    let mut bad_record = record_doc;
    bad_record["limits"]["loop_iterations_scope"] = json!("sometimes");
    assert_rejects(RECORD, &bad_record);

    let repair_doc = json!({
        "protocol": "execute.repair/1",
        "sequence": 1,
        "at_unix_ms": 1000,
        "operation": "add-retry 2 3",
        "kind": "add-retry",
        "line": 2,
        "boundary_line": 2,
        "program_path": "demo.program",
        "before_sha256": "0".repeat(64),
        "after_sha256": "1".repeat(64),
        "before_copy": "repairs/before.program",
        "diff": "--- a\n+++ b\n"
    });
    assert_conforms(REPAIR, &repair_doc);
    let mut bad_repair = repair_doc;
    bad_repair["kind"] = json!("delete-all");
    assert_rejects(REPAIR, &bad_repair);

    let run_parts_report = json!({
        "protocol": "execute.run-parts/1",
        "directory": "/tmp/parts",
        "summary": {"ran": 1, "skipped": 0, "changed": 0, "failed": 0, "not_run": 0},
        "results": [{"name": "10-init.program", "status": "ran", "hash": "0".repeat(64), "exit": null}]
    });
    assert_conforms(RUN_PARTS, &run_parts_report);
    let run_parts_pending = json!({
        "protocol": "execute.run-parts/1",
        "directory": "/tmp/parts",
        "pending": ["20-next.program"]
    });
    assert_conforms(RUN_PARTS, &run_parts_pending);
    let mut bad_run_parts = run_parts_report;
    bad_run_parts["results"][0]["status"] = json!("maybe");
    assert_rejects(RUN_PARTS, &bad_run_parts);

    let show_run_doc = json!({
        "protocol": "execute.show-run/1",
        "ok": true,
        "exit_status": 0,
        "error": null,
        "record_id": "rec-1",
        "program_sha256": "0".repeat(64),
        "plan_sha256": "1".repeat(64),
        "steps": 1,
        "finished": true,
        "truncated": false,
        "failed_step": null,
        "slowest_steps": [{
            "index": 1,
            "line": 1,
            "applets": ["fs.list"],
            "status": 0,
            "outcome": "ok",
            "kind": "success",
            "certainty": "certain",
            "wall_us": 120,
            "stderr_tail": ""
        }],
        "model_decisions": [],
        "policy": {},
        "invocation": {},
        "decisions": [],
        "decision_count": 0,
        "decisions_truncated": false,
        "audit_head": "2".repeat(64),
        "audit_mac": null,
        "audit_verified": false,
        "audit_error": "unsealed",
        "audit_scope": "policy-decisions-only",
        "record_mac": null,
        "record_verified": false,
        "record_error": "unsealed"
    });
    assert_conforms(SHOW_RUN, &show_run_doc);
    let mut bad_show_run = show_run_doc;
    bad_show_run["audit_scope"] = json!("everything");
    assert_rejects(SHOW_RUN, &bad_show_run);

    let test_doc = json!({
        "protocol": "execute.test/1",
        "summary": {"total": 1, "passed": 1, "failed": 0},
        "tests": [{
            "name": "passes_ok",
            "file": "tests/passes_ok.program",
            "status": "pass",
            "exit": 0,
            "stdout": "ok\n",
            "failures": []
        }],
        "not_run": ["skipped_case"]
    });
    assert_conforms(TEST_RUNNER, &test_doc);
    let mut bad_test = test_doc;
    bad_test["summary"]["total"] = json!("zero");
    assert_rejects(TEST_RUNNER, &bad_test);
}
