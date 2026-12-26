use super::plan::{
    value_schema_from_output, BufferPolicy, EdgeSpec, GraphNode, GraphNodeKind, GraphPlan, PortRef,
    PortSchema,
};
use crate::ast::{Connection, Invocation, StepKind};
use crate::contracts::{
    Lifecycle, OutputEncoding, OutputType, PortDelivery, Sensitivity, ValueSchema,
};
use crate::diagnostics::{self, Diagnostic, SourceSpan};
use crate::manifest::{Manifest, Registry};
use crate::parser;
use anyhow::{anyhow, bail, Context, Result};
use std::collections::{BTreeMap, BTreeSet};

/// A graph syntax or validation error with its position and a stable code from
/// `diagnostics::CODES`.
///
/// `message` is the text `parse` returns in `{:#}` form. `line` is 1-based and
/// `column` is the 1-based character column when the parser knows the failing token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetailedError {
    pub code: &'static str,
    pub line: usize,
    pub column: Option<usize>,
    pub message: String,
    outer: Option<String>,
}

impl DetailedError {
    fn new(code: &'static str, line: usize, column: Option<usize>, message: String) -> Self {
        Self {
            code,
            line,
            column,
            message,
            outer: None,
        }
    }

    fn with_layer(mut self, layer: impl Into<String>) -> Self {
        let layer = layer.into();
        self.message = format!("{layer}: {}", self.message);
        self.outer = Some(layer);
        self
    }

    fn from_anyhow(
        code: &'static str,
        line: usize,
        column: Option<usize>,
        error: anyhow::Error,
    ) -> Self {
        let message = format!("{error:#}");
        let detected_line = if line != 0 {
            line
        } else {
            message_line(&message).unwrap_or(0)
        };
        let detected_code = if error
            .downcast_ref::<parser::LocatedParseError>()
            .and_then(parser::LocatedParseError::source_range)
            .is_some()
        {
            "parse.lexical"
        } else {
            code
        };
        Self::new(detected_code, detected_line, column, message)
    }

    fn into_anyhow(self) -> anyhow::Error {
        match self.outer {
            Some(layer) => {
                let cause = self
                    .message
                    .strip_prefix(layer.as_str())
                    .and_then(|rest| rest.strip_prefix(": "))
                    .unwrap_or(&self.message)
                    .to_owned();
                anyhow::Error::msg(cause).context(layer)
            }
            None => anyhow::Error::msg(self.message),
        }
    }
}

impl std::fmt::Display for DetailedError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for DetailedError {}

fn column_of(text: &str, offset: usize) -> usize {
    text.get(..offset)
        .map_or(offset + 1, |prefix| prefix.chars().count() + 1)
}

fn first_column(source: &str, line_number: usize) -> Option<usize> {
    if line_number == 0 {
        return None;
    }
    let raw = source.lines().nth(line_number - 1)?;
    let ws = raw.bytes().take_while(|b| b.is_ascii_whitespace()).count();
    Some(column_of(raw, ws))
}

fn message_line(message: &str) -> Option<usize> {
    message.match_indices("line ").find_map(|(index, _)| {
        let rest = &message[index + "line ".len()..];
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        (digits > 0 && rest[digits..].starts_with(':'))
            .then(|| rest[..digits].parse().ok())
            .flatten()
    })
}

fn classify_code(message: &str, fallback: &'static str) -> &'static str {
    if message.contains("tabs are not allowed") || message.contains("indentation") {
        "parse.indentation"
    } else if message.contains("unterminated") || message.contains("invalid escape") {
        "parse.lexical"
    } else if message.contains("duplicate") {
        "check.duplicate_name"
    } else if message.contains("unknown applet") {
        "applet.unknown"
    } else if message.contains("must be greater than zero")
        || message.contains("must be positive")
        || message.contains("too large")
        || message.contains("exceeds")
        || message.contains("too many")
    {
        "check.range"
    } else {
        fallback
    }
}

fn located_column(source: &str, line_number: usize, error: &anyhow::Error) -> Option<usize> {
    let range = error
        .downcast_ref::<parser::LocatedParseError>()
        .and_then(parser::LocatedParseError::source_range)?;
    let raw = source.lines().nth(line_number.checked_sub(1)?)?;
    Some(column_of(raw, range.start))
}

/// Return true when the first non-input source statement is a graph declaration.
pub fn is_graph(source: &str) -> bool {
    let Ok(mut lines) = parser::logical_lines(source) else {
        return false;
    };
    if parser::take_language_version(&mut lines).is_err() {
        return false;
    }
    for statement in lines {
        let line = statement.text.trim();
        if line.is_empty() || parser::is_input_header(line) {
            continue;
        }
        return line.starts_with("graph ");
    }
    false
}

/// Parse a readable graph block and resolve applet port contracts without
/// launching applets or opening external resources.
pub fn parse(source: &str, registry: &Registry) -> Result<GraphPlan> {
    parse_detailed(source, registry).map_err(DetailedError::into_anyhow)
}

/// `parse` with each error's stable code, 1-based line, and optional 1-based column.
/// The message matches the `{:#}` text returned by [`parse`].
pub fn parse_detailed(source: &str, registry: &Registry) -> Result<GraphPlan, DetailedError> {
    let mut graph: Option<GraphPlan> = None;
    let mut saw_end = false;
    let mut pending_edges = Vec::new();
    let mut inputs = Vec::new();
    let mut saw_node_or_edge = false;
    let mut lines = parser::logical_lines(source).map_err(|error| {
        let message = format!("{error:#}");
        let line = message_line(&message).unwrap_or(1);
        let column = located_column(source, line, &error).or_else(|| first_column(source, line));
        let code = classify_code(&message, "parse.syntax");
        DetailedError::from_anyhow(code, line, column, error)
    })?;
    parser::take_language_version(&mut lines).map_err(|error| {
        let message = format!("{error:#}");
        let line = message_line(&message).unwrap_or(1);
        let column = first_column(source, line);
        let code = classify_code(&message, "parse.syntax");
        DetailedError::from_anyhow(code, line, column, error)
    })?;
    let mut index = 0usize;

    while index < lines.len() {
        let statement = &lines[index];
        let line_number = statement.number;
        index += 1;
        let line = statement.text.trim();
        let line_col = first_column(source, line_number);
        let at = |code: &'static str, message: String| {
            DetailedError::new(code, line_number, line_col, message)
        };
        if line.is_empty() {
            continue;
        }
        if line.split_ascii_whitespace().next() == Some("execute") {
            return Err(at(
                "parse.syntax",
                format!("line {line_number}: the `execute N` version marker must be the first statement"),
            ));
        }
        if graph.is_none() {
            if parser::is_input_header(line) {
                let mut declaration = parser::parse(line).map_err(|error| {
                    let is_lexical = error
                        .downcast_ref::<parser::LocatedParseError>()
                        .and_then(parser::LocatedParseError::source_range)
                        .is_some();
                    let col = located_column(source, line_number, &error).or(line_col);
                    let wrapped = graph_parse_error(error, line_number);
                    let message = format!("{wrapped:#}");
                    let code = if is_lexical {
                        "parse.lexical"
                    } else {
                        classify_code(&message, "parse.syntax")
                    };
                    DetailedError::from_anyhow(code, line_number, col, wrapped)
                })?;
                if !declaration.steps.is_empty() || declaration.inputs.len() != 1 {
                    return Err(at(
                        "parse.syntax",
                        format!("line {line_number}: expected one top-level input declaration"),
                    ));
                }
                let mut input = declaration.inputs.remove(0);
                input.line = line_number;
                inputs.push(input);
                continue;
            }
            let words = line.split_whitespace().collect::<Vec<_>>();
            if words.len() != 2 || words[0] != "graph" || !identifier(words[1]) {
                return Err(at(
                    "parse.syntax",
                    format!("line {line_number}: expected `graph <name>`"),
                ));
            }
            let mut plan = GraphPlan::new(words[1]);
            plan.set_input_declarations(std::mem::take(&mut inputs))
                .map_err(|error| {
                    let message = format!("{error:#}");
                    let code = classify_code(&message, "parse.syntax");
                    DetailedError::from_anyhow(code, line_number, line_col, error)
                        .with_layer(format!("line {line_number}: invalid graph input interface"))
                })?;
            graph = Some(plan);
            continue;
        }
        if saw_end {
            return Err(at(
                "parse.syntax",
                format!("line {line_number}: statements cannot follow `end graph`"),
            ));
        }
        if line == "end graph" {
            saw_end = true;
            continue;
        }
        if line.starts_with("bind ") {
            let mut edge = parse_edge(line, line_number).map_err(|error| {
                let message = format!("{error:#}");
                let code = classify_code(&message, "parse.syntax");
                let column = edge_error_column(source, line_number, &message).or(line_col);
                DetailedError::from_anyhow(code, line_number, column, error)
            })?;
            edge.line = Some(line_number);
            pending_edges.push(edge);
            saw_node_or_edge = true;
            continue;
        }
        if let Some(body) = line.strip_prefix("emit result from ") {
            let words = body.split_whitespace().collect::<Vec<_>>();
            let [node, "to", event_port] = words.as_slice() else {
                return Err(at(
                    "parse.syntax",
                    format!(
                        "line {line_number}: expected `emit result from <node> to <event_port>`"
                    ),
                ));
            };
            if !identifier(node) || !identifier(event_port) {
                return Err(at(
                    "parse.syntax",
                    format!("line {line_number}: invalid result projection node or event port"),
                ));
            }
            graph
                .as_mut()
                .expect("graph header was parsed")
                .project_result_event(node, event_port, line_number)
                .map_err(|error| {
                    let message = format!("{error:#}");
                    let code = classify_code(&message, "parse.syntax");
                    DetailedError::from_anyhow(code, line_number, line_col, error)
                })?;
            continue;
        }
        if line.starts_with("run ") {
            let mut program = parser::parse(line).map_err(|error| {
                let is_lexical = error
                    .downcast_ref::<parser::LocatedParseError>()
                    .and_then(parser::LocatedParseError::source_range)
                    .is_some();
                let col = located_column(source, line_number, &error).or(line_col);
                let wrapped = graph_parse_error(error, line_number);
                let message = format!("{wrapped:#}");
                let code = if is_lexical {
                    "parse.lexical"
                } else {
                    classify_code(&message, "parse.syntax")
                };
                DetailedError::from_anyhow(code, line_number, col, wrapped)
            })?;
            if program.steps.len() != 1 {
                return Err(at(
                    "parse.syntax",
                    format!("line {line_number}: a graph `run` must declare one applet invocation"),
                ));
            }
            let step = program.steps.remove(0);
            let StepKind::Invoke {
                mut call,
                connection: Connection::Start,
            } = step.kind
            else {
                return Err(at(
                    "parse.syntax",
                    format!("line {line_number}: graph nodes use `run <applet> ... as <node>`"),
                ));
            };
            let id = call.binding.take().ok_or_else(|| {
                at(
                    "parse.syntax",
                    format!("line {line_number}: graph applet needs `as <node>`"),
                )
            })?;
            if call.retry.is_some() {
                return Err(at(
                    "parse.syntax",
                    format!("line {line_number}: graph nodes do not accept `and retry`"),
                ));
            }
            if call.cache || call.status_binding.is_some() || call.result_binding.is_some() {
                return Err(at(
                    "parse.syntax",
                    format!("line {line_number}: graph nodes do not accept finite cache/status/result suffixes"),
                ));
            }
            let manifest = registry.resolve_call(&call).map_err(|error| {
                let message = format!("{error:#}");
                let code = classify_code(&message, "applet.unknown");
                DetailedError::from_anyhow(code, line_number, line_col, error)
                    .with_layer(format!("line {line_number}"))
            })?;
            let node = node_for_call(id, call, manifest, line_number).map_err(|error| {
                let message = format!("{error:#}");
                let code = classify_code(&message, "parse.syntax");
                DetailedError::from_anyhow(code, line_number, line_col, error)
            })?;
            graph
                .as_mut()
                .expect("graph header was parsed")
                .add_node(node)
                .map_err(|error| {
                    let message = format!("{error:#}");
                    let code = classify_code(&message, "parse.syntax");
                    DetailedError::new(
                        code,
                        line_number,
                        line_col,
                        format!("line {line_number}: {message}"),
                    )
                })?;
            saw_node_or_edge = true;
            continue;
        }
        if let Some(body) = line.strip_prefix("every ") {
            let (interval, id) = split_graph_binding(body).map_err(|error| {
                let message = format!("{error:#}");
                let code = classify_code(&message, "parse.syntax");
                DetailedError::from_anyhow(code, line_number, line_col, error)
                    .with_layer(format!("line {line_number}"))
            })?;
            if interval.split_whitespace().next().is_some_and(|value| {
                graph.as_ref().is_some_and(|plan| {
                    plan.input_declarations()
                        .iter()
                        .any(|input| input.name == value)
                })
            }) {
                return Err(at(
                    "parse.syntax",
                    format!(
                        "line {line_number}: graph inputs can be used only in applet parameters; timer intervals must be literal"
                    ),
                ));
            }
            let interval_ms = parse_interval_ms(&interval, line_number).map_err(|error| {
                let message = format!("{error:#}");
                let code = classify_code(&message, "parse.syntax");
                DetailedError::from_anyhow(code, line_number, line_col, error)
            })?;
            let node = timer_node(id, interval_ms, line_number);
            graph
                .as_mut()
                .expect("graph header was parsed")
                .add_node(node)
                .map_err(|error| {
                    let message = format!("{error:#}");
                    let code = classify_code(&message, "parse.syntax");
                    DetailedError::new(
                        code,
                        line_number,
                        line_col,
                        format!("line {line_number}: {message}"),
                    )
                })?;
            saw_node_or_edge = true;
            continue;
        }
        if let Some(body) = line.strip_prefix("listen to ") {
            let (source_phrase, id) = split_graph_binding(body).map_err(|error| {
                let message = format!("{error:#}");
                let code = classify_code(&message, "parse.syntax");
                DetailedError::from_anyhow(code, line_number, line_col, error)
                    .with_layer(format!("line {line_number}"))
            })?;
            let source = if source_phrase == "stdin" {
                crate::ast::ListenSource::Stdin
            } else {
                let mut parsed =
                    parser::parse(&format!("run {source_phrase}")).map_err(|error| {
                        let col = located_column(source, line_number, &error).or(line_col);
                        DetailedError::new(
                            if error
                                .downcast_ref::<parser::LocatedParseError>()
                                .and_then(parser::LocatedParseError::source_range)
                                .is_some()
                            {
                                "parse.lexical"
                            } else {
                                "parse.syntax"
                            },
                            line_number,
                            col,
                            format!("line {line_number}: invalid listener source: {error:#}"),
                        )
                    })?;
                if parsed.steps.len() != 1 {
                    return Err(at(
                        "parse.syntax",
                        format!(
                            "line {line_number}: listener source must be one applet invocation"
                        ),
                    ));
                }
                let crate::ast::StepKind::Invoke {
                    call,
                    connection: crate::ast::Connection::Start,
                } = parsed.steps.remove(0).kind
                else {
                    return Err(at(
                        "parse.syntax",
                        format!(
                            "line {line_number}: listener source must be one applet invocation"
                        ),
                    ));
                };
                if call.retry.is_some() {
                    return Err(at(
                        "parse.syntax",
                        format!("line {line_number}: listener sources do not accept `and retry`"),
                    ));
                }
                if call.binding.is_some()
                    || call.status_binding.is_some()
                    || call.result_binding.is_some()
                    || call.cache
                {
                    return Err(at(
                        "parse.syntax",
                        format!("line {line_number}: listener source cannot bind output/status/result or use cache"),
                    ));
                }
                registry.resolve_call(&call).map_err(|error| {
                    let message = format!("{error:#}");
                    let code = classify_code(&message, "applet.unknown");
                    DetailedError::from_anyhow(code, line_number, line_col, error)
                        .with_layer(format!("line {line_number}: resolving listener source"))
                })?;
                crate::ast::ListenSource::Applet(call)
            };
            let node = listener_node(id, source, registry, line_number).map_err(|error| {
                let message = format!("{error:#}");
                let code = classify_code(&message, "parse.syntax");
                DetailedError::from_anyhow(code, line_number, line_col, error)
            })?;
            graph
                .as_mut()
                .expect("graph header was parsed")
                .add_node(node)
                .map_err(|error| {
                    let message = format!("{error:#}");
                    let code = classify_code(&message, "parse.syntax");
                    DetailedError::new(
                        code,
                        line_number,
                        line_col,
                        format!("line {line_number}: {message}"),
                    )
                })?;
            saw_node_or_edge = true;
            continue;
        }
        if let Some(body) = line.strip_prefix("render ") {
            let (render_source, id) = split_graph_binding(body).map_err(|error| {
                let message = format!("{error:#}");
                let code = classify_code(&message, "parse.syntax");
                DetailedError::from_anyhow(code, line_number, line_col, error)
                    .with_layer(format!("line {line_number}"))
            })?;
            let (backend, initial_properties) = parse_renderer_source(&render_source, line_number)
                .map_err(|error| {
                    let message = format!("{error:#}");
                    let code = classify_code(&message, "parse.syntax");
                    DetailedError::from_anyhow(code, line_number, line_col, error)
                })?;
            let node = renderer_node(id.clone(), &backend, line_number).map_err(|error| {
                let message = format!("{error:#}");
                let code = classify_code(&message, "parse.syntax");
                DetailedError::from_anyhow(code, line_number, line_col, error)
            })?;
            graph
                .as_mut()
                .expect("graph header was parsed")
                .add_node(node)
                .map_err(|error| {
                    let message = format!("{error:#}");
                    let code = classify_code(&message, "parse.syntax");
                    DetailedError::new(
                        code,
                        line_number,
                        line_col,
                        format!("line {line_number}: {message}"),
                    )
                })?;
            if let Some(properties) = initial_properties {
                graph
                    .as_mut()
                    .expect("graph header was parsed")
                    .add_initial_input(id, "properties", properties)
                    .map_err(|error| {
                        let message = format!("{error:#}");
                        let code = classify_code(&message, "parse.syntax");
                        DetailedError::new(
                            code,
                            line_number,
                            line_col,
                            format!("line {line_number}: {message}"),
                        )
                    })?;
            }
            saw_node_or_edge = true;
            continue;
        }
        if let Some(body) = line.strip_prefix("stream from ") {
            let (source_phrase, id) = split_graph_binding(body).map_err(|error| {
                let message = format!("{error:#}");
                let code = classify_code(&message, "parse.syntax");
                DetailedError::from_anyhow(code, line_number, line_col, error)
                    .with_layer(format!("line {line_number}"))
            })?;
            let mut stream_source = format!("stream from {source_phrase}\n");
            let mut saw_sink = false;
            while index < lines.len() {
                let directive = lines[index].text.trim();
                if directive.is_empty() {
                    stream_source.push('\n');
                    index += 1;
                    continue;
                }
                if directive == "show each line" {
                    stream_source.push_str("show each line\n");
                    saw_sink = true;
                    index += 1;
                    break;
                }
                if directive.starts_with("pipe to ") || directive.starts_with("take ") {
                    stream_source.push_str(directive);
                    stream_source.push('\n');
                    index += 1;
                    continue;
                }
                break;
            }
            if !saw_sink {
                return Err(at(
                    "parse.syntax",
                    format!(
                        "line {line_number}: graph stream requires final `show each line` before the next graph statement"
                    ),
                ));
            }
            let stream = crate::stream::parse_detailed(&stream_source).map_err(|error| {
                let err_line = line_number + error.line.saturating_sub(1);
                DetailedError::new(error.code, err_line, error.column, error.message)
                    .with_layer(format!("line {line_number}: parsing graph stream"))
            })?;
            if stream.pipeline.steps.iter().any(|step| match &step.kind {
                StepKind::Invoke { call, .. } => call.parameters.values().any(value_has_reference),
                _ => false,
            }) {
                return Err(at(
                    "parse.syntax",
                    format!(
                        "line {line_number}: graph inputs can be used only in `run` applet parameters; native stream parameters must be literal"
                    ),
                ));
            }
            crate::stream::validate(&stream, registry).map_err(|error| {
                let message = format!("{error:#}");
                let code = classify_code(&message, "parse.syntax");
                DetailedError::from_anyhow(code, line_number, line_col, error)
                    .with_layer(format!("line {line_number}: validating graph stream"))
            })?;
            let calls = stream
                .pipeline
                .steps
                .iter()
                .filter_map(|step| match &step.kind {
                    StepKind::Invoke { call, .. } => Some(call.clone()),
                    _ => None,
                })
                .collect();
            let node = native_stream_node(id, stream_source, calls, registry, line_number)
                .map_err(|error| {
                    let message = format!("{error:#}");
                    let code = classify_code(&message, "parse.syntax");
                    DetailedError::from_anyhow(code, line_number, line_col, error)
                })?;
            graph
                .as_mut()
                .expect("graph header was parsed")
                .add_node(node)
                .map_err(|error| {
                    let message = format!("{error:#}");
                    let code = classify_code(&message, "parse.syntax");
                    DetailedError::new(
                        code,
                        line_number,
                        line_col,
                        format!("line {line_number}: {message}"),
                    )
                })?;
            saw_node_or_edge = true;
            continue;
        }
        return Err(at(
            "parse.syntax",
            format!(
                "line {line_number}: expected `run ... as <node>`, `emit result from <node> to <event_port>`, `stream from ... as <node>`, `listen to ... as <node>`, `every ... as <node>`, `render quickshell|tui:<component> as <node>`, `bind <node.port> to <node.port>`, or `end graph`"
            ),
        ));
    }

    if graph.is_none() {
        return Err(DetailedError::new(
            "parse.syntax",
            1,
            None,
            "graph source is empty".to_owned(),
        ));
    }
    if !saw_end {
        let last_line = source.lines().count().max(1);
        return Err(DetailedError::new(
            "parse.syntax",
            last_line,
            None,
            format!(
                "graph {:?} is missing `end graph`",
                graph.as_ref().unwrap().name
            ),
        ));
    }
    if !saw_node_or_edge || graph.as_ref().unwrap().nodes().is_empty() {
        return Err(DetailedError::new(
            "parse.syntax",
            1,
            None,
            "graph must contain at least one `run` node".to_owned(),
        ));
    }
    let mut graph = graph.expect("header required");
    for edge in pending_edges {
        graph.add_edge(edge);
    }
    graph.validate_with_registry(registry).map_err(|error| {
        let message = format!("{error:#}");
        let line = message_line(&message).unwrap_or(1);
        let column = first_column(source, line);
        let code = classify_code(&message, "parse.syntax");
        DetailedError::from_anyhow(code, line, column, error)
    })?;
    Ok(graph)
}

fn edge_error_column(source: &str, line_number: usize, message: &str) -> Option<usize> {
    let raw = source.lines().nth(line_number.checked_sub(1)?)?;
    if message.contains("edge policy") {
        let offset = raw.find("capacity ")?;
        let after = raw.get(offset + "capacity ".len()..)?;
        let num_end = after.find(char::is_whitespace)?;
        let policy = after.get(num_end..)?.trim_start();
        let policy_offset = raw.len() - policy.len();
        return Some(column_of(raw, policy_offset));
    }
    if message.contains("queue capacity") {
        let offset = raw.find("capacity ")?;
        let after = raw.get(offset + "capacity ".len()..)?;
        let trimmed = after.trim_start();
        let num_offset = raw.len() - trimmed.len();
        return Some(column_of(raw, num_offset));
    }
    None
}

struct GraphSpanRewrite {
    line: usize,
    norm_prefix_cols: usize,
    src_prefix_cols: usize,
}

/// Static applet and parameter diagnostics for invocations inside a graph file.
///
/// Inspects `run`, `listen to <applet>`, `stream from <applet>`, and stream `pipe to`
/// stages directly from logical lines so unknown applets and parameter errors are
/// still reported when [`parse`] fails on resolution or contract validation.
/// Reuses [`diagnostics::analyze_source`] so codes, messages, and suggested fixes
/// match finite programs, with spans mapped back to the graph source.
pub fn parameter_diagnostics(source: &str, registry: &Registry) -> Vec<Diagnostic> {
    let Ok(mut lines) = parser::logical_lines(source) else {
        return Vec::new();
    };
    if parser::take_language_version(&mut lines).is_err() {
        return Vec::new();
    }

    let raw_lines: Vec<&str> = source.split('\n').collect();
    let total_lines = raw_lines.len();
    let mut header_accept_lines: Vec<(usize, String)> = Vec::new();
    let mut saw_graph_header = false;
    let mut saw_end = false;
    let mut found = Vec::new();

    let run_unit = |unit_lines: Vec<(usize, String)>,
                    rewrites: Vec<GraphSpanRewrite>,
                    accepts: &[(usize, String)],
                    out: &mut Vec<Diagnostic>| {
        let mut by_line: BTreeMap<usize, String> = BTreeMap::new();
        for (line_no, text) in accepts {
            by_line.insert(*line_no, text.clone());
        }
        for (line_no, text) in unit_lines {
            by_line.insert(line_no, text);
        }
        let mut normalized = String::new();
        for line_no in 1..=total_lines {
            if let Some(text) = by_line.get(&line_no) {
                normalized.push_str(text);
            }
            normalized.push('\n');
        }
        let mut unit_diags = diagnostics::analyze_source(&normalized, registry);
        unit_diags.retain(|diagnostic| {
            diagnostic.code == "applet.unknown" || diagnostic.code.starts_with("applet.parameter.")
        });
        for diagnostic in &mut unit_diags {
            apply_graph_span(source, &rewrites, &mut diagnostic.span);
            for fix in &mut diagnostic.fixes {
                for edit in &mut fix.edits {
                    apply_graph_span(source, &rewrites, &mut edit.span);
                }
            }
            diagnostic.related.clear();
        }
        out.extend(unit_diags);
    };

    let mut index = 0usize;
    while index < lines.len() {
        let statement = &lines[index];
        let line_number = statement.number;
        let next_start = lines
            .get(index + 1)
            .map_or(total_lines + 1, |next| next.number);
        let text = statement.text.trim();
        index += 1;
        if text.is_empty() {
            continue;
        }
        if !saw_graph_header {
            if parser::is_input_header(text) {
                header_accept_lines.push((line_number, text.to_owned()));
                continue;
            }
            let words = text.split_whitespace().collect::<Vec<_>>();
            if words.len() != 2 || words[0] != "graph" || !identifier(words[1]) {
                return Vec::new();
            }
            saw_graph_header = true;
            continue;
        }
        if saw_end {
            break;
        }
        if text == "end graph" {
            saw_end = true;
            continue;
        }
        if text.starts_with("run ") {
            let (unit_lines, rewrite) =
                build_invocation_lines(&raw_lines, line_number, next_start, "run ", "run ", true);
            run_unit(unit_lines, vec![rewrite], &header_accept_lines, &mut found);
            continue;
        }
        if let Some(body) = text.strip_prefix("listen to ") {
            if let Ok((source_phrase, _)) = split_graph_binding(body) {
                if source_phrase != "stdin" {
                    let (unit_lines, rewrite) = build_invocation_lines(
                        &raw_lines,
                        line_number,
                        next_start,
                        "listen to ",
                        "run ",
                        true,
                    );
                    run_unit(unit_lines, vec![rewrite], &header_accept_lines, &mut found);
                }
            }
            continue;
        }
        if text.starts_with("stream from ") {
            let (mut unit_lines, first_rewrite) = build_invocation_lines(
                &raw_lines,
                line_number,
                next_start,
                "stream from ",
                "run ",
                true,
            );
            let mut rewrites = vec![first_rewrite];
            while index < lines.len() {
                let directive_stmt = &lines[index];
                let directive_line = directive_stmt.number;
                let directive_next = lines
                    .get(index + 1)
                    .map_or(total_lines + 1, |next| next.number);
                let directive = directive_stmt.text.trim();
                if directive.is_empty() {
                    index += 1;
                    continue;
                }
                if directive == "show each line" {
                    index += 1;
                    break;
                }
                if directive.starts_with("pipe to ") {
                    let (stage_lines, stage_rewrite) = build_invocation_lines(
                        &raw_lines,
                        directive_line,
                        directive_next,
                        "pipe to ",
                        "pipe to ",
                        false,
                    );
                    unit_lines.extend(stage_lines);
                    rewrites.push(stage_rewrite);
                    index += 1;
                    continue;
                }
                if directive.starts_with("take ") {
                    index += 1;
                    continue;
                }
                break;
            }
            run_unit(unit_lines, rewrites, &[], &mut found);
        }
    }

    found.sort_by(|left, right| {
        left.span
            .line
            .cmp(&right.span.line)
            .then_with(|| left.span.column.cmp(&right.span.column))
            .then_with(|| left.code.cmp(&right.code))
            .then_with(|| left.message.cmp(&right.message))
    });
    found
}

fn build_invocation_lines(
    raw_lines: &[&str],
    start_line: usize,
    next_start_line: usize,
    src_keyword: &str,
    norm_keyword: &str,
    strip_binding: bool,
) -> (Vec<(usize, String)>, GraphSpanRewrite) {
    let mut lines = Vec::new();
    let end_line = next_start_line.saturating_sub(1).min(raw_lines.len());
    let first_raw = raw_lines
        .get(start_line.saturating_sub(1))
        .copied()
        .unwrap_or("");
    let indent_len = first_raw.len() - first_raw.trim_start().len();
    let indent_cols = first_raw[..indent_len].chars().count();
    let src_after_indent = &first_raw[indent_len..];
    let (src_prefix_cols, norm_prefix_cols, mut first_norm) =
        if let Some(rest) = src_after_indent.strip_prefix(src_keyword) {
            (
                indent_cols + src_keyword.chars().count(),
                norm_keyword.chars().count(),
                format!("{norm_keyword}{rest}"),
            )
        } else {
            (indent_cols, 0, src_after_indent.to_owned())
        };

    // Keep continuation lines verbatim so byte/column offsets inside multi-line
    // literals match the original graph source 1-to-1.
    let last_content_line = (start_line..=end_line)
        .rev()
        .find(|line_no| {
            raw_lines
                .get(line_no.saturating_sub(1))
                .is_some_and(|raw| !parser::strip_comment(raw).trim().is_empty())
        })
        .unwrap_or(start_line);

    if start_line == last_content_line && strip_binding {
        first_norm = strip_trailing_as_binding(&first_norm);
    }
    lines.push((start_line, first_norm));

    for line_no in (start_line + 1)..=end_line {
        let raw = raw_lines
            .get(line_no.saturating_sub(1))
            .copied()
            .unwrap_or("");
        let text = if line_no == last_content_line && strip_binding {
            strip_trailing_as_binding(raw)
        } else {
            raw.to_owned()
        };
        lines.push((line_no, text));
    }

    (
        lines,
        GraphSpanRewrite {
            line: start_line,
            norm_prefix_cols,
            src_prefix_cols,
        },
    )
}

fn strip_trailing_as_binding(line: &str) -> String {
    let uncommented = parser::strip_comment(line);
    let comment = &line[uncommented.len()..];
    let Ok(tokens) = parser::tokenize(uncommented) else {
        return line.to_owned();
    };
    let [.., parser::Token::Word("as"), parser::Token::Word(binding)] = tokens.as_slice() else {
        return line.to_owned();
    };
    if !identifier(binding) {
        return line.to_owned();
    }
    let as_offset = match &tokens[tokens.len() - 2] {
        parser::Token::Word(word) => word.as_ptr() as usize - uncommented.as_ptr() as usize,
        _ => return line.to_owned(),
    };
    let prefix = uncommented[..as_offset].trim_end();
    format!("{prefix}{comment}")
}

fn apply_graph_span(source: &str, rewrites: &[GraphSpanRewrite], span: &mut SourceSpan) {
    let map_pos = |line: usize, column: usize| -> (usize, usize) {
        let col = if let Some(rewrite) = rewrites.iter().find(|r| r.line == line) {
            if column > rewrite.norm_prefix_cols {
                column - rewrite.norm_prefix_cols + rewrite.src_prefix_cols
            } else {
                rewrite.src_prefix_cols.max(1)
            }
        } else {
            column
        };
        let byte = byte_offset_of(source, line, col);
        (col, byte)
    };
    let (col, start_byte) = map_pos(span.line, span.column);
    let (end_col, end_byte) = map_pos(span.end_line, span.end_column);
    span.column = col;
    span.start_byte = start_byte;
    span.end_column = end_col;
    span.end_byte = end_byte;
}

fn byte_offset_of(source: &str, line: usize, column: usize) -> usize {
    let mut line_start = 0;
    for (index, text) in source.split('\n').enumerate() {
        if index + 1 == line {
            let within = text
                .char_indices()
                .nth(column.saturating_sub(1))
                .map_or(text.len(), |(offset, _)| offset);
            return line_start + within;
        }
        line_start += text.len() + 1;
    }
    source.len()
}

fn graph_parse_error(error: anyhow::Error, line_number: usize) -> anyhow::Error {
    let message = error.to_string();
    let message = message.strip_prefix("line 1: ").unwrap_or(&message);
    anyhow!("line {line_number}: {message}")
}

fn split_graph_binding(source: &str) -> Result<(String, String)> {
    let tokens = parser::tokenize(source)?;
    let [.., parser::Token::Word("as"), parser::Token::Word(binding)] = tokens.as_slice() else {
        bail!("expected a trailing `as <node>` binding");
    };
    if !identifier(binding) {
        bail!("invalid graph node name {binding:?}");
    }
    let as_offset = match &tokens[tokens.len() - 2] {
        parser::Token::Word(word) => word.as_ptr() as usize - source.as_ptr() as usize,
        _ => unreachable!("matched an `as` word token"),
    };
    let phrase = source[..as_offset].trim_end();
    if phrase.is_empty() {
        bail!("graph node source is empty");
    }
    Ok((phrase.to_owned(), (*binding).to_owned()))
}

fn parse_interval_ms(interval: &str, line: usize) -> Result<u64> {
    let words = interval.split_whitespace().collect::<Vec<_>>();
    if words.len() != 2 {
        bail!(
            "line {line}: expected `every <positive integer> <milliseconds|seconds|minutes|hours> as <node>`"
        );
    }
    let amount = words[0]
        .parse::<u64>()
        .map_err(|_| anyhow!("line {line}: interval must be a positive integer"))?;
    if amount == 0 {
        bail!("line {line}: interval must be greater than zero");
    }
    let factor = match words[1] {
        "millisecond" | "milliseconds" => 1,
        "second" | "seconds" => 1_000,
        "minute" | "minutes" => 60_000,
        "hour" | "hours" => 3_600_000,
        unit => bail!("line {line}: unsupported interval unit {unit:?}"),
    };
    amount
        .checked_mul(factor)
        .ok_or_else(|| anyhow!("line {line}: interval is too large"))
}

fn timer_node(id: String, interval_ms: u64, line: usize) -> GraphNode {
    GraphNode {
        id,
        kind: GraphNodeKind::Timer { interval_ms },
        inputs: BTreeMap::new(),
        outputs: BTreeMap::new(),
        events: BTreeMap::from([(
            "tick".into(),
            PortSchema::events(leaf_schema(OutputType::Integer)),
        )]),
        line: Some(line),
    }
}

fn listener_node(
    id: String,
    source: crate::ast::ListenSource,
    registry: &Registry,
    line: usize,
) -> Result<GraphNode> {
    let events = match &source {
        crate::ast::ListenSource::Stdin => BTreeMap::from([(
            "line".into(),
            PortSchema::events(leaf_schema(OutputType::Bytes)),
        )]),
        crate::ast::ListenSource::Applet(call) => {
            let manifest = registry.resolve_call(call)?;
            if manifest.execution_backend() == crate::contracts::AppletBackend::Remote {
                let ports = manifest
                    .ports()
                    .context("remote listener requires declared event ports")?;
                if ports.events.is_empty() {
                    bail!(
                        "line {line}: remote listener applet {:?} declares no event ports",
                        manifest.name
                    );
                }
                ports
                    .events
                    .iter()
                    .map(|(name, port)| (name.clone(), PortSchema::from_applet(port, false)))
                    .collect()
            } else {
                BTreeMap::from([(
                    "line".into(),
                    PortSchema::events(leaf_schema(OutputType::Bytes)),
                )])
            }
        }
    };
    Ok(GraphNode {
        id,
        kind: GraphNodeKind::Listener {
            source,
            binding: "line".into(),
        },
        inputs: BTreeMap::new(),
        outputs: BTreeMap::new(),
        events,
        line: Some(line),
    })
}

fn native_stream_node(
    id: String,
    source: String,
    calls: Vec<Invocation>,
    registry: &Registry,
    line: usize,
) -> Result<GraphNode> {
    let manifest = calls
        .last()
        .map(|call| registry.resolve_call(call))
        .transpose()?;
    let output = manifest
        .and_then(|manifest| manifest.execution_contract())
        .and_then(|contract| contract.output.as_ref());
    let (schema, encoding) = match output {
        Some(output) => (value_schema_from_output(output), Some(output.encoding)),
        None => (leaf_schema(OutputType::Bytes), None),
    };
    let sensitivity = manifest
        .and_then(|manifest| {
            manifest
                .ports()
                .and_then(|ports| ports.outputs.get("stdout"))
                .map(|port| port.sensitivity)
        })
        .unwrap_or(Sensitivity::Unknown);
    Ok(GraphNode {
        id,
        kind: GraphNodeKind::NativeStream { source, calls },
        inputs: BTreeMap::new(),
        outputs: BTreeMap::from([
            (
                "stdout".into(),
                PortSchema {
                    schema,
                    delivery: PortDelivery::Records,
                    sensitivity,
                    required: false,
                    pointer: None,
                    encoding,
                },
            ),
            (
                "status".into(),
                PortSchema::single(leaf_schema(OutputType::Integer)),
            ),
        ]),
        events: BTreeMap::new(),
        line: Some(line),
    })
}

fn renderer_node(id: String, backend: &str, line: usize) -> Result<GraphNode> {
    let (backend_name, component) = backend
        .split_once(':')
        .ok_or_else(|| anyhow!("line {line}: renderer backend must use `<backend>:<component>`"))?;
    if !matches!(backend_name, "quickshell" | "tui") {
        bail!("line {line}: unsupported renderer backend {backend_name:?}");
    }
    if !matches!(component, "text" | "button") {
        bail!("line {line}: unsupported renderer component {component:?}");
    }
    let mut fields = BTreeMap::from([("text".into(), leaf_schema(OutputType::Text))]);
    let mut required = vec!["text".into()];
    if component == "button" {
        fields.insert("enabled".into(), leaf_schema(OutputType::Boolean));
        required.push("enabled".into());
    }
    let properties = ValueSchema {
        min_items: None,
        scalar_only: false,
        additional_properties: None,
        min_properties: None,
        max_properties: None,
        nonempty: false,
        kind: OutputType::Record,
        nullable: false,
        items: None,
        fields: fields.clone(),
        required: required.clone(),
        enum_values: None,
        single_line: false,
        minimum: None,
        pattern: None,
    };
    let mut inputs = BTreeMap::from([("properties".into(), PortSchema::single(properties))]);
    let updates = ValueSchema {
        min_items: None,
        scalar_only: false,
        additional_properties: None,
        min_properties: None,
        max_properties: None,
        nonempty: false,
        kind: OutputType::Record,
        nullable: false,
        items: None,
        fields,
        required: Vec::new(),
        enum_values: None,
        single_line: false,
        minimum: None,
        pattern: None,
    };
    inputs.insert("property_updates".into(), PortSchema::records(updates));
    let events = if component == "button" {
        BTreeMap::from([(
            "clicked".into(),
            PortSchema::events(ValueSchema {
                min_items: None,
                scalar_only: false,
                additional_properties: None,
                min_properties: None,
                max_properties: None,
                nonempty: false,
                kind: OutputType::Record,
                nullable: false,
                items: None,
                fields: BTreeMap::new(),
                required: Vec::new(),
                enum_values: None,
                single_line: false,
                minimum: None,
                pattern: None,
            }),
        )])
    } else {
        BTreeMap::new()
    };
    Ok(GraphNode {
        id,
        kind: GraphNodeKind::Renderer {
            backend: backend.to_owned(),
        },
        inputs,
        outputs: BTreeMap::new(),
        events,
        line: Some(line),
    })
}

fn parse_renderer_source(source: &str, line: usize) -> Result<(String, Option<crate::ast::Value>)> {
    let Some((backend, value_source)) = source.split_once(" with properties ") else {
        return Ok((source.to_owned(), None));
    };
    let backend = backend.trim();
    let value_source = value_source.trim();
    if backend.is_empty() || value_source.is_empty() {
        bail!("line {line}: renderer seed needs a backend and a properties record");
    }
    let value = parser::parse_value_source(value_source)
        .map_err(|error| anyhow!("line {line}: invalid renderer properties: {error:#}"))?;
    if value_has_reference(&value) {
        bail!(
            "line {line}: graph inputs can be used only in applet parameters; renderer properties must be literal"
        );
    }
    if !matches!(value, crate::ast::Value::Record(_)) {
        bail!("line {line}: renderer properties must be a record literal");
    }
    Ok((backend.to_owned(), Some(value)))
}

fn value_has_reference(value: &crate::ast::Value) -> bool {
    match value {
        crate::ast::Value::Reference(_) => true,
        crate::ast::Value::List(items) => items.iter().any(value_has_reference),
        crate::ast::Value::Record(fields) => fields.values().any(value_has_reference),
        _ => false,
    }
}

fn node_for_call(
    id: String,
    call: Invocation,
    manifest: &Manifest,
    line: usize,
) -> Result<GraphNode> {
    let mut inputs = BTreeMap::new();
    let mut outputs = BTreeMap::new();
    let mut events = BTreeMap::new();

    let is_program_service = manifest
        .execution_contract()
        .is_some_and(|contract| contract.lifecycle == Lifecycle::ProgramService);

    // Explicit graph ports take precedence. Legacy manifests remain composable
    // through their existing parameter schema, stdin capability and one stdout
    // result schema; no text or JSON conversion is guessed.
    if let Some(ports) = manifest.ports() {
        let parameters = parameter_schemas(manifest)?;
        for (name, port) in &ports.inputs {
            let required = parameters.get(name).is_some_and(|(_, required)| *required);
            let mut port_schema = PortSchema::from_applet(port, required);
            // Narrow generic JSON input ports to a projected container
            // parameter schema (list/record) for non-service applets so graph
            // edges are type-checked against the container and preflight
            // validation does not bind a null placeholder for the parameter.
            if !is_program_service && port_schema.schema.kind == OutputType::Json {
                if let Some((parameter_schema, _)) = parameters.get(name) {
                    if matches!(parameter_schema.kind, OutputType::List | OutputType::Record) {
                        port_schema.schema = parameter_schema.clone();
                    }
                }
            }
            inputs.insert(name.clone(), port_schema);
        }
        for (name, port) in &ports.outputs {
            outputs.insert(name.clone(), PortSchema::from_applet(port, false));
        }
        for (name, port) in &ports.events {
            events.insert(name.clone(), PortSchema::from_applet(port, false));
        }
    } else {
        for (name, (schema, required)) in parameter_schemas(manifest)? {
            inputs.insert(
                name,
                PortSchema {
                    schema,
                    delivery: PortDelivery::Single,
                    sensitivity: Sensitivity::Unknown,
                    required,
                    pointer: None,
                    encoding: None,
                },
            );
        }
        if manifest.accepts_stdin {
            inputs.insert(
                "stdin".into(),
                PortSchema {
                    schema: leaf_schema(OutputType::Bytes),
                    // A finite applet invocation owns one byte-vector stdin.
                    // Repeated stream-triggered invocations are represented
                    // by an explicit `records`/`events` input port instead.
                    delivery: PortDelivery::Single,
                    sensitivity: Sensitivity::Unknown,
                    required: false,
                    pointer: None,
                    encoding: Some(OutputEncoding::Raw),
                },
            );
        }
        let output = manifest
            .execution_contract()
            .and_then(|contract| contract.output.as_ref())
            .map(|schema| ValueSchema {
                min_items: None,
                scalar_only: false,
                additional_properties: None,
                min_properties: None,
                max_properties: None,
                nonempty: false,
                kind: schema.kind,
                nullable: false,
                items: schema.items.clone(),
                fields: schema.fields.clone(),
                required: schema.required.clone(),
                enum_values: schema.enum_values.clone(),
                single_line: false,
                minimum: None,
                pattern: None,
            })
            .unwrap_or_else(|| leaf_schema(OutputType::Bytes));
        outputs.insert(
            "stdout".into(),
            PortSchema {
                schema: output,
                delivery: PortDelivery::Single,
                sensitivity: Sensitivity::Unknown,
                required: false,
                pointer: None,
                encoding: None,
            },
        );
    }

    validate_ports_against_manifest(manifest, &inputs)?;
    if outputs.contains_key("status") || events.contains_key("status") {
        bail!(
            "applet {:?} declares reserved graph port `status`; status is generated by the graph runtime",
            manifest.name
        );
    }
    let status_delivery = if inputs
        .values()
        .any(|port| port.delivery != PortDelivery::Single)
    {
        PortDelivery::Records
    } else {
        PortDelivery::Single
    };
    let node = GraphNode {
        id,
        kind: if is_program_service {
            GraphNodeKind::ProgramService { call }
        } else {
            GraphNodeKind::Applet { call }
        },
        inputs,
        outputs,
        events,
        line: Some(line),
    };
    // `status` is a stable result port for all applets, including those with
    // explicit value ports. It is generated from the native invocation result.
    let mut node = node;
    if !is_program_service {
        node.outputs
            .entry("status".into())
            .or_insert_with(|| PortSchema {
                schema: leaf_schema(OutputType::Integer),
                delivery: status_delivery,
                sensitivity: Sensitivity::Unknown,
                required: false,
                pointer: None,
                encoding: None,
            });
    }
    Ok(node)
}

fn validate_ports_against_manifest(
    manifest: &Manifest,
    graph_inputs: &BTreeMap<String, PortSchema>,
) -> Result<()> {
    let parameters = parameter_schemas(manifest)?;
    for name in graph_inputs.keys() {
        if name == "stdin" {
            if !manifest.accepts_stdin {
                bail!("applet {:?} does not accept stdin", manifest.name);
            }
            continue;
        }
        let Some((schema, _)) = parameters.get(name) else {
            bail!("applet {:?} has no input parameter {name:?}", manifest.name);
        };
        // A generic JSON port carries no shape of its own. For list and record
        // parameters the concrete value is checked against the full parameter
        // schema by the manifest's own validation, so admission defers to it.
        let generic_json_into_container = graph_inputs[name].schema.kind == OutputType::Json
            && matches!(schema.kind, OutputType::List | OutputType::Record);
        if !generic_json_into_container && !graph_inputs[name].schema.is_assignable_to(schema) {
            bail!(
                "applet {:?} input port {name:?} schema {:?} does not match parameter schema {:?}",
                manifest.name,
                graph_inputs[name].schema,
                schema
            );
        }
    }
    Ok(())
}

fn parameter_schemas(manifest: &Manifest) -> Result<BTreeMap<String, (ValueSchema, bool)>> {
    let projection = manifest.contract();
    let properties = projection["parameters_schema"]["properties"]
        .as_object()
        .ok_or_else(|| anyhow!("applet {:?} has malformed parameter schema", manifest.name))?;
    let required = projection["parameters_schema"]["required"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_owned)
                .collect::<BTreeSet<_>>()
        })
        .unwrap_or_default();
    properties
        .iter()
        .map(|(name, value)| {
            Ok((
                name.clone(),
                (
                    value_schema_from_json_schema(value)?,
                    required.contains(name),
                ),
            ))
        })
        .collect()
}

fn value_schema_from_json_schema(value: &serde_json::Value) -> Result<ValueSchema> {
    let kind = match value.get("type").and_then(serde_json::Value::as_str) {
        Some("string")
            if value.get("format").and_then(serde_json::Value::as_str) == Some("path") =>
        {
            OutputType::Path
        }
        Some("string") => OutputType::Text,
        Some("integer") => integer_kind(value),
        Some("unsigned_integer") => OutputType::UnsignedInteger,
        Some("usize") => OutputType::Usize,
        Some("number") => OutputType::Number,
        Some("boolean") => OutputType::Boolean,
        Some("array") => OutputType::List,
        Some("object") => OutputType::Record,
        _ => OutputType::Json,
    };
    if kind == OutputType::Record {
        if let Some(properties) = value
            .get("properties")
            .and_then(serde_json::Value::as_object)
        {
            let fields = properties
                .iter()
                .map(|(name, value)| Ok((name.clone(), value_schema_from_json_schema(value)?)))
                .collect::<Result<BTreeMap<_, _>>>()?;
            let required = value
                .get("required")
                .and_then(serde_json::Value::as_array)
                .map(|required| {
                    required
                        .iter()
                        .filter_map(serde_json::Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let additional_properties = match value.get("additionalProperties") {
                None | Some(serde_json::Value::Bool(false)) => None,
                Some(serde_json::Value::Bool(true)) => {
                    Some(Box::new(leaf_schema(OutputType::Json)))
                }
                Some(additional) => Some(Box::new(value_schema_from_json_schema(additional)?)),
            };
            let enum_values = parse_string_enum(value)?;
            let minimum = parse_numeric_minimum(value)?;
            return Ok(ValueSchema {
                min_items: None,
                scalar_only: false,
                additional_properties,
                min_properties: None,
                max_properties: None,
                nonempty: false,
                kind,
                nullable: false,
                fields,
                required,
                items: None,
                enum_values,
                single_line: false,
                minimum,
                pattern: None,
            });
        }
        return Ok(leaf_schema(OutputType::Json));
    }
    let items = if kind == OutputType::List {
        let item_schema = value
            .get("items")
            .ok_or_else(|| anyhow!("list parameter schema must declare item type"))?;
        Some(Box::new(value_schema_from_json_schema(item_schema)?))
    } else {
        None
    };
    let enum_values = parse_string_enum(value)?;
    // The unsigned kinds carry their range in the kind itself; `validate`
    // rejects a separate minimum on them.
    let minimum = parse_numeric_minimum(value)?.filter(|_| kind != OutputType::Usize);
    Ok(ValueSchema {
        min_items: None,
        scalar_only: false,
        additional_properties: None,
        min_properties: None,
        max_properties: None,
        nonempty: false,
        kind,
        nullable: false,
        fields: BTreeMap::new(),
        required: Vec::new(),
        items,
        enum_values,
        single_line: false,
        minimum,
        pattern: None,
    })
}

/// Recover the unsigned kind of a projected `integer` schema. Parameter
/// projections emit `usize` parameters as nonnegative integers bounded by
/// `usize::MAX`; only that exact range maps back to `Usize`, so signed and
/// other integer ranges stay `Integer`.
fn integer_kind(value: &serde_json::Value) -> OutputType {
    let nonnegative = value.get("minimum").and_then(serde_json::Value::as_u64) == Some(0);
    let maximum = value.get("maximum").and_then(serde_json::Value::as_u64);
    match maximum {
        Some(maximum) if nonnegative && maximum == usize::MAX as u64 => OutputType::Usize,
        _ => OutputType::Integer,
    }
}

fn parse_numeric_minimum(value: &serde_json::Value) -> Result<Option<serde_json::Number>> {
    match value.get("minimum") {
        None => Ok(None),
        Some(serde_json::Value::Number(minimum)) => Ok(Some(minimum.clone())),
        Some(_) => bail!("numeric schema minimum must be a JSON number"),
    }
}

fn leaf_schema(kind: OutputType) -> ValueSchema {
    ValueSchema {
        min_items: None,
        scalar_only: false,
        additional_properties: None,
        min_properties: None,
        max_properties: None,
        nonempty: false,
        kind,
        nullable: false,
        fields: BTreeMap::new(),
        required: Vec::new(),
        items: None,
        enum_values: None,
        single_line: false,
        minimum: None,
        pattern: None,
    }
}

fn parse_string_enum(value: &serde_json::Value) -> Result<Option<Vec<String>>> {
    let Some(values) = value.get("enum") else {
        return Ok(None);
    };
    let values = values
        .as_array()
        .ok_or_else(|| anyhow!("string enum must be an array"))?;
    values
        .iter()
        .map(|value| {
            value
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| anyhow!("string enum values must all be strings"))
        })
        .collect::<Result<Vec<_>>>()
        .map(Some)
}

fn parse_edge(line: &str, line_number: usize) -> Result<EdgeSpec> {
    let words = line.split_whitespace().collect::<Vec<_>>();
    if words.len() < 4 || words[0] != "bind" || words[2] != "to" {
        bail!("line {line_number}: expected `bind <node.port> to <node.port>`");
    }
    let from = parse_port_ref(words[1]).with_context(|| format!("line {line_number}"))?;
    let to = parse_port_ref(words[3]).with_context(|| format!("line {line_number}"))?;
    let mut capacity = 16usize;
    let mut policy = BufferPolicy::Lossless;
    match words.get(4..) {
        None | Some([]) => {}
        Some(["with", "capacity", number]) => {
            capacity = parse_capacity(number, line_number)?;
        }
        Some(["with", "capacity", number, policy_words @ ..]) => {
            capacity = parse_capacity(number, line_number)?;
            policy = parse_policy(policy_words).with_context(|| format!("line {line_number}"))?;
        }
        _ => bail!(
            "line {line_number}: expected `with capacity N [lossless|drop newest|drop oldest|latest]`"
        ),
    }
    Ok(EdgeSpec {
        from,
        to,
        capacity,
        policy,
        line: Some(line_number),
    })
}

fn parse_policy(words: &[&str]) -> Result<BufferPolicy> {
    match words {
        ["lossless"] => Ok(BufferPolicy::Lossless),
        ["drop", "newest"] => Ok(BufferPolicy::DropNewest),
        ["drop", "oldest"] => Ok(BufferPolicy::DropOldest),
        ["latest"] => Ok(BufferPolicy::Latest),
        _ => bail!("unknown edge policy; use lossless, drop newest, drop oldest, or latest"),
    }
}

fn parse_capacity(value: &str, line: usize) -> Result<usize> {
    let capacity = value
        .parse::<usize>()
        .with_context(|| format!("line {line}: queue capacity must be a positive integer"))?;
    if capacity == 0 {
        bail!("line {line}: queue capacity must be positive");
    }
    Ok(capacity)
}

fn parse_port_ref(value: &str) -> Result<PortRef> {
    let (node, port) = value
        .split_once('.')
        .ok_or_else(|| anyhow!("expected `node.port`, received {value:?}"))?;
    if !identifier(node) || !identifier(port) {
        bail!("invalid graph port reference {value:?}");
    }
    Ok(PortRef::new(node, port))
}

fn identifier(value: &str) -> bool {
    let mut chars = value.chars();
    matches!(chars.next(), Some(c) if c == '_' || c.is_ascii_alphabetic())
        && chars.all(|c| c == '_' || c.is_ascii_alphanumeric() || c == '-')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry() -> Registry {
        Registry::from_sources(&[
            r#"{"name":"source","binary":"source","arguments":[],"parameters":{},"contract":{"version":1,"output":{"type":"bytes","encoding":"raw"}}}"#,
            r#"{"name":"sink","binary":"sink","accepts_stdin":true,"arguments":[],"parameters":{},"contract":{"version":1,"output":{"type":"bytes","encoding":"raw"}}}"#,
        ])
        .unwrap()
    }

    fn result_projection_registry(
        event_schema: serde_json::Value,
        ordinary_output: bool,
    ) -> Registry {
        let mut outputs = serde_json::Map::new();
        if ordinary_output {
            outputs.insert(
                "summary".into(),
                serde_json::json!({
                    "schema": { "type": "text" },
                    "delivery": "single",
                    "pointer": "/text"
                }),
            );
        }
        let descriptor = serde_json::json!({
            "name": "result.transform",
            "binary": "transform",
            "arguments": [],
            "parameters": {},
            "contract": {
                "version": 1,
                "output": {
                    "type": "record",
                    "encoding": "json",
                    "fields": { "text": { "type": "text" } },
                    "required": ["text"]
                },
                "ports": {
                    "outputs": outputs,
                    "events": {
                        "result": {
                            "schema": event_schema,
                            "delivery": "events"
                        }
                    }
                }
            }
        });
        let raw = serde_json::to_string(&descriptor).unwrap();
        Registry::from_sources(&[raw]).unwrap()
    }

    #[test]
    fn finite_result_projection_uses_one_declared_typed_event_and_suppresses_status() {
        let schema = serde_json::json!({
            "type": "record",
            "fields": { "text": { "type": "text" } },
            "required": ["text"]
        });
        let registry = result_projection_registry(schema, false);
        let plan = parse(
            "graph result_projection\n  run result.transform as mapped\n  emit result from mapped to result\nend graph\n",
            &registry,
        )
        .unwrap();
        let node = plan
            .nodes()
            .iter()
            .find(|node| node.id == "mapped")
            .unwrap();
        assert!(node.outputs.is_empty());
        assert_eq!(node.events.len(), 1);
        assert!(matches!(
            &node.kind,
            GraphNodeKind::AppletResultEvent { call, event_port }
                if call.operation == "result.transform" && event_port == "result"
        ));
        assert!(plan.to_json().unwrap().contains("applet_result_event"));
    }

    #[test]
    fn finite_result_projection_rejects_ambiguous_or_mismatched_contracts() {
        let record = serde_json::json!({
            "type": "record",
            "fields": { "text": { "type": "text" } },
            "required": ["text"]
        });
        let text = serde_json::json!({ "type": "text" });
        let source = |port: &str| {
            format!(
            "graph result_projection\n  run result.transform as mapped\n  emit result from mapped to {port}\nend graph\n"
        )
        };
        let mixed = result_projection_registry(record.clone(), true);
        assert!(parse(&source("result"), &mixed)
            .unwrap_err()
            .to_string()
            .contains("cannot mix ordinary output ports"));

        let mismatched = result_projection_registry(text, false);
        assert!(parse(&source("result"), &mismatched)
            .unwrap_err()
            .to_string()
            .contains("canonical result schema"));

        let mut multiple = serde_json::json!({
            "name": "result.transform",
            "binary": "transform",
            "arguments": [],
            "parameters": {},
            "contract": {
                "version": 1,
                "output": {
                    "type": "record",
                    "encoding": "json",
                    "fields": { "text": { "type": "text" } },
                    "required": ["text"]
                },
                "ports": {
                    "events": {
                        "result": { "schema": record, "delivery": "events" },
                        "other": { "schema": record, "delivery": "events" }
                    }
                }
            }
        });
        multiple["contract"]["ports"]["events"]["other"] = serde_json::json!({
            "schema": record,
            "delivery": "events"
        });
        let raw = serde_json::to_string(&multiple).unwrap();
        let registry = Registry::from_sources(&[raw]).unwrap();
        assert!(parse(&source("result"), &registry)
            .unwrap_err()
            .to_string()
            .contains("exactly one Events port"));
    }

    #[test]
    fn parses_graph_nodes_bindings_and_explicit_queue_policy() {
        let plan = parse(
            "graph demo\n  run source as left\n  run sink as right\n  bind left.stdout to right.stdin with capacity 3 drop oldest\nend graph\n",
            &registry(),
        )
        .unwrap();
        assert_eq!(plan.name, "demo");
        assert_eq!(plan.nodes().len(), 2);
        assert_eq!(plan.edges()[0].capacity, 3);
        assert_eq!(plan.edges()[0].policy, BufferPolicy::DropOldest);
    }

    #[test]
    fn rejects_missing_end_and_bad_edge_policy() {
        assert!(parse("graph demo\n  run source as s\n", &registry())
            .unwrap_err()
            .to_string()
            .contains("missing `end graph`"));
        let error = parse(
            "graph demo\n  run source as s\n  bind s.stdout to s.stdin with capacity 3 discard\nend graph",
            &registry()
        )
        .unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("edge policy"), "{error}");
    }

    /// A `json.merge`-shaped applet. `parameter` and `port` give the
    /// additional-property schema of the record parameters and of the declared
    /// input ports; `None` means the record is closed.
    fn open_record_registry(
        parameter: Option<serde_json::Value>,
        port: Option<serde_json::Value>,
    ) -> Result<Registry> {
        let record_port = |port: &Option<serde_json::Value>| {
            let mut schema = serde_json::json!({ "type": "record", "fields": {} });
            if let Some(additional) = port {
                schema["additionalProperties"] = additional.clone();
            }
            serde_json::json!({ "schema": schema, "delivery": "single" })
        };
        let record_parameter = || {
            let mut spec = serde_json::json!({ "type": "record", "required": true, "fields": {} });
            if let Some(additional) = &parameter {
                spec["additional_properties"] = additional.clone();
            }
            spec
        };
        let descriptor = serde_json::json!({
            "name": "json.merge",
            "binary": "@execute-applet",
            "accepts_stdin": false,
            "arguments": [],
            "parameters": {
                "left": record_parameter(),
                "right": record_parameter()
            },
            "contract": {
                "version": 1,
                "backend": "in_process",
                "lifecycle": { "kind": "oneshot" },
                "output": { "encoding": "json", "type": "json" },
                "ports": {
                    "inputs": {
                        "left": record_port(&port),
                        "right": record_port(&port)
                    },
                    "outputs": {
                        "value": { "delivery": "single", "schema": { "type": "json" } }
                    }
                }
            }
        });
        Registry::from_sources(&[serde_json::to_string(&descriptor).unwrap()])
    }

    /// Registry load or graph admission must reject the pair. The manifest
    /// loader and graph admission both compare port and parameter schemas.
    fn rejected(parameter: Option<serde_json::Value>, port: Option<serde_json::Value>) -> String {
        let error = match open_record_registry(parameter, port) {
            Err(error) => error,
            Ok(registry) => parse(JSON_MERGE_GRAPH, &registry).unwrap_err(),
        };
        format!("{error:#}")
    }

    const JSON_MERGE_GRAPH: &str = "graph merge\n  run json.merge with left {\"a\": 1} and right {\"b\": 2} as merged\nend graph\n";

    #[test]
    fn open_record_parameters_accept_nonempty_records_for_untyped_json_values() {
        let json = serde_json::json!({ "type": "json" });
        let registry = open_record_registry(Some(json.clone()), Some(json)).unwrap();
        parse(JSON_MERGE_GRAPH, &registry).unwrap();
    }

    #[test]
    fn open_record_parameters_accept_records_matching_typed_additional_properties() {
        let integer = serde_json::json!({ "type": "integer" });
        let registry = open_record_registry(Some(integer.clone()), Some(integer)).unwrap();
        parse(JSON_MERGE_GRAPH, &registry).unwrap();
    }

    #[test]
    fn open_record_parameters_reject_incompatible_property_types() {
        let error = rejected(
            Some(serde_json::json!({ "type": "integer" })),
            Some(serde_json::json!({ "type": "text" })),
        );
        assert!(error.contains("does not match"), "{error}");
    }

    #[test]
    fn closed_record_parameters_still_reject_open_record_inputs() {
        let error = rejected(None, Some(serde_json::json!({ "type": "json" })));
        assert!(error.contains("does not match"), "{error}");
    }

    #[test]
    fn parameter_schema_preserves_additional_properties_only_when_declared() {
        let open = value_schema_from_json_schema(&serde_json::json!({
            "type": "object",
            "properties": {},
            "additionalProperties": { "type": "integer" }
        }))
        .unwrap();
        assert_eq!(
            open.additional_properties
                .as_deref()
                .map(|value| value.kind),
            Some(OutputType::Integer)
        );
        let closed = value_schema_from_json_schema(&serde_json::json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
        }))
        .unwrap();
        assert!(closed.additional_properties.is_none());
        let unrestricted = value_schema_from_json_schema(&serde_json::json!({
            "type": "object",
            "properties": {},
            "additionalProperties": true
        }))
        .unwrap();
        assert_eq!(
            unrestricted
                .additional_properties
                .as_deref()
                .map(|value| value.kind),
            Some(OutputType::Json)
        );
    }

    fn text_repeat_registry(count_port: &str) -> Result<Registry> {
        let mut descriptor: serde_json::Value =
            serde_json::from_str(include_str!("../../manifests/core.text_repeat.json")).unwrap();
        descriptor["contract"]["ports"]["inputs"]["count"]["schema"]["type"] =
            serde_json::Value::from(count_port);
        Registry::from_sources(&[descriptor.to_string()])
    }

    const TEXT_REPEAT_GRAPH: &str =
        "graph repeat\n  run text.repeat with text \"ha\" and count 3 as repeated\nend graph\n";

    #[test]
    fn usize_input_port_is_admitted_for_unsigned_parameter() {
        let registry = text_repeat_registry("usize").unwrap();
        parse(TEXT_REPEAT_GRAPH, &registry).unwrap();
    }

    #[test]
    fn unsigned_input_port_is_admitted_for_unsigned_parameter() {
        let registry = text_repeat_registry("unsigned_integer").unwrap();
        parse(TEXT_REPEAT_GRAPH, &registry).unwrap();
    }

    #[test]
    fn signed_input_port_is_rejected_for_unsigned_parameter() {
        // Registry load compares port and parameter schemas, so the mismatch
        // may surface there or at graph admission.
        let error = match text_repeat_registry("integer") {
            Err(error) => error,
            Ok(registry) => parse(TEXT_REPEAT_GRAPH, &registry).unwrap_err(),
        };
        let error = format!("{error:#}");
        assert!(error.contains("does not match"), "{error}");
    }

    #[test]
    fn unsigned_parameter_projection_keeps_nonnegative_usize_range() {
        let schema = value_schema_from_json_schema(&serde_json::json!({
            "type": "integer", "minimum": 0, "maximum": usize::MAX as u64
        }))
        .unwrap();
        assert_eq!(schema.kind, OutputType::Usize);
        schema
            .validate_value(&crate::ast::Value::Integer(0))
            .unwrap();
        schema
            .validate_value(&crate::ast::Value::Integer(3))
            .unwrap();
        assert!(schema
            .validate_value(&crate::ast::Value::Integer(-1))
            .is_err());
    }

    #[test]
    fn signed_and_narrow_integer_projections_stay_integer() {
        for projected in [
            serde_json::json!({"type": "integer", "minimum": i64::MIN, "maximum": i64::MAX}),
            serde_json::json!({"type": "integer", "minimum": 0, "maximum": 100}),
            serde_json::json!({"type": "integer", "minimum": 0}),
        ] {
            assert_eq!(
                value_schema_from_json_schema(&projected).unwrap().kind,
                OutputType::Integer
            );
        }
    }

    fn diag_registry() -> Registry {
        let reader = r#"{
            "name": "fixture.reader",
            "binary": "cat",
            "accepts_stdin": true,
            "parameters": {
                "text": { "type": "string", "required": true },
                "count": { "type": "integer", "required": false }
            },
            "arguments": [],
            "contract": {
                "version": 1,
                "output": { "type": "text", "encoding": "raw" }
            }
        }"#;
        let filter = r#"{
            "name": "fixture.filter",
            "binary": "cat",
            "accepts_stdin": true,
            "parameters": {
                "arguments": { "type": "list", "items": "string" }
            },
            "arguments": [
                { "when_present": "arguments", "append": [ { "spread": "arguments" } ] }
            ],
            "contract": {
                "version": 1,
                "output": { "type": "text", "encoding": "raw" }
            }
        }"#;
        Registry::from_sources(&[reader.to_owned(), filter.to_owned()]).unwrap()
    }

    #[test]
    fn parse_detailed_agrees_with_parse_and_reports_code_line_column() {
        let cases: [(&str, &str, usize); 6] = [
            ("graph demo\n  run source as s\n", "parse.syntax", 2),
            (
                "graph demo\n  run source as s\n  bind s.stdout to s.stdin with capacity 3 discard\nend graph\n",
                "parse.syntax",
                3,
            ),
            (
                "graph demo\n  run source as s\n  bind s.stdout to s.stdin with capacity 0\nend graph\n",
                "check.range",
                3,
            ),
            (
                "graph demo\n  every 0 seconds as tick\nend graph\n",
                "check.range",
                2,
            ),
            (
                "graph demo\n  run missing.applet as m\nend graph\n",
                "applet.unknown",
                2,
            ),
            (
                "graph demo\n  run source as s\n  run source as s\nend graph\n",
                "check.duplicate_name",
                3,
            ),
        ];
        for (source, expected_code, expected_line) in cases {
            let detailed = parse_detailed(source, &registry()).expect_err(source);
            let plain = parse(source, &registry()).expect_err(source);
            assert_eq!(detailed.code, expected_code, "source: {source:?}");
            assert_eq!(detailed.line, expected_line, "source: {source:?}");
            assert_eq!(
                format!("{plain:#}"),
                detailed.message,
                "parse and parse_detailed disagree for {source:?}"
            );
        }
    }

    #[test]
    fn parse_detailed_reports_lexical_error_column() {
        let source = "graph demo\n  run \"unterminated as s\nend graph\n";
        let detailed = parse_detailed(source, &registry()).expect_err("unterminated string");
        assert_eq!(detailed.code, "parse.lexical");
        assert_eq!(detailed.line, 2);
        assert!(detailed.column.is_some());
    }

    #[test]
    fn parameter_diagnostics_reports_unknown_applet_params_required_and_types() {
        let registry = diag_registry();
        let source = "\
graph demo
  run fixture.misspelt as a
  run fixture.reader with txt \"hi\" as b
  run fixture.reader with count \"not-an-int\" as c
end graph
";
        let diagnostics = parameter_diagnostics(source, &registry);
        assert!(
            diagnostics
                .iter()
                .any(|d| d.code == "applet.unknown" && d.span.line == 2),
            "{diagnostics:#?}"
        );
        let unknown_param = diagnostics
            .iter()
            .find(|d| d.code == "applet.parameter.unknown" && d.span.line == 3)
            .expect("unknown parameter diagnostic");
        assert_eq!(
            &source[unknown_param.span.start_byte..unknown_param.span.end_byte],
            "txt"
        );
        let fix = unknown_param.fixes.first().expect("suggested fix for txt");
        assert_eq!(fix.edits[0].replacement, "text");
        assert_eq!(
            &source[fix.edits[0].span.start_byte..fix.edits[0].span.end_byte],
            "txt"
        );
        assert!(
            diagnostics
                .iter()
                .any(|d| d.code == "applet.parameter.required" && d.span.line == 3),
            "{diagnostics:#?}"
        );
        let type_error = diagnostics
            .iter()
            .find(|d| d.code == "applet.parameter.type" && d.span.line == 4)
            .expect("parameter type mismatch diagnostic");
        assert_eq!(
            &source[type_error.span.start_byte..type_error.span.end_byte],
            "\"not-an-int\""
        );
    }

    #[test]
    fn parameter_diagnostics_checks_listen_to_and_graph_stream_stages() {
        let registry = diag_registry();
        let source = "\
graph demo
  listen to fixture.filter with argumnts [\"a\"] as watcher
  stream from fixture.filter with argumnts [\"b\"] as lines
  pipe to fixture.filter with argumnts [\"c\"]
  show each line
end graph
";
        let diagnostics = parameter_diagnostics(source, &registry);
        let unknown: Vec<_> = diagnostics
            .iter()
            .filter(|d| d.code == "applet.parameter.unknown")
            .collect();
        assert_eq!(unknown.len(), 3, "{unknown:#?}");
        for (diag, expected_line) in unknown.iter().zip([2usize, 3, 4]) {
            assert_eq!(diag.span.line, expected_line);
            assert_eq!(
                &source[diag.span.start_byte..diag.span.end_byte],
                "argumnts"
            );
            assert_eq!(diag.fixes[0].edits[0].replacement, "arguments");
        }
    }

    #[test]
    fn parameter_diagnostics_checks_input_reference_types_and_multiline_calls() {
        let registry = diag_registry();
        let source = "\
accept label as text
graph demo
  run fixture.reader with text \"ok\" and count label as bad
  run fixture.filter with argumnts [
    \"a\"
  ] as out
end graph
";
        let diagnostics = parameter_diagnostics(source, &registry);
        assert!(
            diagnostics
                .iter()
                .any(|d| d.code == "applet.parameter.type" && d.span.line == 3),
            "{diagnostics:#?}"
        );
        let multiline = diagnostics
            .iter()
            .find(|d| d.code == "applet.parameter.unknown" && d.span.line == 4)
            .expect("multiline unknown parameter");
        assert_eq!(
            &source[multiline.span.start_byte..multiline.span.end_byte],
            "argumnts"
        );
    }

    #[test]
    fn parameter_diagnostics_returns_empty_for_valid_or_unparsable_header() {
        let registry = diag_registry();
        let valid =
            "graph demo\n  run fixture.reader with text \"ok\" and count 2 as ok\nend graph\n";
        assert!(parameter_diagnostics(valid, &registry).is_empty());
        assert!(parameter_diagnostics("not a graph\n", &registry).is_empty());
    }
}
