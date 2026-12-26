//! `execute help FILE [--json | --format omarchy-metadata]`: usage generated from a
//! program's accept declarations. The command parses the program and runs nothing. It reports
//! each input's name, type, whether it is required or its default, and its
//! source, and shows each input's `described as` text. `--format omarchy-metadata`
//! prints the `# omarchy:` command-metadata lines that the declarations can supply.
//! Leading `# omarchy:KEY=VALUE` headers in the first 80 lines are parsed, validated
//! (including `summary`, `description`, `usage`, `args`, `group`, `category`, `alias`,
//! `flags`, `example`/`examples`, `requires`, `hidden`, and `requires-sudo`), and
//! surfaced in both text help and the optional `omarchy` JSON object (omitted when
//! no `# omarchy:` headers are present to preserve `help.v1.schema.json` compatibility).
//! A `# execute-description: TEXT` header in the leading comment block gives the
//! program's purpose, shown above the usage line and in the `description` field.
//! Indented continuation lines (`#   TEXT` or `#\tTEXT`) immediately following it are
//! joined with a single space. Each `# execute-example: TEXT` header adds one usage
//! example to the `examples` field and the `Examples:` section of text help.
//! Leading comments inside a `define a program named` body accept the same headers.

use crate::ast::{InputDeclaration, InputSource, InputType, Program, Value as ProgramValue};
use crate::terminal_text::{escape_controls, escape_terminal_field};
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::Path;

/// Protocol identifier of the `--json` object.
pub const PROTOCOL: &str = "execute.help/1";
const USAGE: &str = "usage: execute help FILE [--json | --format omarchy-metadata]";
/// The leading-comment header that states a program's purpose.
const DESCRIPTION_HEADER: &str = "execute-description:";
const DESCRIPTION_WORD: &str = "execute-description";
/// The leading-comment header that gives one usage example. A program may repeat it.
const EXAMPLE_HEADER: &str = "execute-example:";
const EXAMPLE_WORD: &str = "execute-example";
/// Recognized policy header word; never swallowed as a description continuation line.
const POLICY_WORD: &str = "execute-policy";
/// Omarchy metadata prefix; never swallowed as a description continuation line.
const OMARCHY_PREFIX: &str = "omarchy:";
/// The `--format` value that prints Omarchy command-metadata comment lines.
const OMARCHY_METADATA: &str = "omarchy-metadata";
/// Omarchy reads its metadata from the first 80 lines of a command file.
const OMARCHY_WINDOW: usize = 80;
/// Supported `# omarchy:KEY=VALUE` metadata keys, listed in diagnostics.
const OMARCHY_KEYS: &[&str] = &[
    "summary",
    "description",
    "usage",
    "args",
    "group",
    "category",
    "alias",
    "flags",
    "example",
    "examples",
    "requires",
    "hidden",
    "requires-sudo",
];

/// Program-level `# execute-description:` and `# execute-example:` metadata parsed from a
/// leading comment block (either the file itself or a `define a program named` body).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProgramHeaders {
    pub description: Option<String>,
    pub examples: Vec<String>,
}

/// Structured `# omarchy:` CLI metadata parsed from the first 80 lines of a command file
/// or supplied to [`render_omarchy_headers`].
///
/// Supports upstream `bin/omarchy` keys (`summary`, `args`, `examples`, `group`, `alias`,
/// `hidden`, `requires-sudo`) and extended CLI metadata keys (`description`, `usage`,
/// `category`, `flags`, `example`, `requires`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OmarchyMetadata {
    pub summary: Option<String>,
    pub description: Option<String>,
    pub usage: Option<String>,
    pub args: Option<String>,
    pub group: Option<String>,
    pub category: Option<String>,
    pub aliases: Vec<String>,
    pub flags: Vec<String>,
    pub examples: Vec<String>,
    pub requires: Vec<String>,
    pub hidden: Option<bool>,
    pub requires_sudo: Option<bool>,
}

impl OmarchyMetadata {
    /// True when no metadata field is populated.
    pub fn is_empty(&self) -> bool {
        self.summary.is_none()
            && self.description.is_none()
            && self.usage.is_none()
            && self.args.is_none()
            && self.group.is_none()
            && self.category.is_none()
            && self.aliases.is_empty()
            && self.flags.is_empty()
            && self.examples.is_empty()
            && self.requires.is_empty()
            && self.hidden.is_none()
            && self.requires_sudo.is_none()
    }

    /// Serialize populated metadata fields to JSON. Unset fields are omitted.
    ///
    /// Field names: `summary`, `description`, `usage`, `args`, `group`, `category`,
    /// `aliases`, `flags`, `examples`, `requires`, `hidden`, `requires_sudo`.
    pub fn to_json(&self) -> Value {
        let mut map = serde_json::Map::new();
        if let Some(value) = &self.summary {
            map.insert("summary".to_owned(), json!(value));
        }
        if let Some(value) = &self.description {
            map.insert("description".to_owned(), json!(value));
        }
        if let Some(value) = &self.usage {
            map.insert("usage".to_owned(), json!(value));
        }
        if let Some(value) = &self.args {
            map.insert("args".to_owned(), json!(value));
        }
        if let Some(value) = &self.group {
            map.insert("group".to_owned(), json!(value));
        }
        if let Some(value) = &self.category {
            map.insert("category".to_owned(), json!(value));
        }
        if !self.aliases.is_empty() {
            map.insert("aliases".to_owned(), json!(self.aliases));
        }
        if !self.flags.is_empty() {
            map.insert("flags".to_owned(), json!(self.flags));
        }
        if !self.examples.is_empty() {
            map.insert("examples".to_owned(), json!(self.examples));
        }
        if !self.requires.is_empty() {
            map.insert("requires".to_owned(), json!(self.requires));
        }
        if let Some(value) = self.hidden {
            map.insert("hidden".to_owned(), json!(value));
        }
        if let Some(value) = self.requires_sudo {
            map.insert("requires_sudo".to_owned(), json!(value));
        }
        Value::Object(map)
    }
}

/// Run the `help` subcommand and return the process exit status.
pub fn cli(arguments: &[String]) -> Result<i32> {
    let registry = crate::manifest::Registry::default();
    let cwd = std::env::current_dir()?;
    cli_with_access(
        arguments,
        crate::program_files::Access {
            registry: &registry,
            cwd: &cwd,
        },
    )
}

/// Run help with the same host-read authority as the caller's program loader.
pub fn cli_with_access(
    arguments: &[String],
    access: crate::program_files::Access<'_>,
) -> Result<i32> {
    let mut as_json = false;
    let mut omarchy_metadata = false;
    let mut file = None;
    let mut remaining = arguments.iter();
    while let Some(argument) = remaining.next() {
        match argument.as_str() {
            "--json" => as_json = true,
            "--format" => match remaining.next().map(String::as_str) {
                Some(OMARCHY_METADATA) => omarchy_metadata = true,
                Some(other) => bail!("unknown format {other}; {USAGE}"),
                None => bail!("--format needs a value; {USAGE}"),
            },
            other if other.starts_with("--") => bail!("unknown option {other}; {USAGE}"),
            other => {
                if file.replace(other).is_some() {
                    bail!("help takes one program file; {USAGE}");
                }
            }
        }
    }
    if as_json && omarchy_metadata {
        bail!("--json and --format are different outputs; {USAGE}");
    }
    let file = file.ok_or_else(|| anyhow!("{USAGE}"))?;
    let registry = access.registry;
    let program = match crate::program_files::parse_file(Path::new(file), Some(access)) {
        Ok(program) => program,
        Err(error) => {
            if let Ok(source) = std::fs::read_to_string(file) {
                if let Some(failure) = super::errors::static_parse_failure_without_manifests(
                    &source,
                    Path::new(file),
                    registry,
                ) {
                    return Err(failure.into());
                }
            }
            return Err(error);
        }
    };
    let source = std::fs::read_to_string(file)?;
    super::errors::static_gate_without_manifests(&source, Path::new(file), &program, registry)?;
    if omarchy_metadata {
        io::stdout().write_all(render_omarchy_metadata(&program).as_bytes())?;
        return Ok(0);
    }
    let description = help_object(
        &program,
        Path::new(file).to_string_lossy().as_ref(),
        &source,
    )?;
    if as_json {
        writeln!(
            io::stdout(),
            "{}",
            serde_json::to_string_pretty(&description)?
        )?;
    } else {
        io::stdout().write_all(render_text(&description).as_bytes())?;
    }
    Ok(0)
}

/// The `--json` object for one program: `describe` plus the leading-comment `description`
/// and `examples` fields, any nested reusable-program headers under `programs`, and any
/// parsed `# omarchy:` metadata under `omarchy`. When no `# omarchy:` headers are present,
/// the `omarchy` key is omitted so the output stays compatible with `help.v1.schema.json`.
pub fn describe_with_source(program: &Program, program_path: &str, source: &str) -> Result<Value> {
    let mut help = describe(program, program_path);
    let headers = parse_headers(source)?;
    let omarchy = parse_omarchy_headers(source)?;
    let description = headers
        .description
        .or_else(|| omarchy.description.clone())
        .or_else(|| omarchy.summary.clone());
    help["description"] = json!(description);
    let examples = if headers.examples.is_empty() && !omarchy.examples.is_empty() {
        omarchy.examples.clone()
    } else {
        headers.examples
    };
    help["examples"] = json!(examples);
    if let Some(usage) = &omarchy.usage {
        help["usage"] = json!(usage);
    }
    let nested = nested_program_headers(source)?;
    if !nested.is_empty() {
        let mut programs = serde_json::Map::new();
        for (name, entry) in nested {
            programs.insert(
                name,
                json!({
                    "description": entry.description,
                    "examples": entry.examples,
                }),
            );
        }
        help["programs"] = Value::Object(programs);
    }
    if !omarchy.is_empty() {
        help["omarchy"] = omarchy.to_json();
    }
    Ok(help)
}

fn help_object(program: &Program, program_path: &str, source: &str) -> Result<Value> {
    describe_with_source(program, program_path, source)
}

/// The same text `execute help FILE` prints, for a script's own `--help`.
pub fn render_program_help(program: &Program, program_path: &str) -> String {
    render_text(&describe(program, program_path))
}

/// The same text `execute help FILE` prints, including leading-comment and `# omarchy:`
/// metadata headers parsed from `source`.
pub fn render_program_help_with_source(
    program: &Program,
    program_path: &str,
    source: &str,
) -> Result<String> {
    Ok(render_text(&describe_with_source(
        program,
        program_path,
        source,
    )?))
}

/// The help object for one parsed program.
pub fn describe(program: &Program, program_path: &str) -> Value {
    let inputs: Vec<Value> = program.inputs.iter().map(input_entry).collect();
    let mut help = json!({
        "protocol": PROTOCOL,
        "program": program_path,
        "usage": format!("execute {program_path} [--input NAME=VALUE ...] [-- OPTIONS]"),
        "inputs": inputs,
    });
    // Only a program that declares its result (`produce`) gets an output entry.
    // Optional `choices` and `schema` keys are omitted when absent so plain
    // declarations remain compatible with help.v1.schema.json.
    if let Some(output) = &program.output {
        let mut entry = json!({
            "type": output.kind.label(),
            "description": output.description,
            "line": output.line,
        });
        if let Some(choices) = &output.choices {
            entry["choices"] = json!(choices);
        }
        if let Some(schema_path) = &output.schema_path {
            entry["schema"] = json!(schema_path);
        }
        help["output"] = entry;
    }
    help
}

fn input_entry(input: &InputDeclaration) -> Value {
    let mut entry = json!({
        "name": input.name,
        "type": type_label(input.kind),
        // A flag without a default is simply false when absent.
        "required": input.default.is_none() && !matches!(input.source, Some(InputSource::Flag { .. })),
        "default": input
            .default
            .as_ref()
            .map(plain_json)
            .or_else(|| matches!(input.source, Some(InputSource::Flag { .. })).then(|| json!(false))),
        "source": input.source.as_ref().map(|source| source_label(source, input.public)),
        "spelling": flag_spelling(input),
        "description": input.description,
        "line": input.line,
    });
    if let Some(env) = input.source.as_ref().and_then(|source| match source {
        InputSource::Flag { env, .. } | InputSource::Option { env, .. } => env.as_deref(),
        _ => None,
    }) {
        entry["env"] = json!(env);
    }
    entry
}

/// The command-line spelling of a flag or option, for example `--output VALUE, -o VALUE`.
/// A default-true boolean flag whose name does not start with `--no-` also lists `--no-NAME`.
fn flag_spelling(input: &InputDeclaration) -> Option<String> {
    let (name, alias, value, negated) = match &input.source {
        Some(InputSource::Flag { name, alias, .. }) => {
            let negated = (input.default == Some(ProgramValue::Bool(true))
                && !name.starts_with("--no-"))
            .then(|| format!("--no-{}", &name[2..]));
            (name, alias, "", negated)
        }
        Some(InputSource::Option { name, alias, .. }) => (name, alias, " VALUE", None),
        _ => return None,
    };
    let mut parts = vec![format!("{name}{value}")];
    if let Some(alias) = alias {
        parts.push(format!("{alias}{value}"));
    }
    if let Some(negated) = negated {
        parts.push(negated);
    }
    Some(parts.join(", "))
}

/// A program default as plain JSON. The program's own serde form is tagged, so it
/// is converted here, and every variant is named.
fn plain_json(value: &ProgramValue) -> Value {
    match value {
        ProgramValue::String(text) => json!(text),
        ProgramValue::Integer(number) => json!(number),
        ProgramValue::Bool(flag) => json!(flag),
        ProgramValue::Number(number) => Value::Number(number.clone()),
        ProgramValue::Null => Value::Null,
        ProgramValue::List(items) => Value::Array(items.iter().map(plain_json).collect()),
        ProgramValue::Record(fields) => Value::Object(
            fields
                .iter()
                .map(|(name, item)| (name.clone(), plain_json(item)))
                .collect(),
        ),
        ProgramValue::Reference(name) => json!({ "reference": name }),
    }
}

/// Exhaustive on purpose: a new input type must be labelled before it compiles.
fn type_label(kind: InputType) -> &'static str {
    match kind {
        InputType::Text => "text",
        InputType::Path => "path",
        InputType::File => "file",
        InputType::Directory => "directory",
        InputType::Integer => "integer",
        InputType::UnsignedInteger => "unsigned integer",
        InputType::Usize => "usize",
        InputType::Boolean => "boolean",
        InputType::TextList => "list of text",
        InputType::IntegerList => "list of integer",
        InputType::UnsignedIntegerList => "list of unsigned integer",
        InputType::UsizeList => "list of usize",
        InputType::JsonList => "list of json",
        InputType::Json => "json",
        InputType::Never => "uninhabited empty-loop item",
        InputType::Bytes => "bytes",
    }
}

/// Exhaustive on purpose: a new source must be labelled before it compiles.
fn source_label(source: &InputSource, public: bool) -> String {
    match source {
        InputSource::Environment(name) if public => format!("public environment {name}"),
        InputSource::Environment(name) => format!("environment {name}"),
        InputSource::Argument(index) => format!("argument {index}"),
        InputSource::Arguments => "all arguments".to_owned(),
        InputSource::ProgramDirectory => "program directory".to_owned(),
        InputSource::ProgramPath => "program path".to_owned(),
        InputSource::Prompt { secret: true, .. } => "secret prompt".to_owned(),
        InputSource::Prompt { secret: false, .. } => "prompt".to_owned(),
        InputSource::Flag {
            name,
            env: Some(env),
            ..
        } if public => format!("flag {name} or public environment {env}"),
        InputSource::Flag {
            name,
            env: Some(env),
            ..
        } => format!("flag {name} or environment {env}"),
        InputSource::Flag { name, .. } => format!("flag {name}"),
        InputSource::Option {
            name,
            env: Some(env),
            ..
        } if public => format!("option {name} or public environment {env}"),
        InputSource::Option {
            name,
            env: Some(env),
            ..
        } => format!("option {name} or environment {env}"),
        InputSource::Option { name, .. } => format!("option {name}"),
    }
}

/// The text of the program's `# execute-description:` header, or `None` when there is
/// no header. It is an ordinary leading comment, so the grammar is unchanged. Fail
/// closed like the policy header: a malformed, empty or repeated header is an error,
/// and a header below the first non-comment line is not read. Indented continuation
/// lines (`#   TEXT` or `#\tTEXT`) immediately after the header are joined with a space.
pub fn header_description(source: &str) -> Result<Option<String>> {
    let (top_level, _) = split_source_sections(source);
    let parsed = parse_header_block(&top_level);
    if let Some(error) = parsed.description_error {
        bail!("{error}");
    }
    Ok(parsed.description.map(|(_, text)| text))
}

/// The texts of the program's `# execute-example:` headers, in source order. A program may
/// have several. Same leading-comment rules as the description header; an empty one fails.
pub fn header_examples(source: &str) -> Result<Vec<String>> {
    let (top_level, _) = split_source_sections(source);
    let parsed = parse_header_block(&top_level);
    if let Some(error) = parsed.example_error {
        bail!("{error}");
    }
    Ok(parsed.examples.into_iter().map(|(_, text)| text).collect())
}

/// Both `# execute-description:` and `# execute-example:` headers from the program's
/// leading comment block, failing closed on malformed, empty, or repeated description
/// headers and malformed or empty example headers.
fn parse_headers(source: &str) -> Result<ProgramHeaders> {
    let (top_level, _) = split_source_sections(source);
    let parsed = parse_header_block(&top_level);
    if let Some(error) = parsed.description_error.or(parsed.example_error) {
        bail!("{error}");
    }
    Ok(ProgramHeaders {
        description: parsed.description.map(|(_, text)| text),
        examples: parsed.examples.into_iter().map(|(_, text)| text).collect(),
    })
}

/// Extract `# execute-description:` and `# execute-example:` headers from the leading
/// comment block of each top-level `define a program named` body that declares at least one.
pub fn nested_program_headers(source: &str) -> Result<BTreeMap<String, ProgramHeaders>> {
    let (_, reusable) = split_source_sections(source);
    let mut programs = BTreeMap::new();
    for (name, body) in reusable {
        let parsed = parse_header_block(&body);
        if let Some(error) = parsed.description_error.or(parsed.example_error) {
            bail!("program `{name}`: {error}");
        }
        let description = parsed.description.map(|(_, text)| text);
        let examples: Vec<String> = parsed.examples.into_iter().map(|(_, text)| text).collect();
        if description.is_some() || !examples.is_empty() {
            programs.insert(
                name.to_owned(),
                ProgramHeaders {
                    description,
                    examples,
                },
            );
        }
    }
    Ok(programs)
}

/// Non-fatal validation messages for `# execute-description:` and `# execute-example:`
/// headers across the top-level program and any `define a program named` bodies:
/// malformed, empty, duplicate (including identical repeated examples), or misplaced
/// headers placed after the first non-comment statement in their block.
pub fn header_warnings(source: &str) -> Vec<String> {
    let (top_level, reusable) = split_source_sections(source);
    let mut entries = parse_header_block(&top_level).warnings;
    for (name, body) in reusable {
        for (line_number, message) in parse_header_block(&body).warnings {
            entries.push((line_number, format!("program `{name}`: {message}")));
        }
    }
    entries.sort_by_key(|(line_number, _)| *line_number);
    entries
        .into_iter()
        .map(|(line_number, message)| format!("line {line_number}: {message}"))
        .collect()
}

#[derive(Default)]
struct ParsedHeaderBlock {
    description: Option<(usize, String)>,
    examples: Vec<(usize, String)>,
    warnings: Vec<(usize, String)>,
    description_error: Option<String>,
    example_error: Option<String>,
}

/// Partition source lines (with 1-based line numbers) into top-level lines and each
/// top-level `define a program named <name>` body, ignoring lines inside `"""` raw blocks.
fn split_source_sections(source: &str) -> (Vec<(usize, &str)>, Vec<(&str, Vec<(usize, &str)>)>) {
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);
    let mut top_level = Vec::new();
    let mut reusable: Vec<(&str, Vec<(usize, &str)>)> = Vec::new();
    let mut current: Option<(&str, Vec<(usize, &str)>)> = None;
    let mut in_raw_block = false;

    for (index, line) in source.lines().enumerate() {
        let number = index + 1;
        let trimmed = line.trim();
        let is_comment = trimmed.starts_with('#');
        if in_raw_block {
            if line.matches("\"\"\"").count() % 2 == 1 {
                in_raw_block = false;
            }
            continue;
        }
        if !is_comment && line.matches("\"\"\"").count() % 2 == 1 {
            in_raw_block = true;
            // Record the opening line as non-comment code in the enclosing section.
            let target = match &mut current {
                Some((_, body)) => body,
                None => &mut top_level,
            };
            target.push((number, line));
            continue;
        }

        let unindented = !trimmed.is_empty() && !line.starts_with(' ') && !line.starts_with('\t');
        if unindented {
            if let Some(finished) = current.take() {
                reusable.push(finished);
            }
            if let Some(name) = define_program_name(line) {
                top_level.push((number, line));
                current = Some((name, Vec::new()));
                continue;
            }
        }

        if let Some((_, body)) = &mut current {
            body.push((number, line));
        } else {
            top_level.push((number, line));
        }
    }
    if let Some(finished) = current.take() {
        reusable.push(finished);
    }
    (top_level, reusable)
}

fn define_program_name(line: &str) -> Option<&str> {
    let parts: Vec<&str> = line.split_ascii_whitespace().collect();
    if parts.len() == 5
        && parts[0] == "define"
        && parts[1] == "a"
        && parts[2] == "program"
        && parts[3] == "named"
    {
        Some(parts[4])
    } else {
        None
    }
}

fn parse_header_block(lines: &[(usize, &str)]) -> ParsedHeaderBlock {
    let mut parsed = ParsedHeaderBlock::default();
    let mut seen_code = false;
    let mut in_description = false;

    for &(number, raw_line) in lines {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            in_description = false;
            continue;
        }
        if !trimmed.starts_with('#') {
            seen_code = true;
            in_description = false;
            continue;
        }

        if let Some(rest) = header_rest(trimmed, DESCRIPTION_HEADER) {
            in_description = false;
            if seen_code {
                parsed.warnings.push((
                    number,
                    format!(
                        "`# {DESCRIPTION_HEADER}` header must appear in the leading comment block"
                    ),
                ));
                continue;
            }
            let text = rest.trim();
            if text.is_empty() {
                let message = format!("`# {DESCRIPTION_HEADER}` needs text after the colon");
                parsed.warnings.push((number, message.clone()));
                parsed.description_error.get_or_insert(message);
            } else if let Some((first_line, _)) = &parsed.description {
                let message = format!(
                    "more than one `# {DESCRIPTION_HEADER}` header in the leading comments"
                );
                parsed.warnings.push((
                    number,
                    format!(
                        "duplicate `# {DESCRIPTION_HEADER}` header (first seen on line {first_line})"
                    ),
                ));
                parsed.description_error.get_or_insert(message);
            } else {
                parsed.description = Some((number, text.to_owned()));
                in_description = true;
            }
        } else if trimmed.contains(DESCRIPTION_WORD) {
            in_description = false;
            if seen_code {
                parsed.warnings.push((
                    number,
                    format!(
                        "`# {DESCRIPTION_HEADER}` header must appear in the leading comment block"
                    ),
                ));
            } else {
                let message = format!("malformed `# {DESCRIPTION_HEADER}` header: {trimmed}");
                parsed.warnings.push((number, message.clone()));
                parsed.description_error.get_or_insert(message);
            }
        } else if let Some(rest) = header_rest(trimmed, EXAMPLE_HEADER) {
            in_description = false;
            if seen_code {
                parsed.warnings.push((
                    number,
                    format!("`# {EXAMPLE_HEADER}` header must appear in the leading comment block"),
                ));
                continue;
            }
            let text = rest.trim();
            if text.is_empty() {
                let message = format!("`# {EXAMPLE_HEADER}` needs text after the colon");
                parsed.warnings.push((number, message.clone()));
                parsed.example_error.get_or_insert(message);
            } else {
                if let Some((first_line, _)) = parsed
                    .examples
                    .iter()
                    .find(|(_, existing)| existing == text)
                {
                    parsed.warnings.push((
                        number,
                        format!(
                            "duplicate `# {EXAMPLE_HEADER}` header (first seen on line {first_line})"
                        ),
                    ));
                }
                parsed.examples.push((number, text.to_owned()));
            }
        } else if trimmed.contains(EXAMPLE_WORD) {
            in_description = false;
            if seen_code {
                parsed.warnings.push((
                    number,
                    format!("`# {EXAMPLE_HEADER}` header must appear in the leading comment block"),
                ));
            } else {
                let message = format!("malformed `# {EXAMPLE_HEADER}` header: {trimmed}");
                parsed.warnings.push((number, message.clone()));
                parsed.example_error.get_or_insert(message);
            }
        } else if in_description {
            if let Some(continuation) = description_continuation(trimmed) {
                if let Some((_, description)) = &mut parsed.description {
                    description.push(' ');
                    description.push_str(continuation);
                }
            } else {
                in_description = false;
            }
        }
    }

    parsed
}

fn description_continuation(comment: &str) -> Option<&str> {
    let after_hashes = comment.strip_prefix('#')?.trim_start_matches('#');
    let body = after_hashes
        .strip_prefix("  ")
        .or_else(|| after_hashes.strip_prefix('\t'))?;
    let trimmed = body.trim();
    if trimmed.is_empty()
        || trimmed.contains(DESCRIPTION_WORD)
        || trimmed.contains(EXAMPLE_WORD)
        || trimmed.contains(POLICY_WORD)
        || trimmed.starts_with(OMARCHY_PREFIX)
    {
        return None;
    }
    Some(trimmed)
}

fn header_rest<'a>(comment: &'a str, header: &str) -> Option<&'a str> {
    comment
        .strip_prefix('#')?
        .trim_start()
        .trim_start_matches('#')
        .trim_start()
        .strip_prefix(header)
}

fn render_text(description: &Value) -> String {
    let mut text = String::new();
    if let Some(purpose) = description["description"].as_str() {
        text.push_str(&format!("{}\n\n", escape_terminal_field(purpose)));
    }
    let usage = escape_terminal_field(description["usage"].as_str().unwrap_or(""));
    text.push_str(&format!("{usage}\n"));
    if let Some(output) = description
        .get("output")
        .filter(|output| output.is_object())
    {
        text.push_str(&format!(
            "\nOutput: {}",
            escape_terminal_field(output["type"].as_str().unwrap_or(""))
        ));
        if let Some(choices) = output
            .get("choices")
            .and_then(Value::as_array)
            .filter(|items| !items.is_empty())
        {
            let formatted = choices
                .iter()
                .filter_map(Value::as_str)
                .map(|choice| escape_terminal_field(&format!("{choice:?}")))
                .collect::<Vec<_>>()
                .join(", ");
            text.push_str(&format!("  one of [{formatted}]"));
        }
        if let Some(schema) = output.get("schema").and_then(Value::as_str) {
            text.push_str(&format!(
                "  matching {}",
                escape_terminal_field(&format!("{schema:?}"))
            ));
        }
        push_description(&mut text, output);
    }
    let inputs = description["inputs"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if inputs.is_empty() {
        text.push_str("\nInputs: none\n");
    } else {
        let (options, arguments): (Vec<&Value>, Vec<&Value>) = inputs
            .iter()
            .partition(|input| input["spelling"].is_string());
        if !options.is_empty() {
            text.push_str("\nOptions:\n");
            for option in options {
                let spelling = escape_terminal_field(option["spelling"].as_str().unwrap_or(""));
                text.push_str(&format!(
                    "  {spelling:<30}  {}  {}",
                    option["type"].as_str().unwrap_or(""),
                    requirement(option)
                ));
                if let Some(env) = option["env"].as_str() {
                    text.push_str(&format!("  [env: {}]", escape_terminal_field(env)));
                }
                push_description(&mut text, option);
            }
            text.push_str("  -h, --help                      show this help\n");
        }
        if !arguments.is_empty() {
            text.push_str("\nInputs:\n");
            for input in arguments {
                let name = escape_terminal_field(input["name"].as_str().unwrap_or(""));
                text.push_str(&format!(
                    "  {}  {}  {}",
                    name,
                    input["type"].as_str().unwrap_or(""),
                    requirement(input)
                ));
                if let Some(source) = input["source"].as_str() {
                    text.push_str(&format!("  (from {})", escape_terminal_field(source)));
                }
                push_description(&mut text, input);
            }
        }
    }
    if let Some(examples) = description["examples"]
        .as_array()
        .filter(|items| !items.is_empty())
    {
        text.push_str("\nExamples:\n");
        for example in examples {
            if let Some(line) = example.as_str() {
                text.push_str(&format!("  {}\n", escape_terminal_field(line)));
            }
        }
    }
    if let Some(programs) = description["programs"]
        .as_object()
        .filter(|items| !items.is_empty())
    {
        text.push_str("\nPrograms:\n");
        for (name, meta) in programs {
            text.push_str(&format!("  {}", escape_terminal_field(name)));
            if let Some(desc) = meta["description"].as_str() {
                text.push_str(&format!("  {}", escape_terminal_field(desc)));
            }
            text.push('\n');
            if let Some(examples) = meta["examples"].as_array() {
                for example in examples {
                    if let Some(line) = example.as_str() {
                        text.push_str(&format!("    example: {}\n", escape_terminal_field(line)));
                    }
                }
            }
        }
    }
    if let Some(omarchy) = description
        .get("omarchy")
        .and_then(Value::as_object)
        .filter(|items| !items.is_empty())
    {
        let mut lines = Vec::new();
        if let Some(summary) = omarchy.get("summary").and_then(Value::as_str) {
            lines.push(format!("  summary: {}", escape_terminal_field(summary)));
        }
        if let Some(desc) = omarchy.get("description").and_then(Value::as_str) {
            if description["description"].as_str() != Some(desc) {
                lines.push(format!("  description: {}", escape_terminal_field(desc)));
            }
        }
        if let Some(args) = omarchy.get("args").and_then(Value::as_str) {
            lines.push(format!("  args: {}", escape_terminal_field(args)));
        }
        if let Some(group) = omarchy.get("group").and_then(Value::as_str) {
            lines.push(format!("  group: {}", escape_terminal_field(group)));
        }
        if let Some(category) = omarchy.get("category").and_then(Value::as_str) {
            lines.push(format!("  category: {}", escape_terminal_field(category)));
        }
        if let Some(aliases) = omarchy
            .get("aliases")
            .and_then(Value::as_array)
            .filter(|items| !items.is_empty())
        {
            let joined = aliases
                .iter()
                .filter_map(Value::as_str)
                .map(escape_terminal_field)
                .collect::<Vec<_>>()
                .join(", ");
            lines.push(format!("  alias: {joined}"));
        }
        if let Some(flags) = omarchy
            .get("flags")
            .and_then(Value::as_array)
            .filter(|items| !items.is_empty())
        {
            let joined = flags
                .iter()
                .filter_map(Value::as_str)
                .map(escape_terminal_field)
                .collect::<Vec<_>>()
                .join(" | ");
            lines.push(format!("  flags: {joined}"));
        }
        if let Some(examples) = omarchy
            .get("examples")
            .and_then(Value::as_array)
            .filter(|items| !items.is_empty())
        {
            let shown_examples = description.get("examples").and_then(Value::as_array);
            if shown_examples != Some(examples) {
                let joined = examples
                    .iter()
                    .filter_map(Value::as_str)
                    .map(escape_terminal_field)
                    .collect::<Vec<_>>()
                    .join(" | ");
                lines.push(format!("  examples: {joined}"));
            }
        }
        if let Some(requires) = omarchy
            .get("requires")
            .and_then(Value::as_array)
            .filter(|items| !items.is_empty())
        {
            let joined = requires
                .iter()
                .filter_map(Value::as_str)
                .map(escape_terminal_field)
                .collect::<Vec<_>>()
                .join(", ");
            lines.push(format!("  requires: {joined}"));
        }
        if let Some(hidden) = omarchy.get("hidden").and_then(Value::as_bool) {
            lines.push(format!("  hidden: {hidden}"));
        }
        if let Some(requires_sudo) = omarchy.get("requires_sudo").and_then(Value::as_bool) {
            lines.push(format!("  requires-sudo: {requires_sudo}"));
        }
        if !lines.is_empty() {
            text.push_str("\nOmarchy:\n");
            for line in lines {
                text.push_str(&line);
                text.push('\n');
            }
        }
    }
    escape_controls(&text)
}

fn requirement(input: &Value) -> String {
    if input["required"] == true {
        "required".to_owned()
    } else {
        escape_terminal_field(&format!("default {}", input["default"]))
    }
}

fn push_description(text: &mut String, input: &Value) {
    if let Some(description) = input["description"].as_str() {
        text.push_str(&format!("  {}", escape_terminal_field(description)));
    }
    text.push('\n');
}

/// The `# omarchy:` lines the declarations can supply, one per line. `summary` joins
/// the `described as` texts, and `args` lists the positional inputs. Keys that need
/// information the language does not declare (group, alias, hidden, requires-sudo)
/// are not emitted. Use [`render_omarchy_headers`] to emit a full header block with
/// explicit [`OmarchyMetadata`] values.
pub fn render_omarchy_metadata(program: &Program) -> String {
    let mut lines = Vec::new();
    let summary: Vec<String> = program
        .inputs
        .iter()
        .filter_map(|input| input.description.as_deref().map(header_value))
        .filter(|value| !value.is_empty())
        .collect();
    if !summary.is_empty() {
        lines.push(format!("# omarchy:summary={}", summary.join("; ")));
    }
    let args: Vec<String> = program.inputs.iter().filter_map(argument_token).collect();
    if !args.is_empty() {
        lines.push(format!("# omarchy:args={}", args.join(" ")));
    }
    lines.iter().map(|line| format!("{line}\n")).collect()
}

/// Generate a canonical `# omarchy:` header comment block from a parsed program's
/// declarations and explicit [`OmarchyMetadata`].
///
/// Explicit fields in `metadata` take precedence. Missing `summary`, `args`, and `flags`
/// values are synthesized from the program's `accept` declarations when available. Every
/// emitted value is sanitized with `header_value` so control characters and line
/// separators cannot break out of the comment line.
pub fn render_omarchy_headers(program: &Program, metadata: &OmarchyMetadata) -> String {
    let mut lines = Vec::new();

    let summary = metadata
        .summary
        .as_deref()
        .map(header_value)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            let parts: Vec<String> = program
                .inputs
                .iter()
                .filter_map(|input| input.description.as_deref().map(header_value))
                .filter(|value| !value.is_empty())
                .collect();
            (!parts.is_empty()).then(|| parts.join("; "))
        });
    if let Some(value) = summary {
        lines.push(format!("# omarchy:summary={value}"));
    }

    if let Some(value) = metadata
        .description
        .as_deref()
        .map(header_value)
        .filter(|value| !value.is_empty())
    {
        lines.push(format!("# omarchy:description={value}"));
    }

    if let Some(value) = metadata
        .usage
        .as_deref()
        .map(header_value)
        .filter(|value| !value.is_empty())
    {
        lines.push(format!("# omarchy:usage={value}"));
    }

    let args = metadata
        .args
        .as_deref()
        .map(header_value)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            let tokens: Vec<String> = program.inputs.iter().filter_map(argument_token).collect();
            (!tokens.is_empty()).then(|| tokens.join(" "))
        });
    if let Some(value) = args {
        lines.push(format!("# omarchy:args={value}"));
    }

    if let Some(value) = metadata
        .group
        .as_deref()
        .map(header_value)
        .filter(|value| !value.is_empty())
    {
        lines.push(format!("# omarchy:group={value}"));
    }

    if let Some(value) = metadata
        .category
        .as_deref()
        .map(header_value)
        .filter(|value| !value.is_empty())
    {
        lines.push(format!("# omarchy:category={value}"));
    }

    for alias in &metadata.aliases {
        let value = header_value(alias);
        if !value.is_empty() {
            lines.push(format!("# omarchy:alias={value}"));
        }
    }

    let flags: Vec<String> = if metadata.flags.is_empty() {
        program
            .inputs
            .iter()
            .filter_map(flag_spelling)
            .map(|flag| header_value(&flag))
            .filter(|value| !value.is_empty())
            .collect()
    } else {
        metadata
            .flags
            .iter()
            .map(|flag| header_value(flag))
            .filter(|value| !value.is_empty())
            .collect()
    };
    if !flags.is_empty() {
        lines.push(format!("# omarchy:flags={}", flags.join(" | ")));
    }

    let examples: Vec<String> = metadata
        .examples
        .iter()
        .map(|example| header_value(example))
        .filter(|value| !value.is_empty())
        .collect();
    if !examples.is_empty() {
        lines.push(format!("# omarchy:examples={}", examples.join(" | ")));
    }

    let requires: Vec<String> = metadata
        .requires
        .iter()
        .map(|item| header_value(item))
        .filter(|value| !value.is_empty())
        .collect();
    if !requires.is_empty() {
        lines.push(format!("# omarchy:requires={}", requires.join(", ")));
    }

    if let Some(hidden) = metadata.hidden {
        lines.push(format!("# omarchy:hidden={hidden}"));
    }

    if let Some(requires_sudo) = metadata.requires_sudo {
        lines.push(format!("# omarchy:requires-sudo={requires_sudo}"));
    }

    lines.iter().map(|line| format!("{line}\n")).collect()
}

/// Parse and validate all `# omarchy:` CLI metadata headers in `source`.
///
/// Fails closed with line-numbered diagnostics if any `# omarchy:` header is malformed,
/// uses an unknown key, has an empty or invalid value, repeats a single-value key, or
/// sits past the first 80 lines.
pub fn parse_omarchy_headers(source: &str) -> Result<OmarchyMetadata> {
    let parsed = parse_omarchy_block(source);
    if !parsed.problems.is_empty() {
        bail!("{}", parsed.problems.join("\n"));
    }
    Ok(parsed.metadata)
}

/// Validation diagnostics for `# omarchy:` headers in `source`, without checking
/// agreement against a parsed program's `accept` declarations.
pub fn omarchy_header_warnings(source: &str) -> Vec<String> {
    parse_omarchy_block(source).problems
}

/// Problems with `# omarchy:` lines already in a command file: malformed or unknown
/// headers, duplicate single-value keys, invalid booleans, lines past the first 80
/// lines, or declaration-derived keys (`summary`, `args`) that differ from what
/// `render_omarchy_metadata` generates.
pub fn omarchy_metadata_problems(source: &str, program: &Program) -> Vec<String> {
    let generated = render_omarchy_metadata(program);
    let expected: BTreeMap<&str, &str> = generated
        .lines()
        .filter_map(|line| Some((metadata_key(line)?, line)))
        .collect();
    let parsed = parse_omarchy_block(source);
    let mut problems = parsed.problems;
    for (number, line, key) in parsed.declaration_lines {
        if key == "summary" || key == "args" {
            if expected.get(key.as_str()).copied() != Some(line.as_str()) {
                problems.push(format!(
                    "line {number}: `# omarchy:{key}` does not match the program's declarations"
                ));
            }
        }
    }
    problems
}

struct ParsedOmarchyBlock {
    metadata: OmarchyMetadata,
    problems: Vec<String>,
    declaration_lines: Vec<(usize, String, String)>,
}

fn parse_omarchy_block(source: &str) -> ParsedOmarchyBlock {
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);
    let mut metadata = OmarchyMetadata::default();
    let mut problems = Vec::new();
    let mut declaration_lines = Vec::new();
    let mut seen_single: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut in_raw_block = false;

    for (index, line) in source.lines().enumerate() {
        let number = index + 1;
        let trimmed = line.trim();
        let is_comment = trimmed.starts_with('#');
        if in_raw_block {
            if line.matches("\"\"\"").count() % 2 == 1 {
                in_raw_block = false;
            }
            continue;
        }
        if !is_comment && line.matches("\"\"\"").count() % 2 == 1 {
            in_raw_block = true;
            continue;
        }
        if !is_comment {
            continue;
        }
        let Some(after_hashes) = trimmed
            .strip_prefix('#')
            .map(|rest| rest.trim_start_matches('#').trim_start())
        else {
            continue;
        };
        let Some(body) = after_hashes.strip_prefix(OMARCHY_PREFIX) else {
            continue;
        };
        let Some((raw_key, raw_value)) = body.split_once('=') else {
            if index >= OMARCHY_WINDOW {
                problems.push(format!(
                    "line {number}: `# omarchy:` metadata must sit within the first {OMARCHY_WINDOW} lines"
                ));
            }
            problems.push(format!(
                "line {number}: malformed `# omarchy:` header (expected `# omarchy:KEY=VALUE`): {trimmed}"
            ));
            continue;
        };
        let key = raw_key.trim();
        if key.is_empty() {
            if index >= OMARCHY_WINDOW {
                problems.push(format!(
                    "line {number}: `# omarchy:` metadata must sit within the first {OMARCHY_WINDOW} lines"
                ));
            }
            problems.push(format!(
                "line {number}: malformed `# omarchy:` header (missing key): {trimmed}"
            ));
            continue;
        }
        if raw_key != key {
            problems.push(format!(
                "line {number}: malformed `# omarchy:` header (unexpected whitespace around key `{key}`): {trimmed}"
            ));
            continue;
        }
        if index >= OMARCHY_WINDOW {
            problems.push(format!(
                "line {number}: `# omarchy:` metadata must sit within the first {OMARCHY_WINDOW} lines"
            ));
        }
        let value = raw_value.trim();
        if value.is_empty() {
            problems.push(format!(
                "line {number}: `# omarchy:{key}` needs a value after '='"
            ));
            continue;
        }
        match key {
            "summary" => {
                declaration_lines.push((number, line.to_owned(), key.to_owned()));
                set_single_header(
                    &mut metadata.summary,
                    &mut seen_single,
                    "summary",
                    number,
                    value.to_owned(),
                    &mut problems,
                );
            }
            "description" => {
                set_single_header(
                    &mut metadata.description,
                    &mut seen_single,
                    "description",
                    number,
                    value.to_owned(),
                    &mut problems,
                );
            }
            "usage" => {
                set_single_header(
                    &mut metadata.usage,
                    &mut seen_single,
                    "usage",
                    number,
                    value.to_owned(),
                    &mut problems,
                );
            }
            "args" => {
                declaration_lines.push((number, line.to_owned(), key.to_owned()));
                set_single_header(
                    &mut metadata.args,
                    &mut seen_single,
                    "args",
                    number,
                    value.to_owned(),
                    &mut problems,
                );
            }
            "group" => {
                set_single_header(
                    &mut metadata.group,
                    &mut seen_single,
                    "group",
                    number,
                    value.to_owned(),
                    &mut problems,
                );
            }
            "category" => {
                set_single_header(
                    &mut metadata.category,
                    &mut seen_single,
                    "category",
                    number,
                    value.to_owned(),
                    &mut problems,
                );
            }
            "hidden" => {
                match parse_omarchy_bool(value) {
                    Some(flag) => set_single_header(
                        &mut metadata.hidden,
                        &mut seen_single,
                        "hidden",
                        number,
                        flag,
                        &mut problems,
                    ),
                    None => problems.push(format!(
                        "line {number}: `# omarchy:hidden` expects `true` or `false`, got `{value}`"
                    )),
                }
            }
            "requires-sudo" => {
                match parse_omarchy_bool(value) {
                    Some(flag) => set_single_header(
                        &mut metadata.requires_sudo,
                        &mut seen_single,
                        "requires-sudo",
                        number,
                        flag,
                        &mut problems,
                    ),
                    None => problems.push(format!(
                        "line {number}: `# omarchy:requires-sudo` expects `true` or `false`, got `{value}`"
                    )),
                }
            }
            "alias" => match split_non_empty_list(value, ',') {
                Ok(items) => metadata.aliases.extend(items),
                Err(message) => problems.push(format!(
                    "line {number}: malformed `# omarchy:alias` header ({message})"
                )),
            },
            "flags" => match split_non_empty_list(value, '|') {
                Ok(items) => metadata.flags.extend(items),
                Err(message) => problems.push(format!(
                    "line {number}: malformed `# omarchy:flags` header ({message})"
                )),
            },
            "example" => metadata.examples.push(value.to_owned()),
            "examples" => match split_non_empty_list(value, '|') {
                Ok(items) => metadata.examples.extend(items),
                Err(message) => problems.push(format!(
                    "line {number}: malformed `# omarchy:examples` header ({message})"
                )),
            },
            "requires" => match split_non_empty_list(value, ',') {
                Ok(items) => metadata.requires.extend(items),
                Err(message) => problems.push(format!(
                    "line {number}: malformed `# omarchy:requires` header ({message})"
                )),
            },
            other => problems.push(format!(
                "line {number}: unknown `# omarchy:` metadata key `{other}`; expected one of: {}",
                OMARCHY_KEYS.join(", ")
            )),
        }
    }

    ParsedOmarchyBlock {
        metadata,
        problems,
        declaration_lines,
    }
}

fn set_single_header<T>(
    slot: &mut Option<T>,
    seen: &mut BTreeMap<&'static str, usize>,
    key: &'static str,
    number: usize,
    value: T,
    problems: &mut Vec<String>,
) {
    if let Some(first_line) = seen.get(key) {
        problems.push(format!(
            "line {number}: duplicate `# omarchy:{key}` header (first seen on line {first_line})"
        ));
    } else {
        seen.insert(key, number);
        *slot = Some(value);
    }
}

fn parse_omarchy_bool(value: &str) -> Option<bool> {
    match value {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

fn split_non_empty_list(value: &str, separator: char) -> Result<Vec<String>, &'static str> {
    let mut items = Vec::new();
    for part in value.split(separator) {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            return Err("empty list entry");
        }
        items.push(trimmed.to_owned());
    }
    Ok(items)
}

/// The key of an `# omarchy:KEY=VALUE` line, or `None` for any other line.
fn metadata_key(line: &str) -> Option<&str> {
    line.strip_prefix("# omarchy:")?
        .split_once('=')
        .map(|(key, _)| key)
}

/// One positional input as Omarchy writes it: `<name>` when required, `[name]` when
/// it has a default, and `a|b|c` for `one of` choices. A variadic input is `[name...]`.
fn argument_token(input: &InputDeclaration) -> Option<String> {
    let body = match &input.source {
        Some(InputSource::Argument(_)) => match input.choices.as_deref() {
            Some(choices) if !choices.is_empty() => choices
                .iter()
                .map(|choice| header_value(choice))
                .collect::<Vec<_>>()
                .join("|"),
            _ => header_value(&input.name),
        },
        Some(InputSource::Arguments) => format!("{}...", header_value(&input.name)),
        _ => return None,
    };
    let variadic = matches!(input.source, Some(InputSource::Arguments));
    Some(if input.default.is_none() && !variadic {
        format!("<{body}>")
    } else {
        format!("[{body}]")
    })
}

/// Makes text safe inside one `#` comment line: control characters and line
/// separators become spaces, so no text can end the comment early.
fn header_value(text: &str) -> String {
    text.chars()
        .map(|character| {
            if character.is_control() || matches!(character, '\u{2028}' | '\u{2029}') {
                ' '
            } else {
                character
            }
        })
        .collect::<String>()
        .trim()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::{describe, render_text};
    use serde_json::json;

    #[test]
    fn declared_output_is_reported_next_to_the_inputs() {
        let declared = crate::parser::parse(
            "accept name as text\nproduce json described as \"Per-host report\"\nrun \"true\"\n",
        )
        .unwrap();
        let description = describe(&declared, "report.program");
        assert_eq!(
            description["output"],
            json!({"type": "json", "description": "Per-host report", "line": 2})
        );
        let text = render_text(&description);
        assert!(text.contains("\nOutput: json  Per-host report\n"), "{text}");
        assert!(text.contains("\nInputs:\n  name  text  required"), "{text}");

        let plain = crate::parser::parse("run \"true\"\n").unwrap();
        let description = describe(&plain, "plain.program");
        assert!(description.get("output").is_none(), "{description}");
        assert!(!render_text(&description).contains("Output:"));
    }

    #[test]
    fn declared_output_choices_and_schema_are_reported_safely() {
        let with_choices = crate::parser::parse(
            "produce text one of [\"ok\", \"degraded\"] described as \"Health status\"\nrun \"true\"\n",
        )
        .unwrap();
        let description = describe(&with_choices, "health.program");
        assert_eq!(description["output"]["choices"], json!(["ok", "degraded"]));
        assert!(description["output"].get("schema").is_none());
        let text = render_text(&description);
        assert!(
            text.contains("\nOutput: text  one of [\"ok\", \"degraded\"]  Health status\n"),
            "{text}"
        );

        let with_schema = crate::parser::parse(
            "produce json matching \"report.schema.json\" described as \"Report\"\nrun \"true\"\n",
        )
        .unwrap();
        let description = describe(&with_schema, "report.program");
        assert_eq!(description["output"]["schema"], json!("report.schema.json"));
        assert!(description["output"].get("choices").is_none());
        let text = render_text(&description);
        assert!(
            text.contains("\nOutput: json  matching \"report.schema.json\"  Report\n"),
            "{text}"
        );

        let escaped = json!({
            "usage": "execute tool",
            "inputs": [],
            "output": {
                "type": "text",
                "choices": ["ok\u{202e}"],
                "schema": "s\u{001b}.json",
                "description": null,
                "line": 1
            }
        });
        let rendered = render_text(&escaped);
        assert!(!rendered.contains('\u{202e}'));
        assert!(!rendered.contains('\u{001b}'));
    }

    #[test]
    fn generated_usage_places_flags_after_the_argument_separator() {
        let program =
            crate::parser::parse("accept verbose as boolean from flag \"--verbose\"\n").unwrap();
        let description = describe(&program, "tool.program");
        assert_eq!(
            description["usage"],
            "execute tool.program [--input NAME=VALUE ...] [-- OPTIONS]"
        );
    }

    #[test]
    fn help_text_escapes_untrusted_descriptions_and_input_names() {
        let description = json!({
            "usage": "execute program",
            "inputs": [{
                "type": "text",
                "required": true,
                "default": null,
                "description": "clear\u{001b}\u{202e}",
                "name": "x\u{009b}",
                "source": null
            }]
        });
        let rendered = render_text(&description);
        assert!(!rendered.contains('\u{001b}'));
        assert!(!rendered.contains('\u{202e}'));
        assert!(!rendered.contains('\u{009b}'));
        assert!(rendered.contains(r"\u{1b}"));
        assert!(rendered.contains(r"\u{202e}"));
        assert!(rendered.contains(r"\u{9b}"));
    }

    #[test]
    fn help_fields_escape_line_controls_without_changing_template_layout() {
        let description = json!({
            "usage": "execute program\nInjected",
            "inputs": [{
                "type": "text",
                "required": true,
                "default": null,
                "description": "first\nsecond\tcolumn\u{2028}line\u{2029}paragraph",
                "name": "name\nInjected",
                "source": "environment NAME\nInjected"
            }]
        });

        let rendered = render_text(&description);
        assert_eq!(rendered.matches('\n').count(), 4, "{rendered:?}");
        assert!(rendered.contains(r"execute program\u{a}Injected"));
        assert!(rendered.contains(r"name\u{a}Injected"));
        assert!(rendered.contains(r"environment NAME\u{a}Injected"));
        assert!(rendered.contains(r"first\u{a}second\u{9}column\u{2028}line\u{2029}paragraph"));
    }

    #[test]
    fn omarchy_metadata_lists_described_inputs_and_positional_arguments() {
        let program = crate::parser::parse(
            "accept name as text from argument 1 described as \"Web app name\"\n\
             accept mode as text from argument 2 with default \"toggle\" described as \"Mode to apply\"\n",
        )
        .unwrap();
        assert_eq!(
            super::render_omarchy_metadata(&program),
            "# omarchy:summary=Web app name; Mode to apply\n# omarchy:args=<name> [mode]\n"
        );
    }

    #[test]
    fn omarchy_metadata_is_empty_without_described_or_positional_inputs() {
        let program =
            crate::parser::parse("accept verbose as boolean from flag \"--verbose\"\n").unwrap();
        assert_eq!(super::render_omarchy_metadata(&program), "");
    }

    #[test]
    fn omarchy_metadata_text_cannot_end_the_comment_line() {
        assert_eq!(super::header_value("a\nb\u{2028}c\r"), "a b c");
    }

    #[test]
    fn omarchy_lint_accepts_matching_lines_within_the_window() {
        let program = crate::parser::parse(
            "accept name as text from argument 1 described as \"Web app name\"\n",
        )
        .unwrap();
        let source = "#!/bin/sh\n# omarchy:summary=Web app name\n# omarchy:args=<name>\n";
        assert!(super::omarchy_metadata_problems(source, &program).is_empty());
    }

    #[test]
    fn omarchy_lint_reports_disagreeing_and_late_lines() {
        let program = crate::parser::parse(
            "accept name as text from argument 1 described as \"Web app name\"\n",
        )
        .unwrap();
        let disagreeing = "# omarchy:summary=Other text\n";
        let problems = super::omarchy_metadata_problems(disagreeing, &program);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("line 1"), "{problems:?}");

        let late = format!("{}# omarchy:summary=Web app name\n", "\n".repeat(80));
        let problems = super::omarchy_metadata_problems(&late, &program);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("first 80 lines"), "{problems:?}");
    }

    #[test]
    fn description_header_is_read_from_the_leading_comment_block_only() {
        let source = "#!/usr/bin/env execute\n# execute-description: Switch the theme\n\
                      # Purpose: an older comment\naccept name as text\n\
                      # execute-description: below the code is not read\n";
        assert_eq!(
            super::header_description(source).unwrap().as_deref(),
            Some("Switch the theme")
        );
        let late = "accept name as text\n# execute-description: too late\n";
        assert_eq!(super::header_description(late).unwrap(), None);
        assert_eq!(
            super::header_description("accept name as text\n").unwrap(),
            None
        );
    }

    #[test]
    fn description_header_fails_closed_on_malformed_empty_or_repeated_headers() {
        let malformed = "# execute-description Switch the theme\n";
        assert!(super::header_description(malformed).is_err());
        let empty = "# execute-description:   \n";
        assert!(super::header_description(empty).is_err());
        let repeated = "# execute-description: one\n## execute-description: two\n";
        assert!(super::header_description(repeated).is_err());
    }

    #[test]
    fn example_headers_are_listed_in_help_json_in_source_order() {
        let source = "# execute-description: Switch the theme\n\
                      # execute-example: execute theme.program --input theme_name=dark\n\
                      # execute-example: execute theme.program --input theme_name=light\n\
                      accept theme_name as text\nrun \"true\"\n";
        let program = crate::parser::parse(source).unwrap();
        let help = super::help_object(&program, "theme.program", source).unwrap();
        assert_eq!(
            help["examples"],
            json!([
                "execute theme.program --input theme_name=dark",
                "execute theme.program --input theme_name=light"
            ])
        );
        assert_eq!(help["description"], json!("Switch the theme"));

        let plain = "accept name as text\nrun \"true\"\n";
        let program = crate::parser::parse(plain).unwrap();
        let help = super::help_object(&program, "plain.program", plain).unwrap();
        assert_eq!(help["examples"], json!([]));
        assert_eq!(help["description"], json!(null));
    }

    #[test]
    fn example_header_fails_closed_when_empty_or_malformed() {
        assert!(super::header_examples("# execute-example:   \n").is_err());
        assert!(super::header_examples("# execute-example run it\n").is_err());
        let late = "accept name as text\n# execute-example: too late\n";
        assert!(super::header_examples(late).unwrap().is_empty());
    }

    #[test]
    fn text_help_prints_the_description_above_the_usage_line() {
        let description = json!({
            "description": "Switch the desktop theme",
            "usage": "execute theme.program [--input NAME=VALUE ...] [-- OPTIONS]",
            "inputs": []
        });
        let rendered = render_text(&description);
        assert!(
            rendered.starts_with(
                "Switch the desktop theme\n\nexecute theme.program [--input NAME=VALUE ...] [-- OPTIONS]\n"
            ),
            "{rendered:?}"
        );
        assert!(rendered.contains("Inputs: none"));
    }

    #[test]
    fn text_help_renders_examples_and_reusable_program_headers_safely() {
        let description = json!({
            "description": "Manage themes",
            "usage": "execute theme.program [--input NAME=VALUE ...] [-- OPTIONS]",
            "inputs": [],
            "examples": [
                "execute theme.program --input mode=dark",
                "execute theme.program --input mode=light\u{001b}\nInjected"
            ],
            "programs": {
                "apply": {
                    "description": "Apply a selected theme",
                    "examples": ["run program apply with mode \"dark\""]
                }
            }
        });
        let rendered = render_text(&description);
        assert!(rendered.contains("\nExamples:\n  execute theme.program --input mode=dark\n"));
        assert!(!rendered.contains('\u{001b}'));
        assert!(rendered.contains(r"mode=light\u{1b}\u{a}Injected"));
        assert!(rendered.contains(
            "\nPrograms:\n  apply  Apply a selected theme\n    example: run program apply with mode \"dark\"\n"
        ));
    }

    #[test]
    fn warnings_format_top_level_and_nested_issues_without_raw_block_false_positives() {
        let source = concat!(
            "# execute-description: first\n",
            "# execute-description: second\n",
            "# execute-example: execute tool.program --input x=1\n",
            "# execute-example: execute tool.program --input x=1\n",
            "use value \"\"\"\n",
            "# execute-description: inside raw string is literal\n",
            "\"\"\"\n",
            "define a program named helper\n",
            "  # execute-description missing colon\n",
            "  run \"true\"\n",
            "# execute-description: after code\n",
        );
        let warnings = super::header_warnings(source);
        assert_eq!(warnings.len(), 4, "{warnings:?}");
        assert!(warnings[0].starts_with("line 2:"));
        assert!(warnings[1].starts_with("line 4:"));
        assert!(warnings[2].starts_with("line 9:") && warnings[2].contains("program `helper`"));
        assert!(
            warnings[3].starts_with("line 11:") && warnings[3].contains("leading comment block")
        );
    }

    #[test]
    fn multiline_description_joins_indented_continuations_only() {
        let source = "# execute-description: Switch the desktop theme\n\
                      #   and reload the compositor.\n\
                      #\tSupports light and dark.\n\
                      # Purpose: separate comment stops continuation\n\
                      #   not joined\n\
                      accept theme_name as text\n";
        assert_eq!(
            super::header_description(source).unwrap().as_deref(),
            Some("Switch the desktop theme and reload the compositor. Supports light and dark.")
        );
    }
}
