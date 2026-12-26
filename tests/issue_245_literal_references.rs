//! docs/grammar.md declarative-expressiveness contract tests (issue #245):
//! literal references in lists/records, `produce`, `accept`, `try`/`catch`/`finally`,
//! `parallel`/`race`/`parallel for each`, `spawn`/`inspect`/`await`/`cancel`,
//! triggers (`every`, `on schedule`, `listen to`), `stream`, `graph`,
//! `with temporary`, and declarative contracts/reconciliation.
use flow::ast::{
    InputSource, InputType, ListenSource, OutputType, StepKind, TaskGroupMode, TempKind, Trigger,
    Value,
};
use flow::contracts::reconcile::{reconcile, Operations, Outcome};
use flow::{manifest::Registry, parser, runtime};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

fn run_options(cwd: &Path, inputs: BTreeMap<String, Value>) -> runtime::RunOptions {
    runtime::RunOptions {
        inputs,
        max_output_bytes: 1024 * 1024,
        command_timeout: Some(Duration::from_secs(5)),
        ..runtime::RunOptions::new(cwd.into())
    }
}

fn run_source_output(source: &str) -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    let program = parser::parse(source).unwrap();
    runtime::run(
        &program,
        &Registry::default(),
        &run_options(dir.path(), BTreeMap::new()),
    )
    .unwrap()
    .output
}

fn bundled_registry(manifest_root: &Path) -> Registry {
    let index = flow::bundled_manifests::index().expect("bundled manifest index");
    for (position, entry) in index.entries().iter().enumerate() {
        let body = index.body(position).expect("bundled manifest body");
        fs::write(manifest_root.join(entry.file()), body).expect("write bundled manifest");
    }
    Registry::from_bundled(manifest_root).expect("load bundled registry")
}

fn run_with_bundled(source: &str, cwd: &Path) -> runtime::RunResult {
    let manifest_root = tempfile::tempdir().unwrap();
    let registry = bundled_registry(manifest_root.path());
    let program = parser::parse(source).unwrap();
    runtime::validate(&program, &registry).unwrap();
    runtime::run(&program, &registry, &run_options(cwd, BTreeMap::new())).unwrap()
}

#[test]
fn object_literal_with_bound_names_parses_names_as_references() {
    let program = flow::parser::parse(
        "run json.stringify with value {\"path\": path, \"count\": count} as report\n",
    )
    .unwrap();
    let StepKind::Invoke { call, .. } = &program.steps[0].kind else {
        panic!("expected an invocation step");
    };
    let expected = Value::Record(BTreeMap::from([
        ("count".to_owned(), Value::Reference("count".into())),
        ("path".to_owned(), Value::Reference("path".into())),
    ]));
    assert_eq!(call.parameters.get("value"), Some(&expected));
}

#[test]
fn list_literal_with_bound_names_parses_names_as_references() {
    let program = flow::parser::parse("run printf with values [\"two words\", name]\n").unwrap();
    let StepKind::Invoke { call, .. } = &program.steps[0].kind else {
        panic!("expected an invocation step");
    };
    let expected = Value::List(vec![
        Value::String("two words".into()),
        Value::Reference("name".into()),
    ]);
    assert_eq!(call.parameters.get("values"), Some(&expected));
}

#[test]
fn object_literal_with_defaulted_bound_names_encodes_its_values() {
    let source = "accept path as text with default \"notes.txt\"\n\
                  accept count as integer with default 3\n\
                  use value {\"path\": path, \"count\": count} as report\n\
                  then encode report as json\n";
    let output = run_source_output(source);
    let json: serde_json::Value = serde_json::from_slice(&output)
        .unwrap_or_else(|error| panic!("output is not JSON ({error}): {output:?}"));
    assert_eq!(
        json,
        serde_json::json!({"path": "notes.txt", "count": 3}),
        "output: {}",
        String::from_utf8_lossy(&output)
    );
}

#[test]
fn list_literal_with_defaulted_bound_names_encodes_its_values() {
    let source = "accept path as text with default \"notes.txt\"\n\
                  accept count as integer with default 3\n\
                  use value [path, count] as items\n\
                  then encode items as json\n";
    let output = run_source_output(source);
    let json: serde_json::Value = serde_json::from_slice(&output)
        .unwrap_or_else(|error| panic!("output is not JSON ({error}): {output:?}"));
    assert_eq!(
        json,
        serde_json::json!(["notes.txt", 3]),
        "output: {}",
        String::from_utf8_lossy(&output)
    );
}

#[test]
fn nested_object_and_list_literals_resolve_references_and_mixed_scalars() {
    let source = "accept host as text with default \"web-1\"\n\
                  accept port as integer with default 8080\n\
                  accept enabled as boolean with default true\n\
                  use value {\"service\": {\"host\": host, \"port\": port}, \"flags\": [enabled, null, 1.5], \"tags\": [host, \"prod\"]} as config\n\
                  then encode config as json\n";
    let output = run_source_output(source);
    let json: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(
        json,
        serde_json::json!({
            "service": {"host": "web-1", "port": 8080},
            "flags": [true, null, 1.5],
            "tags": ["web-1", "prod"]
        })
    );
}

#[test]
fn malformed_literals_and_reserved_binding_names_fail_to_parse() {
    for invalid in [
        "use value {\"a\": 1, \"a\": 2} as dup\n",
        "use value [1, 2,] as trailing\n",
        "use value {\"a\": 1,} as trailing\n",
        "use value {a: 1} as unquoted\n",
        "use value \"x\" as true\n",
        "use value \"x\" as false\n",
        "use value \"x\" as null\n",
    ] {
        assert!(
            parser::parse(invalid).is_err(),
            "expected parse error for {invalid:?}"
        );
    }
}

#[test]
fn produce_declaration_parses_and_preserves_runtime_output() {
    let source = "produce json described as \"Report with per-host status\"\n\
                  use value {\"ok\": true} as report\n\
                  then encode report as json\n";
    let program = parser::parse(source).unwrap();
    let output_decl = program.output.as_ref().expect("produce declaration");
    assert_eq!(output_decl.kind, OutputType::Json);
    assert_eq!(
        output_decl.description.as_deref(),
        Some("Report with per-host status")
    );

    let output = run_source_output(source);
    let json: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(json, serde_json::json!({"ok": true}));

    for invalid in [
        "produce text\nproduce json\nuse value \"x\"\n",
        "produce path\nuse value \"x\"\n",
        "produce list of integer\nuse value \"x\"\n",
        "produce list of json\nuse value \"x\"\n",
    ] {
        assert!(
            parser::parse(invalid).is_err(),
            "expected parse error for {invalid:?}"
        );
    }
}

#[test]
fn accept_declarations_support_defaults_choices_descriptions_and_sources() {
    let source = "accept mode as text one of [\"light\", \"dark\"] with default \"light\" described as \"Theme\"\n\
                  accept retries as integer described as \"Retry count\" with default 2\n\
                  accept verbose as boolean from flag \"--verbose\" alias \"-v\" or public environment \"VERBOSE\"\n\
                  accept token as text from option \"--token\" alias \"-t\" or environment \"API_TOKEN\" with default \"dev\"\n\
                  accept payload as json matching \"schema.json\"\n\
                  accept counts as list of integer with default [1, 2]\n\
                  accept records as list of json with default [{\"id\": 1}]\n\
                  accept region as text from public environment \"REGION\" with default \"us-east-1\"\n\
                  use value {\"mode\": mode, \"retries\": retries, \"counts\": counts} as out\n\
                  then encode out as json\n";
    let program = parser::parse(source).unwrap();
    assert_eq!(program.inputs.len(), 8);

    let mode = &program.inputs[0];
    assert_eq!(mode.kind, InputType::Text);
    assert_eq!(
        mode.choices.as_deref(),
        Some(&["light".to_owned(), "dark".to_owned()][..])
    );
    assert_eq!(mode.default, Some(Value::String("light".into())));
    assert_eq!(mode.description.as_deref(), Some("Theme"));

    let retries = &program.inputs[1];
    assert_eq!(retries.kind, InputType::Integer);
    assert_eq!(retries.description.as_deref(), Some("Retry count"));
    assert_eq!(retries.default, Some(Value::Integer(2)));

    let verbose = &program.inputs[2];
    assert!(verbose.public);
    assert_eq!(
        verbose.source,
        Some(InputSource::Flag {
            name: "--verbose".into(),
            alias: Some("-v".into()),
            env: Some("VERBOSE".into()),
        })
    );

    let token = &program.inputs[3];
    assert!(!token.public);
    assert_eq!(
        token.source,
        Some(InputSource::Option {
            name: "--token".into(),
            alias: Some("-t".into()),
            env: Some("API_TOKEN".into()),
        })
    );

    assert_eq!(
        program.inputs[4].schema_path.as_deref(),
        Some("schema.json")
    );
    assert_eq!(program.inputs[5].kind, InputType::IntegerList);
    assert_eq!(program.inputs[6].kind, InputType::JsonList);
    assert!(program.inputs[7].public);

    // Runtime: defaults and explicit input overrides both resolve cleanly.
    let dir = tempfile::tempdir().unwrap();
    let simple = "accept mode as text one of [\"light\", \"dark\"] with default \"light\" described as \"Theme\"\n\
                  accept retries as integer with default 2\n\
                  use value {\"mode\": mode, \"retries\": retries} as out\n\
                  then encode out as json\n";
    let parsed = parser::parse(simple).unwrap();
    let default_out = runtime::run(
        &parsed,
        &Registry::default(),
        &run_options(dir.path(), BTreeMap::new()),
    )
    .unwrap()
    .output;
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&default_out).unwrap(),
        serde_json::json!({"mode": "light", "retries": 2})
    );

    let overrides = BTreeMap::from([
        ("mode".to_owned(), Value::String("dark".into())),
        ("retries".to_owned(), Value::Integer(5)),
    ]);
    let override_out = runtime::run(
        &parsed,
        &Registry::default(),
        &run_options(dir.path(), overrides),
    )
    .unwrap()
    .output;
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&override_out).unwrap(),
        serde_json::json!({"mode": "dark", "retries": 5})
    );
}

#[test]
fn accept_rejects_default_outside_choices() {
    let source = "accept mode as text one of [\"light\", \"dark\"] with default \"blue\"\n";
    assert!(parser::parse(source).is_err());
}

#[test]
fn try_catch_finally_captures_failure_and_runs_cleanup() {
    let source = concat!(
        "try\n",
        "  run number.parse_integer with text \"bad\"\n",
        "catch failure\n",
        "  then encode failure as json\n",
        "  then save to \"caught.json\"\n",
        "finally\n",
        "  use value \"cleanup\"\n",
        "  then save to \"finally.txt\"\n",
    );
    let program = parser::parse(source).unwrap();
    assert!(matches!(
        program.steps.first().map(|s| &s.kind),
        Some(StepKind::Try {
            catch: Some(_),
            finally: Some(_),
            ..
        })
    ));
    assert!(program
        .steps
        .iter()
        .any(|s| matches!(&s.kind, StepKind::Catch { binding, .. } if binding == "failure")));
    assert!(program
        .steps
        .iter()
        .any(|s| matches!(&s.kind, StepKind::Finally)));
    assert!(program
        .steps
        .iter()
        .any(|s| matches!(&s.kind, StepKind::EndTry)));

    let dir = tempfile::tempdir().unwrap();
    let result = run_with_bundled(source, dir.path());
    assert_eq!(result.output, b"cleanup");

    let caught: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.path().join("caught.json")).unwrap()).unwrap();
    assert_eq!(caught["kind"], "failure", "{caught}");
    assert_eq!(
        fs::read_to_string(dir.path().join("finally.txt")).unwrap(),
        "cleanup"
    );
}

#[test]
fn try_rejects_missing_catch_binding_or_empty_clauses() {
    for invalid in [
        "try\n  use value \"a\"\n",
        "try\n  use value \"a\"\ncatch\n  use value \"b\"\n",
        "try\n  use value \"a\"\ncatch e1\n  use value \"b\"\ncatch e2\n  use value \"c\"\n",
    ] {
        assert!(
            parser::parse(invalid).is_err(),
            "expected parse error for {invalid:?}"
        );
    }
}

#[test]
fn parallel_and_race_parse_and_execute_with_bundled_applets() {
    let source = concat!(
        "parallel at most 2 as results\n",
        "  run number.parse_integer with text \"1\" as first\n",
        "  run number.parse_integer with text \"2\" as second\n",
        "race at most 2 as winner\n",
        "  run number.parse_integer with text \"1\" as left\n",
        "  run number.parse_integer with text \"2\" as right\n",
        "then encode {\"parallel\": results, \"race\": winner} as json\n",
    );
    let program = parser::parse(source).unwrap();
    assert!(matches!(
        &program.steps[0].kind,
        StepKind::TaskGroup {
            mode: TaskGroupMode::Join,
            limit: 2,
            binding,
            tasks,
            each: None,
        } if binding == "results" && tasks.len() == 2
    ));
    assert!(matches!(
        &program.steps[1].kind,
        StepKind::TaskGroup {
            mode: TaskGroupMode::Race,
            limit: 2,
            binding,
            tasks,
            each: None,
        } if binding == "winner" && tasks.len() == 2
    ));

    let dir = tempfile::tempdir().unwrap();
    let result = run_with_bundled(source, dir.path());
    let json: serde_json::Value = serde_json::from_slice(&result.output).unwrap();
    assert_eq!(json["parallel"]["mode"], "join");
    assert_eq!(json["parallel"]["tasks"].as_array().unwrap().len(), 2);
    assert_eq!(json["race"]["mode"], "race");
    assert_eq!(json["race"]["tasks"].as_array().unwrap().len(), 2);
    assert!(json["race"]["winner"].is_string());
}

#[test]
fn parallel_for_each_parses_and_executes_with_bundled_applets() {
    let source = concat!(
        "parallel for each item in [\"a\", \"b\"] at most 2 as batch\n",
        "  run text.upper with text item\n",
        "then encode batch as json\n",
    );
    let program = parser::parse(source).unwrap();
    assert!(matches!(
        &program.steps[0].kind,
        StepKind::TaskGroup {
            mode: TaskGroupMode::Join,
            limit: 2,
            binding,
            each: Some(each),
            ..
        } if binding == "batch" && each.binding == "item"
    ));

    let dir = tempfile::tempdir().unwrap();
    let result = run_with_bundled(source, dir.path());
    let json: serde_json::Value = serde_json::from_slice(&result.output).unwrap();
    assert_eq!(json["mode"], "for_each");
    assert_eq!(json["schema_version"], 3);
    assert_eq!(json["succeeded"], 2);
    assert_eq!(json["failed"], 0);
    assert_eq!(json["items"].as_array().unwrap().len(), 2);
}

#[test]
fn spawn_inspect_await_and_cancel_parse_and_run_jobs() {
    let stage = tempfile::tempdir().unwrap();
    let staged_fixture = stage.path().join("native-fixture");
    fs::copy(env!("CARGO_BIN_EXE_native-fixture"), &staged_fixture).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&staged_fixture, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let fixture = serde_json::to_string(staged_fixture.to_str().unwrap()).unwrap();
    let cancel_source = format!(
        "spawn as worker\n  run {fixture} with arguments [\"repeat-byte\", \"5\"]\ncancel worker\n"
    );
    let cancel_program = parser::parse(&cancel_source).unwrap();
    assert!(matches!(
        &cancel_program.steps[0].kind,
        StepKind::SpawnJob { name, stages } if name == "worker" && stages.len() == 1
    ));
    assert!(matches!(
        &cancel_program.steps[1].kind,
        StepKind::CancelJob { name } if name == "worker"
    ));

    let run_source = format!(
        "spawn as worker\n  run {fixture} with arguments [\"repeat-byte\", \"5\"]\ninspect worker as state\nawait worker and keep status as code and keep result as details\nthen encode {{\"state\": state, \"code\": code, \"details\": details}} as json\n"
    );
    let program = parser::parse(&run_source).unwrap();
    assert!(matches!(
        &program.steps[1].kind,
        StepKind::InspectJob { name, binding } if name == "worker" && binding == "state"
    ));
    assert!(matches!(
        &program.steps[2].kind,
        StepKind::AwaitJob {
            name,
            status_binding: Some(status),
            result_binding: Some(result),
        } if name == "worker" && status == "code" && result == "details"
    ));

    let dir = tempfile::tempdir().unwrap();
    let output = run_source_output(&run_source);
    let json: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(json["code"], 0);
    assert!(json["state"].is_object(), "{json}");
    assert!(json["details"].is_object(), "{json}");

    let raw_source = format!(
        "spawn as worker\n  run {fixture} with arguments [\"repeat-byte\", \"5\"]\nawait worker\n"
    );
    let raw_program = parser::parse(&raw_source).unwrap();
    let raw_result = runtime::run(
        &raw_program,
        &Registry::default(),
        &run_options(dir.path(), BTreeMap::new()),
    )
    .unwrap();
    assert_eq!(raw_result.output, b"xxxxx");
}

#[test]
fn triggers_parse_every_cron_and_listen_forms() {
    let every = parser::parse("every 5 seconds\n  use value \"tick\"\n").unwrap();
    assert!(matches!(
        every.trigger,
        Some(Trigger::Every {
            interval_ms: 5_000,
            ..
        })
    ));

    let cron = parser::parse("on schedule \"0 9 * * 1-5\"\n  use value \"run\"\n").unwrap();
    assert!(matches!(
        cron.trigger,
        Some(Trigger::Cron { ref expression, .. }) if expression == "0 9 * * 1-5"
    ));

    let listen_stdin =
        parser::parse("listen to stdin\nwhenever a line arrives as line\n  use value line\n")
            .unwrap();
    assert!(matches!(
        listen_stdin.trigger,
        Some(Trigger::Listen {
            source: ListenSource::Stdin,
            ref binding,
            ..
        }) if binding == "line"
    ));

    let listen_applet = parser::parse(concat!(
        "listen to tail with flags [\"-n\", \"0\", \"-F\"] and path \"events.log\"\n",
        "whenever a line arrives as event\n",
        "  use value event\n",
    ))
    .unwrap();
    assert!(matches!(
        listen_applet.trigger,
        Some(Trigger::Listen {
            source: ListenSource::Applet(ref call),
            ref binding,
            ..
        }) if call.operation == "tail" && binding == "event"
    ));

    for invalid in [
        "every 0 seconds\n  use value \"tick\"\n",
        "every 5 fortnights\n  use value \"tick\"\n",
        "on schedule \"\"\n  use value \"tick\"\n",
        "every 5 seconds\n  use value \"tick\"\nuse value \"after\"\n",
    ] {
        assert!(
            parser::parse(invalid).is_err(),
            "expected parse error for {invalid:?}"
        );
    }
}

#[test]
fn stream_and_graph_declarative_forms_parse() {
    let stream_source = "stream from \"printf\" with arguments [\"alpha\\nbeta\\ngamma\\n\"]\n\
                         pipe to \"tr\" with arguments [\"a-z\", \"A-Z\"]\n\
                         take the first 2 lines\n\
                         show each line\n";
    let stream = flow::stream::parse(stream_source).unwrap();
    assert_eq!(stream.line_limit, Some(2));
    assert_eq!(stream.pipeline.steps.len(), 2);

    #[cfg(feature = "graph")]
    {
        let manifest_root = tempfile::tempdir().unwrap();
        let registry = bundled_registry(manifest_root.path());
        let graph_source = "graph declarative\n\
                            every 1 second as clock\n\
                            listen to stdin as input\n\
                            run text.trim_final_lf with text \"hello\\n\" as trimmed\n\
                            render tui:text with properties {\"text\": \"Hello\"} as label\n\
                            stream from text.trim_final_lf with text \"a\\nb\\n\" as lines\n\
                            take the first 1 lines\n\
                            show each line\n\
                            end graph\n";
        let plan = flow::graph::parse(graph_source, &registry).unwrap();
        assert!(!plan.nodes().is_empty());
    }
}

#[test]
fn with_temporary_file_and_directory_parse_and_clean_up() {
    let file_source = concat!(
        "with temporary file as scratch\n",
        "  use value \"hello\"\n",
        "  then save to scratch\n",
        "  read scratch as content\n",
        "  use value scratch\n",
        "  then save to \"file_path.txt\"\n",
        "  then encode content as json\n",
    );
    let file_program = parser::parse(file_source).unwrap();
    assert!(matches!(
        &file_program.steps[0].kind,
        StepKind::TempScope {
            kind: TempKind::File,
            binding,
            ..
        } if binding == "scratch"
    ));

    let dir = tempfile::tempdir().unwrap();
    let result = runtime::run(
        &file_program,
        &Registry::default(),
        &run_options(dir.path(), BTreeMap::new()),
    )
    .unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&result.output).unwrap(),
        serde_json::json!("hello")
    );
    let temp_file = fs::read_to_string(dir.path().join("file_path.txt")).unwrap();
    assert!(
        !Path::new(temp_file.trim()).exists(),
        "temporary file was not cleaned up: {temp_file}"
    );

    let dir_source = concat!(
        "with temporary directory as work\n",
        "  use value work\n",
        "  then save to \"dir_path.txt\"\n",
    );
    let dir_program = parser::parse(dir_source).unwrap();
    assert!(matches!(
        &dir_program.steps[0].kind,
        StepKind::TempScope {
            kind: TempKind::Directory,
            binding,
            ..
        } if binding == "work"
    ));
    runtime::run(
        &dir_program,
        &Registry::default(),
        &run_options(dir.path(), BTreeMap::new()),
    )
    .unwrap();
    let temp_dir = fs::read_to_string(dir.path().join("dir_path.txt")).unwrap();
    assert!(
        !Path::new(temp_dir.trim()).exists(),
        "temporary directory was not cleaned up: {temp_dir}"
    );
}

#[test]
fn fs_ensure_line_is_previewable_and_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    let preview_source = "accept config_path as text with default \"app.conf\"\n\
                          run fs.ensure_line with path config_path and line \"enabled=true\" and state \"present\" and preview true as plan\n\
                          then encode plan as json\n";
    let preview: serde_json::Value =
        serde_json::from_slice(&run_with_bundled(preview_source, dir.path()).output).unwrap();
    assert_eq!(preview["changed"], true, "{preview}");
    assert_eq!(preview["preview"], true, "{preview}");
    assert!(
        !preview["diff"].as_str().unwrap().is_empty(),
        "expected diff in preview: {preview}"
    );
    assert!(!dir.path().join("app.conf").exists());

    let apply_source = "accept config_path as text with default \"app.conf\"\n\
                        run fs.ensure_line with path config_path and line \"enabled=true\" and state \"present\" as result\n\
                        then encode result as json\n";
    let first: serde_json::Value =
        serde_json::from_slice(&run_with_bundled(apply_source, dir.path()).output).unwrap();
    assert_eq!(first["changed"], true, "{first}");
    assert_eq!(
        fs::read_to_string(dir.path().join("app.conf")).unwrap(),
        "enabled=true\n"
    );

    let second: serde_json::Value =
        serde_json::from_slice(&run_with_bundled(apply_source, dir.path()).output).unwrap();
    assert_eq!(second["changed"], false, "{second}");
}

#[test]
fn reconcile_engine_observes_diffs_applies_once_then_is_unchanged() {
    let desired = serde_json::json!({"mode": "on"});
    let state = Rc::new(RefCell::new(serde_json::json!({"mode": "off"})));
    let apply_calls = Rc::new(RefCell::new(0usize));

    let first_state = Rc::clone(&state);
    let first_calls = Rc::clone(&apply_calls);
    let first = reconcile(
        &desired,
        Operations {
            observe: Box::new(move || Ok(first_state.borrow().clone())),
            diff: None,
            apply: Box::new({
                let apply_state = Rc::clone(&state);
                move |_diff| {
                    *first_calls.borrow_mut() += 1;
                    *apply_state.borrow_mut() = serde_json::json!({"mode": "on"});
                    Ok(())
                }
            }),
            verify: None,
        },
    );
    assert!(matches!(first, Outcome::Changed { .. }), "{first:?}");
    assert_eq!(*apply_calls.borrow(), 1);

    let second_state = Rc::clone(&state);
    let second_calls = Rc::clone(&apply_calls);
    let second = reconcile(
        &desired,
        Operations {
            observe: Box::new(move || Ok(second_state.borrow().clone())),
            diff: None,
            apply: Box::new(move |_diff| {
                *second_calls.borrow_mut() += 1;
                Ok(())
            }),
            verify: None,
        },
    );
    assert!(matches!(second, Outcome::Unchanged { .. }), "{second:?}");
    assert_eq!(*apply_calls.borrow(), 1);
}
