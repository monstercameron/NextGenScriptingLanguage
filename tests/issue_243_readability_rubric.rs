//! Verification suite for GitHub issue #243:
//! Rubric — raise Readability to 8/10 ("A person who does not program can follow
//! what a script does and why, without the docs").
//!
//! Covers:
//! - `flow::agent::explain::explain_json` and `explain_text` plain-English plans
//!   with zero leaked Rust `Debug` formatting (`StepKind::`, `Value::String(`, etc.).
//! - `flow::agent::help::render_program_help` and `render_program_help_with_source`
//!   surfacing `# execute-description:`, `# execute-example:`, declared `accept`
//!   inputs, `produce` output, and `--` option separator formatting.
//! - `flow::format::format_program` idempotency and canonical readable layout
//!   across pipelines, conditionals, loops, try/catch/finally, and record/list
//!   literals (plus real shipped programs).
//! - Readability audit of shipped examples (`examples/demo/theme-refresh.program`,
//!   `docs/recipes/*.program`, and
//!   `examples/omarchy-ports/omarchy-monitor-profile/monitor-profile.program`).

use anyhow::Result;
use flow::agent::explain::{explain_json, explain_text, PROTOCOL as EXPLAIN_PROTOCOL};
use flow::agent::help::{
    describe_with_source, render_program_help, render_program_help_with_source,
    PROTOCOL as HELP_PROTOCOL,
};
use flow::ast::Value;
use flow::format::{format_diff, format_program, full_document_text_edit};
use flow::manifest::Registry;
use flow::parser::parse;
use serde_json::Value as Json;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

const FORBIDDEN_DEBUG_TOKENS: &[&str] = &[
    "StepKind::",
    "Value::String(",
    "Value::Integer(",
    "Value::Bool(",
    "Value::Number(",
    "Value::List(",
    "Value::Record(",
    "Value::Reference(",
    "Value::Null",
    "LoopKind::",
    "ConditionOperator::",
    "RedirectTarget::",
    "TempKind::",
    "TaskGroupMode::",
    "InputSource::",
    "InputType::",
    "Connection::",
    "Some(",
    "None,",
    "None}",
    "Ok(",
    "Err(",
];

const ALLOWED_STATEMENT_STARTERS: &[&str] = &[
    "execute",
    "accept",
    "produce",
    "run",
    "then",
    "pipe",
    "take",
    "read",
    "use",
    "if",
    "otherwise",
    "for",
    "parallel",
    "while",
    "repeat",
    "try",
    "catch",
    "finally",
    "fail",
    "exit",
    "return",
    "break",
    "continue",
    "with",
    "save",
    "append",
    "define",
    "on",
    "spawn",
    "inspect",
    "await",
    "cancel",
];

fn repo_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

/// Materialize bundled manifests into a private temp directory so tests avoid
/// host ACL differences while resolving real applet contracts.
fn bundled_registry(manifest_root: &Path) -> Result<Registry> {
    let index = flow::bundled_manifests::index()?;
    for (position, entry) in index.entries().iter().enumerate() {
        fs::write(manifest_root.join(entry.file()), index.body(position)?)?;
    }
    Registry::from_bundled(manifest_root)
}

fn assert_no_rust_debug_leaks(output: &str, context: &str) {
    for token in FORBIDDEN_DEBUG_TOKENS {
        assert!(
            !output.contains(token),
            "{context} leaked raw Rust Debug token {token:?}:\n{output}"
        );
    }
}

/// Strip a `#` comment outside double-quoted string literals.
fn strip_code_comment(line: &str) -> &str {
    let mut quoted = false;
    let mut escaped = false;
    for (index, ch) in line.char_indices() {
        if quoted {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                quoted = false;
            }
        } else if ch == '"' {
            quoted = true;
        } else if ch == '#' {
            return &line[..index];
        }
    }
    line
}

/// Return non-string segments of a code line so descriptive literal strings
/// (for example `"status: ok"`) do not trigger shell-operator checks.
fn outside_quotes(code: &str) -> String {
    let mut out = String::with_capacity(code.len());
    let mut quoted = false;
    let mut escaped = false;
    for ch in code.chars() {
        if quoted {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                quoted = false;
                out.push('"');
            }
        } else if ch == '"' {
            quoted = true;
            out.push('"');
        } else {
            out.push(ch);
        }
    }
    out
}

fn shipped_recipe_files() -> Result<Vec<PathBuf>> {
    let dir = repo_root().join("docs/recipes");
    let mut files = Vec::new();
    for entry in fs::read_dir(&dir)? {
        let path = entry?.path();
        if path.extension().and_then(|ext| ext.to_str()) == Some("program") {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

#[test]
fn explain_json_and_text_describe_control_flow_in_plain_english_without_debug_leaks() -> Result<()>
{
    let source = r#"accept root as text with default "/tmp/demo" described as "Base directory"
accept raw_json as text described as "JSON payload to inspect"
accept items as list of text with default ["alpha", "beta"]
use value {
  "name": "readability",
  "tags": ["plain", "english"]
} as meta
then encode meta as json
run path.join with parts [root, "report.json"] as report_path
run json.parse with text raw_json as parsed
take text at "/name" from parsed as target_name
if target_name is "alpha"
  for each item in items
    run "printf" with arguments ["item: %s (%s)\n", item, report_path]
otherwise if target_name is "retry"
  try
    repeat 2 times
      run "printf" with arguments ["retrying\n"]
  catch failure
    run "printf" with arguments ["recovered\n"]
    fail with message "fallback failed" and status 1
  finally
    run "printf" with arguments ["cleanup\n"]
otherwise
  run "printf" with arguments ["other: %s\n", target_name]
"#;

    let program = parse(source)?;
    let manifest_root = tempfile::tempdir()?;
    let registry = bundled_registry(manifest_root.path())?;

    let plan = explain_json(&program, &registry, "readability.program")?;
    assert_eq!(plan["protocol"], EXPLAIN_PROTOCOL);
    assert_eq!(plan["program"], "readability.program");
    assert!(
        plan["steps"].is_array(),
        "plan steps must be an array: {plan}"
    );
    assert!(
        plan["summary"].is_object(),
        "plan summary must be an object: {plan}"
    );
    assert_no_rust_debug_leaks(&serde_json::to_string_pretty(&plan)?, "explain_json");

    let mut resolved_applets = BTreeSet::new();
    for step in plan["steps"].as_array().expect("steps array") {
        if let Some(applet) = step["applet"].as_str() {
            resolved_applets.insert(applet.to_owned());
            assert_eq!(
                step["resolved"], true,
                "expected bundled applet {applet} to resolve in explain_json: {step}"
            );
        }
    }
    assert!(
        resolved_applets.contains("path.join") && resolved_applets.contains("json.parse"),
        "expected bundled applets in explain_json steps: {resolved_applets:?}"
    );

    let mut inputs = BTreeMap::new();
    inputs.insert(
        "raw_json".to_owned(),
        Value::String(r#"{"name":"SENTINEL_NEVER_LEAK_243"}"#.to_owned()),
    );
    let text = explain_text(&program, &registry, "readability.program", &inputs)?;
    assert_no_rust_debug_leaks(&text, "explain_text");
    assert!(
        !text.contains("SENTINEL_NEVER_LEAK_243"),
        "explain_text must preserve source spelling without substituting input values:\n{text}"
    );

    for expected in [
        "accept root as text; default \"/tmp/demo\"",
        "accept raw_json as text; required input",
        "accept items as list of text; default [\"alpha\", \"beta\"]",
        "use value {\"name\": \"readability\", \"tags\": [\"plain\", \"english\"]} as meta",
        "encode meta as json",
        "run path.join with parts [root, \"report.json\"] as report_path",
        "run json.parse with text raw_json as parsed",
        "take text \"/name\" from parsed as target_name",
        "if target_name is \"alpha\"",
        "for each item in items",
        "otherwise if target_name is \"retry\"",
        "try",
        "repeat 2 times",
        "catch failure",
        "fail with message \"fallback failed\" and status 1",
        "finally",
        "otherwise",
    ] {
        assert!(
            text.contains(expected),
            "explain_text missing plain-English line {expected:?}:\n{text}"
        );
    }

    // Confirm nested statements are visibly indented under control-flow headers.
    assert!(
        text.lines()
            .any(|line| line.starts_with("  line ") && line.contains("for each item in items")),
        "expected nested loop indented under `if`:\n{text}"
    );
    assert!(
        text.lines()
            .any(|line| line.starts_with("    line ") && line.contains("run \"printf\"")),
        "expected loop body indented under nested `for each`:\n{text}"
    );
    Ok(())
}

#[test]
fn explain_json_and_text_cover_shipped_flagship_examples() -> Result<()> {
    let manifest_root = tempfile::tempdir()?;
    let registry = bundled_registry(manifest_root.path())?;
    let mut inputs = BTreeMap::new();
    inputs.insert(
        "theme_name".to_owned(),
        Value::String("SENTINEL_THEME_243".to_owned()),
    );

    for relative in [
        "examples/demo/theme-refresh.program",
        "examples/omarchy-ports/omarchy-monitor-profile/monitor-profile.program",
    ] {
        let path = repo_root().join(relative);
        let source = fs::read_to_string(&path)?;
        let program = parse(&source)?;

        let plan = explain_json(&program, &registry, relative)?;
        assert_eq!(plan["protocol"], EXPLAIN_PROTOCOL, "{relative}");
        assert!(
            !plan["steps"].as_array().expect("steps array").is_empty(),
            "{relative} explain_json produced no steps"
        );
        assert_no_rust_debug_leaks(
            &serde_json::to_string_pretty(&plan)?,
            &format!("explain_json({relative})"),
        );

        let text = explain_text(&program, &registry, relative, &inputs)?;
        assert_no_rust_debug_leaks(&text, &format!("explain_text({relative})"));
        assert!(
            !text.contains("SENTINEL_THEME_243"),
            "explain_text({relative}) leaked supplied input value"
        );
        assert!(
            text.contains("line ") && text.contains("accept "),
            "explain_text({relative}) should show line-numbered declarations:\n{text}"
        );
    }
    Ok(())
}

#[test]
fn help_renders_headers_inputs_produce_output_and_option_separator() -> Result<()> {
    let source = concat!(
        "# execute-description: Check repository readability metrics\n",
        "#   and emit a structured report.\n",
        "# execute-example: execute readability.program --target src\n",
        "# execute-example: execute readability.program --target examples -- --format json\n",
        "accept target as text from argument 1 described as \"Directory to inspect\"\n",
        "accept format as text from option \"--format\" alias \"-f\" with default \"json\" described as \"Output format\"\n",
        "accept verbose as boolean from flag \"--verbose\" alias \"-v\" described as \"Show extra detail\"\n",
        "accept color as boolean from flag \"--color\" with default true described as \"Colorize output\"\n",
        "produce json matching \"report.schema.json\" described as \"Structured readability report\"\n",
        "run \"printf\" with arguments [\"checking %s (%s)\\n\", target, format]\n",
    );

    let program = parse(source)?;

    // AST-only `render_program_help` reports usage with `[-- OPTIONS]`, declared
    // `produce` output, flag/option spellings (including `--no-color`), and positional inputs.
    let basic_help = render_program_help(&program, "readability.program");
    assert_no_rust_debug_leaks(&basic_help, "render_program_help");
    assert!(
        basic_help
            .starts_with("execute readability.program [--input NAME=VALUE ...] [-- OPTIONS]\n"),
        "unexpected usage line with option separator:\n{basic_help}"
    );
    assert!(
        basic_help.contains(
            "\nOutput: json  matching \"report.schema.json\"  Structured readability report\n"
        ),
        "missing produce output section:\n{basic_help}"
    );
    assert!(
        basic_help.contains("--format VALUE, -f VALUE"),
        "missing --format option spelling:\n{basic_help}"
    );
    assert!(
        basic_help.contains("--verbose, -v"),
        "missing --verbose flag spelling:\n{basic_help}"
    );
    assert!(
        basic_help.contains("--color, --no-color"),
        "missing default-true flag negation:\n{basic_help}"
    );
    assert!(
        basic_help.contains("  -h, --help"),
        "missing standard help option:\n{basic_help}"
    );
    assert!(
        basic_help.contains("  target  text  required  (from argument 1)  Directory to inspect\n"),
        "missing positional accept input:\n{basic_help}"
    );

    // Source-aware `render_program_help_with_source` adds `# execute-description:`
    // (with continuation joining) and `# execute-example:` lines in source order.
    let full_help = render_program_help_with_source(&program, "readability.program", source)?;
    assert_no_rust_debug_leaks(&full_help, "render_program_help_with_source");
    assert!(
        full_help.starts_with(
            "Check repository readability metrics and emit a structured report.\n\n\
             execute readability.program [--input NAME=VALUE ...] [-- OPTIONS]\n"
        ),
        "description must appear above usage line:\n{full_help}"
    );
    assert!(
        full_help.contains(
            "\nExamples:\n  execute readability.program --target src\n  \
             execute readability.program --target examples -- --format json\n"
        ),
        "missing examples section in source order:\n{full_help}"
    );
    assert!(
        full_help.contains(
            "\nOutput: json  matching \"report.schema.json\"  Structured readability report\n"
        ),
        "missing produce output in full help:\n{full_help}"
    );

    // Verify structured JSON help matches the rendered text contract.
    let json_help = describe_with_source(&program, "readability.program", source)?;
    assert_eq!(json_help["protocol"], HELP_PROTOCOL);
    assert_eq!(
        json_help["usage"],
        "execute readability.program [--input NAME=VALUE ...] [-- OPTIONS]"
    );
    assert_eq!(
        json_help["description"],
        "Check repository readability metrics and emit a structured report."
    );
    assert_eq!(
        json_help["examples"],
        serde_json::json!([
            "execute readability.program --target src",
            "execute readability.program --target examples -- --format json"
        ])
    );
    assert_eq!(json_help["output"]["type"], "json");
    assert_eq!(json_help["output"]["schema"], "report.schema.json");
    assert_eq!(
        json_help["output"]["description"],
        "Structured readability report"
    );
    assert_eq!(
        json_help["inputs"].as_array().expect("inputs array").len(),
        4
    );

    // Verify `produce ... one of [...]` choices also render cleanly.
    let choices_source = concat!(
        "# execute-description: Check system health\n",
        "produce text one of [\"ok\", \"degraded\"] described as \"Health status\"\n",
        "run \"true\"\n",
    );
    let choices_program = parse(choices_source)?;
    let choices_help =
        render_program_help_with_source(&choices_program, "health.program", choices_source)?;
    assert!(
        choices_help.contains("\nOutput: text  one of [\"ok\", \"degraded\"]  Health status\n"),
        "missing output choices in help:\n{choices_help}"
    );
    assert!(choices_help.contains("Inputs: none"));
    assert_no_rust_debug_leaks(&choices_help, "choices render_program_help_with_source");
    Ok(())
}

#[test]
fn format_program_is_canonical_and_idempotent_across_language_constructs() -> Result<()> {
    let messy = concat!(
        "\r\n\r\n",
        "      #   Readability check workflow\r\n",
        "\r\n\r\n\r\n",
        "accept mode as text with default \"check\"   \r\n",
        "accept items as list of text with default [\"alpha\", \"beta\"]\t\r\n",
        "\r\n\r\n",
        "use value {\r\n",
        "\"name\": \"readability\",\r\n",
        "\"tags\": [\r\n",
        "\"plain\",\r\n",
        "\"english\"\r\n",
        "]\r\n",
        "} as meta\r\n",
        "then encode meta as json   \r\n",
        "\r\n",
        "if mode is \"check\"\r\n",
        "      for each item in items\r\n",
        "          run \"printf\" with arguments [\"item: %s\\n\", item]   \r\n",
        "otherwise if mode is \"skip\"\r\n",
        "    run \"printf\" with arguments [\"skipped\\n\"]\r\n",
        "otherwise\r\n",
        "    try\r\n",
        "        repeat 2 times\r\n",
        "            run \"printf\" with arguments [\"fallback\\n\"]\r\n",
        "    catch err\r\n",
        "        run \"printf\" with arguments [\"recovered\\n\"]\r\n",
        "        fail with message \"fallback failed\" and status 1\r\n",
        "    finally\r\n",
        "        run \"printf\" with arguments [\"done\\n\"]\r\n\r\n",
    );

    let expected = concat!(
        "#   Readability check workflow\n",
        "\n",
        "accept mode as text with default \"check\"\n",
        "accept items as list of text with default [\"alpha\", \"beta\"]\n",
        "\n",
        "use value {\n",
        "  \"name\": \"readability\",\n",
        "  \"tags\": [\n",
        "    \"plain\",\n",
        "    \"english\"\n",
        "  ]\n",
        "} as meta\n",
        "then encode meta as json\n",
        "\n",
        "if mode is \"check\"\n",
        "  for each item in items\n",
        "    run \"printf\" with arguments [\"item: %s\\n\", item]\n",
        "otherwise if mode is \"skip\"\n",
        "  run \"printf\" with arguments [\"skipped\\n\"]\n",
        "otherwise\n",
        "  try\n",
        "    repeat 2 times\n",
        "      run \"printf\" with arguments [\"fallback\\n\"]\n",
        "  catch err\n",
        "    run \"printf\" with arguments [\"recovered\\n\"]\n",
        "    fail with message \"fallback failed\" and status 1\n",
        "  finally\n",
        "    run \"printf\" with arguments [\"done\\n\"]\n",
    );

    let once = format_program(messy)?;
    assert_eq!(once, expected);
    assert!(!once.contains('\r'), "canonical format must use LF endings");

    let twice = format_program(&once)?;
    assert_eq!(twice, once, "format_program must be idempotent");
    assert_eq!(
        format_diff(&once, &twice),
        "",
        "already-canonical output must have empty diff"
    );
    assert_eq!(
        full_document_text_edit(&once)?,
        None,
        "already-canonical output must emit no LSP formatting edit"
    );
    let edit =
        full_document_text_edit(messy)?.expect("messy input should produce a formatting edit");
    assert_eq!(edit["newText"], Json::String(once.clone()));
    Ok(())
}

#[test]
fn shipped_examples_and_recipes_are_readable_and_free_of_opaque_shell_constructs() -> Result<()> {
    let mut files = vec![
        repo_root().join("examples/demo/theme-refresh.program"),
        repo_root().join("examples/omarchy-ports/omarchy-monitor-profile/monitor-profile.program"),
    ];
    let recipes = shipped_recipe_files()?;
    assert!(
        recipes.len() >= 27,
        "expected at least 27 shipped recipes in docs/recipes, found {}",
        recipes.len()
    );
    files.extend(recipes);

    let mut combined_code = String::new();
    let mut seen_starters = BTreeSet::new();

    for path in &files {
        let display = path
            .strip_prefix(repo_root())
            .unwrap_or(path)
            .display()
            .to_string();
        let source = fs::read_to_string(path)?;
        let _parsed = parse(&source).map_err(|err| anyhow::anyhow!("{display}: {err:#}"))?;

        let formatted = format_program(&source)
            .map_err(|err| anyhow::anyhow!("{display} failed format_program: {err}"))?;
        let reformatted = format_program(&formatted)
            .map_err(|err| anyhow::anyhow!("{display} failed second format_program: {err}"))?;
        assert_eq!(
            reformatted, formatted,
            "{display}: format_program is not idempotent"
        );

        let mut in_raw_block = false;
        for (index, raw_line) in source.lines().enumerate() {
            let line_no = index + 1;
            let trimmed = raw_line.trim();
            if in_raw_block {
                if trimmed == "\"\"\"" {
                    in_raw_block = false;
                }
                continue;
            }
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let code = strip_code_comment(raw_line);
            let code_trimmed = code.trim();
            if code_trimmed.is_empty() {
                continue;
            }
            if code_trimmed.ends_with(" \"\"\"") || code_trimmed == "\"\"\"" {
                in_raw_block = true;
            }

            combined_code.push_str(code_trimmed);
            combined_code.push('\n');

            // No opaque shell quoting, substitution, or eval constructs in code lines.
            let structural = outside_quotes(code_trimmed);
            for shell_token in ["$(", "${", "`", "&&", "||", "2>&1", "1>&2", ">/dev/null"] {
                assert!(
                    !structural.contains(shell_token),
                    "{display}:{line_no} contains opaque shell token {shell_token:?}: {code_trimmed}"
                );
            }
            for direct_shell in [
                "run \"eval\"",
                "run \"sh\"",
                "run \"bash\"",
                "run \"/bin/sh\"",
                "run \"/bin/bash\"",
            ] {
                assert!(
                    !code_trimmed.starts_with(direct_shell),
                    "{display}:{line_no} invokes opaque shell {direct_shell}: {code_trimmed}"
                );
            }
            assert!(
                !structural
                    .split_ascii_whitespace()
                    .any(|word| word == "xargs"),
                "{display}:{line_no} uses opaque xargs pipeline: {code_trimmed}"
            );

            // Every statement line starts with a plain-English keyword (multiline
            // bracketed literals may start with a quote or closing delimiter).
            let first = code_trimmed
                .split_ascii_whitespace()
                .next()
                .unwrap_or_default();
            let continuation_token = first.starts_with('"')
                || first.starts_with(']')
                || first.starts_with('}')
                || first.starts_with('[')
                || first.starts_with('{');
            if !continuation_token {
                assert!(
                    ALLOWED_STATEMENT_STARTERS.contains(&first),
                    "{display}:{line_no} starts with non-English/unexpected token {first:?}: {code_trimmed}"
                );
                seen_starters.insert(first.to_owned());
            }
        }
    }

    // Confirm the shipped corpus demonstrates the core readable English keywords.
    for keyword in [
        "accept",
        "run",
        "then",
        "take",
        "if",
        "otherwise",
        "for each",
        "try",
        "catch",
    ] {
        assert!(
            combined_code.contains(keyword),
            "shipped example corpus missing readable keyword {keyword:?}"
        );
    }
    assert!(
        seen_starters.contains("accept")
            && seen_starters.contains("run")
            && seen_starters.contains("if")
            && seen_starters.contains("otherwise")
            && seen_starters.contains("try")
            && seen_starters.contains("catch"),
        "expected core English statement starters across shipped examples: {seen_starters:?}"
    );
    Ok(())
}
