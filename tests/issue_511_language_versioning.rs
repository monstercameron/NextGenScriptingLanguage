//! Issue #511: parser compatibility tests for the `execute N` language version
//! header across finite programs, graphs, streams, and screens.
//!
//! These tests lock in the current version-1 behavior documented in
//! `docs/versioning.md`: `execute 1` is accepted only as the first unindented
//! statement, unmarked programs parse identically to `execute 1`, unsupported
//! versions fail with the upgrade diagnostic, and stream/screen front ends do
//! not yet strip `execute N`.

use flow::parser::{parse, parse_collecting_errors, LANGUAGE_VERSION};

#[test]
fn language_version_constant_is_one() {
    assert_eq!(LANGUAGE_VERSION, 1);
}

#[test]
fn accepts_execute_1_as_first_statement_in_supported_positions() {
    let cases = [
        "execute 1\n",
        "execute 1 # pinned version\nrun \"true\"\n",
        "\u{feff}execute 1\nrun \"true\"\n",
        "# leading comment\n\nexecute 1\nrun \"true\"\n",
        "execute 1\r\nrun \"true\"\r\n",
        "execute 1\naccept name as text\nproduce text\nrun \"true\"\n",
        "execute 1\nevery 5 seconds\n  run \"true\"\n",
        "execute 1\non schedule \"0 9 * * 1-5\"\n  run \"true\"\n",
        "execute 1\nlisten to stdin\nwhenever a line arrives as line\n  run \"true\"\n",
    ];
    for source in cases {
        parse(source).unwrap_or_else(|error| panic!("expected Ok for {source:?}: {error:#}"));
    }
}

#[test]
fn unmarked_program_parses_identically_to_execute_1() {
    let unmarked =
        "accept target as text\nproduce text\nrun \"printf\" with arguments [\"%s\\n\", target]\n";
    let marked = format!("execute 1\n{unmarked}");
    let plain_ast = parse(unmarked).unwrap();
    let marked_ast = parse(&marked).unwrap();
    let mut normalized_inputs = marked_ast.inputs.clone();
    for input in &mut normalized_inputs {
        input.line = input.line.saturating_sub(1);
    }
    assert_eq!(plain_ast.inputs, normalized_inputs);
    let mut normalized_output = marked_ast.output.clone();
    if let Some(out) = &mut normalized_output {
        out.line = out.line.saturating_sub(1);
    }
    assert_eq!(plain_ast.output, normalized_output);
    assert_eq!(plain_ast.trigger, marked_ast.trigger);
    let mut normalized_steps = marked_ast.steps.clone();
    for step in &mut normalized_steps {
        step.line = step.line.saturating_sub(1);
    }
    assert_eq!(
        serde_json::to_value(&plain_ast.steps).unwrap(),
        serde_json::to_value(&normalized_steps).unwrap()
    );
}

#[test]
fn rejects_unsupported_versions_with_upgrade_message() {
    for declared in [0_u32, 2, 99, u32::MAX] {
        let source = format!("# header comment\nexecute {declared}\nrun \"true\"\n");
        let error = parse(&source).expect_err(&format!("expected version {declared} to fail"));
        let message = format!("{error:#}");
        let expected = format!(
            "line 2: program declares language version {declared}, \
             but this execute implements version 1; upgrade execute or remove the marker to use version 1"
        );
        assert_eq!(message, expected, "version {declared}: {message}");
    }
}

#[test]
fn rejects_overflowing_version_numbers() {
    for raw in ["4294967296", "99999999999999999999"] {
        let source = format!("execute {raw}\nrun \"true\"\n");
        let error = parse(&source).expect_err(raw);
        let message = format!("{error:#}");
        assert!(
            message.contains("line 1:") && message.contains("outside the supported numeric range"),
            "{raw}: {message}"
        );
    }
}

#[test]
fn rejects_malformed_version_markers() {
    let malformed = [
        "execute\n",
        "execute 01\n",
        "execute 00\n",
        "execute -1\n",
        "execute +1\n",
        "execute 1.0\n",
        "execute v1\n",
        "execute \"1\"\n",
        "execute 1 extra\n",
        "  execute 1\n",
    ];
    for source in malformed {
        let error = parse(source).expect_err(&format!("expected failure for {source:?}"));
        let message = format!("{error:#}");
        assert!(
            message.contains("malformed language version marker"),
            "{source:?}: {message}"
        );
    }

    let tabbed = parse("\texecute 1\n").expect_err("tab-indented marker must fail");
    assert!(
        format!("{tabbed:#}").contains("tabs are not allowed for indentation"),
        "{tabbed:#}"
    );
}

#[test]
fn rejects_version_marker_when_not_first_statement() {
    let cases = [
        ("accept x as text\nexecute 1\nrun \"true\"\n", "line 2:"),
        ("produce text\nexecute 1\nrun \"true\"\n", "line 2:"),
        ("run \"true\"\nexecute 1\n", "line 2:"),
        ("execute 1\nexecute 1\nrun \"true\"\n", "line 2:"),
        ("if \"a\" is \"a\"\n  execute 1\n", "line 2:"),
        ("try\n  execute 1\ncatch err\n  run \"true\"\n", "line 2:"),
        (
            "define a program named helper\n  execute 1\nrun \"true\"\n",
            "line 2:",
        ),
        ("every 5 seconds\n  execute 1\n", "line 2:"),
        ("v: execute 1\n", "line 1:"),
    ];
    for (source, line_prefix) in cases {
        let error = parse(source).expect_err(&format!("expected failure for {source:?}"));
        let message = format!("{error:#}");
        assert!(
            message.contains(line_prefix)
                && message.contains("the `execute N` version marker must be the first statement"),
            "{source:?}: {message}"
        );
    }
}

#[test]
fn execute_keyword_cannot_be_used_as_step_label() {
    let error = parse("execute: run \"true\"\n").unwrap_err();
    let message = format!("{error:#}");
    assert!(
        message.contains("line 1:") && message.contains("is a keyword and cannot label a step"),
        "{message}"
    );
}

#[test]
fn parse_collecting_errors_stops_on_unsupported_version_marker() {
    let report = parse_collecting_errors("execute 2\nrun \"true\"\n");
    assert!(report.program.is_none());
    assert_eq!(report.errors.len(), 1);
    assert_eq!(report.errors[0].line, Some(1));
    assert!(
        report.errors[0]
            .message
            .contains("program declares language version 2"),
        "{}",
        report.errors[0].message
    );
}

#[cfg(feature = "graph")]
#[test]
fn graph_parser_accepts_execute_1_and_rejects_unsupported_or_late_markers() {
    let registry = flow::manifest::Registry::from_sources(&[serde_json::json!({
        "name": "ping",
        "binary": "ping",
        "arguments": []
    })
    .to_string()])
    .unwrap();

    let valid = "execute 1\naccept x as text\ngraph demo\n  run ping as p\nend graph\n";
    assert!(flow::graph::is_graph(valid));
    flow::graph::parse(valid, &registry).unwrap();

    let unsupported = "execute 2\ngraph demo\n  run ping as p\nend graph\n";
    assert!(!flow::graph::is_graph(unsupported));
    let err = flow::graph::parse(unsupported, &registry).unwrap_err();
    assert!(
        format!("{err:#}").contains("program declares language version 2"),
        "{err:#}"
    );

    let late = "accept x as text\nexecute 1\ngraph demo\n  run ping as p\nend graph\n";
    let err = flow::graph::parse(late, &registry).unwrap_err();
    assert!(
        format!("{err:#}").contains("line 2:")
            && format!("{err:#}")
                .contains("the `execute N` version marker must be the first statement"),
        "{err:#}"
    );
}

#[test]
fn stream_parser_does_not_yet_strip_version_marker() {
    let source = "execute 1\nstream from cat\nshow each line\n";
    assert!(!flow::stream::is_stream(source));
    let error = flow::stream::parse(source).unwrap_err();
    assert!(
        format!("{error:#}").contains("expected `stream from <applet>`"),
        "{error:#}"
    );
}

#[cfg(feature = "screens")]
#[test]
fn screen_parser_does_not_yet_strip_version_marker() {
    let source = "execute 1\nopen a screen titled \"Demo\"\n";
    assert!(!flow::ui::syntax::is_screen(source));
    let error = flow::ui::syntax::parse(source).unwrap_err();
    assert!(
        format!("{error:#}").contains("unknown screen declaration"),
        "{error:#}"
    );
}
