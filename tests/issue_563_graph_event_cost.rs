#[cfg(feature = "graph")]
mod issue_563_graph_event_cost_tests {
    use anyhow::Result;
    use flow::ast::Value;
    use flow::contracts::{OutputType, Sensitivity, ValueSchema};
    use flow::graph::{
        graph_event_line, graph_event_line_json, BufferPolicy, EdgeSpec, EventEnvelope,
        GraphContext, GraphExecutor, GraphNode, GraphNodeKind, GraphPlan, GraphRunOptions,
        GraphSession, NodeIo, PortRef, PortSchema, PortValue, RuntimeGraphExecutor,
    };
    use flow::manifest::Registry;
    use flow::runtime::RunOptions;
    use flow::security::SensitivitySet;
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::time::Instant;

    fn schema(kind: OutputType) -> ValueSchema {
        ValueSchema {
            min_items: None,
            scalar_only: false,
            additional_properties: None,
            min_properties: None,
            max_properties: None,
            nonempty: false,
            kind,
            nullable: false,
            items: None,
            fields: BTreeMap::new(),
            required: Vec::new(),
            enum_values: None,
            single_line: false,
            minimum: None,
            pattern: None,
        }
    }

    struct BurstProducer {
        count: i64,
        port: &'static str,
    }

    impl GraphExecutor for BurstProducer {
        fn execute(
            &self,
            _node: &GraphNode,
            io: &mut NodeIo,
            _context: &GraphContext,
        ) -> Result<()> {
            for index in 0..self.count {
                io.emit(self.port, PortValue::Value(Value::Integer(index)))?;
            }
            Ok(())
        }
    }

    struct CombinedExecutor {
        count: i64,
        inner: RuntimeGraphExecutor,
    }

    impl GraphExecutor for CombinedExecutor {
        fn execute(&self, node: &GraphNode, io: &mut NodeIo, context: &GraphContext) -> Result<()> {
            match node.id.as_str() {
                "left_src" | "right_src" => {
                    for index in 0..self.count {
                        let record = Value::Record(BTreeMap::from([
                            ("id".into(), Value::Integer(index)),
                            ("side".into(), Value::String(node.id.clone())),
                        ]));
                        io.emit("out", PortValue::Value(record))?;
                    }
                    Ok(())
                }
                _ => self.inner.execute(node, io, context),
            }
        }
    }

    #[test]
    fn fanout_preserves_encoded_bytes_and_order_across_multiple_sinks() -> Result<()> {
        const COUNT: i64 = 128;
        let mut plan = GraphPlan::new("fanout-563");
        plan.add_node(GraphNode {
            id: "producer".into(),
            kind: GraphNodeKind::Renderer {
                backend: "test".into(),
            },
            inputs: BTreeMap::new(),
            outputs: BTreeMap::from([(
                "out".into(),
                PortSchema::records(schema(OutputType::Integer)),
            )]),
            events: BTreeMap::new(),
            line: None,
        })?;
        for sink in ["sink_a", "sink_b", "sink_c"] {
            plan.add_node(GraphNode {
                id: sink.into(),
                kind: GraphNodeKind::Renderer {
                    backend: "test".into(),
                },
                inputs: BTreeMap::from([(
                    "in".into(),
                    PortSchema::records(schema(OutputType::Integer)),
                )]),
                outputs: BTreeMap::from([(
                    "out".into(),
                    PortSchema::records(schema(OutputType::Integer)),
                )]),
                events: BTreeMap::new(),
                line: None,
            })?;
            plan.add_edge(EdgeSpec::lossless(
                PortRef::new("producer", "out"),
                PortRef::new(sink, "in"),
                16,
            ));
        }

        struct PassThrough;
        impl GraphExecutor for PassThrough {
            fn execute(
                &self,
                node: &GraphNode,
                io: &mut NodeIo,
                context: &GraphContext,
            ) -> Result<()> {
                if node.id == "producer" {
                    BurstProducer {
                        count: COUNT,
                        port: "out",
                    }
                    .execute(node, io, context)
                } else {
                    while let Some(event) = io.recv_any()? {
                        assert!(event.encoded_bytes.is_some());
                        io.emit("out", event.payload)?;
                    }
                    Ok(())
                }
            }
        }

        let result = GraphSession::start(plan, Arc::new(PassThrough), GraphRunOptions::default())?
            .run_to_completion()?;
        assert_eq!(result.outputs.len(), (COUNT * 3) as usize);
        for sink in ["sink_a", "sink_b", "sink_c"] {
            let values: Vec<i64> = result
                .outputs
                .iter()
                .filter(|event| event.port.node == sink)
                .map(|event| match &event.payload {
                    PortValue::Value(Value::Integer(value)) => *value,
                    other => panic!("unexpected payload: {other:?}"),
                })
                .collect();
            let expected: Vec<i64> = (0..COUNT).collect();
            assert_eq!(values, expected, "sink {sink}");
        }
        Ok(())
    }

    #[test]
    fn keyed_join_preserves_outputs_with_borrowed_key_serialization() -> Result<()> {
        const COUNT: i64 = 32;
        let dir = tempfile::tempdir()?;
        let runtime = RuntimeGraphExecutor::new(
            Registry::default(),
            RunOptions::new(dir.path().to_path_buf()),
        );

        let mut plan = GraphPlan::new("join-563");
        for src in ["left_src", "right_src"] {
            plan.add_node(GraphNode {
                id: src.into(),
                kind: GraphNodeKind::Renderer {
                    backend: "test".into(),
                },
                inputs: BTreeMap::new(),
                outputs: BTreeMap::from([(
                    "out".into(),
                    PortSchema::records(schema(OutputType::Json)),
                )]),
                events: BTreeMap::new(),
                line: None,
            })?;
        }
        plan.add_node(GraphNode {
            id: "join".into(),
            kind: GraphNodeKind::KeyedJoin {
                key_pointer: "/id".into(),
                max_pending_per_side: 64,
            },
            inputs: BTreeMap::from([
                ("left".into(), PortSchema::records(schema(OutputType::Json))),
                (
                    "right".into(),
                    PortSchema::records(schema(OutputType::Json)),
                ),
            ]),
            outputs: BTreeMap::from([(
                "joined".into(),
                PortSchema::records(schema(OutputType::Json)),
            )]),
            events: BTreeMap::new(),
            line: None,
        })?;
        plan.add_edge(EdgeSpec {
            from: PortRef::new("left_src", "out"),
            to: PortRef::new("join", "left"),
            capacity: 32,
            policy: BufferPolicy::Lossless,
            line: None,
        });
        plan.add_edge(EdgeSpec {
            from: PortRef::new("right_src", "out"),
            to: PortRef::new("join", "right"),
            capacity: 32,
            policy: BufferPolicy::Lossless,
            line: None,
        });

        let result = GraphSession::start(
            plan,
            Arc::new(CombinedExecutor {
                count: COUNT,
                inner: runtime,
            }),
            GraphRunOptions::default(),
        )?
        .run_to_completion()?;
        assert_eq!(result.outputs.len(), COUNT as usize);
        for event in &result.outputs {
            let PortValue::Value(Value::Record(fields)) = &event.payload else {
                panic!("expected record output");
            };
            assert!(fields.contains_key("key"));
            assert!(fields.contains_key("left"));
            assert!(fields.contains_key("right"));
        }
        Ok(())
    }

    #[test]
    fn latest_of_preserves_outputs_across_repeated_updates() -> Result<()> {
        const COUNT: i64 = 16;
        let dir = tempfile::tempdir()?;
        let runtime = RuntimeGraphExecutor::new(
            Registry::default(),
            RunOptions::new(dir.path().to_path_buf()),
        );

        let mut plan = GraphPlan::new("latest-of-563");
        for src in ["left_src", "right_src"] {
            plan.add_node(GraphNode {
                id: src.into(),
                kind: GraphNodeKind::Renderer {
                    backend: "test".into(),
                },
                inputs: BTreeMap::new(),
                outputs: BTreeMap::from([(
                    "out".into(),
                    PortSchema::records(schema(OutputType::Json)),
                )]),
                events: BTreeMap::new(),
                line: None,
            })?;
        }
        let mut left_in = PortSchema::records(schema(OutputType::Json));
        left_in.required = true;
        let mut right_in = PortSchema::records(schema(OutputType::Json));
        right_in.required = true;
        plan.add_node(GraphNode {
            id: "latest".into(),
            kind: GraphNodeKind::LatestOf,
            inputs: BTreeMap::from([("left".into(), left_in), ("right".into(), right_in)]),
            outputs: BTreeMap::from([(
                "latest".into(),
                PortSchema::records(schema(OutputType::Json)),
            )]),
            events: BTreeMap::new(),
            line: None,
        })?;
        plan.add_edge(EdgeSpec::lossless(
            PortRef::new("left_src", "out"),
            PortRef::new("latest", "left"),
            32,
        ));
        plan.add_edge(EdgeSpec::lossless(
            PortRef::new("right_src", "out"),
            PortRef::new("latest", "right"),
            32,
        ));

        let result = GraphSession::start(
            plan,
            Arc::new(CombinedExecutor {
                count: COUNT,
                inner: runtime,
            }),
            GraphRunOptions::default(),
        )?
        .run_to_completion()?;
        assert!(!result.outputs.is_empty());
        for event in &result.outputs {
            let PortValue::Value(Value::Record(fields)) = &event.payload else {
                panic!("expected record output");
            };
            assert!(fields.contains_key("left"));
            assert!(fields.contains_key("right"));
        }
        Ok(())
    }

    #[test]
    fn graph_event_line_json_streaming_matches_dom_value_exactly() {
        let complex = Value::Record(BTreeMap::from([
            ("z_key".into(), Value::String("é🦀\n\t\"\\".into())),
            ("a_key".into(), Value::Integer(-42)),
            (
                "nested".into(),
                Value::List(vec![
                    Value::Bool(true),
                    Value::Null,
                    Value::Number(serde_json::Number::from_f64(3.5).unwrap()),
                ]),
            ),
        ]));
        for payload in [
            PortValue::Value(complex),
            PortValue::Bytes(vec![0, 42, 255]),
            PortValue::Value(Value::Reference("node.port".into())),
        ] {
            let event = EventEnvelope {
                port: PortRef::new("n", "out"),
                input: None,
                generation: 3,
                revision: 7,
                sequence: 99,
                sensitivity: SensitivitySet::from_labels([
                    Sensitivity::Public,
                    Sensitivity::Internal,
                ]),
                remote: None,
                payload,
                encoded_bytes: None,
            };
            let expected = serde_json::to_string(&graph_event_line("g", 3, 7, &event)).unwrap();
            let actual = graph_event_line_json("g", 3, 7, &event, expected.len()).unwrap();
            assert_eq!(actual, expected);
            assert!(graph_event_line_json("g", 3, 7, &event, expected.len() - 1).is_err());
        }
    }

    #[test]
    #[ignore = "throughput check for #563; run in release mode"]
    fn in_process_transform_handles_100k_events_within_budget() -> Result<()> {
        const COUNT: i64 = 100_000;
        let mut plan = GraphPlan::new("throughput-563");
        plan.add_node(GraphNode {
            id: "producer".into(),
            kind: GraphNodeKind::Renderer {
                backend: "test".into(),
            },
            inputs: BTreeMap::new(),
            outputs: BTreeMap::from([(
                "out".into(),
                PortSchema::events(schema(OutputType::Integer)),
            )]),
            events: BTreeMap::new(),
            line: None,
        })?;
        plan.add_node(GraphNode {
            id: "transform".into(),
            kind: GraphNodeKind::Renderer {
                backend: "test".into(),
            },
            inputs: BTreeMap::from([(
                "in".into(),
                PortSchema::events(schema(OutputType::Integer)),
            )]),
            outputs: BTreeMap::from([(
                "out".into(),
                PortSchema::events(schema(OutputType::Integer)),
            )]),
            events: BTreeMap::new(),
            line: None,
        })?;
        plan.add_edge(EdgeSpec::lossless(
            PortRef::new("producer", "out"),
            PortRef::new("transform", "in"),
            1024,
        ));

        struct TransformExecutor;
        impl GraphExecutor for TransformExecutor {
            fn execute(
                &self,
                node: &GraphNode,
                io: &mut NodeIo,
                _context: &GraphContext,
            ) -> Result<()> {
                if node.id == "producer" {
                    for index in 0..COUNT {
                        io.emit("out", PortValue::Value(Value::Integer(index)))?;
                    }
                } else {
                    while let Some(event) = io.recv_any()? {
                        let next = match event.payload {
                            PortValue::Value(Value::Integer(value)) => value + 1,
                            other => panic!("unexpected payload: {other:?}"),
                        };
                        io.emit("out", PortValue::Value(Value::Integer(next)))?;
                    }
                }
                Ok(())
            }
        }

        let started = Instant::now();
        let mut session = GraphSession::start(
            plan,
            Arc::new(TransformExecutor),
            GraphRunOptions {
                terminal_capacity: 1024,
                ..GraphRunOptions::default()
            },
        )?;
        let mut seen = 0i64;
        while let Some(event) = session.recv_output()? {
            assert_eq!(event.payload, PortValue::Value(Value::Integer(seen + 1)));
            seen += 1;
        }
        session.cancel_and_join()?;
        let elapsed = started.elapsed();
        assert_eq!(seen, COUNT);
        let per_event_us = elapsed.as_secs_f64() * 1_000_000.0 / COUNT as f64;
        eprintln!(
            "issue #563 throughput: {COUNT} events in {elapsed:?} ({per_event_us:.2} us/event)"
        );
        assert!(
            per_event_us <= 5.0,
            "per-event overhead {per_event_us:.2} us exceeded 5.0 us budget"
        );
        Ok(())
    }
}
