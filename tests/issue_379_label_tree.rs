//! Issue #379: tree routing over a large closed label set. The classifier is a
//! deterministic in-process fake, so these tests make no model call.
#![cfg(feature = "model")]

use flow::models::{
    label_tree_level_request, parse_model_budget, route_label_tree, route_label_tree_traced,
    route_label_tree_with_fixture_dir, validate_label_tree, LabelTreeOptions, LevelAnswer,
    RouteStop, RunModelBudget, LABEL_TREE_MAX_DEPTH, LABEL_TREE_MAX_WIDTH,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

const LEVEL_PREFIX: [&str; 3] = ["a", "b", "c"];

/// 5 groups x 8 subgroups x 10 leaves = 400 leaves.
fn synthetic_tree() -> Value {
    let groups: Vec<Value> = (0..5)
        .map(|a| {
            let subs: Vec<Value> = (0..8)
                .map(|b| {
                    let leaves: Vec<Value> = (0..10)
                        .map(|c| json!({"id": format!("c{c}"), "description": format!("leaf {a}.{b}.{c}")}))
                        .collect();
                    json!({"id": format!("b{b}"), "description": format!("sub {a}.{b}"), "children": leaves})
                })
                .collect();
            json!({"id": format!("a{a}"), "description": format!("group {a}"), "children": subs})
        })
        .collect();
    json!({ "children": groups })
}

fn count_leaves(node: &Value) -> usize {
    match node.get("children").and_then(Value::as_array) {
        Some(children) if !children.is_empty() => children.iter().map(count_leaves).sum(),
        _ => 1,
    }
}

/// A chain of `levels` nested labels, the deepest one a leaf.
fn chain(levels: usize) -> Value {
    let mut node = json!({"id": format!("n{levels}"), "description": "deepest"});
    for level in (1..levels).rev() {
        node = json!({"id": format!("n{level}"), "description": "level", "children": [node]});
    }
    json!({ "children": [node] })
}

/// Deterministic fake classifier. It answers the target leaf's label at each
/// level, or `none` when `target` is None. Every call is recorded by level.
fn fake(
    seen: &mut Vec<usize>,
    target: Option<[usize; 3]>,
    confidence: u8,
) -> impl FnMut(usize, &[String], &BTreeMap<String, String>) -> anyhow::Result<LevelAnswer> + '_ {
    move |level, labels, criteria| {
        seen.push(level);
        assert_eq!(
            labels.last().map(String::as_str),
            Some("none"),
            "every level offers none"
        );
        assert_eq!(
            criteria.len(),
            labels.len(),
            "every label has a description"
        );
        match target {
            Some(path) => Ok(LevelAnswer {
                label: format!("{}{}", LEVEL_PREFIX[level - 1], path[level - 1]),
                confidence,
            }),
            None => Ok(LevelAnswer {
                label: "none".to_owned(),
                confidence: 100,
            }),
        }
    }
}

#[test]
fn synthetic_tree_has_400_leaves_and_routes_twenty_phrases() {
    let tree = synthetic_tree();
    assert_eq!(count_leaves(&tree), 400);
    for i in 0..20 {
        let target = [(i * 7) % 5, (i * 3) % 8, (i * 11) % 10];
        let mut seen = Vec::new();
        let outcome = route_label_tree(&tree, &[60], fake(&mut seen, Some(target), 90))
            .unwrap_or_else(|error| panic!("phrase {i} failed: {error}"));
        assert!(outcome.accepted, "phrase {i} should be accepted");
        assert_eq!(
            outcome.path,
            vec![
                format!("a{}", target[0]),
                format!("b{}", target[1]),
                format!("c{}", target[2]),
            ],
            "phrase {i} routed to the wrong leaf"
        );
        assert_eq!(
            outcome.leaf.as_deref(),
            Some(format!("c{}", target[2]).as_str())
        );
        assert_eq!(outcome.failed_level, None);
        assert_eq!(outcome.stop, None);
        assert_eq!(outcome.confidences, vec![90, 90, 90]);
        assert_eq!(seen, vec![1, 2, 3], "one classify call per level");
        let leaf_confidence = outcome
            .leaf_confidence
            .expect("accepted routes report a confidence");
        assert!((leaf_confidence - 0.9f64.powi(3)).abs() < 1e-9);
    }
}

#[test]
fn out_of_tree_phrase_returns_none_at_level_one() {
    let tree = synthetic_tree();
    let mut seen = Vec::new();
    let outcome = route_label_tree(&tree, &[60], fake(&mut seen, None, 100)).expect("routing");
    assert!(!outcome.accepted);
    assert_eq!(outcome.failed_level, Some(1));
    assert_eq!(outcome.stop, Some(RouteStop::None));
    assert!(outcome.path.is_empty());
    assert_eq!(outcome.leaf, None);
    assert_eq!(outcome.leaf_confidence, None);
    assert_eq!(seen, vec![1], "routing stops at the first none");
}

#[test]
fn low_confidence_level_two_returns_partial_path() {
    let tree = synthetic_tree();
    let mut seen = Vec::new();
    // Level 1 clears its minimum of 30; level 2 answers 40 against a minimum of 60.
    let outcome = route_label_tree(&tree, &[30, 60, 60], fake(&mut seen, Some([1, 2, 3]), 40))
        .expect("routing");
    assert!(!outcome.accepted);
    assert_eq!(outcome.failed_level, Some(2));
    assert_eq!(outcome.stop, Some(RouteStop::BelowThreshold));
    assert_eq!(outcome.path, vec!["a1".to_owned()]);
    assert_eq!(outcome.confidences, vec![40, 40]);
    assert_eq!(seen, vec![1, 2]);
}

#[test]
fn none_answer_at_level_two_returns_partial_path() {
    let tree = synthetic_tree();
    let mut seen = Vec::new();
    let outcome = route_label_tree(&tree, &[50], |level, _labels, _criteria| {
        seen.push(level);
        Ok(LevelAnswer {
            label: if level == 1 { "a2" } else { "none" }.to_owned(),
            confidence: 95,
        })
    })
    .expect("routing");
    assert_eq!(outcome.failed_level, Some(2));
    assert_eq!(outcome.stop, Some(RouteStop::None));
    assert_eq!(outcome.path, vec!["a2".to_owned()]);
}

#[test]
fn per_level_minimums_must_cover_the_walk() {
    let tree = synthetic_tree();
    let mut seen = Vec::new();
    let error = route_label_tree(&tree, &[10, 10], fake(&mut seen, Some([0, 0, 0]), 90))
        .expect_err("two minimums cannot cover three levels");
    assert!(error.to_string().contains("3 levels"), "{error}");
    assert!(
        seen.is_empty(),
        "no classify call before the minimums are checked"
    );
}

#[test]
fn classifier_answer_outside_the_closed_set_is_an_error() {
    let tree = synthetic_tree();
    let error = route_label_tree(&tree, &[50], |_, _, _| {
        Ok(LevelAnswer {
            label: "not-a-label".to_owned(),
            confidence: 90,
        })
    })
    .expect_err("an answer outside the set must fail");
    assert!(error.to_string().contains("closed label set"), "{error}");
}

#[test]
fn depth_limit_is_six_levels() {
    assert_eq!(LABEL_TREE_MAX_DEPTH, 6);
    let mut walked = 0usize;
    let outcome = route_label_tree(&chain(6), &[50], |level, labels, _| {
        walked = level;
        Ok(LevelAnswer {
            label: labels[0].clone(),
            confidence: 90,
        })
    })
    .expect("a six-level tree is within the limit");
    assert!(outcome.accepted);
    assert_eq!(outcome.path.len(), 6);
    assert_eq!(walked, 6);

    let mut calls = 0usize;
    let error = route_label_tree(&chain(7), &[50], |_, _, _| {
        calls += 1;
        Ok(LevelAnswer {
            label: "none".to_owned(),
            confidence: 100,
        })
    })
    .expect_err("a seven-level tree must be refused");
    assert!(
        error.to_string().contains("deeper than 6 levels"),
        "{error}"
    );
    assert_eq!(calls, 0, "the depth is checked before any classify call");
}

fn wide_tree(width: usize, level: usize) -> Value {
    let labels: Vec<Value> = (0..width)
        .map(|i| json!({"id": format!("w{i}"), "description": format!("item {i}")}))
        .collect();
    if level == 1 {
        json!({ "children": labels })
    } else {
        // Put the wide level under a single parent at level 1.
        json!({ "children": [{"id": "p", "description": "parent", "children": labels}] })
    }
}

#[test]
fn width_limit_is_128_children_per_level() {
    let mut seen = Vec::new();
    let at_limit = route_label_tree(&wide_tree(128, 1), &[50], fake(&mut seen, None, 100));
    assert!(at_limit.is_ok(), "128 children are allowed");

    let mut calls = 0usize;
    let over = route_label_tree(&wide_tree(129, 1), &[50], |_, _, _| {
        calls += 1;
        Ok(LevelAnswer {
            label: "none".to_owned(),
            confidence: 100,
        })
    })
    .expect_err("129 children must be refused");
    assert!(
        over.to_string().contains("level 1 has 129 children"),
        "{over}"
    );
    assert_eq!(calls, 0);

    let deeper = route_label_tree(&wide_tree(129, 2), &[50, 50], |_, _, _| {
        Ok(LevelAnswer {
            label: "none".to_owned(),
            confidence: 100,
        })
    })
    .expect_err("a wide second level must be refused");
    assert!(
        deeper.to_string().contains("level 2 has 129 children"),
        "{deeper}"
    );
}

#[test]
fn reserved_none_id_and_bad_confidence_are_refused() {
    let tree = json!({"children": [{"id": "none", "description": "reserved"}, {"id": "x", "description": "y"}]});
    let error = route_label_tree(&tree, &[50], |_, _, _| unreachable!("no call"))
        .expect_err("none is reserved");
    assert!(error.to_string().contains("reserved"), "{error}");

    let tree = synthetic_tree();
    let error = route_label_tree(&tree, &[101], |_, _, _| unreachable!("no call"))
        .expect_err("minimum above 100 is refused");
    assert!(error.to_string().contains("between 0 and 100"), "{error}");

    let error = route_label_tree(&tree, &[50], |_, _, _| {
        Ok(LevelAnswer {
            label: "a0".to_owned(),
            confidence: 101,
        })
    })
    .expect_err("confidence above 100 is refused");
    assert!(error.to_string().contains("confidence"), "{error}");
}

const NONE_DESCRIPTION: &str = "none of the labels above fits the input";

/// 10 groups x 12 globally unique leaves = 120 leaves (2 levels).
fn two_level_unique_tree() -> Value {
    let groups: Vec<Value> = (0..10)
        .map(|g| {
            let leaves: Vec<Value> = (0..12)
                .map(|l| {
                    json!({
                        "id": format!("g{g}_l{l}"),
                        "description": format!("leaf {g}.{l}")
                    })
                })
                .collect();
            json!({
                "id": format!("g{g}"),
                "description": format!("group {g}"),
                "children": leaves
            })
        })
        .collect();
    json!({ "children": groups })
}

/// 5 groups x 8 subgroups x 10 globally unique leaves = 400 leaves (3 levels).
fn three_level_unique_tree() -> Value {
    let groups: Vec<Value> = (0..5)
        .map(|a| {
            let subs: Vec<Value> = (0..8)
                .map(|b| {
                    let leaves: Vec<Value> = (0..10)
                        .map(|c| {
                            json!({
                                "id": format!("a{a}_b{b}_c{c}"),
                                "description": format!("leaf {a}.{b}.{c}")
                            })
                        })
                        .collect();
                    json!({
                        "id": format!("a{a}_b{b}"),
                        "description": format!("sub {a}.{b}"),
                        "children": leaves
                    })
                })
                .collect();
            json!({
                "id": format!("a{a}"),
                "description": format!("group {a}"),
                "children": subs
            })
        })
        .collect();
    json!({ "children": groups })
}

fn criteria_for_node(node: &Value) -> BTreeMap<String, String> {
    let mut criteria = BTreeMap::new();
    for child in node["children"].as_array().expect("children array") {
        criteria.insert(
            child["id"].as_str().expect("id").to_owned(),
            child["description"]
                .as_str()
                .expect("description")
                .to_owned(),
        );
    }
    criteria.insert("none".to_owned(), NONE_DESCRIPTION.to_owned());
    criteria
}

fn canonical_json(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let sorted: BTreeMap<&str, Value> = map
                .iter()
                .map(|(key, item)| (key.as_str(), canonical_json(item)))
                .collect();
            Value::Object(
                sorted
                    .into_iter()
                    .map(|(key, item)| (key.to_owned(), item))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(items.iter().map(canonical_json).collect()),
        other => other.clone(),
    }
}

fn request_hash(request: &Value) -> String {
    let bytes = serde_json::to_vec(&canonical_json(request)).expect("serialize canonical json");
    Sha256::digest(&bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn write_level_fixture(
    dir: &std::path::Path,
    question: &str,
    state: &str,
    criteria: &BTreeMap<String, String>,
    minimum: u8,
    chosen: &str,
    confidence_percent: u8,
) {
    let request = label_tree_level_request(
        question,
        Value::String(state.to_owned()),
        criteria,
        minimum,
        None,
    );
    let hash = request_hash(&request);
    let mut probabilities = serde_json::Map::new();
    for key in criteria.keys() {
        probabilities.insert(key.clone(), json!(if key == chosen { 1.0 } else { 0.0 }));
    }
    let body = json!({
        "expected_request": request,
        "response": {
            "model": "jev-latest",
            "answers": {
                "decision": {
                    "type": "choice",
                    "choice": chosen,
                    "confidence": f64::from(confidence_percent) / 100.0,
                    "probabilities": probabilities,
                }
            },
            "usage": {
                "input_tokens": 10,
                "output_tokens": 2,
            }
        }
    });
    std::fs::write(dir.join(format!("{hash}.json")), body.to_string()).expect("write fixture");
}

#[test]
fn two_level_unique_tree_routes_with_default_threshold_fallback() {
    let tree = two_level_unique_tree();
    assert_eq!(count_leaves(&tree), 120);
    let options = LabelTreeOptions {
        minimums: vec![40],
        default_minimum: 75,
        ..LabelTreeOptions::default()
    };

    let accepted = route_label_tree_traced(&tree, &options, |level, labels, _| {
        assert_eq!(labels.last().map(String::as_str), Some("none"));
        Ok(match level {
            1 => LevelAnswer {
                label: "g3".to_owned(),
                confidence: 60,
            },
            _ => LevelAnswer {
                label: "g3_l7".to_owned(),
                confidence: 75,
            },
        })
    })
    .expect("2-level routing");
    assert!(accepted.accepted);
    assert_eq!(accepted.label, "g3_l7");
    assert_eq!(accepted.leaf.as_deref(), Some("g3_l7"));
    assert_eq!(accepted.reason, "accepted");
    assert_eq!(accepted.path, vec!["g3".to_owned(), "g3_l7".to_owned()]);
    assert_eq!(accepted.call_count, 2);
    assert_eq!(accepted.level_decisions.len(), 2);
    assert_eq!(accepted.level_decisions[0].minimum, 40);
    assert_eq!(accepted.level_decisions[1].minimum, 75);
    assert_eq!(accepted.level_decisions[0].path, vec!["g3".to_owned()]);
    assert_eq!(
        accepted.level_decisions[1].path,
        vec!["g3".to_owned(), "g3_l7".to_owned()]
    );

    // Level 2 falls back to default_minimum (75), so confidence 60 fails closed to "none".
    let rejected = route_label_tree_traced(&tree, &options, |level, _, _| {
        Ok(match level {
            1 => LevelAnswer {
                label: "g3".to_owned(),
                confidence: 60,
            },
            _ => LevelAnswer {
                label: "g3_l7".to_owned(),
                confidence: 60,
            },
        })
    })
    .expect("2-level threshold rejection");
    assert!(!rejected.accepted);
    assert_eq!(rejected.label, "none");
    assert_eq!(rejected.leaf, None);
    assert_eq!(rejected.reason, "low_confidence");
    assert_eq!(rejected.failed_level, Some(2));
    assert_eq!(rejected.stop, Some(RouteStop::BelowThreshold));
    assert_eq!(rejected.path, vec!["g3".to_owned()]);
    assert_eq!(rejected.call_count, 2);
    assert!(!rejected.level_decisions[1].accepted);
    assert_eq!(rejected.level_decisions[1].reason, "low_confidence");
    assert_eq!(rejected.level_decisions[1].path, vec!["g3".to_owned()]);
}

#[test]
fn traced_router_fails_closed_to_none_on_out_of_set_and_intermediate_none() {
    let tree = three_level_unique_tree();
    let options = LabelTreeOptions {
        minimums: vec![50, 60, 70],
        ..LabelTreeOptions::default()
    };

    let out_of_set = route_label_tree_traced(&tree, &options, |level, _, _| {
        Ok(match level {
            1 => LevelAnswer {
                label: "a1".to_owned(),
                confidence: 90,
            },
            _ => LevelAnswer {
                label: "hallucinated".to_owned(),
                confidence: 95,
            },
        })
    })
    .expect("out-of-set must fail closed");
    assert!(!out_of_set.accepted);
    assert_eq!(out_of_set.label, "none");
    assert_eq!(out_of_set.leaf, None);
    assert_eq!(out_of_set.reason, "out_of_set");
    assert_eq!(out_of_set.failed_level, Some(2));
    assert_eq!(out_of_set.stop, None);
    assert_eq!(out_of_set.path, vec!["a1".to_owned()]);
    assert_eq!(out_of_set.level_decisions[1].chosen, "none");
    assert_eq!(out_of_set.level_decisions[1].reason, "out_of_set");

    let root_none = route_label_tree_traced(&tree, &options, |_, _, _| {
        Ok(LevelAnswer {
            label: "none".to_owned(),
            confidence: 100,
        })
    })
    .expect("root none escape");
    assert!(!root_none.accepted);
    assert_eq!(root_none.label, "none");
    assert_eq!(root_none.reason, "none");
    assert_eq!(root_none.failed_level, Some(1));
    assert_eq!(root_none.stop, Some(RouteStop::None));
    assert!(root_none.path.is_empty());
    assert_eq!(root_none.call_count, 1);

    let mid_none = route_label_tree_traced(&tree, &options, |level, _, _| {
        Ok(match level {
            1 => LevelAnswer {
                label: "a2".to_owned(),
                confidence: 90,
            },
            _ => LevelAnswer {
                label: "none".to_owned(),
                confidence: 80,
            },
        })
    })
    .expect("intermediate none escape");
    assert!(!mid_none.accepted);
    assert_eq!(mid_none.label, "none");
    assert_eq!(mid_none.reason, "none");
    assert_eq!(mid_none.failed_level, Some(2));
    assert_eq!(mid_none.stop, Some(RouteStop::None));
    assert_eq!(mid_none.path, vec!["a2".to_owned()]);
    assert_eq!(mid_none.call_count, 2);
}

#[test]
fn strict_validation_rejects_duplicates_empty_branches_cycles_and_bounds() {
    let options = LabelTreeOptions::default();

    let duplicate_leaves = json!({
        "children": [
            {"id": "g0", "description": "group 0", "children": [
                {"id": "shared_leaf", "description": "first"}
            ]},
            {"id": "g1", "description": "group 1", "children": [
                {"id": "shared_leaf", "description": "second"}
            ]}
        ]
    });
    let err = validate_label_tree(&duplicate_leaves, &options).expect_err("duplicate leaf");
    assert!(err.to_string().contains("duplicate leaf"), "{err}");

    let empty_branch = json!({
        "children": [
            {"id": "g0", "description": "group 0", "children": []}
        ]
    });
    let err = validate_label_tree(&empty_branch, &options).expect_err("empty branch");
    assert!(err.to_string().contains("empty"), "{err}");

    let cycle_tree = json!({
        "children": [
            {"id": "alpha", "description": "level 1", "children": [
                {"id": "beta", "description": "level 2", "children": [
                    {"id": "alpha", "description": "repeats ancestor"}
                ]}
            ]}
        ]
    });
    let err = validate_label_tree(&cycle_tree, &options).expect_err("cycle");
    assert!(err.to_string().contains("cycle"), "{err}");

    let reserved_root = json!({
        "id": "none",
        "children": [{"id": "x", "description": "item"}]
    });
    let err = validate_label_tree(&reserved_root, &options).expect_err("reserved root");
    assert!(err.to_string().contains("reserved"), "{err}");

    let reserved_child = json!({
        "children": [{"id": "none", "description": "reserved"}]
    });
    let err = validate_label_tree(&reserved_child, &options).expect_err("reserved child");
    assert!(err.to_string().contains("reserved"), "{err}");

    let err = validate_label_tree(&chain(7), &options).expect_err("depth 7");
    assert!(err.to_string().contains("deeper than 6 levels"), "{err}");

    let tight_depth = LabelTreeOptions {
        max_depth: 2,
        ..LabelTreeOptions::default()
    };
    let err = validate_label_tree(&chain(3), &tight_depth).expect_err("depth > max_depth");
    assert!(err.to_string().contains("deeper than 2 levels"), "{err}");

    // Default max_branching leaves room for the mandatory `none` label within 128.
    assert_eq!(options.max_branching, LABEL_TREE_MAX_WIDTH - 1);
    validate_label_tree(&wide_tree(127, 1), &options).expect("127 children + none == 128");
    let err = validate_label_tree(&wide_tree(128, 1), &options).expect_err("128 + none > 128");
    assert!(
        err.to_string().contains("level 1 has 128 children"),
        "{err}"
    );

    let tight_branch = LabelTreeOptions {
        max_branching: 3,
        ..LabelTreeOptions::default()
    };
    let err = validate_label_tree(&wide_tree(4, 1), &tight_branch).expect_err("width > 3");
    assert!(err.to_string().contains("level 1 has 4 children"), "{err}");

    for bad_options in [
        LabelTreeOptions {
            max_depth: 0,
            ..LabelTreeOptions::default()
        },
        LabelTreeOptions {
            max_depth: LABEL_TREE_MAX_DEPTH + 1,
            ..LabelTreeOptions::default()
        },
        LabelTreeOptions {
            max_branching: 0,
            ..LabelTreeOptions::default()
        },
        LabelTreeOptions {
            max_branching: LABEL_TREE_MAX_WIDTH + 1,
            ..LabelTreeOptions::default()
        },
        LabelTreeOptions {
            default_minimum: 101,
            ..LabelTreeOptions::default()
        },
    ] {
        assert!(validate_label_tree(&chain(1), &bad_options).is_err());
    }

    assert!(validate_label_tree(&json!([]), &options).is_err());
    assert!(validate_label_tree(&json!({"children": []}), &options).is_err());
}

#[test]
fn deterministic_fixture_dir_routes_400_leaf_tree_and_counts_budget() {
    let tree = three_level_unique_tree();
    assert_eq!(count_leaves(&tree), 400);
    let temp = tempfile::tempdir().expect("tempdir");
    let dir = temp.path();
    let dir_str = dir.to_str().expect("utf-8 tempdir");
    let question = "Route this request into the label tree";
    let options = LabelTreeOptions {
        minimums: vec![50, 60, 70],
        default_minimum: 70,
        ..LabelTreeOptions::default()
    };

    // Route 20 phrases across the 400-leaf tree using real SHA-256 fixtures.
    let c1 = criteria_for_node(&tree);
    let mut expected_first_json = None;
    for i in 0..20 {
        let a = (i * 7) % 5;
        let b = (i * 3) % 8;
        let c = (i * 11) % 10;
        let id1 = format!("a{a}");
        let id2 = format!("a{a}_b{b}");
        let id3 = format!("a{a}_b{b}_c{c}");
        let phrase = format!("phrase-{i}");

        let node1 = &tree["children"][a];
        let node2 = &node1["children"][b];
        let c2 = criteria_for_node(node1);
        let c3 = criteria_for_node(node2);
        write_level_fixture(dir, question, &phrase, &c1, 50, &id1, 90);
        write_level_fixture(dir, question, &phrase, &c2, 60, &id2, 90);
        write_level_fixture(dir, question, &phrase, &c3, 70, &id3, 90);

        let budget = RunModelBudget::new(parse_model_budget("calls=3,tokens=100").expect("budget"));
        let trace = route_label_tree_with_fixture_dir(
            &tree,
            &options,
            question,
            &phrase,
            dir_str,
            None,
            Some(&budget),
        )
        .unwrap_or_else(|error| panic!("fixture phrase {i} failed: {error}"));
        assert!(trace.accepted);
        assert_eq!(trace.label, id3);
        assert_eq!(trace.leaf.as_deref(), Some(id3.as_str()));
        assert_eq!(trace.reason, "accepted");
        assert_eq!(trace.path, vec![id1, id2, id3]);
        assert_eq!(trace.call_count, 3);
        assert_eq!(trace.confidences, vec![90, 90, 90]);
        let usage = budget.usage();
        assert_eq!(usage.calls, 3);
        assert_eq!(usage.tokens, 36);

        let serialized = trace.to_json();
        if i == 0 {
            expected_first_json = Some(serialized.clone());
        }
        let replay = route_label_tree_with_fixture_dir(
            &tree, &options, question, &phrase, dir_str, None, None,
        )
        .expect("deterministic replay");
        assert_eq!(replay.to_json(), serialized);
        assert_eq!(
            serialized.as_object().expect("trace object").keys().len(),
            10
        );
    }

    // Verify deterministic byte-for-byte JSON output across runs.
    let again = route_label_tree_with_fixture_dir(
        &tree, &options, question, "phrase-0", dir_str, None, None,
    )
    .expect("repeat phrase-0");
    assert_eq!(again.to_json(), expected_first_json.expect("first json"));

    // Out-of-tree phrase returns none at level 1 and consumes only 1 call.
    write_level_fixture(dir, question, "outside-phrase", &c1, 50, "none", 100);
    let budget = RunModelBudget::new(parse_model_budget("calls=3").expect("budget"));
    let escaped = route_label_tree_with_fixture_dir(
        &tree,
        &options,
        question,
        "outside-phrase",
        dir_str,
        None,
        Some(&budget),
    )
    .expect("outside phrase fixture");
    assert!(!escaped.accepted);
    assert_eq!(escaped.label, "none");
    assert_eq!(escaped.reason, "none");
    assert_eq!(escaped.failed_level, Some(1));
    assert_eq!(escaped.call_count, 1);
    assert_eq!(budget.usage().calls, 1);

    // Budget cap refuses level 2 before touching its fixture.
    let tight_budget = RunModelBudget::new(parse_model_budget("calls=1").expect("tight budget"));
    let err = route_label_tree_with_fixture_dir(
        &tree,
        &options,
        question,
        "phrase-0",
        dir_str,
        None,
        Some(&tight_budget),
    )
    .expect_err("calls=1 cannot cover a 3-level route");
    assert_eq!(err.to_string(), "model_budget_exhausted");
    assert_eq!(tight_budget.usage().calls, 1);
}
