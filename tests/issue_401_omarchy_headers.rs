//! `# omarchy:` headers for the ports in `examples/omarchy-ports/` and full Omarchy CLI
//! metadata parity: parsing, validation diagnostics, canonical header generation,
//! round-trip stability, `--help` text/JSON parity, and backwards compatibility with
//! `docs/schemas/help.v1.schema.json` when no `# omarchy:` headers are present.
//! Nothing here runs a port.

use flow::agent::help::{
    describe, describe_with_source, omarchy_header_warnings, omarchy_metadata_problems,
    parse_omarchy_headers, render_omarchy_headers, render_omarchy_metadata,
    render_program_help_with_source, OmarchyMetadata,
};
use serde_json::json;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

fn ports_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/omarchy-ports")
}

/// The ten interface ports (`<name>.program`) and the twenty behaviour ports
/// (`<name>/port.program`).
fn port_files() -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(ports_root()).unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("program") {
            files.push(path);
        } else if path.is_dir() && path.join("port.program").is_file() {
            files.push(path.join("port.program"));
        }
    }
    files.sort();
    files
}

#[test]
fn every_port_metadata_is_well_formed_and_lints_clean_when_embedded() {
    let files = port_files();
    assert!(files.len() >= 30, "found {} ports", files.len());
    let mut with_metadata = 0;
    for file in &files {
        let source = std::fs::read_to_string(file).unwrap();
        let program = flow::parser::parse(&source)
            .unwrap_or_else(|error| panic!("{}: {error:#}", file.display()));
        let metadata = render_omarchy_metadata(&program);
        for line in metadata.lines() {
            assert!(
                line.starts_with("# omarchy:summary=") || line.starts_with("# omarchy:args="),
                "{}: unexpected metadata line {line:?}",
                file.display()
            );
        }
        if metadata.is_empty() {
            continue;
        }
        with_metadata += 1;
        // Embed the generated lines directly below the shebang, as a port would carry them.
        let mut embedded = String::new();
        for (index, line) in source.lines().enumerate() {
            embedded.push_str(line);
            embedded.push('\n');
            if index == 0 {
                embedded.push_str(&metadata);
            }
        }
        let problems = omarchy_metadata_problems(&embedded, &program);
        assert!(problems.is_empty(), "{}: {problems:?}", file.display());
    }
    assert!(with_metadata > 0, "no port declares metadata inputs");
}

#[test]
fn a_stale_or_late_header_on_a_real_port_is_reported() {
    let file = ports_root().join("omarchy-notification-dismiss.program");
    let source = std::fs::read_to_string(&file).unwrap();
    let program = flow::parser::parse(&source).unwrap();

    let stale = format!(
        "#!/usr/bin/env -S execute --\n# omarchy:args=<stale>\n{}",
        source.split_once('\n').unwrap().1
    );
    let problems = omarchy_metadata_problems(&stale, &program);
    assert!(
        problems
            .iter()
            .any(|problem| problem.contains("does not match")),
        "{problems:?}"
    );

    let filler = "#\n".repeat(80);
    let late = format!("#!/usr/bin/env -S execute --\n{filler}# omarchy:args=<late>\n");
    let problems = omarchy_metadata_problems(&late, &program);
    assert!(
        problems
            .iter()
            .any(|problem| problem.contains("within the first 80 lines")),
        "{problems:?}"
    );
}

#[test]
fn parses_all_supported_omarchy_cli_metadata_headers() {
    let source = concat!(
        "\u{feff}#!/usr/bin/env -S execute --\n",
        "# omarchy:summary=Switch the desktop theme\n",
        "# omarchy:description=Applies a named theme and reloads running clients\n",
        "# omarchy:usage=omarchy theme set <name> [--dry-run]\n",
        "# omarchy:args=<name>\n",
        "# omarchy:group=theme\n",
        "# omarchy:category=appearance\n",
        "# omarchy:alias=ts, theme-switch\n",
        "# omarchy:alias=set-theme\n",
        "# omarchy:flags=--dry-run, -n | --verbose\n",
        "# omarchy:example=omarchy theme set tokyo-night\n",
        "# omarchy:examples=omarchy theme set catppuccin | omarchy theme set gruvbox\n",
        "# omarchy:requires=hyprctl, jq\n",
        "# omarchy:requires=notify-send\n",
        "# omarchy:hidden=false\n",
        "# omarchy:requires-sudo=true\n",
        "accept name as text from argument 1 described as \"Theme name\"\n",
    );

    let parsed = parse_omarchy_headers(source).expect("valid omarchy headers");
    assert_eq!(parsed.summary.as_deref(), Some("Switch the desktop theme"));
    assert_eq!(
        parsed.description.as_deref(),
        Some("Applies a named theme and reloads running clients")
    );
    assert_eq!(
        parsed.usage.as_deref(),
        Some("omarchy theme set <name> [--dry-run]")
    );
    assert_eq!(parsed.args.as_deref(), Some("<name>"));
    assert_eq!(parsed.group.as_deref(), Some("theme"));
    assert_eq!(parsed.category.as_deref(), Some("appearance"));
    assert_eq!(parsed.aliases, vec!["ts", "theme-switch", "set-theme"]);
    assert_eq!(parsed.flags, vec!["--dry-run, -n", "--verbose"]);
    assert_eq!(
        parsed.examples,
        vec![
            "omarchy theme set tokyo-night",
            "omarchy theme set catppuccin",
            "omarchy theme set gruvbox",
        ]
    );
    assert_eq!(parsed.requires, vec!["hyprctl", "jq", "notify-send"]);
    assert_eq!(parsed.hidden, Some(false));
    assert_eq!(parsed.requires_sudo, Some(true));
    assert!(omarchy_header_warnings(source).is_empty());
}

#[test]
fn validates_unknown_malformed_duplicate_and_late_omarchy_headers() {
    let source = concat!(
        "# omarchy:summary=First summary\n",
        "# omarchy:summary=Duplicate summary\n",
        "# omarchy:bogus=value\n",
        "# omarchy:missing-equals\n",
        "# omarchy:=missing-key\n",
        "# omarchy: group=leading-space\n",
        "# omarchy:description=   \n",
        "# omarchy:hidden=yes\n",
        "# omarchy:requires-sudo=1\n",
        "# omarchy:alias=ok, \n",
        "# omarchy:examples=one | \n",
        "# omarchy:flags= | --verbose\n",
        "# omarchy:requires=, jq\n",
        "use sample \"\"\"\n",
        "# omarchy:bogus=inside-raw-string-is-ignored\n",
        "\"\"\"\n",
    );

    let warnings = omarchy_header_warnings(source);
    let joined = warnings.join("\n");
    assert_eq!(warnings.len(), 12, "{joined}");
    assert!(warnings[0].contains("line 2") && warnings[0].contains("duplicate"));
    assert!(warnings[1].contains("line 3") && warnings[1].contains("unknown"));
    assert!(warnings[2].contains("line 4") && warnings[2].contains("malformed"));
    assert!(warnings[3].contains("line 5") && warnings[3].contains("missing key"));
    assert!(warnings[4].contains("line 6") && warnings[4].contains("whitespace"));
    assert!(warnings[5].contains("line 7") && warnings[5].contains("needs a value"));
    assert!(warnings[6].contains("line 8") && warnings[6].contains("true"));
    assert!(warnings[7].contains("line 9") && warnings[7].contains("true"));
    assert!(warnings[8].contains("line 10") && warnings[8].contains("alias"));
    assert!(warnings[9].contains("line 11") && warnings[9].contains("examples"));
    assert!(warnings[10].contains("line 12") && warnings[10].contains("flags"));
    assert!(warnings[11].contains("line 13") && warnings[11].contains("requires"));
    assert!(parse_omarchy_headers(source).is_err());

    let late = format!("{}# omarchy:category=system\n", "#\n".repeat(80));
    let late_error = parse_omarchy_headers(&late).unwrap_err().to_string();
    assert!(late_error.contains("line 81"), "{late_error}");
    assert!(late_error.contains("first 80 lines"), "{late_error}");
}

#[test]
fn render_omarchy_headers_synthesizes_from_declarations_and_round_trips() {
    let source = concat!(
        "accept theme as text from argument 1 described as \"Theme name\"\n",
        "accept mode as text from argument 2 with default \"dark\" described as \"Color mode\"\n",
        "accept dry_run as boolean from flag \"--dry-run\" alias \"-n\" described as \"Preview only\"\n",
        "run \"true\"\n",
    );
    let program = flow::parser::parse(source).unwrap();

    // Synthesize solely from parsed program declarations.
    let synthesized = render_omarchy_headers(&program, &OmarchyMetadata::default());
    assert_eq!(
        synthesized,
        concat!(
            "# omarchy:summary=Theme name; Color mode; Preview only\n",
            "# omarchy:args=<theme> [mode]\n",
            "# omarchy:flags=--dry-run, -n\n",
        )
    );
    let reparsed_synth = parse_omarchy_headers(&synthesized).unwrap();
    assert_eq!(
        render_omarchy_headers(&program, &reparsed_synth),
        synthesized
    );

    // Explicit metadata overrides declarations, sanitizes control chars, and round-trips cleanly.
    let meta = OmarchyMetadata {
        summary: Some("Apply a\ntheme".to_owned()),
        description: Some("Switch desktop colors and reload clients\u{2028}safely".to_owned()),
        usage: Some("omarchy theme set <theme> [--dry-run]".to_owned()),
        args: Some("<theme> [mode]".to_owned()),
        group: Some("theme".to_owned()),
        category: Some("appearance".to_owned()),
        aliases: vec!["ts".to_owned(), "theme-switch".to_owned()],
        flags: vec!["--dry-run, -n".to_owned(), "--verbose".to_owned()],
        examples: vec![
            "omarchy theme set tokyo-night".to_owned(),
            "omarchy theme set gruvbox dark".to_owned(),
        ],
        requires: vec!["hyprctl".to_owned(), "jq".to_owned()],
        hidden: Some(false),
        requires_sudo: Some(true),
    };
    let rendered = render_omarchy_headers(&program, &meta);
    let expected = concat!(
        "# omarchy:summary=Apply a theme\n",
        "# omarchy:description=Switch desktop colors and reload clients safely\n",
        "# omarchy:usage=omarchy theme set <theme> [--dry-run]\n",
        "# omarchy:args=<theme> [mode]\n",
        "# omarchy:group=theme\n",
        "# omarchy:category=appearance\n",
        "# omarchy:alias=ts\n",
        "# omarchy:alias=theme-switch\n",
        "# omarchy:flags=--dry-run, -n | --verbose\n",
        "# omarchy:examples=omarchy theme set tokyo-night | omarchy theme set gruvbox dark\n",
        "# omarchy:requires=hyprctl, jq\n",
        "# omarchy:hidden=false\n",
        "# omarchy:requires-sudo=true\n",
    );
    assert_eq!(rendered, expected);
    let round_tripped = parse_omarchy_headers(&rendered).unwrap();
    assert_eq!(round_tripped.summary.as_deref(), Some("Apply a theme"));
    assert_eq!(
        round_tripped.description.as_deref(),
        Some("Switch desktop colors and reload clients safely")
    );
    assert_eq!(round_tripped.group.as_deref(), Some("theme"));
    assert_eq!(round_tripped.category.as_deref(), Some("appearance"));
    assert_eq!(round_tripped.aliases, vec!["ts", "theme-switch"]);
    assert_eq!(round_tripped.flags, vec!["--dry-run, -n", "--verbose"]);
    assert_eq!(
        round_tripped.examples,
        vec![
            "omarchy theme set tokyo-night",
            "omarchy theme set gruvbox dark"
        ]
    );
    assert_eq!(round_tripped.requires, vec!["hyprctl", "jq"]);
    assert_eq!(round_tripped.hidden, Some(false));
    assert_eq!(round_tripped.requires_sudo, Some(true));
    assert_eq!(render_omarchy_headers(&program, &round_tripped), rendered);
}

#[test]
fn omarchy_metadata_problems_allows_non_declaration_keys_and_catches_invalid_lines() {
    let source = concat!(
        "#!/usr/bin/env -S execute --\n",
        "# omarchy:summary=Web app name\n",
        "# omarchy:args=<name>\n",
        "# omarchy:group=webapp\n",
        "# omarchy:category=apps\n",
        "# omarchy:alias=wa\n",
        "# omarchy:flags=--dry-run, -n\n",
        "# omarchy:example=omarchy webapp open docs\n",
        "# omarchy:requires=jq\n",
        "# omarchy:hidden=false\n",
        "# omarchy:requires-sudo=false\n",
        "accept name as text from argument 1 described as \"Web app name\"\n",
        "run \"true\"\n",
    );
    let program = flow::parser::parse(source).unwrap();
    assert!(
        omarchy_metadata_problems(source, &program).is_empty(),
        "valid non-declaration headers must not trigger false mismatches"
    );

    let bad = concat!(
        "#!/usr/bin/env -S execute --\n",
        "# omarchy:summary=Stale summary\n",
        "# omarchy:unknown=oops\n",
        "# omarchy:hidden=maybe\n",
        "accept name as text from argument 1 described as \"Web app name\"\n",
        "run \"true\"\n",
    );
    let problems = omarchy_metadata_problems(bad, &program);
    let joined = problems.join("\n");
    assert!(joined.contains("does not match"), "{joined}");
    assert!(joined.contains("unknown"), "{joined}");
    assert!(joined.contains("true"), "{joined}");
}

#[test]
fn help_text_and_json_parity_for_omarchy_headers_and_precedence() {
    let source = concat!(
        "# omarchy:summary=Manage desktop themes\n",
        "# omarchy:description=Applies a desktop theme and reloads clients\n",
        "# omarchy:usage=omarchy theme set <name> [--dry-run]\n",
        "# omarchy:args=<name>\n",
        "# omarchy:group=theme\n",
        "# omarchy:category=appearance\n",
        "# omarchy:alias=ts\n",
        "# omarchy:flags=--dry-run, -n\n",
        "# omarchy:examples=omarchy theme set tokyo-night | omarchy theme set catppuccin\n",
        "# omarchy:requires=hyprctl, jq\n",
        "# omarchy:hidden=false\n",
        "# omarchy:requires-sudo=false\n",
        "accept name as text from argument 1 described as \"Theme name\"\n",
        "accept dry_run as boolean from flag \"--dry-run\" alias \"-n\" described as \"Preview changes\"\n",
        "run \"true\"\n",
    );
    let program = flow::parser::parse(source).unwrap();
    let json_help = describe_with_source(&program, "theme.program", source).unwrap();
    let text_help = render_program_help_with_source(&program, "theme.program", source).unwrap();

    assert_eq!(json_help["usage"], "omarchy theme set <name> [--dry-run]");
    assert_eq!(
        json_help["description"],
        "Applies a desktop theme and reloads clients"
    );
    assert_eq!(
        json_help["examples"],
        json!([
            "omarchy theme set tokyo-night",
            "omarchy theme set catppuccin"
        ])
    );
    assert_eq!(
        json_help["omarchy"],
        json!({
            "summary": "Manage desktop themes",
            "description": "Applies a desktop theme and reloads clients",
            "usage": "omarchy theme set <name> [--dry-run]",
            "args": "<name>",
            "group": "theme",
            "category": "appearance",
            "aliases": ["ts"],
            "flags": ["--dry-run, -n"],
            "examples": ["omarchy theme set tokyo-night", "omarchy theme set catppuccin"],
            "requires": ["hyprctl", "jq"],
            "hidden": false,
            "requires_sudo": false
        })
    );

    assert!(
        text_help.starts_with(
            "Applies a desktop theme and reloads clients\n\nomarchy theme set <name> [--dry-run]\n"
        ),
        "{text_help}"
    );
    assert!(
        text_help.contains(
            "\nExamples:\n  omarchy theme set tokyo-night\n  omarchy theme set catppuccin\n"
        ),
        "{text_help}"
    );
    assert!(text_help.contains("\nOmarchy:\n"), "{text_help}");
    assert!(
        text_help.contains("  summary: Manage desktop themes\n"),
        "{text_help}"
    );
    assert!(text_help.contains("  args: <name>\n"), "{text_help}");
    assert!(text_help.contains("  group: theme\n"), "{text_help}");
    assert!(
        text_help.contains("  category: appearance\n"),
        "{text_help}"
    );
    assert!(text_help.contains("  alias: ts\n"), "{text_help}");
    assert!(
        text_help.contains("  flags: --dry-run, -n\n"),
        "{text_help}"
    );
    assert!(
        text_help.contains("  requires: hyprctl, jq\n"),
        "{text_help}"
    );
    assert!(text_help.contains("  hidden: false\n"), "{text_help}");
    assert!(
        text_help.contains("  requires-sudo: false\n"),
        "{text_help}"
    );

    // When execute-description / execute-example exist, they take top-level precedence while
    // Omarchy values remain intact in both JSON and rendered text.
    let combined = concat!(
        "# execute-description: Execute description wins\n",
        "# execute-example: execute theme.program --input name=nord\n",
        "# omarchy:description=Omarchy description preserved\n",
        "# omarchy:example=omarchy theme set nord\n",
        "accept name as text\n",
        "run \"true\"\n",
    );
    let combined_program = flow::parser::parse(combined).unwrap();
    let combined_json = describe_with_source(&combined_program, "theme.program", combined).unwrap();
    let combined_text =
        render_program_help_with_source(&combined_program, "theme.program", combined).unwrap();
    assert_eq!(combined_json["description"], "Execute description wins");
    assert_eq!(
        combined_json["examples"],
        json!(["execute theme.program --input name=nord"])
    );
    assert_eq!(
        combined_json["omarchy"]["description"],
        "Omarchy description preserved"
    );
    assert_eq!(
        combined_json["omarchy"]["examples"],
        json!(["omarchy theme set nord"])
    );
    assert!(
        combined_text.contains("  description: Omarchy description preserved\n"),
        "{combined_text}"
    );
    assert!(
        combined_text.contains("  examples: omarchy theme set nord\n"),
        "{combined_text}"
    );

    // Terminal control characters inside Omarchy metadata must be escaped.
    let hostile = "# omarchy:summary=safe\u{001b}[31mred\nrun \"true\"\n";
    let hostile_program = flow::parser::parse(hostile).unwrap();
    let hostile_text =
        render_program_help_with_source(&hostile_program, "hostile.program", hostile).unwrap();
    assert!(!hostile_text.contains('\u{001b}'), "{hostile_text:?}");
    assert!(hostile_text.contains(r"\u{1b}[31mred"), "{hostile_text:?}");
}

#[test]
fn non_omarchy_program_preserves_help_v1_schema_compatibility() {
    let source = concat!(
        "# execute-description: Plain program without omarchy headers\n",
        "# execute-example: execute plain.program --input name=world\n",
        "accept name as text with default \"world\" described as \"Recipient\"\n",
        "run \"true\"\n",
    );
    let program = flow::parser::parse(source).unwrap();

    let bare = describe(&program, "plain.program");
    assert!(bare.get("omarchy").is_none(), "{bare}");

    let with_source = describe_with_source(&program, "plain.program", source).unwrap();
    assert!(with_source.get("omarchy").is_none(), "{with_source}");

    let schema: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/schemas/help.v1.schema.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let allowed: BTreeSet<&str> = schema["properties"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    let actual: BTreeSet<&str> = with_source
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert!(
        actual.is_subset(&allowed),
        "unexpected keys not in help.v1.schema.json: {:?}",
        actual.difference(&allowed).collect::<Vec<_>>()
    );

    let text = render_program_help_with_source(&program, "plain.program", source).unwrap();
    assert!(!text.contains("\nOmarchy:\n"), "{text}");
}

#[test]
fn every_upstream_port_original_omarchy_headers_parse_cleanly() {
    let mut checked = 0;
    for entry in std::fs::read_dir(ports_root()).unwrap() {
        let path = entry.unwrap().path();
        let original = path.join("original.sh");
        if !original.is_file() {
            continue;
        }
        let source = std::fs::read_to_string(&original).unwrap();
        let metadata = parse_omarchy_headers(&source)
            .unwrap_or_else(|error| panic!("{}: {error}", original.display()));
        if !metadata.is_empty() {
            checked += 1;
        }
    }
    assert!(
        checked >= 20,
        "expected >= 20 upstream originals with metadata, found {checked}"
    );
}
