#![cfg(feature = "graph")]
use anyhow::Result;
use flow::ast::Value;
use flow::graph::{
    self, EventEnvelope, GraphRunOptions, GraphSession, PortValue, RuntimeGraphExecutor,
};
use flow::manifest::Registry;
use flow::runtime::RunOptions;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

fn filter_registry() -> Registry {
    Registry::from_sources(&[
        include_str!("../manifests/core.json_filter.json"),
        include_str!("../manifests/core.json_map.json"),
        include_str!("../manifests/core.json_parse.json"),
        include_str!("../manifests/core.json_stringify.json"),
    ])
    .unwrap()
}

fn filter_graph(where_literal: &str) -> String {
    format!(
        "graph demo\n  run json.filter with document [{{\"active\":true}}] and pointer \"\" and where {where_literal} as filtered\nend graph\n"
    )
}

fn execute_plan(plan: flow::graph::GraphPlan, registry: Registry) -> Result<Vec<EventEnvelope>> {
    let root = tempfile::tempdir()?;
    let executor = RuntimeGraphExecutor::new(
        registry,
        RunOptions {
            max_output_bytes: 1024 * 1024,
            command_timeout: Some(Duration::from_secs(5)),
            ..RunOptions::new(root.path().to_path_buf())
        },
    );
    let session = GraphSession::start(plan, Arc::new(executor), GraphRunOptions::default())?;
    Ok(session.run_to_completion()?.outputs)
}

fn run_graph(source: &str, registry: Registry) -> Result<Vec<EventEnvelope>> {
    let plan = graph::parse(source, &registry)?;
    execute_plan(plan, registry)
}

fn port_payload<'a>(outputs: &'a [EventEnvelope], node: &str, port: &str) -> &'a PortValue {
    outputs
        .iter()
        .find(|event| event.port.node == node && event.port.port == port)
        .map(|event| &event.payload)
        .unwrap_or_else(|| panic!("missing output {node}.{port} in {outputs:?}"))
}

#[test]
fn json_filter_accepts_valid_literal_predicates_at_graph_admission() {
    let registry = filter_registry();
    let source = filter_graph(r#"[{"pointer":"/active","equals":true}]"#);
    let plan = graph::parse(&source, &registry)
        .unwrap_or_else(|error| panic!("valid json.filter predicates rejected: {error:#}"));
    let node = plan
        .nodes()
        .iter()
        .find(|node| node.id == "filtered")
        .expect("filtered node exists");
    assert_eq!(
        node.inputs["where"].schema.kind,
        flow::graph::OutputType::List
    );
}

#[test]
fn json_filter_rejects_malformed_literal_predicates_at_graph_admission() {
    let registry = filter_registry();
    for where_literal in [
        r#"[{"pointer":"/active"}]"#,
        r#"[{"exists":"yes"}]"#,
        r#"[{"exists":true,"equals":1}]"#,
        r#"[{"pointer":"/active","equals":true,"extra":1}]"#,
    ] {
        let source = filter_graph(where_literal);
        let error = graph::parse(&source, &registry)
            .expect_err("malformed json.filter predicate must be rejected at admission");
        let message = format!("{error:#}");
        assert!(message.contains("where"), "{where_literal}: {message}");
    }
}

#[test]
fn json_filter_rejects_non_list_where_at_graph_admission() {
    let registry = filter_registry();
    let source = filter_graph(r#"{"pointer":"/active","equals":true}"#);
    let error = graph::parse(&source, &registry)
        .expect_err("a single predicate record is not a list of predicates");
    let message = format!("{error:#}");
    assert!(message.contains("where"), "{message}");
}

#[test]
fn json_filter_executes_with_valid_and_empty_literal_predicates() -> Result<()> {
    let source = concat!(
        "graph demo\n",
        "  run json.filter with document [{\"name\":\"Ada\",\"active\":true},{\"name\":\"Lin\",\"active\":false}] ",
        "and pointer \"\" and where [{\"pointer\":\"/active\",\"equals\":true}] as filtered\n",
        "end graph\n",
    );
    let outputs = run_graph(source, filter_registry())?;
    assert_eq!(
        port_payload(&outputs, "filtered", "status"),
        &PortValue::Value(Value::Integer(0))
    );
    assert_eq!(
        port_payload(&outputs, "filtered", "value"),
        &PortValue::Value(Value::List(vec![Value::Record(BTreeMap::from([
            ("active".into(), Value::Bool(true)),
            ("name".into(), Value::String("Ada".into())),
        ]))]))
    );

    let empty_source = concat!(
        "graph demo\n",
        "  run json.filter with document [{\"name\":\"Ada\"},{\"name\":\"Lin\"}] ",
        "and pointer \"\" and where [] as filtered\n",
        "end graph\n",
    );
    let empty_outputs = run_graph(empty_source, filter_registry())?;
    assert_eq!(
        port_payload(&empty_outputs, "filtered", "status"),
        &PortValue::Value(Value::Integer(0))
    );
    assert_eq!(
        port_payload(&empty_outputs, "filtered", "value"),
        &PortValue::Value(Value::List(vec![
            Value::Record(BTreeMap::from([(
                "name".into(),
                Value::String("Ada".into())
            )])),
            Value::Record(BTreeMap::from([(
                "name".into(),
                Value::String("Lin".into())
            )])),
        ]))
    );
    Ok(())
}

#[test]
fn json_filter_executes_with_connected_valid_where_predicates() -> Result<()> {
    let source = concat!(
        "graph demo\n",
        "  run json.map with document [{\"pointer\":\"/active\",\"equals\":true}] and pointer \"\" and select \"\" as predicates\n",
        "  run json.filter with document [{\"name\":\"Ada\",\"active\":true},{\"name\":\"Lin\",\"active\":false}] and pointer \"\" as filtered\n",
        "  bind predicates.value to filtered.where\n",
        "end graph\n",
    );
    let outputs = run_graph(source, filter_registry())?;
    assert_eq!(
        port_payload(&outputs, "filtered", "status"),
        &PortValue::Value(Value::Integer(0))
    );
    assert_eq!(
        port_payload(&outputs, "filtered", "value"),
        &PortValue::Value(Value::List(vec![Value::Record(BTreeMap::from([
            ("active".into(), Value::Bool(true)),
            ("name".into(), Value::String("Ada".into())),
        ]))]))
    );
    Ok(())
}

#[test]
fn json_filter_rejects_connected_invalid_where_predicates_at_runtime() {
    for invalid_literal in [
        r#"[{"pointer":"/active"}]"#,
        r#"[{"exists":"yes"}]"#,
        r#"[{"exists":true,"equals":1}]"#,
        r#"[{"pointer":"/active","equals":true,"extra":1}]"#,
    ] {
        let source = format!(
            concat!(
                "graph demo\n",
                "  run json.map with document {invalid_literal} and pointer \"\" and select \"\" as predicates\n",
                "  run json.filter with document [{{\"active\":true}}] and pointer \"\" as filtered\n",
                "  bind predicates.value to filtered.where\n",
                "end graph\n",
            ),
            invalid_literal = invalid_literal,
        );
        let registry = filter_registry();
        let plan = graph::parse(&source, &registry).unwrap_or_else(|error| {
            panic!("list<json> edge should pass admission before runtime validation: {invalid_literal}: {error:#}")
        });
        let error = execute_plan(plan, registry)
            .expect_err("invalid connected json.filter predicates must fail at runtime");
        let message = format!("{error:#}");
        assert!(
            message.contains("where") || message.contains("schema"),
            "{invalid_literal}: {message}"
        );
    }
}

#[test]
fn json_filter_rejects_incompatible_connected_where_inputs_at_admission() {
    let registry = filter_registry();
    let cases = [
        (
            "plain text",
            concat!(
                "graph demo\n",
                "  run json.stringify with value [{\"pointer\":\"/active\",\"equals\":true}] as predicates\n",
                "  run json.filter with document [{\"active\":true}] and pointer \"\" as filtered\n",
                "  bind predicates.value to filtered.where\n",
                "end graph\n",
            ),
        ),
        (
            "untyped json",
            concat!(
                "graph demo\n",
                "  run json.parse with text \"[{\\\"pointer\\\":\\\"/active\\\",\\\"equals\\\":true}]\" as predicates\n",
                "  run json.filter with document [{\"active\":true}] and pointer \"\" as filtered\n",
                "  bind predicates.value to filtered.where\n",
                "end graph\n",
            ),
        ),
    ];
    for (label, source) in cases {
        let error = match graph::parse(source, &registry) {
            Err(error) => error,
            Ok(_) => panic!("{label} must be rejected when connected to where"),
        };
        let message = format!("{error:#}");
        assert!(
            message.contains("port_schema_mismatch"),
            "{label}: {message}"
        );
        assert!(message.contains("where"), "{label}: {message}");
    }
}

#[test]
fn generic_json_record_port_narrows_to_record_parameter_schema() {
    let sink = serde_json::json!({
        "name": "fixture.config_sink",
        "binary": "unused",
        "accepts_stdin": false,
        "arguments": [],
        "parameters": {
            "config": {
                "type": "json",
                "required": true,
                "schema": {
                    "type": "record",
                    "fields": { "flag": { "type": "boolean" } },
                    "required": ["flag"]
                }
            }
        },
        "contract": {
            "version": 1,
            "output": { "type": "bytes", "encoding": "raw" },
            "ports": {
                "inputs": {
                    "config": { "schema": { "type": "json" }, "delivery": "single" }
                },
                "outputs": {
                    "stdout": { "schema": { "type": "bytes" }, "delivery": "single" }
                }
            }
        }
    });
    let record_source = serde_json::json!({
        "name": "fixture.record_source",
        "binary": "unused",
        "accepts_stdin": false,
        "arguments": [],
        "parameters": {},
        "contract": {
            "version": 1,
            "output": {
                "type": "record",
                "encoding": "json",
                "fields": { "flag": { "type": "boolean" } },
                "required": ["flag"]
            },
            "ports": {
                "outputs": {
                    "value": {
                        "schema": {
                            "type": "record",
                            "fields": { "flag": { "type": "boolean" } },
                            "required": ["flag"]
                        },
                        "delivery": "single"
                    }
                }
            }
        }
    });
    let text_source = serde_json::json!({
        "name": "fixture.text_source",
        "binary": "unused",
        "accepts_stdin": false,
        "arguments": [],
        "parameters": {},
        "contract": {
            "version": 1,
            "output": { "type": "text", "encoding": "raw" },
            "ports": {
                "outputs": {
                    "value": { "schema": { "type": "text" }, "delivery": "single" }
                }
            }
        }
    });
    let registry = Registry::from_sources(&[
        sink.to_string(),
        record_source.to_string(),
        text_source.to_string(),
    ])
    .unwrap();

    let valid = concat!(
        "graph demo\n",
        "  run fixture.record_source as source\n",
        "  run fixture.config_sink as sink\n",
        "  bind source.value to sink.config\n",
        "end graph\n",
    );
    graph::parse(valid, &registry)
        .unwrap_or_else(|error| panic!("matching record edge rejected: {error:#}"));

    let invalid = concat!(
        "graph demo\n",
        "  run fixture.text_source as source\n",
        "  run fixture.config_sink as sink\n",
        "  bind source.value to sink.config\n",
        "end graph\n",
    );
    let error = graph::parse(invalid, &registry)
        .expect_err("plain text edge must be rejected by record parameter");
    let message = format!("{error:#}");
    assert!(message.contains("port_schema_mismatch"), "{message}");
    assert!(message.contains("config"), "{message}");
}
