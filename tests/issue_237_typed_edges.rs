//! #237: `check` validates a `then` edge against the producer's declared output and the
//! consumer's typed stdin using the published `applet.pipeline.incompatible` code, and
//! typed in-process bindings propagate values across steps without JSON re-parsing.

use flow::{
    ast::Value,
    diagnostics::{analyze_source, code_info},
    manifest::Registry,
    parser::parse,
    runtime::{invoke_applet, run, RunOptions},
};
use serde_json::json;
use std::{
    collections::BTreeMap,
    fs,
    path::Path,
    sync::{atomic::AtomicBool, Arc},
};

fn registry() -> Registry {
    let producer = json!({
        "name":"fixture.record",
        "binary":"fixture",
        "arguments":[],
        "contract":{"version":1,"output":{
            "type":"record","encoding":"json",
            "fields":{"count":{"type":"integer"}},"required":["count"]
        }}
    });
    let envelope_producer = json!({
        "name":"fixture.envelope_text",
        "binary":"fixture",
        "arguments":[],
        "contract":{
            "version":1,
            "result_envelope":true,
            "output":{"type":"text","encoding":"raw"}
        }
    });
    let undeclared = json!({
        "name":"fixture.undeclared",
        "binary":"fixture",
        "arguments":[],
        "contract":{"version":1}
    });
    let text_sink = json!({
        "name":"fixture.text_sink",
        "binary":"/bin/cat",
        "accepts_stdin":true,
        "parameters":{},
        "arguments":[],
        "contract":{"version":1,"ports":{"inputs":{
            "stdin":{"schema":{"type":"text"},"delivery":"single","encoding":"raw"}
        }}}
    });
    let bytes_sink = json!({
        "name":"fixture.bytes_sink",
        "binary":"/bin/cat",
        "accepts_stdin":true,
        "parameters":{},
        "arguments":[],
        "contract":{"version":1,"ports":{"inputs":{
            "stdin":{"schema":{"type":"bytes"},"delivery":"single","encoding":"raw"}
        }}}
    });
    let record_sink = json!({
        "name":"fixture.record_sink",
        "binary":"/bin/cat",
        "accepts_stdin":true,
        "parameters":{},
        "arguments":[],
        "contract":{"version":1,"ports":{"inputs":{
            "stdin":{
                "schema":{
                    "type":"record",
                    "fields":{"count":{"type":"integer"}},"required":["count"]
                },
                "delivery":"single","encoding":"json"
            }
        }}}
    });
    Registry::from_sources(&[
        producer.to_string(),
        envelope_producer.to_string(),
        undeclared.to_string(),
        text_sink.to_string(),
        bytes_sink.to_string(),
        record_sink.to_string(),
    ])
    .unwrap()
}

fn in_process_registry() -> Registry {
    let csv_parse = json!({
        "name":"csv.parse",
        "binary":"@execute-applet",
        "accepts_stdin":true,
        "parameters":{
            "text":{"type":"string"},
            "has_headers":{"type":"boolean"}
        },
        "arguments":[{"literal":"csv.parse"},{"literal":"--args"},{"json_arguments":true}],
        "contract":{
            "version":1,
            "backend":"in_process",
            "lifecycle":{"kind":"oneshot"},
            "output":{
                "type":"record","encoding":"json",
                "fields":{
                    "headers":{"type":"list","items":{"type":"text"}},
                    "rows":{"type":"list","items":{"type":"list","items":{"type":"text"}}}
                },
                "required":["headers","rows"]
            }
        }
    });
    let json_parse = json!({
        "name":"json.parse",
        "binary":"@execute-applet",
        "accepts_stdin":true,
        "parameters":{"text":{"type":"string"}},
        "arguments":[{"literal":"json.parse"},{"literal":"--args"},{"json_arguments":true}],
        "contract":{
            "version":1,
            "backend":"in_process",
            "lifecycle":{"kind":"oneshot"},
            "output":{"type":"json","encoding":"json"}
        }
    });
    let json_filter = json!({
        "name":"json.filter",
        "binary":"@execute-applet",
        "accepts_stdin":true,
        "parameters":{
            "document":{"type":"json"},
            "pointer":{"type":"string"},
            "where":{"type":"json","required":true}
        },
        "arguments":[{"literal":"json.filter"},{"literal":"--args"},{"json_arguments":true}],
        "contract":{
            "version":1,
            "backend":"in_process",
            "lifecycle":{"kind":"oneshot"},
            "output":{"type":"list","encoding":"json","items":{"type":"json"}}
        }
    });
    let json_map = json!({
        "name":"json.map",
        "binary":"@execute-applet",
        "accepts_stdin":true,
        "parameters":{
            "document":{"type":"json"},
            "pointer":{"type":"string"},
            "select":{"type":"string","required":true}
        },
        "arguments":[{"literal":"json.map"},{"literal":"--args"},{"json_arguments":true}],
        "contract":{
            "version":1,
            "backend":"in_process",
            "lifecycle":{"kind":"oneshot"},
            "output":{"type":"list","encoding":"json","items":{"type":"json"}}
        }
    });
    Registry::from_sources(&[
        csv_parse.to_string(),
        json_parse.to_string(),
        json_filter.to_string(),
        json_map.to_string(),
    ])
    .unwrap()
}

fn then_mismatches(source: &str, registry: &Registry) -> Vec<flow::diagnostics::Diagnostic> {
    analyze_source(source, registry)
        .into_iter()
        .filter(|diagnostic| {
            diagnostic.code == "applet.pipeline.incompatible"
                && diagnostic.message.starts_with("then connects ")
        })
        .collect()
}

#[test]
fn then_edge_rejects_a_typed_record_into_a_text_stdin_at_the_consumer_step() {
    let registry = registry();
    let source = "run fixture.record\nthen fixture.text_sink\n";

    let mismatches = then_mismatches(source, &registry);
    assert_eq!(mismatches.len(), 1, "{mismatches:?}");
    assert!(
        code_info(&mismatches[0].code).is_some(),
        "then mismatch must reuse a published diagnostic code: {:?}",
        mismatches[0].code
    );
    assert!(
        mismatches[0]
            .message
            .contains("output → stdin is record, expected text"),
        "expected detailed mismatch reason in {:?}",
        mismatches[0].message
    );
    let span = &mismatches[0].span;
    assert_eq!(
        source[span.start_byte..span.end_byte].trim_end(),
        "then fixture.text_sink"
    );
}

#[test]
fn then_edge_rejects_a_result_envelope_into_a_text_stdin() {
    let registry = registry();
    let source = "run fixture.envelope_text\nthen fixture.text_sink\n";

    let mismatches = then_mismatches(source, &registry);
    assert_eq!(mismatches.len(), 1, "{mismatches:?}");
    assert!(
        mismatches[0]
            .message
            .contains("output → stdin is record, expected text"),
        "result_envelope outputs a record envelope, not raw text: {:?}",
        mismatches[0].message
    );
}

#[test]
fn then_edge_accepts_a_matching_typed_record_unchanged() {
    let registry = registry();
    let source = "run fixture.record\nthen fixture.record_sink\n";

    assert!(then_mismatches(source, &registry).is_empty());
    assert!(analyze_source(source, &registry)
        .iter()
        .all(|diagnostic| diagnostic.code != "applet.pipeline.incompatible"));
}

#[test]
fn then_edge_accepts_bytes_sink_and_undeclared_output() {
    let registry = registry();
    assert!(then_mismatches("run fixture.record\nthen fixture.bytes_sink\n", &registry).is_empty());
    assert!(then_mismatches(
        "run fixture.undeclared\nthen fixture.text_sink\n",
        &registry
    )
    .is_empty());
}

#[test]
fn typed_in_process_bindings_propagate_end_to_end() {
    let registry = in_process_registry();
    let work = tempfile::tempdir().unwrap();
    let options = RunOptions::new(work.path().to_path_buf());

    let csv_chain = parse(
        "run csv.parse with text \"name,city\\nAda,London\\nLin,Paris\\n\" as table\n\
         run json.map with document table and pointer \"/rows\" and select \"/0\" as names\n\
         then encode names as json\n",
    )
    .unwrap();
    let csv_result = run(&csv_chain, &registry, &options).unwrap();
    assert_eq!(csv_result.output, br#"["Ada","Lin"]"#);

    let json_chain = parse(
        "run json.parse with text \"[{\\\"name\\\":\\\"Ada\\\",\\\"active\\\":true},{\\\"name\\\":\\\"Lin\\\",\\\"active\\\":false}]\" as parsed\n\
         run json.filter with document parsed and where [{\"pointer\":\"/active\",\"equals\":true}] as active\n\
         run json.map with document active and select \"/name\" as names\n\
         then encode names as json\n",
    )
    .unwrap();
    let json_result = run(&json_chain, &registry, &options).unwrap();
    assert_eq!(json_result.output, br#"["Ada"]"#);
}

#[test]
fn invoke_applet_returns_typed_value_and_exact_bytes_for_in_process_json_output() {
    let registry = in_process_registry();
    let work = tempfile::tempdir().unwrap();
    let options = RunOptions::new(work.path().to_path_buf());

    let invoked = invoke_applet(
        &registry,
        "csv.parse",
        BTreeMap::from([(
            "text".to_owned(),
            Value::String("name,city\nAda,London\n".to_owned()),
        )]),
        Vec::new(),
        &options,
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    assert_eq!(
        invoked.output,
        b"{\"headers\":[\"name\",\"city\"],\"rows\":[[\"Ada\",\"London\"]]}\n"
    );
    assert_eq!(
        invoked.value,
        Some(Value::Record(BTreeMap::from([
            (
                "headers".to_owned(),
                Value::List(vec![
                    Value::String("name".to_owned()),
                    Value::String("city".to_owned()),
                ]),
            ),
            (
                "rows".to_owned(),
                Value::List(vec![Value::List(vec![
                    Value::String("Ada".to_owned()),
                    Value::String("London".to_owned()),
                ])]),
            ),
        ])))
    );
}

#[test]
fn shipped_examples_have_no_then_type_mismatch_against_builtin_applets() {
    fn collect(directory: &Path, programs: &mut Vec<std::path::PathBuf>) {
        let Ok(entries) = fs::read_dir(directory) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect(&path, programs);
            } else if path
                .extension()
                .is_some_and(|extension| extension == "program")
            {
                programs.push(path);
            }
        }
    }

    // Only builtin applets are resolvable without the repository's manifests folder, so
    // edges to external applets are skipped here. The coordinator runs the full corpus
    // against the real manifests in a clean export.
    let registry = Registry::default();
    let mut programs = Vec::new();
    collect(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("examples"),
        &mut programs,
    );
    assert!(!programs.is_empty(), "no example programs were found");

    let mut offenders = Vec::new();
    for program in &programs {
        let Ok(source) = fs::read_to_string(program) else {
            continue;
        };
        if !then_mismatches(&source, &registry).is_empty() {
            offenders.push(program.display().to_string());
        }
    }
    assert!(
        offenders.is_empty(),
        "then edges rejected by check: {offenders:#?}"
    );
}
