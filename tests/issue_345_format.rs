//! Corpus and contract checks for `flow::format` (#345). Every valid `.program` under
//! `examples/` must format to an equivalent, idempotent program with matching diff and
//! LSP text-edit helpers. `format_program` itself refuses any output whose program differs
//! from the input (line numbers and generated call labels ignored), so a successful format
//! is also an equivalence check.

use flow::format::{
    format_check_paths, format_diff, format_diff_labeled, format_program, full_document_text_edit,
    FormatError, PathFormatStatus,
};
use std::fs;
use std::path::{Path, PathBuf};

/// Examples the parser rejects before any formatting. Each entry names the parser error
/// seen at #345 time. The test fails when an entry starts parsing, so this list cannot go
/// stale, and fails when a new example stops parsing.
const KNOWN_UNPARSEABLE: &[&str] = &[
    // line 2: operation name must contain words, not quoted values
    "github-stars.program",
    // line 4: operation name must contain words, not quoted values
    "live/widget-console.program",
    // line 5: operation name must contain words, not quoted values
    "stream-file.program",
    // line 2: operation name must contain words, not quoted values
    "top-cpu.program",
    // line 2: unexpected indentation outside a trigger body
    "composition/graph-runtime/graph.program",
    // line 2: unexpected indentation outside a trigger body
    "graph/composition.program",
    // line 7: expected `take <text|integer|unsigned integer|usize|boolean|list of text|json> at <quoted pointer> from <value> as <name>`
    "ladder/127-tail-deployment-jsonl.program",
    // line 2: unexpected indentation outside a trigger body
    "modules/queue_monitor/queue_monitor.graph.program",
    // line 5: expected `take <text|integer|unsigned integer|usize|boolean|list of text|json> at <quoted pointer> from <value> as <name>`
    "stream-events-macos.program",
    // line 4: expected `take <text|integer|unsigned integer|usize|boolean|list of text|json> at <quoted pointer> from <value> as <name>`
    "stream-three-lines.program",
];

/// How many meaning-change failures get a diagnostic in the report.
const DIAGNOSED_FAILURES: usize = 3;

fn collect_programs(directory: &Path, found: &mut Vec<PathBuf>) {
    let entries = fs::read_dir(directory).expect("read examples directory");
    for entry in entries {
        let path = entry.expect("read examples entry").path();
        if path.is_dir() {
            collect_programs(&path, found);
        } else if path
            .extension()
            .is_some_and(|extension| extension == "program")
        {
            found.push(path);
        }
    }
}

#[test]
fn every_example_formats_to_an_equivalent_idempotent_program() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples");
    let mut programs = Vec::new();
    collect_programs(&root, &mut programs);
    assert!(
        !programs.is_empty(),
        "no .program files found under examples/"
    );

    let mut failures = Vec::new();
    let mut diagnosed = 0;
    for path in &programs {
        let source = fs::read_to_string(path).expect("read example program");
        let relative = path
            .strip_prefix(&root)
            .expect("example under root")
            .to_string_lossy()
            .replace('\\', "/");
        let parse_error = flow::parser::parse(&source)
            .err()
            .map(|error| format!("{error:#}"));
        let known = KNOWN_UNPARSEABLE.contains(&relative.as_str());
        match (parse_error, known) {
            (None, false) => {}
            (None, true) => failures.push(format!(
                "{}: now parses; remove it from KNOWN_UNPARSEABLE",
                path.display()
            )),
            (Some(_), true) => continue,
            (Some(error), false) => {
                failures.push(format!("{}: does not parse: {error}", path.display()));
                continue;
            }
        }

        let once = match format_program(&source) {
            Ok(text) => text,
            Err(error) => {
                let mut message = format!("{}: {error}", path.display());
                if matches!(error, FormatError::MeaningChanged) && diagnosed < DIAGNOSED_FAILURES {
                    diagnosed += 1;
                    if let Some(difference) = flow::format::first_meaning_difference(&source) {
                        message.push_str(" | ");
                        message.push_str(&difference);
                    }
                }
                failures.push(message);
                continue;
            }
        };
        match format_program(&once) {
            Ok(twice) if twice == once => {}
            Ok(_) => failures.push(format!("{}: formatting is not idempotent", path.display())),
            Err(error) => failures.push(format!(
                "{}: formatted output does not format again: {error}",
                path.display()
            )),
        }

        let diff = format_diff(&source, &once);
        if source == once {
            if !diff.is_empty() {
                failures.push(format!(
                    "{}: unchanged file produced a non-empty diff",
                    path.display()
                ));
            }
            if full_document_text_edit(&source) != Ok(None) {
                failures.push(format!(
                    "{}: unchanged file produced an LSP text edit",
                    path.display()
                ));
            }
        } else if diff.is_empty() {
            failures.push(format!(
                "{}: changed file produced an empty diff",
                path.display()
            ));
        } else if !matches!(full_document_text_edit(&source), Ok(Some(_))) {
            failures.push(format!(
                "{}: changed file did not produce an LSP text edit",
                path.display()
            ));
        }
    }
    // Every report line starts with the example's path, so each line is self-describing.
    assert!(
        failures.is_empty(),
        "{}\n{} of {} examples did not pass",
        failures.join("\n"),
        failures.len(),
        programs.len()
    );
}

#[test]
fn headers_pragmas_and_inline_comments_are_preserved_canonically() {
    let source = "\r\n\
        \x20\x20# execute-modules: ./catalog\r\n\
        \x20\x20# execute-policy: allow reads writes\r\n\
        \r\n\r\n\
        execute 1   \r\n\
        \r\n\r\n\
        accept name as text with default \"world\" # execute-allow: lint.unused_input kept for callers\r\n\
        produce text described as \"Greeting\"   \r\n\
        \r\n\r\n\
        # greeting comment\r\n\
        use value name # inline note\r\n\
        then \"cat\"   ";
    let expected = "\
        # execute-modules: ./catalog\n\
        # execute-policy: allow reads writes\n\
        \n\
        execute 1\n\
        \n\
        accept name as text with default \"world\" # execute-allow: lint.unused_input kept for callers\n\
        produce text described as \"Greeting\"\n\
        \n\
        # greeting comment\n\
        use value name # inline note\n\
        then \"cat\"\n";
    let once = format_program(source).expect("format with headers and pragmas");
    assert_eq!(once, expected);
    assert_eq!(format_program(&once).expect("idempotent re-format"), once);
}

#[test]
fn control_flow_definitions_and_loops_format_with_two_space_indentation() {
    let source = concat!(
        "define a program named greet\n",
        "  accept flag as boolean with default false\n",
        "  if flag is true\n",
        "      use value \"yes\"\n",
        "  otherwise if flag is false\n",
        "      use value \"no\"\n",
        "  otherwise\n",
        "      use value \"unknown\"\n",
        "\n\n",
        "accept items as list of text with default [\"a\", \"b\"]\n",
        "accept count as integer with default 2\n",
        "on interrupt\n",
        "    use value \"interrupted\"\n",
        "try\n",
        "    for each item in items\n",
        "        use value item\n",
        "        pipe to \"cat\"\n",
        "    repeat count times\n",
        "        run printf with message \"tick\"\n",
        "    use value \"done\" as marker\n",
        "    while marker is \"loop\"\n",
        "        use value \"done\" as marker\n",
        "catch err # execute-allow: lint.unused_binding intentional catch binding\n",
        "    use value \"recovered\"\n",
        "finally\n",
        "    run printf with message \"cleanup\"\n",
    );
    let expected = concat!(
        "define a program named greet\n",
        "  accept flag as boolean with default false\n",
        "  if flag is true\n",
        "    use value \"yes\"\n",
        "  otherwise if flag is false\n",
        "    use value \"no\"\n",
        "  otherwise\n",
        "    use value \"unknown\"\n",
        "\n",
        "accept items as list of text with default [\"a\", \"b\"]\n",
        "accept count as integer with default 2\n",
        "on interrupt\n",
        "  use value \"interrupted\"\n",
        "try\n",
        "  for each item in items\n",
        "    use value item\n",
        "    pipe to \"cat\"\n",
        "  repeat count times\n",
        "    run printf with message \"tick\"\n",
        "  use value \"done\" as marker\n",
        "  while marker is \"loop\"\n",
        "    use value \"done\" as marker\n",
        "catch err # execute-allow: lint.unused_binding intentional catch binding\n",
        "  use value \"recovered\"\n",
        "finally\n",
        "  run printf with message \"cleanup\"\n",
    );
    let once = format_program(source).expect("format control flow program");
    assert_eq!(once, expected);
    assert_eq!(format_program(&once).expect("idempotent re-format"), once);
}

#[test]
fn triggers_and_parallel_for_each_format_canonically() {
    let listener = "listen to dbus.monitor_user with match \"type='signal'\"\n\
                    whenever a line arrives as message\n\
                    \x20\x20\x20\x20then \"cat\"   \n";
    assert_eq!(
        format_program(listener).expect("format listener trigger"),
        "listen to dbus.monitor_user with match \"type='signal'\"\n\
         whenever a line arrives as message\n\
         \x20\x20then \"cat\"\n"
    );

    let scheduled = "on schedule \"*/5 * * * *\"\n\
                     \x20\x20\x20\x20run ls with flags [\"-la\"] and path \".\"";
    assert_eq!(
        format_program(scheduled).expect("format schedule trigger"),
        "on schedule \"*/5 * * * *\"\n\
         \x20\x20run ls with flags [\"-la\"] and path \".\"\n"
    );

    let parallel = "accept divisors as json with default [6, 0, 3]\n\
                    parallel for each divisor in divisors at most 2 as results\n\
                    \x20\x20\x20\x20run number.divide with left 12 and right divisor\n\
                    then encode results as json";
    assert_eq!(
        format_program(parallel).expect("format parallel for each"),
        "accept divisors as json with default [6, 0, 3]\n\
         parallel for each divisor in divisors at most 2 as results\n\
         \x20\x20run number.divide with left 12 and right divisor\n\
         then encode results as json\n"
    );
}

#[test]
fn format_diff_and_lsp_text_edit_cover_changes_and_no_ops() {
    let clean = "use value \"ok\"\n";
    assert_eq!(format_diff(clean, clean), "");
    assert_eq!(full_document_text_edit(clean), Ok(None));

    let dirty = "use value \"ok\"   \r\n\r\n\r\nthen \"cat\"";
    let formatted = format_program(dirty).expect("format dirty program");
    assert_eq!(formatted, "use value \"ok\"\n\nthen \"cat\"\n");

    let diff = format_diff_labeled("demo.program", "demo.program", dirty, &formatted);
    assert!(
        diff.starts_with("--- demo.program\n+++ demo.program\n"),
        "{diff}"
    );
    assert!(diff.contains("-use value \"ok\"   \r\n"), "{diff}");
    assert!(diff.contains("+use value \"ok\"\n"), "{diff}");
    assert!(diff.contains("No newline at end of file"), "{diff}");

    let edit = full_document_text_edit(dirty)
        .expect("lsp edit succeeds")
        .expect("lsp edit present for dirty document");
    assert_eq!(edit["range"]["start"]["line"], 0);
    assert_eq!(edit["range"]["start"]["character"], 0);
    assert_eq!(edit["range"]["end"]["line"], 3);
    assert_eq!(edit["range"]["end"]["character"], "then \"cat\"".len());
    assert_eq!(edit["newText"], formatted);
}

#[test]
fn format_check_paths_supports_check_write_and_error_reporting() {
    let directory = tempfile::tempdir().expect("create temp dir");
    let clean_path = directory.path().join("clean.program");
    let dirty_path = directory.path().join("dirty.program");
    let broken_path = directory.path().join("broken.program");

    let clean_source = "use value \"clean\"\n";
    let dirty_source = "use value \"dirty\"   \r\n\r\n\r\nthen \"cat\"";
    let broken_source = "run \"printf\" with arguments [\"unclosed\n";

    fs::write(&clean_path, clean_source).expect("write clean");
    fs::write(&dirty_path, dirty_source).expect("write dirty");
    fs::write(&broken_path, broken_source).expect("write broken");

    let paths = [clean_path.clone(), dirty_path.clone(), broken_path.clone()];

    // Check mode leaves every file untouched and reports diffs/errors.
    let check_report = format_check_paths(&paths, false);
    assert!(!check_report.all_clean());
    assert_eq!(check_report.exit_code(), 1);
    assert_eq!(check_report.changed_paths(), vec![dirty_path.as_path()]);
    assert_eq!(check_report.unformatted_paths(), vec![dirty_path.as_path()]);
    assert_eq!(check_report.errors().len(), 1);
    assert_eq!(check_report.errors()[0].0, broken_path.as_path());
    assert!(matches!(
        &check_report.results[0].status,
        PathFormatStatus::Unchanged
    ));
    assert!(matches!(
        &check_report.results[1].status,
        PathFormatStatus::NeedsFormat { diff } if !diff.is_empty()
    ));
    assert!(matches!(
        &check_report.results[2].status,
        PathFormatStatus::Error(_)
    ));
    assert_eq!(fs::read_to_string(&dirty_path).unwrap(), dirty_source);
    assert_eq!(fs::read_to_string(&broken_path).unwrap(), broken_source);

    // Write mode rewrites only dirty.program, leaves broken.program untouched.
    let write_report = format_check_paths(&paths, true);
    assert!(!write_report.all_clean());
    assert_eq!(write_report.exit_code(), 1);
    assert_eq!(write_report.changed_paths(), vec![dirty_path.as_path()]);
    assert!(write_report.unformatted_paths().is_empty());
    assert!(matches!(
        &write_report.results[1].status,
        PathFormatStatus::Formatted { diff } if !diff.is_empty()
    ));
    assert_eq!(
        fs::read_to_string(&dirty_path).unwrap(),
        "use value \"dirty\"\n\nthen \"cat\"\n"
    );
    assert_eq!(fs::read_to_string(&broken_path).unwrap(), broken_source);

    // Re-checking just the valid files is now clean with exit code 0.
    let valid_only = format_check_paths(&[clean_path, dirty_path], false);
    assert!(valid_only.all_clean());
    assert_eq!(valid_only.exit_code(), 0);
    assert!(valid_only.changed_paths().is_empty());
    assert!(valid_only.errors().is_empty());
}
