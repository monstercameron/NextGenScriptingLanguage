//! Issue #463, round-trip criterion: for every example program, the control tree
//! rebuilt from the structure plan (each row's `id`, `parent` and `depth`) matches
//! the nesting of the parser's steps. The expected placement is computed from
//! `program.steps` alone, so the explain walk and this check are separate code.
//! Rows are matched by step id, not by line: the parser gives implicit `EndIf` and
//! `EndLoop` steps the line of the statement that follows, so lines repeat.

use flow::agent::explain;
use flow::ast::{step_ids, Step, StepKind};
use flow::manifest::Registry;
use flow::parser;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// One step (from the parser) or one plan row, reduced to what the tree needs.
#[derive(Debug, Clone, PartialEq)]
struct Node {
    id: String,
    line: u64,
    depth: u64,
    parent: Option<String>,
}

/// The placement the explain walk should report for each top-level step, in step
/// order. A called program's body is inlined after its `CallProgram`; the walk
/// reports that body through the call, so the inlined copy is skipped here.
fn expected_nodes(steps: &[Step]) -> Vec<Node> {
    let ids = step_ids(steps);
    let make = |index: usize, open: &[usize]| Node {
        id: ids[index].clone(),
        line: steps[index].line as u64,
        depth: open.len() as u64,
        parent: open.last().map(|block| ids[*block].clone()),
    };
    let mut out = Vec::new();
    let mut open: Vec<usize> = Vec::new();
    let mut index = 0;
    while index < steps.len() {
        let step = &steps[index];
        if let StepKind::CallProgram { end, .. } = &step.kind {
            if let Some(target) = index
                .checked_add(*end)
                .filter(|target| *target > index && *target <= steps.len())
            {
                out.push(make(index, open.as_slice()));
                index = target;
                continue;
            }
        }
        match &step.kind {
            // Clause markers sit at the level of the block they belong to.
            StepKind::Otherwise { .. } | StepKind::Catch { .. } | StepKind::Finally => {
                let block = open.pop();
                out.push(make(index, open.as_slice()));
                open.extend(block);
            }
            // Closers take the level outside the block they end.
            StepKind::EndIf
            | StepKind::EndLoop { .. }
            | StepKind::EndTry
            | StepKind::EndTempScope { .. } => {
                open.pop();
                out.push(make(index, open.as_slice()));
            }
            StepKind::If { .. }
            | StepKind::IfCommand { .. }
            | StepKind::Loop { .. }
            | StepKind::Try { .. }
            | StepKind::TempScope { .. } => {
                out.push(make(index, open.as_slice()));
                open.push(index);
            }
            _ => out.push(make(index, open.as_slice())),
        }
        index += 1;
    }
    out
}

/// The plan's rows, one node per step id (rows of one step share its id), read from
/// `id`, `parent`, `depth` and `line`. Rows of called bodies are included too.
fn plan_nodes(plan: &Value) -> Result<Vec<Node>, String> {
    let rows = plan["steps"].as_array().ok_or("no steps array")?;
    let mut out: Vec<Node> = Vec::new();
    for row in rows {
        let Some(id) = row["id"].as_str().map(str::to_string) else {
            // The listen trigger row is walked before the steps, outside any block, and is
            // not a step, so the parser has no node for it. Any other id-less row is an error.
            if row["kind"] == json!("listen_source") {
                continue;
            }
            return Err("row without id".to_string());
        };
        if out.iter().any(|node| node.id == id) {
            continue;
        }
        out.push(Node {
            line: row["line"].as_u64().ok_or("row without line")?,
            depth: row["depth"].as_u64().ok_or("row without depth")?,
            parent: row
                .get("parent")
                .map(|parent| {
                    parent
                        .as_str()
                        .map(str::to_string)
                        .ok_or("parent is not an id")
                })
                .transpose()?,
            id,
        });
    }
    Ok(out)
}

/// Nested tree rebuilt from parent links alone.
fn rebuild(nodes: &[Node], parent: Option<&str>) -> Value {
    Value::Array(
        nodes
            .iter()
            .filter(|node| node.parent.as_deref() == parent)
            .map(|node| json!({"line": node.line, "children": rebuild(nodes, Some(node.id.as_str()))}))
            .collect(),
    )
}

fn example_programs(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            example_programs(&path, out);
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("program") {
            out.push(path);
        }
    }
}

/// Compare one parsed program with its structure plan. Returns the first mismatch.
fn check_program(source: &str, label: &str) -> Result<(), String> {
    let program = parser::parse(source).map_err(|e| format!("{label}: parse: {e}"))?;
    let plan = explain::explain_json_with_structure(
        &program,
        &Registry::default(),
        label,
        &BTreeMap::new(),
    )
    .map_err(|e| format!("{label}: explain: {e}"))?;

    let expected = expected_nodes(&program.steps);
    let top_ids: BTreeSet<&str> = expected.iter().map(|node| node.id.as_str()).collect();
    let rows: Vec<Node> = plan_nodes(&plan)
        .map_err(|e| format!("{label}: {e}"))?
        .into_iter()
        .filter(|node| top_ids.contains(node.id.as_str()))
        .collect();

    for node in &expected {
        match rows.iter().find(|row| row.id == node.id) {
            None => {
                return Err(format!(
                    "{label}: no plan row for the step at line {}",
                    node.line
                ))
            }
            Some(row) if row.depth != node.depth || row.parent != node.parent => {
                return Err(format!(
                    "{label}: line {} expected depth {} parent {:?}, plan has depth {} parent {:?}",
                    node.line, node.depth, node.parent, row.depth, row.parent
                ));
            }
            Some(_) => {}
        }
    }

    if rebuild(&expected, None) != rebuild(&rows, None) {
        return Err(format!(
            "{label}: rebuilt control tree differs from the parser's"
        ));
    }
    Ok(())
}

#[test]
fn every_example_round_trips_its_control_tree() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples");
    let mut programs = Vec::new();
    example_programs(&root, &mut programs);
    programs.sort();
    assert!(!programs.is_empty(), "no example programs found");

    // Files that are not standalone programs (graph fragments, modules, and older
    // syntax) do not parse and have no control tree to compare. They are listed, not
    // hidden, so the coordinator can see them.
    let mut mismatches = Vec::new();
    let mut skipped = Vec::new();
    let mut checked = 0;
    for path in &programs {
        let label = path.display().to_string();
        let source = match std::fs::read_to_string(path) {
            Ok(source) => source,
            Err(e) => {
                mismatches.push(format!("{label}: read: {e}"));
                continue;
            }
        };
        if let Err(e) = parser::parse(&source) {
            skipped.push(format!("{label}: {e}"));
            continue;
        }
        checked += 1;
        if let Err(message) = check_program(&source, &label) {
            mismatches.push(message);
        }
    }
    let shown: Vec<String> = mismatches
        .iter()
        .map(|message| {
            message
                .chars()
                .take(400)
                .collect::<String>()
                .replace('\n', " | ")
        })
        .collect();
    eprintln!(
        "round trip checked {checked} of {} examples; skipped as non-parsing:\n{}\n{}",
        programs.len(),
        skipped.join("\n"),
        shown.join("\n")
    );
    assert!(checked >= 40, "only {checked} examples parsed");
    assert!(
        mismatches.is_empty(),
        "{} of {checked} examples differ from the parser's tree: {}",
        mismatches.len(),
        shown.join(" || ")
    );
}

#[test]
fn round_trip_helper_rebuilds_the_sample_nesting() {
    let source = "accept mode as text with default \"x\"
use value [\"a\", \"b\"] as items
for each item in items
  if mode is \"x\"
    run \"rm\" with arguments [\"-f\", item]
  otherwise
    run \"touch\" with arguments [item]
run \"echo\" with arguments [\"done\"]
";
    if let Err(message) = check_program(source, "sample.program") {
        eprintln!("sample.program: {}", message.replace('\n', " | "));
        panic!("sample round-trips");
    }

    let program = parser::parse(source).expect("sample parses");
    let tree = rebuild(&expected_nodes(&program.steps), None);
    // Line 3 is the loop, line 4 the if inside it, line 5 the rm inside the if.
    let loop_node = tree
        .as_array()
        .and_then(|nodes| nodes.iter().find(|node| node["line"] == json!(3)))
        .expect("loop node at top level");
    let if_node = loop_node["children"]
        .as_array()
        .and_then(|nodes| nodes.iter().find(|node| node["line"] == json!(4)))
        .expect("if node inside the loop");
    let rm_under_if = if_node["children"]
        .as_array()
        .is_some_and(|nodes| nodes.iter().any(|node| node["line"] == json!(5)));
    assert!(rm_under_if, "the rm on line 5 sits under the if on line 4");
}

enum ExpectedFrame {
    Body {
        id: String,
        line: u64,
        body: Vec<Value>,
    },
    If {
        id: String,
        line: u64,
        body: Vec<Value>,
        otherwise: Option<Vec<Value>>,
        in_otherwise: bool,
    },
    Try {
        id: String,
        line: u64,
        body: Vec<Value>,
        catch: Option<Vec<Value>>,
        finally: Option<Vec<Value>>,
        clause: u8, // 0 = body, 1 = catch, 2 = finally
    },
}

fn push_expected_child(roots: &mut Vec<Value>, frames: &mut [ExpectedFrame], child: Value) {
    match frames.last_mut() {
        None => roots.push(child),
        Some(ExpectedFrame::Body { body, .. }) => body.push(child),
        Some(ExpectedFrame::If {
            body,
            otherwise,
            in_otherwise,
            ..
        }) => {
            if *in_otherwise {
                otherwise.get_or_insert_with(Vec::new).push(child);
            } else {
                body.push(child);
            }
        }
        Some(ExpectedFrame::Try {
            body,
            catch,
            finally,
            clause,
            ..
        }) => match clause {
            0 => body.push(child),
            1 => catch.get_or_insert_with(Vec::new).push(child),
            _ => finally.get_or_insert_with(Vec::new).push(child),
        },
    }
}

fn finish_expected_frame(frame: ExpectedFrame) -> Value {
    match frame {
        ExpectedFrame::Body { id, line, body } => {
            json!({"id": id, "line": line, "body": body})
        }
        ExpectedFrame::If {
            id,
            line,
            body,
            otherwise,
            ..
        } => {
            let mut node = json!({"id": id, "line": line, "body": body});
            if let Some(otherwise) = otherwise {
                node["otherwise"] = Value::Array(otherwise);
            }
            node
        }
        ExpectedFrame::Try {
            id,
            line,
            body,
            catch,
            finally,
            ..
        } => {
            let mut node = json!({"id": id, "line": line, "body": body});
            if let Some(catch) = catch {
                node["catch"] = Value::Array(catch);
            }
            if let Some(finally) = finally {
                node["finally"] = Value::Array(finally);
            }
            node
        }
    }
}

/// Independent parser-side nested tree matching `explain::explain_tree`'s shape.
fn expected_tree(steps: &[Step]) -> (Vec<Value>, BTreeSet<String>) {
    let ids = step_ids(steps);
    let top_ids: BTreeSet<String> = ids.iter().cloned().collect();
    let mut roots = Vec::new();
    let mut frames: Vec<ExpectedFrame> = Vec::new();
    let mut pending_interrupt_closes: Vec<usize> = Vec::new();
    let mut index = 0;
    while index < steps.len() {
        while let Some(pos) = pending_interrupt_closes
            .iter()
            .position(|&target| target <= index)
        {
            pending_interrupt_closes.swap_remove(pos);
            if matches!(frames.last(), Some(ExpectedFrame::Body { .. })) {
                if let Some(frame) = frames.pop() {
                    push_expected_child(&mut roots, &mut frames, finish_expected_frame(frame));
                }
            }
        }
        let step = &steps[index];
        let id = ids[index].clone();
        let line = step.line as u64;
        if let StepKind::CallProgram { end, .. } = &step.kind {
            if let Some(target) = index
                .checked_add(*end)
                .filter(|target| *target > index && *target <= steps.len())
            {
                push_expected_child(
                    &mut roots,
                    &mut frames,
                    json!({"id": id, "line": line, "body": []}),
                );
                index = target;
                continue;
            }
        }
        match &step.kind {
            StepKind::If { .. } | StepKind::IfCommand { .. } => {
                frames.push(ExpectedFrame::If {
                    id,
                    line,
                    body: Vec::new(),
                    otherwise: None,
                    in_otherwise: false,
                });
            }
            StepKind::Otherwise { .. } => {
                if let Some(ExpectedFrame::If {
                    otherwise,
                    in_otherwise,
                    ..
                }) = frames.last_mut()
                {
                    *in_otherwise = true;
                    otherwise.get_or_insert_with(Vec::new);
                }
            }
            StepKind::EndIf => {
                if matches!(frames.last(), Some(ExpectedFrame::If { .. })) {
                    if let Some(frame) = frames.pop() {
                        push_expected_child(&mut roots, &mut frames, finish_expected_frame(frame));
                    }
                }
            }
            StepKind::Loop { .. } | StepKind::TempScope { .. } | StepKind::CallProgram { .. } => {
                frames.push(ExpectedFrame::Body {
                    id,
                    line,
                    body: Vec::new(),
                });
            }
            StepKind::EndLoop { .. } | StepKind::EndTempScope { .. } | StepKind::EndCall => {
                if matches!(frames.last(), Some(ExpectedFrame::Body { .. })) {
                    if let Some(frame) = frames.pop() {
                        push_expected_child(&mut roots, &mut frames, finish_expected_frame(frame));
                    }
                }
            }
            StepKind::Try { .. } => {
                frames.push(ExpectedFrame::Try {
                    id,
                    line,
                    body: Vec::new(),
                    catch: None,
                    finally: None,
                    clause: 0,
                });
            }
            StepKind::Catch { .. } => {
                if let Some(ExpectedFrame::Try { catch, clause, .. }) = frames.last_mut() {
                    *clause = 1;
                    catch.get_or_insert_with(Vec::new);
                }
            }
            StepKind::Finally => {
                if let Some(ExpectedFrame::Try {
                    finally, clause, ..
                }) = frames.last_mut()
                {
                    *clause = 2;
                    finally.get_or_insert_with(Vec::new);
                }
            }
            StepKind::EndTry => {
                if matches!(frames.last(), Some(ExpectedFrame::Try { .. })) {
                    if let Some(frame) = frames.pop() {
                        push_expected_child(&mut roots, &mut frames, finish_expected_frame(frame));
                    }
                }
            }
            StepKind::OnInterrupt { end } => {
                let close_at = index.saturating_add(*end).min(steps.len());
                frames.push(ExpectedFrame::Body {
                    id,
                    line,
                    body: Vec::new(),
                });
                if close_at > index + 1 {
                    pending_interrupt_closes.push(close_at);
                } else if let Some(frame) = frames.pop() {
                    push_expected_child(&mut roots, &mut frames, finish_expected_frame(frame));
                }
            }
            _ => {
                push_expected_child(&mut roots, &mut frames, json!({"id": id, "line": line}));
            }
        }
        index += 1;
    }
    while let Some(frame) = frames.pop() {
        push_expected_child(&mut roots, &mut frames, finish_expected_frame(frame));
    }
    (roots, top_ids)
}

fn normalize_plan_tree(nodes: &[Value], top_ids: &BTreeSet<String>) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    let mut seen_ids: BTreeSet<String> = BTreeSet::new();
    for node in nodes {
        let Some(id) = node["id"].as_str() else {
            // Skip synthetic trigger rows (`listen_source`).
            continue;
        };
        if !top_ids.contains(id) {
            continue;
        }
        if !seen_ids.insert(id.to_owned()) {
            // Multi-row steps (`task_group`, `spawn_job`, `launch_detached`) share one id.
            continue;
        }
        let mut norm = json!({"id": id, "line": node["line"]});
        if let Some(body) = node.get("body").and_then(Value::as_array) {
            if id.starts_with("CallProgram:") {
                // `explain_tree` expands reusable definition bodies; the parser-only
                // reference tree inspects top-level `program.steps` without inlining.
                norm["body"] = Value::Array(Vec::new());
            } else {
                norm["body"] = Value::Array(normalize_plan_tree(body, top_ids));
            }
        }
        if let Some(otherwise) = node.get("otherwise").and_then(Value::as_array) {
            norm["otherwise"] = Value::Array(normalize_plan_tree(otherwise, top_ids));
        }
        if let Some(catch) = node.get("catch").and_then(Value::as_array) {
            norm["catch"] = Value::Array(normalize_plan_tree(catch, top_ids));
        }
        if let Some(finally) = node.get("finally").and_then(Value::as_array) {
            norm["finally"] = Value::Array(normalize_plan_tree(finally, top_ids));
        }
        out.push(norm);
    }
    out
}

fn check_program_tree(source: &str, label: &str) -> Result<(), String> {
    let program = parser::parse(source).map_err(|e| format!("{label}: parse: {e}"))?;
    let plan = explain::explain_tree(&program, &Registry::default(), label, &BTreeMap::new())
        .map_err(|e| format!("{label}: explain_tree: {e}"))?;
    let tree = plan["tree"]
        .as_array()
        .ok_or_else(|| format!("{label}: missing tree array"))?;
    let (expected, top_ids) = expected_tree(&program.steps);
    let actual = normalize_plan_tree(tree, &top_ids);
    if actual != expected {
        return Err(format!(
            "{label}: explain_tree hierarchy differs from parser AST\nexpected: {expected:?}\nactual: {actual:?}"
        ));
    }
    Ok(())
}

#[test]
fn every_example_tree_matches_parser_nesting() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples");
    let mut programs = Vec::new();
    example_programs(&root, &mut programs);
    programs.sort();
    assert!(!programs.is_empty(), "no example programs found");

    let mut mismatches = Vec::new();
    let mut checked = 0;
    for path in &programs {
        let label = path.display().to_string();
        let Ok(source) = std::fs::read_to_string(path) else {
            continue;
        };
        if parser::parse(&source).is_err() {
            continue;
        }
        checked += 1;
        if let Err(message) = check_program_tree(&source, &label) {
            mismatches.push(message);
        }
    }
    assert!(checked >= 40, "only {checked} examples parsed");
    assert!(
        mismatches.is_empty(),
        "{} of {checked} example trees differ from the parser AST:\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
}

#[test]
fn tree_round_trips_otherwise_if_and_try_catch_finally() {
    let source = "accept mode as text with default \"x\"
for each item in [\"a\", \"b\"]
  if mode is \"a\"
    run \"echo\" with arguments [item]
  otherwise if mode is not \"b\"
    try
      repeat 2 times
        run \"printf\" with arguments [\"%s\", item]
    catch err
      run \"echo\" with arguments [\"err\"]
    finally
      run \"echo\" with arguments [\"fin\"]
  otherwise
    run \"echo\" with arguments [\"fallback\"]
";
    check_program_tree(source, "branches.program").expect("nested tree round-trips");
}
