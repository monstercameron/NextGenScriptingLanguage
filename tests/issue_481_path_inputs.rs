//! Issue #481: `path`, `file` and `directory` input types, exercised through the library.
use flow::{ast::Value, diagnostics, manifest::Registry, parser};
use std::collections::BTreeMap;

fn program(source: &str) -> flow::ast::Program {
    parser::parse(source).unwrap_or_else(|error| panic!("{source:?}: {error:#}"))
}

fn resolve_target(source: &str, value: &str) -> Result<BTreeMap<String, Value>, String> {
    let program = program(source);
    let supplied = BTreeMap::from([("target".to_owned(), Value::String(value.to_owned()))]);
    flow::inputs::resolve(&program.inputs, &supplied, false).map_err(|error| format!("{error:#}"))
}

#[test]
fn path_types_parse_and_describe_with_their_spelling() {
    for (word, label) in [
        ("path", "path"),
        ("file", "file"),
        ("directory", "directory"),
    ] {
        let source = format!("accept target as {word}\n");
        let program = program(&source);
        assert_eq!(program.inputs[0].kind.to_string(), label);
        let described = flow::agent::help::describe(&program, "job.program");
        assert_eq!(described["inputs"][0]["type"], label, "{source:?}");
    }
}

#[test]
fn path_types_are_refused_for_produce_and_one_of() {
    assert!(parser::parse("produce directory\n").is_err());
    assert!(parser::parse("accept target as directory one of [\"a\"]\n").is_err());
}

#[test]
fn an_empty_path_value_is_refused_before_any_filesystem_check() {
    let error = resolve_target("accept target as path\n", "").unwrap_err();
    assert!(error.contains("nonempty path"), "{error}");
}

#[test]
fn path_input_accepts_a_missing_path_because_it_is_not_checked() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("not-created-yet");
    let resolved = resolve_target("accept target as path\n", missing.to_str().unwrap()).unwrap();
    assert_eq!(
        resolved["target"],
        Value::String(missing.to_str().unwrap().into())
    );
}

#[test]
fn file_and_directory_inputs_check_existence_and_kind_at_resolution() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("notes.txt");
    std::fs::write(&file, "x").unwrap();
    let sub = dir.path().join("sub");
    std::fs::create_dir(&sub).unwrap();
    let missing = dir.path().join("missing");
    let file_text = file.to_str().unwrap();
    let sub_text = sub.to_str().unwrap();
    let missing_text = missing.to_str().unwrap();
    let file_source = "accept target as file\n";
    let directory_source = "accept target as directory\n";

    assert!(resolve_target(file_source, file_text).is_ok());
    assert!(resolve_target(directory_source, sub_text).is_ok());

    let error = resolve_target(directory_source, missing_text).unwrap_err();
    assert!(error.contains("must name a directory"), "{error}");
    assert!(error.contains("does not exist"), "{error}");

    let error = resolve_target(directory_source, file_text).unwrap_err();
    assert!(error.contains("is not a directory"), "{error}");

    let error = resolve_target(file_source, sub_text).unwrap_err();
    assert!(error.contains("is not a regular file"), "{error}");

    let error = resolve_target(file_source, missing_text).unwrap_err();
    assert!(error.contains("must name a regular file"), "{error}");
}

#[test]
fn a_sensitive_path_value_is_not_shown_in_the_refusal() {
    let dir = tempfile::tempdir().unwrap();
    let secret = dir.path().join("token-481-missing");
    let error = resolve_target(
        "accept target as file from environment \"FLOW_481_TARGET\"\n",
        secret.to_str().unwrap(),
    )
    .unwrap_err();
    assert!(error.contains("the supplied value is not shown"), "{error}");
    assert!(!error.contains("token-481-missing"), "{error}");
}

#[test]
fn static_check_does_not_touch_the_filesystem_for_a_path_default() {
    let source = "accept target as directory with default \"/flow-481-does-not-exist\"\n";
    let program = program(source);
    flow::inputs::validate(&program.inputs).unwrap();
    for diagnostic in diagnostics::analyze_source(source, &Registry::default()) {
        assert!(
            !diagnostic.message.contains("does not exist")
                && !diagnostic.message.contains("must name"),
            "{}",
            diagnostic.message
        );
    }
}

#[test]
fn path_inputs_reject_nul_and_non_string_values_and_empty_defaults() {
    let program = program("accept target as path\n");
    let nul = BTreeMap::from([("target".to_owned(), Value::String("a\0b".to_owned()))]);
    let error = flow::inputs::resolve(&program.inputs, &nul, false)
        .unwrap_err()
        .to_string();
    assert!(error.contains("NUL byte"), "{error}");

    let wrong_type = BTreeMap::from([("target".to_owned(), Value::Integer(7))]);
    let error = flow::inputs::resolve(&program.inputs, &wrong_type, false)
        .unwrap_err()
        .to_string();
    assert!(error.contains("expects path, got number"), "{error}");

    let empty_cli = BTreeMap::from([("target".to_owned(), String::new())]);
    let error = flow::inputs::parse_cli(&program.inputs, &empty_cli)
        .unwrap_err()
        .to_string();
    assert!(error.contains("nonempty path"), "{error}");

    let mut bad_default = program.inputs[0].clone();
    bad_default.default = Some(Value::String(String::new()));
    let error = flow::inputs::validate(&[bad_default])
        .unwrap_err()
        .to_string();
    assert!(error.contains("nonempty path"), "{error}");
}

#[test]
fn validate_rejects_choices_on_path_file_and_directory_declarations() {
    for word in ["path", "file", "directory"] {
        let mut decl = program(&format!("accept target as {word}\n")).inputs[0].clone();
        decl.choices = Some(vec!["a".to_owned()]);
        let error = flow::inputs::validate(&[decl]).unwrap_err().to_string();
        assert!(error.contains("`one of` requires a text input"), "{error}");
    }
}

#[test]
fn file_and_directory_inputs_report_kind_mismatch_and_parent_not_directory() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("notes.txt");
    std::fs::write(&file, "x").unwrap();
    let sub = dir.path().join("sub");
    std::fs::create_dir(&sub).unwrap();

    let dir_error =
        resolve_target("accept target as directory\n", file.to_str().unwrap()).unwrap_err();
    assert!(dir_error.contains("is not a directory"), "{dir_error}");
    assert!(dir_error.contains("found a regular file"), "{dir_error}");

    let file_error = resolve_target("accept target as file\n", sub.to_str().unwrap()).unwrap_err();
    assert!(file_error.contains("is not a regular file"), "{file_error}");
    assert!(file_error.contains("found a directory"), "{file_error}");

    let under_file = file.join("child");
    let under_file_error =
        resolve_target("accept target as file\n", under_file.to_str().unwrap()).unwrap_err();
    assert!(
        under_file_error.contains("not a directory") || under_file_error.contains("does not exist"),
        "{under_file_error}"
    );
}

#[cfg(unix)]
#[test]
fn file_and_directory_inputs_follow_symlinks_and_report_broken_symlinks() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let real_file = dir.path().join("real.txt");
    std::fs::write(&real_file, "ok").unwrap();
    let real_dir = dir.path().join("real_dir");
    std::fs::create_dir(&real_dir).unwrap();

    let file_link = dir.path().join("file_link");
    let dir_link = dir.path().join("dir_link");
    let broken_link = dir.path().join("broken_link");
    symlink(&real_file, &file_link).unwrap();
    symlink(&real_dir, &dir_link).unwrap();
    symlink(dir.path().join("gone"), &broken_link).unwrap();

    assert!(resolve_target("accept target as file\n", file_link.to_str().unwrap()).is_ok());
    assert!(resolve_target("accept target as directory\n", dir_link.to_str().unwrap()).is_ok());

    let broken_err =
        resolve_target("accept target as file\n", broken_link.to_str().unwrap()).unwrap_err();
    assert!(broken_err.contains("broken symlink"), "{broken_err}");
    assert!(broken_err.contains("does not exist"), "{broken_err}");

    let secret_broken = resolve_target(
        "accept target as file from environment \"FLOW_481_LINK\"\n",
        broken_link.to_str().unwrap(),
    )
    .unwrap_err();
    assert!(
        secret_broken.contains("the supplied value is not shown"),
        "{secret_broken}"
    );
    assert!(!secret_broken.contains("broken_link"), "{secret_broken}");
}

#[test]
fn path_types_work_as_cli_options_and_validate_early() {
    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("out");
    std::fs::create_dir(&sub).unwrap();
    let program = program("accept target as directory from option \"--dir\" alias \"-d\"\n");
    let parsed = flow::inputs::parse_cli_arguments(
        &program.inputs,
        &BTreeMap::new(),
        &["-d".to_owned(), sub.to_str().unwrap().to_owned()],
    )
    .unwrap();
    assert_eq!(
        parsed["target"],
        Value::String(sub.to_str().unwrap().into())
    );
    assert!(flow::inputs::resolve(&program.inputs, &parsed, false).is_ok());

    let empty = flow::inputs::parse_cli_arguments(
        &program.inputs,
        &BTreeMap::new(),
        &["--dir=".to_owned()],
    );
    assert!(empty
        .unwrap_err()
        .to_string()
        .contains("nonempty directory"));
}

#[test]
fn validated_text_format_helpers_accept_valid_and_reject_invalid_values() {
    use flow::inputs::{
        validate_basename, validate_date, validate_datetime, validate_email, validate_ipv4,
        validate_path_text, validate_text_format, validate_url, validate_uuid,
    };

    assert!(validate_path_text("relative/file.txt").is_ok());
    assert!(validate_path_text("").is_err());
    assert!(validate_path_text("a\0b").is_err());

    for ok in ["report.txt", ".gitignore", "my file (1).pdf", "café.txt"] {
        assert!(validate_basename(ok).is_ok(), "{ok:?}");
    }
    let too_long = "a".repeat(256);
    for bad in [
        "",
        ".",
        "..",
        "a/b",
        "a\\b",
        "a\0b",
        "a\nb",
        too_long.as_str(),
    ] {
        assert!(validate_basename(bad).is_err(), "{bad:?}");
    }

    for ok in [
        "http://example.com",
        "https://example.com/path?a=1#frag",
        "http://127.0.0.1:8080/api",
        "http://[::1]:8080/api",
        "https://user:pass@example.com/ok%20here",
        "HTTP://LOCALHOST:3000",
    ] {
        assert!(validate_url(ok).is_ok(), "{ok:?}");
    }
    for bad in [
        "",
        "example.com",
        "ftp://example.com",
        "javascript:alert(1)",
        "file:///etc/passwd",
        "https:///missing-host",
        "https://example.com\\@evil.com",
        "https://@example.com",
        "https://user@host@example.com",
        "https://example.com:0/",
        "https://example.com:99999/",
        "https://example.com:/",
        "https://999.999.999.999/",
        "https://[::1/",
        "https://example.com/bad%2",
        "https://example.com/bad%GG",
        "https://example.com/a b",
        "https://-bad.example.com",
    ] {
        assert!(validate_url(bad).is_err(), "{bad:?}");
    }

    for ok in ["alice@example.com", "alice.bob+tag@sub.example.co.uk"] {
        assert!(validate_email(ok).is_ok(), "{ok:?}");
    }
    for bad in [
        "",
        "alice",
        "a@b@example.com",
        "@example.com",
        "alice@",
        ".alice@example.com",
        "alice.@example.com",
        "al..ice@example.com",
        "alice@localhost",
        "alice@example.c",
        "alice@example.12",
        "alice@-example.com",
        "alice @example.com",
    ] {
        assert!(validate_email(bad).is_err(), "{bad:?}");
    }

    for ok in [
        "550e8400-e29b-41d4-a716-446655440000",
        "550E8400-E29B-41D4-A716-446655440000",
        "00000000-0000-0000-0000-000000000000",
    ] {
        assert!(validate_uuid(ok).is_ok(), "{ok:?}");
    }
    for bad in [
        "",
        "550e8400e29b41d4a716446655440000",
        "{550e8400-e29b-41d4-a716-446655440000}",
        "550e8400-e29b-41d4-a716-44665544000g",
        "550e8400_e29b_41d4_a716_446655440000",
    ] {
        assert!(validate_uuid(bad).is_err(), "{bad:?}");
    }

    for ok in ["0.0.0.0", "127.0.0.1", "192.168.1.10", "255.255.255.255"] {
        assert!(validate_ipv4(ok).is_ok(), "{ok:?}");
    }
    for bad in [
        "",
        "1.2.3",
        "1.2.3.4.5",
        "256.0.0.1",
        "01.2.3.4",
        "1..3.4",
        "1.2.3.a",
        " 1.2.3.4",
    ] {
        assert!(validate_ipv4(bad).is_err(), "{bad:?}");
    }

    for ok in ["2024-02-29", "2000-02-29", "2026-12-31", "0001-01-01"] {
        assert!(validate_date(ok).is_ok(), "{ok:?}");
    }
    for bad in [
        "",
        "0000-01-01",
        "2023-02-29",
        "2100-02-29",
        "2024-04-31",
        "2024-13-01",
        "2024-00-10",
        "2024-01-00",
        "2024-1-1",
    ] {
        assert!(validate_date(bad).is_err(), "{bad:?}");
    }

    for ok in [
        "2024-02-29T23:59:59Z",
        "2024-02-29t23:59:59z",
        "2024-02-29T12:30:45.123Z",
        "2024-02-29T12:30:45.123456789+05:30",
        "2024-02-29T12:30:45-07:00",
    ] {
        assert!(validate_datetime(ok).is_ok(), "{ok:?}");
    }
    for bad in [
        "",
        "2024-02-29T12:30:45",
        "2024-02-29 12:30:45Z",
        "2024-02-29T24:00:00Z",
        "2024-02-29T12:60:00Z",
        "2024-02-29T12:00:60Z",
        "2024-02-29T12:00:00.Z",
        "2024-02-29T12:00:00.1234567890Z",
        "2024-02-29T12:00:00+24:00",
        "2024-02-29T12:00:00+0530",
        "2023-02-29T12:00:00Z",
    ] {
        assert!(validate_datetime(bad).is_err(), "{bad:?}");
    }

    assert!(validate_text_format("url", "https://example.com").is_ok());
    assert!(validate_text_format("email", "alice@example.com").is_ok());
    assert!(validate_text_format("uuid", "550e8400-e29b-41d4-a716-446655440000").is_ok());
    assert!(validate_text_format("ipv4", "127.0.0.1").is_ok());
    assert!(validate_text_format("date", "2024-02-29").is_ok());
    assert!(validate_text_format("datetime", "2024-02-29T12:30:45Z").is_ok());
    assert!(validate_text_format("basename", "notes.txt").is_ok());
    assert!(validate_text_format("path", "dir/notes.txt").is_ok());
    assert!(validate_text_format("unknown", "x").is_err());
}

#[test]
fn shell_completions_distinguish_directories_files_and_input_types() {
    let bash = include_str!("../completions/execute.bash");
    let zsh = include_str!("../completions/_execute");
    let fish = include_str!("../completions/execute.fish");

    assert!(
        bash.contains("compgen -d"),
        "bash must complete directories"
    );
    assert!(
        bash.contains("--record"),
        "bash must handle --record as directory"
    );
    assert!(
        bash.contains("_execute_query_inputs"),
        "bash must support type-aware input completion"
    );
    assert!(
        zsh.contains("_execute_input_value") && zsh.contains("_directories"),
        "zsh must support type-aware input and directory completion"
    );
    assert!(
        fish.contains("__execute_complete_input") && fish.contains("__fish_complete_directories"),
        "fish must support type-aware input and directory completion"
    );
}
