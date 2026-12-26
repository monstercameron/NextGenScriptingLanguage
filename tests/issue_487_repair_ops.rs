//! Tests for issue #487: `--ops FILE` atomic JSON operation batches, block-aware
//! repair operations (`remove-block`, `wrap-try`, `add-otherwise`, `keep-status`,
//! `insert-block-before`), rollback on mid-batch error, and `--json` diff output.

#[cfg(feature = "records")]
use flow::manifest::Registry;
#[cfg(feature = "records")]
use flow::repair::{self, Operation, Target};
#[cfg(feature = "records")]
use std::fs;
#[cfg(feature = "records")]
use std::path::{Path, PathBuf};
#[cfg(feature = "records")]
use std::process::{Command, Output};

#[cfg(feature = "records")]
fn execute(directory: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_execute"))
        .current_dir(directory)
        .args(arguments)
        .output()
        .unwrap()
}

#[cfg(feature = "records")]
fn manifests() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests")
}

#[cfg(feature = "records")]
fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[cfg(feature = "records")]
fn fixture_registry() -> Registry {
    Registry::from_sources(&[serde_json::json!({
        "name": "fixture.count",
        "binary": "fixture-count",
        "accepts_stdin": false,
        "cacheable": false,
        "parameters": {
            "count": { "type": "integer", "required": true },
            "message": { "type": "string" }
        },
        "arguments": [{ "parameter": "count" }]
    })
    .to_string()])
    .unwrap()
}

#[cfg(feature = "records")]
fn run_failing_program(work: &Path, source: &str) -> (PathBuf, PathBuf) {
    let program = work.join("demo.program");
    fs::write(&program, source).unwrap();
    let checkpoint = work.join("ckpt");
    let run = execute(
        work,
        &[
            "run",
            "demo.program",
            "--checkpoint",
            checkpoint.to_str().unwrap(),
            "--manifest-dir",
            manifests().to_str().unwrap(),
        ],
    );
    assert_eq!(run.status.code(), Some(1), "{}", text(&run.stderr));
    (program, checkpoint)
}

#[cfg(feature = "records")]
#[test]
fn remove_block_deletes_if_otherwise_and_try_and_loop_in_one_op() {
    let if_source = "\
run \"printf\" with arguments [\"before\\n\"]
if \"a\" is \"b\"
  run \"printf\" with arguments [\"then1\\n\"]
  run \"printf\" with arguments [\"then2\\n\"]
otherwise
  run \"printf\" with arguments [\"else\\n\"]
run \"printf\" with arguments [\"after\\n\"]
";
    let plan = repair::apply(
        if_source,
        &Operation::parse("remove-block 2").unwrap(),
        2,
        &Registry::default(),
    )
    .unwrap();
    assert_eq!(
        plan.after,
        "run \"printf\" with arguments [\"before\\n\"]\nrun \"printf\" with arguments [\"after\\n\"]\n"
    );

    let try_source = "\
run \"printf\" with arguments [\"before\\n\"]
try
  run \"false\"
catch failure
  run \"printf\" with arguments [\"caught\\n\"]
finally
  run \"printf\" with arguments [\"done\\n\"]
run \"printf\" with arguments [\"after\\n\"]
";
    let plan = repair::apply(
        try_source,
        &Operation::parse("remove-block 2").unwrap(),
        2,
        &Registry::default(),
    )
    .unwrap();
    assert_eq!(
        plan.after,
        "run \"printf\" with arguments [\"before\\n\"]\nrun \"printf\" with arguments [\"after\\n\"]\n"
    );

    let loop_source = "\
run \"printf\" with arguments [\"start\\n\"]
retry_loop: repeat 2 times
  run \"printf\" with arguments [\"tick\\n\"]
run \"printf\" with arguments [\"end\\n\"]
";
    let plan = repair::apply(
        loop_source,
        &Operation::parse("remove-block retry_loop").unwrap(),
        2,
        &Registry::default(),
    )
    .unwrap();
    assert_eq!(
        plan.after,
        "run \"printf\" with arguments [\"start\\n\"]\nrun \"printf\" with arguments [\"end\\n\"]\n"
    );

    // Completed prefix is still protected.
    let error = repair::apply(
        if_source,
        &Operation::parse("remove-block 2").unwrap(),
        3,
        &Registry::default(),
    )
    .unwrap_err();
    assert!(
        format!("{error:#}").contains("completed steps"),
        "{error:#}"
    );
}

#[cfg(feature = "records")]
#[test]
fn wrap_try_wraps_statements_and_blocks_preserving_indentation_and_raw_blocks() {
    let source = "run \"printf\" with arguments [\"ok\\n\"]\nreload: run \"false\"\nrun \"printf\" with arguments [\"done\\n\"]\n";

    // Default catch binding and body.
    let default_plan = repair::apply(
        source,
        &Operation::parse("wrap-try reload").unwrap(),
        2,
        &Registry::default(),
    )
    .unwrap();
    assert_eq!(
        default_plan.after,
        concat!(
            "run \"printf\" with arguments [\"ok\\n\"]\n",
            "try\n",
            "  reload: run \"false\"\n",
            "catch failure\n",
            "  fail with message \"step failed\"\n",
            "run \"printf\" with arguments [\"done\\n\"]\n",
        )
    );

    // Keyword-led catch body omits explicit binding.
    let keyword_plan = repair::apply(
        source,
        &Operation::parse("wrap-try reload catch run \"printf\" with arguments [\"fallback\\n\"]")
            .unwrap(),
        2,
        &Registry::default(),
    )
    .unwrap();
    assert_eq!(
        keyword_plan.after,
        concat!(
            "run \"printf\" with arguments [\"ok\\n\"]\n",
            "try\n",
            "  reload: run \"false\"\n",
            "catch failure\n",
            "  run \"printf\" with arguments [\"fallback\\n\"]\n",
            "run \"printf\" with arguments [\"done\\n\"]\n",
        )
    );

    // Explicit catch binding and multi-line body.
    let custom_plan = repair::apply(
        source,
        &Operation::parse(
            "wrap-try reload catch err\n  run \"printf\" with arguments [\"fallback\\n\"]\n  run \"true\"",
        )
        .unwrap(),
        2,
        &Registry::default(),
    )
    .unwrap();
    assert_eq!(
        custom_plan.after,
        concat!(
            "run \"printf\" with arguments [\"ok\\n\"]\n",
            "try\n",
            "  reload: run \"false\"\n",
            "catch err\n",
            "  run \"printf\" with arguments [\"fallback\\n\"]\n",
            "  run \"true\"\n",
            "run \"printf\" with arguments [\"done\\n\"]\n",
        )
    );

    // Wrapping a statement inside an indented block keeps outer indentation.
    let nested = "if \"a\" is \"a\"\n  reload: run \"false\"\n";
    let nested_plan = repair::apply(
        nested,
        &Operation::parse("wrap-try reload catch run \"true\"").unwrap(),
        2,
        &Registry::default(),
    )
    .unwrap();
    assert_eq!(
        nested_plan.after,
        "if \"a\" is \"a\"\n  try\n    reload: run \"false\"\n  catch failure\n    run \"true\"\n"
    );

    // Wrapping an `if ... otherwise ...` block wraps the whole conditional.
    let cond = "guard: if \"a\" is \"b\"\n  run \"true\"\notherwise\n  run \"false\"\n";
    let cond_plan = repair::apply(
        cond,
        &Operation::parse("wrap-try guard catch err run \"true\"").unwrap(),
        1,
        &Registry::default(),
    )
    .unwrap();
    assert_eq!(
        cond_plan.after,
        "try\n  guard: if \"a\" is \"b\"\n    run \"true\"\n  otherwise\n    run \"false\"\ncatch err\n  run \"true\"\n"
    );

    // Raw block body lines remain verbatim when wrapped.
    let raw = "use value \"\"\"\nline one\n  indented\n\"\"\"\n";
    let raw_plan = repair::apply(
        raw,
        &Operation::parse("wrap-try 1 catch run \"true\"").unwrap(),
        1,
        &Registry::default(),
    )
    .unwrap();
    assert_eq!(
        raw_plan.after,
        "try\n  use value \"\"\"\nline one\n  indented\n\"\"\"\ncatch failure\n  run \"true\"\n"
    );
}

#[cfg(feature = "records")]
#[test]
fn add_otherwise_attaches_normalized_branch_and_rejects_duplicate_or_non_if() {
    let source = "check: if \"a\" is \"b\"\n  run \"printf\" with arguments [\"yes\\n\"]\n";
    let plan = repair::apply(
        source,
        &Operation::parse(
            "add-otherwise check\n    run \"printf\" with arguments [\"no\\n\"]\n    run \"true\"",
        )
        .unwrap(),
        1,
        &Registry::default(),
    )
    .unwrap();
    assert_eq!(
        plan.after,
        concat!(
            "check: if \"a\" is \"b\"\n",
            "  run \"printf\" with arguments [\"yes\\n\"]\n",
            "otherwise\n",
            "  run \"printf\" with arguments [\"no\\n\"]\n",
            "  run \"true\"\n",
        )
    );

    // Attaching to an `if ... otherwise if ...` chain appends at the end of the chain.
    let chain = "\
if \"a\" is \"b\"
  run \"printf\" with arguments [\"first\\n\"]
otherwise if \"a\" is \"c\"
  run \"printf\" with arguments [\"second\\n\"]
";
    let chain_plan = repair::apply(
        chain,
        &Operation::parse("add-otherwise 1 run \"printf\" with arguments [\"default\\n\"]")
            .unwrap(),
        1,
        &Registry::default(),
    )
    .unwrap();
    assert_eq!(
        chain_plan.after,
        concat!(
            "if \"a\" is \"b\"\n",
            "  run \"printf\" with arguments [\"first\\n\"]\n",
            "otherwise if \"a\" is \"c\"\n",
            "  run \"printf\" with arguments [\"second\\n\"]\n",
            "otherwise\n",
            "  run \"printf\" with arguments [\"default\\n\"]\n",
        )
    );

    // Duplicate plain `otherwise` is rejected.
    let already_else = "if \"a\" is \"b\"\n  run \"true\"\notherwise\n  run \"false\"\n";
    let error = repair::apply(
        already_else,
        &Operation::parse("add-otherwise 1 run \"true\"").unwrap(),
        1,
        &Registry::default(),
    )
    .unwrap_err();
    assert!(
        format!("{error:#}").contains("already has an otherwise branch"),
        "{error:#}"
    );

    // Non-`if` target is rejected.
    let error = repair::apply(
        "run \"true\"\n",
        &Operation::parse("add-otherwise 1 run \"false\"").unwrap(),
        1,
        &Registry::default(),
    )
    .unwrap_err();
    assert!(
        format!("{error:#}").contains("not an `if` statement"),
        "{error:#}"
    );

    // Unterminated final line gets a separator before `otherwise`.
    let unterminated = "if \"a\" is \"b\"\n  run \"true\"";
    let unterminated_plan = repair::apply(
        unterminated,
        &Operation::parse("add-otherwise 1 run \"false\"").unwrap(),
        1,
        &Registry::default(),
    )
    .unwrap();
    assert_eq!(
        unterminated_plan.after,
        "if \"a\" is \"b\"\n  run \"true\"\notherwise\n  run \"false\"\n"
    );
}

#[cfg(feature = "records")]
#[test]
fn keep_status_inserts_at_grammar_position_and_rejects_conflicts() {
    let cases = [
        (
            "run \"test\" with arguments [\"-f\", \"a\"]\n",
            "keep-status 1 exists",
            "run \"test\" with arguments [\"-f\", \"a\"] and keep status as exists\n",
        ),
        (
            "probe: run \"test\" with arguments [\"-f\", \"a\"] as out and discard stderr # comment\n",
            "keep-status probe code",
            "probe: run \"test\" with arguments [\"-f\", \"a\"] as out and discard stderr and keep status as code # comment\n",
        ),
        (
            "run \"test\" with arguments [\"-f\", \"a\"] and keep result as res\n",
            "keep-status 1 code",
            "run \"test\" with arguments [\"-f\", \"a\"] and keep status as code and keep result as res\n",
        ),
        (
            "run \"test\" with arguments [\"-f\", \"a\"] and environment {\"K\": \"v\"}\n",
            "keep-status 1 code",
            "run \"test\" with arguments [\"-f\", \"a\"] and keep status as code and environment {\"K\": \"v\"}\n",
        ),
        (
            "run \"test\" with arguments [\"-f\", \"a\"] and timeout 2 seconds\n",
            "keep-status 1 code",
            "run \"test\" with arguments [\"-f\", \"a\"] and timeout 2 seconds and keep status as code\n",
        ),
    ];
    for (source, op, expected) in cases {
        let plan = repair::apply(
            source,
            &Operation::parse(op).unwrap(),
            1,
            &Registry::default(),
        )
        .unwrap_or_else(|error| panic!("{source} / {op}: {error:#}"));
        assert_eq!(plan.after, expected, "{source}");
    }

    // Raw block literal is converted to a quoted string before appending suffix.
    let raw_source = "run fixture.count with count 1 and message \"\"\"\nraw text\n\"\"\"\n";
    let raw_plan = repair::apply(
        raw_source,
        &Operation::parse("keep-status 1 code").unwrap(),
        1,
        &fixture_registry(),
    )
    .unwrap();
    assert_eq!(
        raw_plan.after,
        "run fixture.count with count 1 and message \"raw text\" and keep status as code\n"
    );

    // Existing `and keep status` is refused.
    let error = repair::apply(
        "run \"true\" and keep status as existing\n",
        &Operation::parse("keep-status 1 other").unwrap(),
        1,
        &Registry::default(),
    )
    .unwrap_err();
    assert!(
        format!("{error:#}").contains("already keeps its exit status"),
        "{error:#}"
    );

    // Combining with `and retry` is refused.
    let error = repair::apply(
        "run \"true\" and retry up to 2 times\n",
        &Operation::parse("keep-status 1 code").unwrap(),
        1,
        &Registry::default(),
    )
    .unwrap_err();
    assert!(
        format!("{error:#}").contains("cannot be combined with `and retry`"),
        "{error:#}"
    );

    // Invalid binding identifiers are refused at parse time.
    for bad in [
        "keep-status 1 true",
        "keep-status 1 123",
        "keep-status 1 bad-name",
    ] {
        assert!(Operation::parse(bad).is_err(), "{bad}");
    }
}

#[cfg(feature = "records")]
#[test]
fn insert_block_before_normalizes_indentation_and_handles_nested_targets() {
    let source = "run \"printf\" with arguments [\"first\\n\"]\nlast: run \"printf\" with arguments [\"last\\n\"]\n";
    let op = Operation::InsertBlockBefore {
        target: Target::Step("last".into()),
        text: "    if \"a\" is \"a\"\n      run \"printf\" with arguments [\"mid\\n\"]\n".into(),
    };
    let plan = repair::apply(source, &op, 2, &Registry::default()).unwrap();
    assert_eq!(
        plan.after,
        concat!(
            "run \"printf\" with arguments [\"first\\n\"]\n",
            "if \"a\" is \"a\"\n",
            "  run \"printf\" with arguments [\"mid\\n\"]\n",
            "last: run \"printf\" with arguments [\"last\\n\"]\n",
        )
    );

    // Inserting before an indented target matches its indentation.
    let nested = "if \"a\" is \"a\"\n  target: run \"true\"\n";
    let nested_plan = repair::apply(
        nested,
        &Operation::parse(
            "insert-block-before target\n    if \"b\" is \"b\"\n      run \"printf\" with arguments [\"nested\\n\"]",
        )
        .unwrap(),
        2,
        &Registry::default(),
    )
    .unwrap();
    assert_eq!(
        nested_plan.after,
        concat!(
            "if \"a\" is \"a\"\n",
            "  if \"b\" is \"b\"\n",
            "    run \"printf\" with arguments [\"nested\\n\"]\n",
            "  target: run \"true\"\n",
        )
    );

    // Inserting before an unterminated final line keeps statements separate.
    let unterminated = "run \"true\"\nrun \"false\"";
    let unterminated_plan = repair::apply(
        unterminated,
        &Operation::parse("insert-block-before 2\n  if \"a\" is \"a\"\n    run \"true\"").unwrap(),
        2,
        &Registry::default(),
    )
    .unwrap();
    assert_eq!(
        unterminated_plan.after,
        "run \"true\"\nif \"a\" is \"a\"\n  run \"true\"\nrun \"false\""
    );
}

#[cfg(feature = "records")]
#[test]
fn parse_operations_json_validates_array_and_typed_variants() {
    let valid = serde_json::json!([
        { "op": "insert-block-before", "target": "reload", "text": "if \"a\" is \"a\"\n  run \"true\"\n" },
        { "op": "wrap-try", "target": "reload", "catch_binding": "err", "catch_body": "run \"printf\" with arguments [\"fallback\\n\"]" },
        { "op": "add-otherwise", "target": 2, "body": "run \"true\"" },
        { "op": "keep-status", "target": "reload", "name": "rc" },
        { "op": "remove-block", "target": 2 }
    ])
    .to_string();
    let parsed = repair::parse_operations_json(&valid).unwrap();
    assert_eq!(parsed.len(), 5);
    assert!(matches!(parsed[0], Operation::InsertBlockBefore { .. }));
    assert!(matches!(parsed[1], Operation::WrapTry { .. }));
    assert!(matches!(
        parsed[2],
        Operation::AddOtherwise {
            target: Target::Line(2),
            ..
        }
    ));
    assert!(matches!(parsed[3], Operation::KeepStatus { .. }));
    assert!(matches!(parsed[4], Operation::RemoveBlock { .. }));

    // Invalid JSON operation arrays are refused.
    for bad in [
        "[]",
        r#"[{"op":"add-retry","target":1,"count":0}]"#,
        r#"[{"op":"remove-block","target":0}]"#,
        r#"[{"op":"keep-status","target":1,"name":"true"}]"#,
        r#"[{"op":"insert-block-before","target":1,"text":"   "}]"#,
        r#"[{"op":"wrap-try","target":1,"catch_body":""}]"#,
        r#"[{"op":"unknown-op","target":1}]"#,
    ] {
        assert!(repair::parse_operations_json(bad).is_err(), "{bad}");
    }
}

#[cfg(feature = "records")]
#[test]
fn ops_file_repairs_theme_refresh_demo_atomically_and_emits_json_report_then_resumes() {
    let work = tempfile::tempdir().unwrap();
    let source = concat!(
        "run printf with message \"theme updated\"\n",
        "reload: run \"/bin/sh\" with arguments [\"-c\", \"exit 1\"]\n",
        "run printf with message \"done\"\n",
    )
    .to_owned();
    let (program, checkpoint) = run_failing_program(work.path(), &source);
    let ops_path = work.path().join("ops.json");
    let ops_json = serde_json::json!([
        {
            "op": "wrap-try",
            "target": "reload",
            "catch_binding": "failure",
            "catch_body": "run printf with message \"fallback reload\""
        },
        {
            "op": "insert-block-before",
            "target": "reload",
            "text": "if \"ok\" is \"ok\"\n  run printf with message \"guard\"\n"
        }
    ]);
    fs::write(&ops_path, serde_json::to_string_pretty(&ops_json).unwrap()).unwrap();

    // First verify --dry-run --json leaves program and checkpoint untouched.
    let dry = execute(
        work.path(),
        &[
            "repair",
            checkpoint.to_str().unwrap(),
            "--ops",
            ops_path.to_str().unwrap(),
            "--dry-run",
            "--json",
            "--manifest-dir",
            manifests().to_str().unwrap(),
        ],
    );
    assert_eq!(dry.status.code(), Some(0), "{}", text(&dry.stderr));
    let dry_report: serde_json::Value = serde_json::from_slice(&dry.stdout).unwrap();
    assert_eq!(dry_report["protocol"], "execute.repair/1");
    assert_eq!(dry_report["file"], program.display().to_string());
    assert_eq!(dry_report["changed"], true);
    assert_eq!(dry_report["dry_run"], true);
    assert!(dry_report.get("sequence").is_none());
    assert_eq!(dry_report["applied_ops"].as_array().unwrap().len(), 2);
    assert_eq!(
        dry_report["before_fingerprint"],
        repair::content_fingerprint(source.as_bytes())
    );
    assert_ne!(
        dry_report["before_fingerprint"],
        dry_report["after_fingerprint"]
    );
    assert!(dry_report["diff"].as_str().unwrap().contains("try"));
    assert_eq!(fs::read_to_string(&program).unwrap(), source);
    assert!(!checkpoint.join("repairs.jsonl").exists());

    // Now apply the batch atomically with --json.
    let applied = execute(
        work.path(),
        &[
            "repair",
            checkpoint.to_str().unwrap(),
            "--ops",
            ops_path.to_str().unwrap(),
            "--json",
            "--manifest-dir",
            manifests().to_str().unwrap(),
        ],
    );
    assert_eq!(applied.status.code(), Some(0), "{}", text(&applied.stderr));
    let report: serde_json::Value = serde_json::from_slice(&applied.stdout).unwrap();
    let after = fs::read_to_string(&program).unwrap();
    assert_eq!(report["protocol"], "execute.repair/1");
    assert_eq!(report["file"], program.display().to_string());
    assert_eq!(report["changed"], true);
    assert_eq!(report["dry_run"], false);
    assert_eq!(report["sequence"], 1);
    assert_eq!(
        report["before_fingerprint"],
        repair::content_fingerprint(source.as_bytes())
    );
    assert_eq!(
        report["after_fingerprint"],
        repair::content_fingerprint(after.as_bytes())
    );
    // `applied_ops` round-trips through `parse_operations_json`.
    let roundtrip = serde_json::to_string(&report["applied_ops"]).unwrap();
    assert_eq!(repair::parse_operations_json(&roundtrip).unwrap().len(), 2);

    // One batch entry in repairs.jsonl.
    let log = fs::read_to_string(checkpoint.join("repairs.jsonl")).unwrap();
    assert_eq!(log.lines().count(), 1, "{log}");
    let entry: serde_json::Value = serde_json::from_str(log.lines().next().unwrap()).unwrap();
    assert_eq!(entry["kind"], "batch");
    assert_eq!(entry["protocol"], "execute.repair/1");

    // Resume runs the repaired suffix to completion.
    let resumed = execute(
        work.path(),
        &[
            "resume",
            "demo.program",
            "--checkpoint",
            checkpoint.to_str().unwrap(),
            "--manifest-dir",
            manifests().to_str().unwrap(),
            "--retry-uncertain",
        ],
    );
    assert_eq!(resumed.status.code(), Some(0), "{}", text(&resumed.stderr));
    let output = text(&resumed.stdout);
    assert!(
        output.contains("guard\n")
            && output.contains("fallback reload\n")
            && output.contains("done\n"),
        "{output}"
    );
}

#[cfg(feature = "records")]
#[test]
fn ops_file_rolls_back_cleanly_on_mid_batch_error_and_rejects_conflicting_flags() {
    let work = tempfile::tempdir().unwrap();
    let source = concat!(
        "run printf with message \"one\\n\"\n",
        "reload: run \"/bin/sh\" with arguments [\"-c\", \"exit 1\"]\n",
        "run printf with message \"three\\n\"\n",
    )
    .to_owned();
    let (program, checkpoint) = run_failing_program(work.path(), &source);
    let ops_path = work.path().join("bad_ops.json");
    let ops_json = serde_json::json!([
        {
            "op": "wrap-try",
            "target": "reload",
            "catch_binding": "failure",
            "catch_body": "run printf with message \"fallback\\n\""
        },
        {
            "op": "remove-block",
            "target": "nonexistent_step"
        }
    ]);
    fs::write(&ops_path, serde_json::to_string(&ops_json).unwrap()).unwrap();

    let failed = execute(
        work.path(),
        &[
            "repair",
            checkpoint.to_str().unwrap(),
            "--ops",
            ops_path.to_str().unwrap(),
            "--json",
            "--manifest-dir",
            manifests().to_str().unwrap(),
        ],
    );
    assert_eq!(failed.status.code(), Some(1));
    assert!(
        text(&failed.stderr).contains("no step has the id or label"),
        "{}",
        text(&failed.stderr)
    );
    // Program and audit log are completely untouched.
    assert_eq!(fs::read_to_string(&program).unwrap(), source);
    assert!(!checkpoint.join("repairs.jsonl").exists());

    // `--ops` combined with `--op` is refused.
    let conflict = execute(
        work.path(),
        &[
            "repair",
            checkpoint.to_str().unwrap(),
            "--ops",
            ops_path.to_str().unwrap(),
            "--op",
            "remove 2",
            "--manifest-dir",
            manifests().to_str().unwrap(),
        ],
    );
    assert_eq!(conflict.status.code(), Some(1));
    assert!(
        text(&conflict.stderr).contains("cannot be combined"),
        "{}",
        text(&conflict.stderr)
    );

    // `--suggest` combined with `--json` is refused.
    let suggest_json = execute(
        work.path(),
        &[
            "repair",
            checkpoint.to_str().unwrap(),
            "--suggest",
            "--json",
            "--manifest-dir",
            manifests().to_str().unwrap(),
        ],
    );
    assert_eq!(suggest_json.status.code(), Some(1));
}
