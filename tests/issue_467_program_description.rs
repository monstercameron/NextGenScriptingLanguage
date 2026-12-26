//! Issue #467: `execute help FILE` shows the program's `# execute-description:`
//! and `# execute-example:` headers (from the leading comment block and from
//! reusable `define a program named` bodies) in text and JSON output. The headers
//! add no grammar.

use flow::agent::help::{
    describe_with_source, header_description, header_examples, header_warnings,
    nested_program_headers, ProgramHeaders,
};
use serde_json::{json, Value};
use std::path::Path;
use std::process::{Command, Output};

const DESCRIPTION: &str = "Switch the desktop theme and reload the compositor";

fn program() -> String {
    format!(
        "# execute-description: {DESCRIPTION}\n\
         accept theme_name as text\n\
         run printf with message theme_name\n"
    )
}

fn help(directory: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_execute"))
        .arg("help")
        .args(arguments)
        .current_dir(directory)
        .env_remove("EXECUTE_MODELS_OFFLINE")
        .output()
        .expect("start execute")
}

fn write_program(directory: &Path, source: &str) {
    std::fs::write(directory.join("theme.program"), source).unwrap();
}

#[test]
fn text_help_shows_the_description_above_the_usage_line() {
    let directory = tempfile::tempdir().unwrap();
    write_program(directory.path(), &program());
    let output = help(directory.path(), &["theme.program"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(
        text.starts_with(&format!("{DESCRIPTION}\n\nexecute theme.program ")),
        "{text}"
    );
}

#[test]
fn json_help_carries_the_description_field() {
    let directory = tempfile::tempdir().unwrap();
    write_program(directory.path(), &program());
    let output = help(directory.path(), &["theme.program", "--json"]);
    assert!(output.status.success());
    let object: Value = serde_json::from_slice(&output.stdout).expect("one JSON object");
    assert_eq!(object["description"], DESCRIPTION);
    assert_eq!(object["examples"], json!([]));
    assert!(object.get("programs").is_none(), "{object}");
    assert_eq!(object["inputs"][0]["name"], "theme_name");
}

#[test]
fn a_program_without_the_header_has_no_description() {
    let directory = tempfile::tempdir().unwrap();
    write_program(
        directory.path(),
        "accept theme_name as text\nrun printf with message theme_name\n",
    );
    let output = help(directory.path(), &["theme.program", "--json"]);
    assert!(output.status.success());
    let object: Value = serde_json::from_slice(&output.stdout).expect("one JSON object");
    assert!(object["description"].is_null(), "{object}");
    assert_eq!(object["examples"], json!([]));
    let text = help(directory.path(), &["theme.program"]);
    assert!(String::from_utf8_lossy(&text.stdout).starts_with("execute theme.program "));
}

#[test]
fn a_repeated_header_fails_help_with_no_output() {
    let directory = tempfile::tempdir().unwrap();
    write_program(
        directory.path(),
        &format!(
            "# execute-description: one\n# execute-description: two\n{}",
            "accept theme_name as text\n"
        ),
    );
    let output = help(directory.path(), &["theme.program"]);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("more than one"));
}

#[test]
fn an_empty_header_fails_help_with_no_output() {
    let directory = tempfile::tempdir().unwrap();
    write_program(
        directory.path(),
        "# execute-description:\naccept theme_name as text\n",
    );
    let output = help(directory.path(), &["theme.program"]);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
}

#[test]
fn multiline_description_and_multiple_examples_appear_in_text_and_json_help() {
    let source = "#!/usr/bin/env execute\n\
                  # execute-description: Switch the desktop theme\n\
                  #   and reload the compositor.\n\
                  #\tApplies to active monitors.\n\
                  # execute-example: execute theme.program --input theme_name=dark\n\
                  # execute-example: execute theme.program --input theme_name=light\n\
                  accept theme_name as text\n\
                  run printf with message theme_name\n";
    let expected =
        "Switch the desktop theme and reload the compositor. Applies to active monitors.";
    assert_eq!(
        header_description(source).unwrap().as_deref(),
        Some(expected)
    );
    assert_eq!(
        header_examples(source).unwrap(),
        vec![
            "execute theme.program --input theme_name=dark",
            "execute theme.program --input theme_name=light",
        ]
    );
    assert!(header_warnings(source).is_empty());

    let directory = tempfile::tempdir().unwrap();
    write_program(directory.path(), source);

    let json_output = help(directory.path(), &["theme.program", "--json"]);
    assert!(
        json_output.status.success(),
        "{}",
        String::from_utf8_lossy(&json_output.stderr)
    );
    let object: Value = serde_json::from_slice(&json_output.stdout).expect("one JSON object");
    assert_eq!(object["description"], expected);
    assert_eq!(
        object["examples"],
        json!([
            "execute theme.program --input theme_name=dark",
            "execute theme.program --input theme_name=light"
        ])
    );

    let text_output = help(directory.path(), &["theme.program"]);
    assert!(
        text_output.status.success(),
        "{}",
        String::from_utf8_lossy(&text_output.stderr)
    );
    let text = String::from_utf8(text_output.stdout).unwrap();
    assert!(
        text.starts_with(&format!("{expected}\n\nexecute theme.program ")),
        "{text}"
    );
    assert!(
        text.contains(
            "\nExamples:\n  execute theme.program --input theme_name=dark\n  execute theme.program --input theme_name=light\n"
        ),
        "{text}"
    );
}

#[test]
fn header_warnings_reports_malformed_empty_duplicate_and_late_headers() {
    let source = "# execute-description: first\n\
                  # execute-description: second\n\
                  # execute-description missing colon\n\
                  # execute-example:\n\
                  # execute-example: execute theme.program --input theme_name=dark\n\
                  # execute-example: execute theme.program --input theme_name=dark\n\
                  # execute-example missing colon\n\
                  accept theme_name as text\n\
                  # execute-description: placed after code\n\
                  # execute-example: execute theme.program --input theme_name=late\n";
    let warnings = header_warnings(source);
    assert_eq!(warnings.len(), 7, "{warnings:?}");
    assert!(warnings[0].contains("line 2") && warnings[0].contains("duplicate"));
    assert!(warnings[1].contains("line 3") && warnings[1].contains("malformed"));
    assert!(warnings[2].contains("line 4") && warnings[2].contains("needs text"));
    assert!(warnings[3].contains("line 6") && warnings[3].contains("duplicate"));
    assert!(warnings[4].contains("line 7") && warnings[4].contains("malformed"));
    assert!(warnings[5].contains("line 9") && warnings[5].contains("leading comment block"));
    assert!(warnings[6].contains("line 10") && warnings[6].contains("leading comment block"));
}

#[test]
fn reusable_program_body_headers_are_extracted_and_reported() {
    let source = concat!(
        "# execute-description: Manage theme operations\n",
        "define a program named apply\n",
        "  # execute-description: Apply one theme\n",
        "  #   to the current session.\n",
        "  # execute-example: run program apply with name \"dark\"\n",
        "  accept name as text\n",
        "  run \"printf\" with arguments [\"%s\\n\", name]\n",
        "define a program named plain\n",
        "  run \"true\"\n",
        "run program apply with name \"dark\"\n",
    );
    assert!(header_warnings(source).is_empty());
    let nested = nested_program_headers(source).unwrap();
    assert_eq!(nested.len(), 1, "{nested:?}");
    assert_eq!(
        nested.get("apply"),
        Some(&ProgramHeaders {
            description: Some("Apply one theme to the current session.".to_owned()),
            examples: vec!["run program apply with name \"dark\"".to_owned()],
        })
    );

    let parsed = flow::parser::parse(source).unwrap();
    let help_json = describe_with_source(&parsed, "theme.program", source).unwrap();
    assert_eq!(
        help_json["programs"],
        json!({
            "apply": {
                "description": "Apply one theme to the current session.",
                "examples": ["run program apply with name \"dark\""]
            }
        })
    );

    let directory = tempfile::tempdir().unwrap();
    write_program(directory.path(), source);
    let text_output = help(directory.path(), &["theme.program"]);
    assert!(
        text_output.status.success(),
        "{}",
        String::from_utf8_lossy(&text_output.stderr)
    );
    let text = String::from_utf8(text_output.stdout).unwrap();
    assert!(
        text.contains(
            "\nPrograms:\n  apply  Apply one theme to the current session.\n    example: run program apply with name \"dark\"\n"
        ),
        "{text}"
    );
}

#[test]
fn malformed_reusable_program_header_fails_help_and_warns() {
    let source = concat!(
        "define a program named broken\n",
        "  # execute-description: one\n",
        "  # execute-description: two\n",
        "  run \"true\"\n",
        "run program broken\n",
    );
    let warnings = header_warnings(source);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("program `broken`") && warnings[0].contains("duplicate"));

    let directory = tempfile::tempdir().unwrap();
    write_program(directory.path(), source);
    let output = help(directory.path(), &["theme.program"]);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("broken"));
}
