//! Statement-level syntax recovery: `parse_collecting_errors` reports several independent
//! errors in one pass and keeps `parse`'s first error and its program unchanged.

use flow::parser::{parse, parse_collecting_errors, MAX_COLLECTED_ERRORS};
use std::path::Path;

fn error_lines(source: &str) -> Vec<Option<usize>> {
    parse_collecting_errors(source)
        .errors
        .iter()
        .map(|error| error.line)
        .collect()
}

#[test]
fn three_independent_bad_statements_yield_three_errors_at_their_lines() {
    let source = concat!(
        "accept a as text\n",
        "run \"true\" |\n",
        "run \"true\" as x\n",
        "rnu \"printf\" with arguments [\"x\"]\n",
        "run \"true\" as y\n",
        "run \"true\" |\n",
    );
    let report = parse_collecting_errors(source);
    assert_eq!(report.errors.len(), 3, "{:?}", report.errors);
    assert_eq!(
        report.errors.iter().map(|e| e.line).collect::<Vec<_>>(),
        [Some(2), Some(4), Some(6)]
    );
    assert!(report.program.is_none());
    assert!(!report.truncated);
    assert_eq!(
        report.errors[0].message,
        format!("{:#}", parse(source).unwrap_err())
    );
}

#[test]
fn bad_line_inside_a_loop_body_is_one_error_and_the_statement_after_is_still_checked() {
    let source = concat!(
        "accept a as text\n",
        "for each file in files\n",
        "  run \"true\" |\n",
        "  run \"true\" as ok\n",
        "rnu \"printf\" with arguments [\"x\"]\n",
        "run \"true\" as after\n",
    );
    assert_eq!(error_lines(source), [Some(3), Some(5)]);
}

#[test]
fn unterminated_block_at_end_of_file_is_one_error_matching_parse() {
    let source = "accept a as text\nfor each file in files\n";
    let report = parse_collecting_errors(source);
    assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
    assert!(report.program.is_none());
    assert_eq!(
        report.errors[0].message,
        format!("{:#}", parse(source).unwrap_err())
    );
}

#[test]
fn first_error_matches_parse_for_every_example_and_broken_input() {
    let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples");
    let mut sources: Vec<String> = std::fs::read_dir(&examples)
        .expect("examples directory")
        .map(|entry| entry.expect("directory entry").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "program"))
        .map(|path| std::fs::read_to_string(path).expect("example source"))
        .collect();
    assert!(!sources.is_empty(), "no .program examples found");
    for broken in [
        "accept name\n",
        "run \"true\" |\n",
        "if a is \"x\"\n",
        "accept a as text\nif a is \"x\"\n  run \"true\" |\n",
        "run \"printf\" with arguments [\"unterminated]\n",
        "on exit\n",
        "accept a as text\non exit\n",
        "rnu \"printf\" with arguments [\"x\"]\n",
        "accept a as text\nrun \"true\" |\non exit\n  run \"true\" as z\n",
    ] {
        sources.push(broken.to_string());
    }
    for source in &sources {
        let report = parse_collecting_errors(source);
        match parse(source) {
            Ok(program) => {
                assert!(report.errors.is_empty(), "{source:?}: {:?}", report.errors);
                assert_eq!(report.program, Some(program), "{source:?}");
            }
            Err(error) => {
                assert!(report.program.is_none(), "{source:?}");
                let first = report.errors.first().expect("at least one error");
                assert_eq!(first.message, format!("{error:#}"), "{source:?}");
            }
        }
    }
}

#[test]
fn inputs_without_errors_give_the_same_program_as_parse() {
    for source in [
        "accept a as text\nrun \"true\" as x\n",
        "accept a as text\nfor each file in files\n  run \"true\" as ok\nrun \"true\" as after\n",
    ] {
        let report = parse_collecting_errors(source);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(!report.truncated);
        assert_eq!(report.program, Some(parse(source).unwrap()));
    }
}

#[test]
fn error_count_is_bounded_and_truncation_is_reported() {
    let source = "run \"true\" |\n".repeat(MAX_COLLECTED_ERRORS + 5);
    let report = parse_collecting_errors(&source);
    assert_eq!(report.errors.len(), MAX_COLLECTED_ERRORS);
    assert!(report.truncated);
    assert_eq!(report.errors[0].line, Some(1));
}

#[test]
fn issue_470_example_stray_pipe_inside_if_does_not_cascade_or_hide_other_errors() {
    let source = concat!(
        "accept a as text\n",
        "if a is \"x\"\n",
        "  run no.such.applet\n",
        "  run \"true\" |\n",
        "  use value missing_name\n",
        "  run program unknown_prog\n",
        "  run \"true\" as dup\n",
        "  run \"true\" as dup\n",
        "  await unknown_job\n",
        "rnu \"printf\" with arguments [\"after\"]\n",
    );
    let report = parse_collecting_errors(source);
    assert_eq!(
        error_lines(source),
        [Some(4), Some(10)],
        "{:?}",
        report.errors
    );
    assert!(report.program.is_none());
    assert_eq!(
        report.errors[0].message,
        format!("{:#}", parse(source).unwrap_err())
    );
}

#[test]
fn bad_lines_inside_if_otherwise_if_and_otherwise_are_all_reported() {
    let source = concat!(
        "accept a as text\n",
        "if a is \"x\"\n",
        "  run \"true\" |\n",
        "  run \"true\" as ok1\n",
        "  rnu \"echo\"\n",
        "otherwise if a is \"y\"\n",
        "  run \"false\" |\n",
        "otherwise\n",
        "  run \"true\" |\n",
        "  run \"true\" as ok2\n",
        "run \"true\" |\n",
    );
    let report = parse_collecting_errors(source);
    assert_eq!(
        error_lines(source),
        [Some(3), Some(5), Some(7), Some(9), Some(11)],
        "{:?}",
        report.errors
    );
    assert_eq!(
        report.errors[0].message,
        format!("{:#}", parse(source).unwrap_err())
    );
}

#[test]
fn bad_lines_inside_loops_are_all_reported() {
    let source = concat!(
        "accept items as list of text\n",
        "for each item in items\n",
        "  run \"true\" |\n",
        "  rnu \"echo\"\n",
        "repeat 2 times\n",
        "  run \"false\" |\n",
        "while true is false\n",
        "  rnu \"printf\"\n",
        "run \"true\" |\n",
    );
    let report = parse_collecting_errors(source);
    assert_eq!(
        error_lines(source),
        [Some(3), Some(4), Some(6), Some(8), Some(9)],
        "{:?}",
        report.errors
    );
}

#[test]
fn bad_lines_inside_try_catch_and_finally_are_all_reported() {
    let source = concat!(
        "try\n",
        "  run \"true\" |\n",
        "  rnu \"echo\"\n",
        "catch err\n",
        "  run \"false\" |\n",
        "finally\n",
        "  run \"true\" |\n",
        "run \"true\" as after\n",
    );
    let report = parse_collecting_errors(source);
    assert_eq!(
        error_lines(source),
        [Some(2), Some(3), Some(5), Some(7)],
        "{:?}",
        report.errors
    );
    assert_eq!(
        report.errors[0].message,
        format!("{:#}", parse(source).unwrap_err())
    );
}

#[test]
fn bad_lines_inside_temp_scope_and_definition_are_all_reported() {
    let source = concat!(
        "define a program named helper\n",
        "  accept x\n",
        "  run \"true\" |\n",
        "  rnu \"echo\"\n",
        "with temporary file as scratch\n",
        "  run \"true\" |\n",
        "  run \"true\" as ok\n",
        "  rnu \"printf\"\n",
        "run \"true\" |\n",
    );
    let report = parse_collecting_errors(source);
    assert_eq!(
        error_lines(source),
        [Some(2), Some(3), Some(4), Some(6), Some(8), Some(9)],
        "{:?}",
        report.errors
    );
}

#[test]
fn bad_lines_inside_on_exit_and_trigger_bodies_are_all_reported() {
    let with_exit = concat!(
        "run \"true\" |\n",
        "on exit\n",
        "  rnu \"echo\"\n",
        "  run \"false\" |\n",
    );
    assert_eq!(error_lines(with_exit), [Some(1), Some(3), Some(4)]);

    let with_trigger = concat!(
        "every 5 seconds\n",
        "  run \"true\" |\n",
        "  run \"true\" as ok\n",
        "  rnu \"echo\"\n",
    );
    assert_eq!(error_lines(with_trigger), [Some(2), Some(4)]);
}

#[test]
fn bad_lines_inside_spawn_and_task_group_are_all_reported() {
    let source = concat!(
        "spawn as bg\n",
        "  run \"true\" |\n",
        "  pipe to \"cat\" |\n",
        "parallel at most 2 as res\n",
        "  run \"true\" as a\n",
        "  run text.trim with text |\n",
        "run \"true\" |\n",
    );
    let report = parse_collecting_errors(source);
    assert_eq!(
        error_lines(source),
        [Some(2), Some(3), Some(5), Some(6), Some(7)],
        "{:?}",
        report.errors
    );
}

#[test]
fn unterminated_quote_and_tab_inside_if_do_not_hide_siblings_or_cascade() {
    let mixed = concat!(
        "accept a as text\n",
        "if a is \"x\"\n",
        "  run \"printf\" with arguments [\"unterminated]\n",
        "\trun \"true\"\n",
        "  run \"true\" |\n",
        "rnu \"echo\"\n",
    );
    let report = parse_collecting_errors(mixed);
    assert_eq!(
        error_lines(mixed),
        [Some(3), Some(4), Some(5), Some(6)],
        "{:?}",
        report.errors
    );

    let sole = concat!(
        "accept a as text\n",
        "if a is \"x\"\n",
        "  run \"printf\" with arguments [\"unterminated]\n",
        "run \"true\" as after\n",
    );
    assert_eq!(error_lines(sole), [Some(3)]);
}

#[test]
fn multiple_undefined_programs_and_duplicate_labels_are_reported() {
    let undefined = concat!(
        "accept a as text\n",
        "run program alpha\n",
        "run program beta\n",
    );
    let report = parse_collecting_errors(undefined);
    assert_eq!(
        error_lines(undefined),
        [Some(2), Some(3)],
        "{:?}",
        report.errors
    );
    assert_eq!(
        report.errors[0].message,
        format!("{:#}", parse(undefined).unwrap_err())
    );

    let labels_and_call = concat!(
        "first: run \"true\"\n",
        "first: run \"true\"\n",
        "run program missing\n",
    );
    let report = parse_collecting_errors(labels_and_call);
    assert_eq!(
        error_lines(labels_and_call),
        [Some(2), Some(3)],
        "{:?}",
        report.errors
    );
    assert_eq!(
        report.errors[0].message,
        format!("{:#}", parse(labels_and_call).unwrap_err())
    );
}

#[test]
fn bad_execute_version_and_step_label_do_not_hide_later_errors() {
    let source = concat!(
        "execute 99\n",
        "bad_lbl: accept a as text\n",
        "run \"true\" |\n",
    );
    let report = parse_collecting_errors(source);
    assert_eq!(
        error_lines(source),
        [Some(1), Some(2), Some(3)],
        "{:?}",
        report.errors
    );
    assert_eq!(
        report.errors[0].message,
        format!("{:#}", parse(source).unwrap_err())
    );
}

#[test]
fn wave_11_take_and_wave_12_produce_errors_coexist_with_recovery() {
    let source = concat!(
        "produce text one of [\"ok\", \"err\"]\n",
        "produce json matching \"schema.json\"\n",
        "use value \"{}\" as raw\n",
        "take unsigned integer at \"/count\" from raw as count\n",
        "take number at \"/x\" from raw as x\n",
        "run \"true\" |\n",
    );
    let report = parse_collecting_errors(source);
    assert_eq!(
        error_lines(source),
        [Some(2), Some(5), Some(6)],
        "{:?}",
        report.errors
    );
    assert!(report.errors[0].message.contains("already declares it"));
    assert!(report.errors[1].message.contains("take number"));
    assert!(report.errors[1].message.contains("#394"));
}
