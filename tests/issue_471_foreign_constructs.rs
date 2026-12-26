//! Shell and scripting habits with one Execute form get a `parse.foreign.*`
//! diagnostic (or `check.parameter.direct` for direct-executable `args`/`argv`),
//! and every offered fix must make the program check. A keyword suggestion never
//! names a keyword for a first word that is a known applet, and `set x to 5` never
//! suggests running `set`.

use flow::diagnostics::{
    analyze_source, code_info, Diagnostic, DiagnosticSeverity, SuggestedFix, CODES,
};
use flow::manifest::Registry;
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::Path;

/// Apply every edit of a fix, highest offset first so earlier offsets stay valid.
fn apply(source: &str, fix: &SuggestedFix) -> String {
    let mut edits = fix.edits.clone();
    edits.sort_by_key(|edit| std::cmp::Reverse(edit.span.start_byte));
    let mut text = source.to_owned();
    for edit in edits {
        text.replace_range(edit.span.start_byte..edit.span.end_byte, &edit.replacement);
    }
    text
}

fn errors(source: &str, registry: &Registry) -> Vec<Diagnostic> {
    analyze_source(source, registry)
        .into_iter()
        .filter(|diagnostic| diagnostic.severity == DiagnosticSeverity::Error)
        .collect()
}

fn only_diagnostic(source: &str, registry: &Registry, code: &str) -> Diagnostic {
    let diagnostics = analyze_source(source, registry);
    let matches = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.code == code)
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(matches.len(), 1, "expected one {code}: {diagnostics:#?}");
    matches.into_iter().next().unwrap()
}

#[test]
fn a_shell_pipe_becomes_a_pipe_to_line_that_checks() {
    let registry = Registry::default();
    let source = "run \"ls\" | \"wc\"\n";
    let diagnostic = only_diagnostic(source, &registry, "parse.foreign.pipe");
    assert!(
        diagnostic.message.contains("`pipe to"),
        "{}",
        diagnostic.message
    );
    let fix = diagnostic.fixes.first().expect("a pipe fix");
    let repaired = apply(source, fix);
    assert_eq!(repaired, "run \"ls\"\npipe to \"wc\"\n");
    assert!(errors(&repaired, &registry).is_empty(), "{repaired:?}");
}

#[test]
fn every_pipe_in_a_line_is_rewritten_together() {
    let registry = Registry::default();
    let source = "run \"a\" | \"b\" | \"c\"\n";
    let diagnostic = only_diagnostic(source, &registry, "parse.foreign.pipe");
    let fix = diagnostic.fixes.first().expect("a pipe fix");
    let repaired = apply(source, fix);
    assert_eq!(repaired, "run \"a\"\npipe to \"b\"\npipe to \"c\"\n");
    assert!(errors(&repaired, &registry).is_empty(), "{repaired:?}");
}

#[test]
fn a_stderr_redirect_to_dev_null_becomes_discard_stderr_that_checks() {
    let registry = Registry::default();
    let source = "run \"ls\" 2>/dev/null\n";
    let diagnostic = only_diagnostic(source, &registry, "parse.foreign.discard_stderr");
    assert!(
        diagnostic.message.contains("and discard stderr"),
        "{}",
        diagnostic.message
    );
    let fix = diagnostic.fixes.first().expect("a discard fix");
    let repaired = apply(source, fix);
    assert_eq!(repaired, "run \"ls\" and discard stderr\n");
    assert!(errors(&repaired, &registry).is_empty(), "{repaired:?}");
}

#[test]
fn a_pipe_after_a_non_run_head_gets_a_diagnostic_but_no_fix() {
    let registry = Registry::default();
    let source = "then \"a\" | \"b\"\n";
    for diagnostic in analyze_source(source, &registry) {
        if diagnostic.code == "parse.foreign.pipe" {
            assert!(
                diagnostic.fixes.is_empty(),
                "a pipe stage cannot follow a non-run head: {diagnostic:#?}"
            );
        }
    }
}

#[test]
fn a_known_applet_head_gets_no_keyword_suggestion() {
    // `thne` is one transposition from the keyword `then`, but it is a registered
    // applet name, so it must never be offered as the keyword.
    let registry = Registry::from_sources(&[serde_json::json!({
        "name": "thne",
        "binary": "thne-bin",
        "accepts_stdin": false,
        "cacheable": false,
        "parameters": {},
        "arguments": []
    })
    .to_string()])
    .unwrap();
    let source = "thne \"x\" | \"y\"\n";
    let diagnostics = analyze_source(source, &registry);
    assert!(!diagnostics.is_empty(), "the line must fail to check");
    for diagnostic in diagnostics {
        assert!(
            !diagnostic.message.contains("did you mean \"then\""),
            "{diagnostic:#?}"
        );
        assert!(
            diagnostic
                .fixes
                .iter()
                .all(|fix| fix.edits.iter().all(|edit| edit.replacement != "then")),
            "{diagnostic:#?}"
        );
    }
}

#[test]
fn an_else_block_becomes_otherwise_that_checks() {
    let registry = Registry::default();
    let source = "if true is true\n  run \"true\"\nelse\n  run \"false\"\n";
    let diagnostic = only_diagnostic(source, &registry, "parse.foreign.else");
    assert!(
        diagnostic.message.contains("`otherwise`"),
        "{}",
        diagnostic.message
    );
    let fix = diagnostic.fixes.first().expect("an otherwise fix");
    let repaired = apply(source, fix);
    assert_eq!(
        repaired,
        "if true is true\n  run \"true\"\notherwise\n  run \"false\"\n"
    );
    assert!(errors(&repaired, &registry).is_empty(), "{repaired:?}");
}

#[test]
fn an_else_with_no_if_gets_a_diagnostic_but_no_fix() {
    let registry = Registry::default();
    let source = "else\n  run \"true\"\n";
    let diagnostic = only_diagnostic(source, &registry, "parse.foreign.else");
    assert!(
        diagnostic.fixes.is_empty(),
        "an otherwise with no if does not check: {diagnostic:#?}"
    );
}

#[test]
fn a_for_in_loop_becomes_for_each_that_checks() {
    let registry = Registry::default();
    let source = "for item in [\"a\", \"b\"]\n  run \"true\"\n";
    let diagnostic = only_diagnostic(source, &registry, "parse.foreign.for_in");
    assert!(
        diagnostic.message.contains("`for each X in`"),
        "{}",
        diagnostic.message
    );
    let fix = diagnostic.fixes.first().expect("a for each fix");
    let repaired = apply(source, fix);
    assert_eq!(
        repaired,
        "for each item in [\"a\", \"b\"]\n  run \"true\"\n"
    );
    assert!(errors(&repaired, &registry).is_empty(), "{repaired:?}");
}

#[test]
fn stdout_redirects_become_then_save_to_and_then_append_to() {
    let registry = Registry::default();
    for (source, needle, expected) in [
        (
            "run \"ls\" with arguments [\"-l\"] > \"out.txt\"\n",
            "then save to",
            "run \"ls\" with arguments [\"-l\"]\nthen save to \"out.txt\"\n",
        ),
        (
            "run \"ls\" >> \"log.txt\"\n",
            "then append to",
            "run \"ls\"\nthen append to \"log.txt\"\n",
        ),
        (
            "run \"ls\" >out.txt\n",
            "then save to",
            "run \"ls\"\nthen save to \"out.txt\"\n",
        ),
    ] {
        let diagnostic = only_diagnostic(source, &registry, "parse.foreign.redirect_stdout");
        assert!(
            diagnostic.message.contains(needle),
            "{}",
            diagnostic.message
        );
        let fix = diagnostic.fixes.first().expect("a stdout redirect fix");
        let repaired = apply(source, fix);
        assert_eq!(repaired, expected);
        assert!(errors(&repaired, &registry).is_empty(), "{repaired:?}");
    }
}

#[test]
fn stderr_file_redirect_becomes_and_stderr_to() {
    let registry = Registry::default();
    for (source, expected) in [
        (
            "run \"ls\" 2>\"err.txt\"\n",
            "run \"ls\" and stderr to \"err.txt\"\n",
        ),
        (
            "run \"ls\" 2>err.txt\n",
            "run \"ls\" and stderr to \"err.txt\"\n",
        ),
    ] {
        let diagnostic = only_diagnostic(source, &registry, "parse.foreign.redirect_stderr");
        assert!(
            diagnostic.message.contains("and stderr to"),
            "{}",
            diagnostic.message
        );
        let fix = diagnostic.fixes.first().expect("a stderr redirect fix");
        let repaired = apply(source, fix);
        assert_eq!(repaired, expected);
        assert!(errors(&repaired, &registry).is_empty(), "{repaired:?}");
    }
}

#[test]
fn elif_becomes_otherwise_if_that_checks() {
    let registry = Registry::default();
    let source = "if true is true\n  run \"true\"\nelif false is true\n  run \"false\"\n";
    let diagnostic = only_diagnostic(source, &registry, "parse.foreign.elif");
    assert!(
        diagnostic.message.contains("`otherwise if`"),
        "{}",
        diagnostic.message
    );
    let fix = diagnostic.fixes.first().expect("an otherwise if fix");
    let repaired = apply(source, fix);
    assert_eq!(
        repaired,
        "if true is true\n  run \"true\"\notherwise if false is true\n  run \"false\"\n"
    );
    assert!(errors(&repaired, &registry).is_empty(), "{repaired:?}");

    let standalone = "elif true is true\n  run \"true\"\n";
    let standalone_diag = only_diagnostic(standalone, &registry, "parse.foreign.elif");
    assert!(
        standalone_diag.fixes.is_empty(),
        "an otherwise if with no if does not check: {standalone_diag:#?}"
    );
}

#[test]
fn args_and_argv_suggest_from_arguments_or_arguments_parameter() {
    let registry = Registry::default();
    for (source, expected) in [
        (
            "run \"printf\" with arguments args\n",
            "accept args as list of text from arguments\nrun \"printf\" with arguments args\n",
        ),
        (
            "run \"printf\" with arguments argv\n",
            "accept argv as list of text from arguments\nrun \"printf\" with arguments argv\n",
        ),
        (
            "accept x as list of text from args\n",
            "accept x as list of text from arguments\n",
        ),
        (
            "accept x as list of text from argv\n",
            "accept x as list of text from arguments\n",
        ),
    ] {
        let diagnostic = only_diagnostic(source, &registry, "parse.foreign.arguments");
        assert!(
            diagnostic.message.contains("from arguments"),
            "{}",
            diagnostic.message
        );
        let fix = diagnostic.fixes.first().expect("an arguments fix");
        let repaired = apply(source, fix);
        assert_eq!(repaired, expected);
        assert!(errors(&repaired, &registry).is_empty(), "{repaired:?}");
    }

    for source in [
        "run \"grep\" with args [\"needle\"]\n",
        "run \"grep\" with argv [\"needle\"]\n",
    ] {
        let diagnostic = only_diagnostic(source, &registry, "check.parameter.direct");
        assert!(
            diagnostic.message.contains("`arguments`"),
            "{}",
            diagnostic.message
        );
        let fix = diagnostic.fixes.first().expect("a parameter rename fix");
        let repaired = apply(source, fix);
        assert_eq!(repaired, "run \"grep\" with arguments [\"needle\"]\n");
        assert!(errors(&repaired, &registry).is_empty(), "{repaired:?}");
    }
}

#[test]
fn foreign_type_aliases_rewrite_to_text_or_integer() {
    let registry = Registry::default();
    for (source, needle, expected) in [
        ("accept name as string\n", "`text`", "accept name as text\n"),
        ("accept name as str\n", "`text`", "accept name as text\n"),
        (
            "accept count as int\n",
            "`integer`",
            "accept count as integer\n",
        ),
        (
            "accept count as number\n",
            "not an input type",
            "accept count as integer\n",
        ),
        (
            "accept items as list of string\n",
            "`text`",
            "accept items as list of text\n",
        ),
    ] {
        let diagnostic = only_diagnostic(source, &registry, "parse.foreign.type_alias");
        assert!(
            diagnostic.message.contains(needle),
            "{}",
            diagnostic.message
        );
        let fix = diagnostic.fixes.first().expect("a type alias fix");
        let repaired = apply(source, fix);
        assert_eq!(repaired, expected);
        assert!(errors(&repaired, &registry).is_empty(), "{repaired:?}");
    }
}

#[test]
fn compound_and_numeric_comparison_conditions_explain_execute_form_without_fix() {
    let registry = Registry::default();
    for source in [
        "if a is 1 && b is 2\n  run \"true\"\n",
        "if n is 1 and n is 2\n  run \"true\"\n",
        "while a is 1 && b is 2\n  run \"true\"\n",
    ] {
        let diagnostic = only_diagnostic(source, &registry, "parse.foreign.compound_condition");
        assert!(
            diagnostic.message.contains("nest a second `if`"),
            "{}",
            diagnostic.message
        );
        assert!(diagnostic.fixes.is_empty(), "{diagnostic:#?}");
    }

    for (source, check) in [
        ("if count > 3\n  run \"true\"\n", "cmp is 1"),
        ("if count < 3\n  run \"true\"\n", "cmp is -1"),
        ("if count >= 3\n  run \"true\"\n", "cmp is not -1"),
        ("if count <= 3\n  run \"true\"\n", "cmp is not 1"),
        ("if count>3\n  run \"true\"\n", "cmp is 1"),
    ] {
        let diagnostic = only_diagnostic(source, &registry, "parse.foreign.comparison");
        assert!(
            diagnostic.message.contains("number.compare") && diagnostic.message.contains(check),
            "{}",
            diagnostic.message
        );
        assert!(diagnostic.fixes.is_empty(), "{diagnostic:#?}");
    }

    // Quoted strings containing foreign operators are literal values, not errors.
    for source in [
        "if a is \"foo && bar\"\n  run \"true\"\n",
        "if a is \"1 > 2\"\n  run \"true\"\n",
    ] {
        let diagnostics = analyze_source(source, &registry);
        assert!(
            diagnostics
                .iter()
                .all(|d| !d.code.starts_with("parse.foreign.")),
            "{diagnostics:#?}"
        );
    }
}

#[test]
fn then_save_missing_to_inserts_to_that_checks() {
    let registry = Registry::default();
    for (source, needle, expected) in [
        (
            "run \"ls\"\nthen save \"out.txt\"\n",
            "then save to",
            "run \"ls\"\nthen save to \"out.txt\"\n",
        ),
        (
            "run \"ls\"\nthen append \"log.txt\"\n",
            "then append to",
            "run \"ls\"\nthen append to \"log.txt\"\n",
        ),
    ] {
        let diagnostic = only_diagnostic(source, &registry, "parse.foreign.save_missing_to");
        assert!(
            diagnostic.message.contains(needle),
            "{}",
            diagnostic.message
        );
        let fix = diagnostic.fixes.first().expect("a missing-to fix");
        let repaired = apply(source, fix);
        assert_eq!(repaired, expected);
        assert!(errors(&repaired, &registry).is_empty(), "{repaired:?}");
    }
}

#[test]
fn set_and_let_suggest_use_value_and_never_run_set() {
    let registry = Registry::default();
    for (source, expected) in [
        ("set x to 5\n", "use value 5 as x\n"),
        ("set x = 5\n", "use value 5 as x\n"),
        ("let x = 5\n", "use value 5 as x\n"),
        ("set msg to \"hello\"\n", "use value \"hello\" as msg\n"),
        ("set x=5\n", "use value 5 as x\n"),
    ] {
        let diagnostics = analyze_source(source, &registry);
        for diagnostic in &diagnostics {
            assert_ne!(diagnostic.code, "applet.unknown", "{diagnostics:#?}");
            assert!(
                !diagnostic.message.contains("run \"set\"")
                    && !diagnostic.message.contains("run \"let\""),
                "{diagnostics:#?}"
            );
            for fix in &diagnostic.fixes {
                for edit in &fix.edits {
                    assert!(
                        !edit.replacement.contains("run \"set\"")
                            && !edit.replacement.contains("run \"let\""),
                        "{diagnostics:#?}"
                    );
                }
            }
        }
        let diagnostic = only_diagnostic(source, &registry, "parse.foreign.assignment");
        assert!(
            diagnostic.message.contains("use value"),
            "{}",
            diagnostic.message
        );
        let fix = diagnostic.fixes.first().expect("an assignment fix");
        let repaired = apply(source, fix);
        assert_eq!(repaired, expected);
        assert!(errors(&repaired, &registry).is_empty(), "{repaired:?}");
    }

    let with_equals = only_diagnostic("foo=bar\n", &registry, "applet.unknown");
    assert!(
        with_equals.fixes.is_empty(),
        "unknown applet containing `=` must not be quoted as an executable: {with_equals:#?}"
    );
}

#[test]
fn foreign_constructs_json_matches_diagnostics_and_codes() {
    let registry = Registry::default();
    let catalog_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tools/foreign_constructs.json");
    let raw = std::fs::read_to_string(&catalog_path).expect("read tools/foreign_constructs.json");
    let catalog: Value = serde_json::from_str(&raw).expect("parse tools/foreign_constructs.json");
    assert_eq!(catalog["schema"], "execute.foreign_constructs.v1");

    let constructs = catalog["constructs"].as_array().expect("constructs array");
    let mut ids = BTreeSet::new();
    let mut catalog_codes = BTreeSet::new();
    for entry in constructs {
        let id = entry["id"].as_str().expect("id string");
        assert!(ids.insert(id), "duplicate construct id {id}");

        let code = entry["code"].as_str().expect("code string");
        assert!(
            code_info(code).is_some(),
            "construct {id} references unpublished code {code}"
        );
        catalog_codes.insert(code);

        let example = entry["example"].as_str().expect("example string");
        let message_contains = entry["message_contains"]
            .as_str()
            .expect("message_contains string");
        let fixable = entry["fixable"].as_bool().expect("fixable bool");
        let checks_after_fix = entry["checks_after_fix"]
            .as_bool()
            .expect("checks_after_fix bool");

        let diagnostic = only_diagnostic(example, &registry, code);
        assert!(
            diagnostic.message.contains(message_contains),
            "construct {id}: message {:?} missing {:?}",
            diagnostic.message,
            message_contains
        );
        if fixable {
            let expected_fix = entry["expected_fix"].as_str().expect("expected_fix string");
            let fix = diagnostic
                .fixes
                .first()
                .unwrap_or_else(|| panic!("construct {id}: expected a fix in {diagnostic:#?}"));
            let repaired = apply(example, fix);
            assert_eq!(repaired, expected_fix, "construct {id}");
            if checks_after_fix {
                assert!(
                    errors(&repaired, &registry).is_empty(),
                    "construct {id}: repaired {repaired:?} did not check"
                );
            }
        } else {
            assert!(
                diagnostic.fixes.is_empty(),
                "construct {id}: expected no fix in {diagnostic:#?}"
            );
        }
    }

    for info in CODES {
        if info.code.starts_with("parse.foreign.") {
            assert!(
                catalog_codes.contains(info.code),
                "published foreign code {} missing from tools/foreign_constructs.json",
                info.code
            );
        }
    }
}
