#![cfg(feature = "graph")]
//! #372: the graph admission limit used by `check` is configurable, so 100-,
//! 300-, and 1,000-node persistent scale graphs can be planned and validated by
//! an embedder that raises `GraphRunOptions::max_nodes`, while the default
//! limit (`max_nodes: 64`, `max_edges: 4096`) and zero limits still refuse them.

use flow::contracts::{OutputType, ValueSchema};
use flow::graph::{
    BufferPolicy, EdgeSpec, GraphNode, GraphNodeKind, GraphPlan, GraphRunOptions, PortRef,
    PortSchema,
};
use flow::manifest::Registry;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

const SCALE_SIZES: [usize; 3] = [100, 300, 1_000];

fn integer_schema() -> ValueSchema {
    ValueSchema {
        min_items: None,
        scalar_only: false,
        additional_properties: None,
        min_properties: None,
        max_properties: None,
        nonempty: false,
        kind: OutputType::Integer,
        nullable: false,
        enum_values: None,
        single_line: false,
        minimum: None,
        fields: BTreeMap::new(),
        required: Vec::new(),
        items: None,
        pattern: None,
    }
}

fn timer_plan(nodes: usize) -> GraphPlan {
    let mut plan = GraphPlan::new("scale");
    for index in 0..nodes {
        plan.add_node(GraphNode {
            id: format!("timer{index}"),
            kind: GraphNodeKind::Timer { interval_ms: 1000 },
            inputs: BTreeMap::new(),
            outputs: BTreeMap::new(),
            events: BTreeMap::from([("tick".into(), PortSchema::events(integer_schema()))]),
            line: None,
        })
        .unwrap();
    }
    plan
}

fn persistent_pipeline_plan(nodes: usize) -> GraphPlan {
    assert!(nodes >= 2, "pipeline requires at least one source and sink");
    let mut plan = GraphPlan::new("scale_pipeline");
    for index in 0..nodes {
        let mut inputs = BTreeMap::new();
        let events = BTreeMap::from([("tick".into(), PortSchema::events(integer_schema()))]);
        let kind = if index == 0 {
            GraphNodeKind::Timer { interval_ms: 1000 }
        } else {
            inputs.insert("in".into(), PortSchema::events(integer_schema()));
            GraphNodeKind::Renderer {
                backend: "tui:panel".into(),
            }
        };
        plan.add_node(GraphNode {
            id: format!("stage{index}"),
            kind,
            inputs,
            outputs: BTreeMap::new(),
            events,
            line: None,
        })
        .unwrap();
    }
    for index in 1..nodes {
        plan.add_edge(EdgeSpec {
            from: PortRef::new(format!("stage{}", index - 1), "tick"),
            to: PortRef::new(format!("stage{index}"), "in"),
            capacity: 16,
            policy: BufferPolicy::DropNewest,
            line: None,
        });
    }
    plan
}

#[test]
fn default_limits_match_documented_baseline() {
    let defaults = GraphRunOptions::default();
    assert_eq!(defaults.max_nodes, 64);
    assert_eq!(defaults.max_edges, 4_096);
    assert_eq!(defaults.max_parallel, 64);
}

#[test]
fn hundred_node_graph_is_admitted_only_when_max_nodes_is_raised() {
    let registry = Registry::default();
    let plan = timer_plan(100);

    let raised = GraphRunOptions {
        max_nodes: 100,
        ..GraphRunOptions::default()
    };
    plan.validate_with_registry_and_limits(&registry, &raised)
        .unwrap();

    let default_limit = GraphRunOptions::default();
    let error = plan
        .validate_with_registry_and_limits(&registry, &default_limit)
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("graph node count 100 exceeds max_nodes 64"),
        "{error:#}"
    );

    let error = plan.validate_with_registry(&registry).unwrap_err();
    assert!(
        format!("{error:#}").contains("graph node count 100 exceeds max_nodes 64"),
        "{error:#}"
    );
}

#[test]
fn zero_limits_are_refused_for_empty_and_nonempty_plans() {
    let registry = Registry::default();
    let empty = GraphPlan::new("empty");
    let zero_nodes = GraphRunOptions {
        max_nodes: 0,
        ..GraphRunOptions::default()
    };
    let error = empty
        .validate_with_registry_and_limits(&registry, &zero_nodes)
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("graph node count 0 exceeds max_nodes 0"),
        "{error:#}"
    );

    let zero_edges = GraphRunOptions {
        max_edges: 0,
        ..GraphRunOptions::default()
    };
    let error = empty
        .validate_with_registry_and_limits(&registry, &zero_edges)
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("graph edge count 0 exceeds max_edges 0"),
        "{error:#}"
    );
}

#[test]
fn scale_tiers_100_300_1000_validate_cleanly_within_latency_budget() {
    let registry = Registry::default();
    let default_limit = GraphRunOptions::default();

    for nodes in SCALE_SIZES {
        let start = Instant::now();
        let plan = timer_plan(nodes);
        assert_eq!(plan.nodes().len(), nodes);
        assert_eq!(plan.persistent_node_count(), nodes);
        assert!(plan.has_persistent_nodes());

        let raised = GraphRunOptions {
            max_nodes: nodes,
            max_parallel: nodes,
            ..GraphRunOptions::default()
        };
        plan.validate_with_registry_and_limits(&registry, &raised)
            .unwrap_or_else(|error| panic!("{nodes}-node timer plan failed: {error:#}"));
        let elapsed = start.elapsed();

        assert!(
            elapsed < Duration::from_secs(5),
            "{nodes}-node timer plan build+validate took {elapsed:?}"
        );
        // Ensure default 64-node limit consistently rejects every scale tier.
        let error = plan
            .validate_with_registry_and_limits(&registry, &default_limit)
            .unwrap_err();
        assert!(
            format!("{error:#}")
                .contains(&format!("graph node count {nodes} exceeds max_nodes 64")),
            "{error:#}"
        );
    }
}

#[test]
fn persistent_pipeline_scale_tiers_enforce_node_and_edge_limits() {
    let registry = Registry::default();

    for nodes in SCALE_SIZES {
        let expected_edges = nodes - 1;
        let start = Instant::now();
        let plan = persistent_pipeline_plan(nodes);
        assert_eq!(plan.nodes().len(), nodes);
        assert_eq!(plan.edges().len(), expected_edges);
        assert_eq!(plan.persistent_node_count(), nodes);
        assert!(plan.has_persistent_nodes());

        let raised = GraphRunOptions {
            max_nodes: nodes,
            max_edges: expected_edges,
            max_parallel: nodes,
            ..GraphRunOptions::default()
        };
        plan.validate_with_registry_and_limits(&registry, &raised)
            .unwrap_or_else(|error| panic!("{nodes}-node pipeline plan failed: {error:#}"));
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_secs(5),
            "{nodes}-node pipeline plan build+validate took {elapsed:?}"
        );

        // One below max_nodes must be refused.
        let tight_nodes = GraphRunOptions {
            max_nodes: nodes - 1,
            max_edges: expected_edges,
            max_parallel: nodes,
            ..GraphRunOptions::default()
        };
        let error = plan
            .validate_with_registry_and_limits(&registry, &tight_nodes)
            .unwrap_err();
        assert!(
            format!("{error:#}").contains(&format!(
                "graph node count {nodes} exceeds max_nodes {}",
                nodes - 1
            )),
            "{error:#}"
        );

        // One below max_edges must be refused.
        let tight_edges = GraphRunOptions {
            max_nodes: nodes,
            max_edges: expected_edges - 1,
            max_parallel: nodes,
            ..GraphRunOptions::default()
        };
        let error = plan
            .validate_with_registry_and_limits(&registry, &tight_edges)
            .unwrap_err();
        assert!(
            format!("{error:#}").contains(&format!(
                "graph edge count {expected_edges} exceeds max_edges {}",
                expected_edges - 1
            )),
            "{error:#}"
        );
    }
}

#[test]
fn thousand_node_plan_serialization_is_bounded() {
    let plan = persistent_pipeline_plan(1_000);
    let json = plan.to_json().unwrap();
    // Bounded memory guard: 1,000 simple persistent nodes + 999 edges should
    // serialize well under 4 MiB of JSON.
    assert!(
        json.len() < 4 * 1024 * 1024,
        "1,000-node serialized plan exceeded 4 MiB: {} bytes",
        json.len()
    );
    let decoded: GraphPlan = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded.nodes().len(), 1_000);
    assert_eq!(decoded.edges().len(), 999);
    assert_eq!(decoded.persistent_node_count(), 1_000);
}
