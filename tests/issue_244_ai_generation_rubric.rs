//! Comprehensive verification suite for GitHub issue #244:
//! Rubric — raise AI generation efficiency to 8/10 ("Agents produce valid,
//! correct scripts on the first try most of the time, with a small grammar and
//! actionable repair hints, demonstrated by a benchmark").

use flow::diagnostics::{
    analyze_source, apply_machine_fixes, code_info, render_check_compact, Diagnostic,
    DiagnosticSeverity, CODES,
};
use flow::manifest::{ManifestCheck, Registry};
use flow::parser::{gbnf_grammar, parse, GRAMMAR_FORMS};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn manifests_dir() -> PathBuf {
    repo_root().join("manifests")
}

fn default_registry() -> Registry {
    Registry::load_default(&manifests_dir(), ManifestCheck::Full)
        .expect("bundled manifests should load")
}

fn error_diagnostics(diagnostics: &[Diagnostic]) -> Vec<&Diagnostic> {
    diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.severity == DiagnosticSeverity::Error)
        .collect()
}

fn assert_all_codes_published(diagnostics: &[Diagnostic]) {
    for diagnostic in diagnostics {
        assert!(
            code_info(&diagnostic.code).is_some(),
            "diagnostic code {:?} is not published in CODES: {:?}",
            diagnostic.code,
            diagnostic.message
        );
    }
}

fn assert_no_null_values(value: &Value, path: &str) {
    match value {
        Value::Null => panic!("unexpected null value at {path}"),
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                assert_no_null_values(item, &format!("{path}[{index}]"));
            }
        }
        Value::Object(map) => {
            for (key, entry) in map {
                assert_no_null_values(entry, &format!("{path}.{key}"));
            }
        }
        Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
}

fn classify_fixture_registry() -> Registry {
    let manifest = json!({
        "name": "fixture.classify",
        "binary": "fixture-classify",
        "parameters": {
            "question": { "type": "string", "required": true }
        },
        "arguments": [
            { "literal": "classify" },
            { "parameter": "question" }
        ],
        "contract": {
            "version": 1,
            "backend": "command",
            "lifecycle": { "kind": "oneshot" },
            "output": {
                "type": "record",
                "encoding": "json",
                "fields": {
                    "label": { "type": "text" },
                    "accepted": { "type": "boolean" }
                },
                "required": ["label", "accepted"]
            },
            "capabilities": ["network.loopback"],
            "effects": ["network.loopback"]
        }
    });
    Registry::from_sources(&[manifest.to_string()]).expect("fixture registry should load")
}

fn write_temp_program(dir: &Path, name: &str, source: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, source).expect("write temp program");
    path
}

fn run_execute(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_execute"))
        .args(args)
        .output()
        .expect("execute binary should run")
}

#[test]
fn valid_programs_pass_static_analysis_and_check_matches_run() {
    let registry = default_registry();
    let valid_sources = [
        (
            "concat_and_emit.program",
            "accept name as text with default \"world\"\nrun text.concat with parts [\"hi \", name] as greeting\nuse value greeting\n",
            "hi world",
        ),
        (
            "trim_and_emit.program",
            "run text.trim with text \"  ready  \" and mode \"both\" as trimmed\nuse value trimmed\n",
            "ready",
        ),
        (
            "trim_final_lf_and_emit.program",
            "run text.trim_final_lf with text \"line\\n\\n\" as value\nuse value value\n",
            "line\n",
        ),
    ];

    let temp = tempfile::tempdir().expect("create tempdir");
    let manifest_dir = manifests_dir();
    let manifest_arg = manifest_dir.to_str().expect("UTF-8 manifest dir");

    for (filename, source, expected_stdout) in valid_sources {
        let diagnostics = analyze_source(source, &registry);
        assert!(
            error_diagnostics(&diagnostics).is_empty(),
            "{filename}: expected 0 errors, got {diagnostics:#?}"
        );
        assert_all_codes_published(&diagnostics);

        let path = write_temp_program(temp.path(), filename, source);
        let path_arg = path.to_str().expect("UTF-8 program path");

        let check_full =
            run_execute(&["check", "--json", path_arg, "--manifest-dir", manifest_arg]);
        assert!(
            check_full.status.success(),
            "{filename}: check --json failed: {}",
            String::from_utf8_lossy(&check_full.stderr)
        );
        let full_text = String::from_utf8(check_full.stdout).expect("UTF-8 check output");
        let full_json: Value = serde_json::from_str(&full_text).expect("valid check JSON");
        assert_eq!(full_json["protocol"], "execute.check/1");
        assert_eq!(full_json["validation"], "static");
        assert_eq!(full_json["ok"], true);
        assert_eq!(full_json["diagnostics"].as_array().map(Vec::len), Some(0));

        let check_compact = run_execute(&[
            "check",
            "--json=compact",
            path_arg,
            "--manifest-dir",
            manifest_arg,
        ]);
        assert!(
            check_compact.status.success(),
            "{filename}: check --json=compact failed: {}",
            String::from_utf8_lossy(&check_compact.stderr)
        );
        let compact_text = String::from_utf8(check_compact.stdout).expect("UTF-8 compact output");
        let compact_line = compact_text.trim_end_matches(['\r', '\n']);
        assert!(
            !compact_line.contains('\n'),
            "{filename}: compact output must be one line, got {compact_line:?}"
        );
        assert!(
            compact_line.len() < full_text.len(),
            "{filename}: compact ({}) must be smaller than pretty ({})",
            compact_line.len(),
            full_text.len()
        );
        let compact_json: Value = serde_json::from_str(compact_line).expect("valid compact JSON");
        assert_eq!(compact_json["ok"], true);
        assert!(compact_json.get("path_bytes").is_none());
        assert_no_null_values(&compact_json, filename);

        let run_output = run_execute(&["run", path_arg, "--manifest-dir", manifest_arg]);
        assert!(
            run_output.status.success(),
            "{filename}: run failed despite check ok:true: {}",
            String::from_utf8_lossy(&run_output.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&run_output.stdout),
            expected_stdout,
            "{filename}: unexpected runtime output"
        );
    }
}

#[test]
fn foreign_constructs_and_typos_emit_published_codes_and_actionable_fixes() {
    let registry = default_registry();
    let cases = [
        (
            "elif",
            "if true is true\n  run \"true\"\nelif false is true\n  run \"false\"\n",
            "parse.foreign.elif",
            "otherwise if",
        ),
        (
            "else",
            "if true is true\n  run \"true\"\nelse\n  run \"false\"\n",
            "parse.foreign.else",
            "otherwise",
        ),
        (
            "for_in",
            "for item in [\"a\", \"b\"]\n  run \"true\"\n",
            "parse.foreign.for_in",
            "for each item in",
        ),
        (
            "set_equals",
            "set x = 1\n",
            "parse.foreign.assignment",
            "use value 1 as x",
        ),
        (
            "redirect_stdout",
            "run \"ls\" with arguments [\"-l\"] > \"out.txt\"\n",
            "parse.foreign.redirect_stdout",
            "then save to \"out.txt\"",
        ),
        (
            "pipe",
            "run \"ls\" | \"wc\"\n",
            "parse.foreign.pipe",
            "pipe to \"wc\"",
        ),
        (
            "type_alias_string",
            "accept name as string\n",
            "parse.foreign.type_alias",
            "accept name as text",
        ),
        (
            "type_alias_int",
            "accept count as int\n",
            "parse.foreign.type_alias",
            "accept count as integer",
        ),
        (
            "misspelled_applet",
            "run text.trim_finall_lf with text \"x\"\n",
            "applet.unknown",
            "text.trim_final_lf",
        ),
        (
            "misspelled_parameter",
            "run text.trim_final_lf with txet \"hello\"\n",
            "applet.parameter.unknown",
            "with text \"hello\"",
        ),
    ];

    let temp = tempfile::tempdir().expect("create tempdir");
    let manifest_dir = manifests_dir();
    let manifest_arg = manifest_dir.to_str().expect("UTF-8 manifest dir");

    for (label, source, expected_code, expected_in_repaired) in cases {
        let diagnostics = analyze_source(source, &registry);
        assert_all_codes_published(&diagnostics);
        let errors = error_diagnostics(&diagnostics);
        assert!(
            !errors.is_empty(),
            "{label}: expected error diagnostic for {source:?}"
        );
        let target = errors
            .iter()
            .find(|diagnostic| diagnostic.code == expected_code)
            .unwrap_or_else(|| {
                panic!("{label}: expected code {expected_code:?}, got {diagnostics:#?}")
            });
        assert!(
            !target.fixes.is_empty(),
            "{label}: expected actionable fix for {expected_code:?}, got {target:#?}"
        );

        let applied = apply_machine_fixes(source, &diagnostics);
        assert!(
            !applied.applied.is_empty(),
            "{label}: apply_machine_fixes did not apply any fix: {applied:?}"
        );
        assert!(
            applied.text.contains(expected_in_repaired),
            "{label}: repaired source {:?} did not contain {expected_in_repaired:?}",
            applied.text
        );
        let after = analyze_source(&applied.text, &registry);
        assert!(
            error_diagnostics(&after).is_empty(),
            "{label}: repaired source still has errors: {:?}\n{after:#?}",
            applied.text
        );

        let path = write_temp_program(temp.path(), &format!("{label}.program"), source);
        let path_arg = path.to_str().expect("UTF-8 path");

        let check_out = run_execute(&[
            "check",
            "--json=compact",
            path_arg,
            "--manifest-dir",
            manifest_arg,
        ]);
        assert!(
            !check_out.status.success(),
            "{label}: check must fail for invalid program"
        );
        let line = String::from_utf8(check_out.stdout).expect("UTF-8 compact output");
        let parsed: Value = serde_json::from_str(line.trim()).expect("valid compact JSON");
        assert_eq!(
            parsed["ok"], false,
            "{label}: invalid program must report ok:false"
        );
        assert_no_null_values(&parsed, label);
        assert!(
            parsed["diagnostics"]
                .as_array()
                .is_some_and(|items| items.iter().any(|item| {
                    item["code"] == expected_code
                        && item["fixes"]
                            .as_array()
                            .is_some_and(|fixes| !fixes.is_empty())
                })),
            "{label}: CLI compact report missing {expected_code:?} with fixes: {parsed}"
        );

        let run_out = run_execute(&["run", path_arg, "--manifest-dir", manifest_arg]);
        assert!(
            !run_out.status.success(),
            "{label}: run must fail consistently with check ok:false"
        );
    }
}

#[test]
fn misspelled_json_pointer_field_emits_fixable_diagnostic() {
    let registry = classify_fixture_registry();
    let source = concat!(
        "run fixture.classify with question \"Which team?\" as raw\n",
        "then parse json as verdict\n",
        "take text at \"/lable\" from verdict as label\n",
    );
    let diagnostics = analyze_source(source, &registry);
    assert_all_codes_published(&diagnostics);

    let unknown = diagnostics
        .iter()
        .find(|diagnostic| diagnostic.code == "check.pointer.unknown")
        .unwrap_or_else(|| panic!("expected check.pointer.unknown, got {diagnostics:#?}"));
    assert_eq!(unknown.severity, DiagnosticSeverity::Error);
    assert_eq!(unknown.span.line, 3);
    assert_eq!(unknown.fixes.len(), 1, "{unknown:#?}");
    assert_eq!(unknown.fixes[0].edits[0].replacement, "\"/label\"");

    let applied = apply_machine_fixes(source, &diagnostics);
    assert!(applied
        .text
        .contains("take text at \"/label\" from verdict as label"));
    let after = analyze_source(&applied.text, &registry);
    assert!(
        error_diagnostics(&after).is_empty(),
        "repaired pointer source still has errors: {after:#?}"
    );
}

#[test]
fn render_check_compact_omits_null_bloat_redundant_bytes_and_matching_spans() {
    let path = "workflow.program";
    let path_bytes: Vec<u8> = path.bytes().collect();
    let shared_span = json!({
        "start_byte": 0,
        "end_byte": 9,
        "line": 1,
        "column": 1,
        "end_line": 1,
        "end_column": 10,
        "precision": "token",
        "path": null,
        "path_bytes": null
    });
    let full = json!({
        "protocol": "execute.check/1",
        "validation": "static",
        "ok": false,
        "path": path,
        "path_bytes": path_bytes,
        "extra_null": null,
        "extra_false": false,
        "extra_empty_array": [],
        "extra_empty_object": {},
        "diagnostics": [
            {
                "severity": "error",
                "code": "parse.foreign.assignment",
                "message": "`set x = 1` is not Execute syntax; use `use value 1 as x`",
                "span": shared_span,
                "related": [],
                "causes": null,
                "fixes": [
                    {
                        "message": "replace `set` assignment with `use value 1 as x`",
                        "edits": [
                            {
                                "span": shared_span,
                                "replacement": "use value 1 as x"
                            }
                        ]
                    }
                ]
            }
        ]
    });

    let pretty = serde_json::to_string_pretty(&full).expect("pretty JSON");
    let unformatted = serde_json::to_string(&full).expect("compact raw JSON");
    let compact = render_check_compact(&full);

    assert!(
        !compact.contains('\n'),
        "compact output must be a single line"
    );
    assert!(
        compact.len() < unformatted.len(),
        "compact ({}) should be shorter than raw JSON ({})",
        compact.len(),
        unformatted.len()
    );
    assert!(
        compact.len() < pretty.len() / 2,
        "compact ({}) should be less than half of pretty JSON ({})",
        compact.len(),
        pretty.len()
    );

    let parsed: Value = serde_json::from_str(&compact).expect("valid compact JSON");
    assert_no_null_values(&parsed, "compact_report");
    assert_eq!(parsed["protocol"], "execute.check/1");
    assert_eq!(parsed["validation"], "static");
    assert_eq!(parsed["ok"], false);
    assert_eq!(parsed["path"], path);
    assert!(parsed.get("path_bytes").is_none());
    assert!(parsed.get("extra_null").is_none());
    assert!(parsed.get("extra_false").is_none());
    assert!(parsed.get("extra_empty_array").is_none());
    assert!(parsed.get("extra_empty_object").is_none());

    let diag = &parsed["diagnostics"][0];
    assert!(diag.get("related").is_none());
    assert!(diag.get("causes").is_none());
    assert!(diag["span"].get("path").is_none());
    assert!(diag["span"].get("path_bytes").is_none());
    assert!(
        diag["fixes"][0]["edits"][0].get("span").is_none(),
        "edit span matching diagnostic span should be omitted"
    );

    // Non-UTF-8 path_bytes must be preserved so callers do not lose the raw path.
    let non_utf8 = json!({
        "protocol": "execute.check/1",
        "validation": "static",
        "ok": true,
        "path": "lossy.program",
        "path_bytes": [0xff, 0xfe],
        "diagnostics": []
    });
    let non_utf8_parsed: Value = serde_json::from_str(&render_check_compact(&non_utf8))
        .expect("valid non-UTF-8 compact JSON");
    assert_eq!(non_utf8_parsed["path_bytes"], json!([255, 254]));
}

#[test]
fn grammar_is_thin_self_consistent_and_examples_parse() {
    let registry = default_registry();
    assert!(!GRAMMAR_FORMS.is_empty(), "GRAMMAR_FORMS must not be empty");
    assert!(
        GRAMMAR_FORMS.len() <= 16,
        "grammar should stay thin for LLM generation, got {} forms",
        GRAMMAR_FORMS.len()
    );

    let gbnf = gbnf_grammar();
    assert!(
        gbnf.len() < 4096,
        "GBNF grammar should remain concise, got {} bytes",
        gbnf.len()
    );
    assert!(gbnf.contains("root ::="), "GBNF missing root rule:\n{gbnf}");
    assert!(
        gbnf.starts_with("statement ::="),
        "GBNF should lead with statement alternation:\n{gbnf}"
    );

    let mut rules = BTreeSet::new();
    for form in GRAMMAR_FORMS {
        assert!(
            rules.insert(form.rule),
            "duplicate GRAMMAR_FORMS rule {:?}",
            form.rule
        );
        assert!(
            gbnf.contains(&format!("{} ::= {}", form.rule, form.body)),
            "GBNF missing production for {:?}",
            form.rule
        );
        parse(form.example).unwrap_or_else(|error| {
            panic!(
                "GRAMMAR_FORMS example for {:?} failed to parse: {error:#}",
                form.rule
            )
        });
        let diagnostics = analyze_source(form.example, &registry);
        assert!(
            error_diagnostics(&diagnostics).is_empty(),
            "GRAMMAR_FORMS example for {:?} failed static analysis: {diagnostics:#?}",
            form.rule
        );
    }

    let doc_text = fs::read_to_string(repo_root().join("docs/grammar.md"))
        .expect("docs/grammar.md should exist");
    for form in GRAMMAR_FORMS {
        assert!(
            doc_text.contains(form.example),
            "docs/grammar.md missing verbatim example for {:?}",
            form.rule
        );
    }
}

#[test]
fn foreign_constructs_catalog_matches_codes_and_fixes_end_to_end() {
    let catalog_path = repo_root().join("tools/foreign_constructs.json");
    let raw =
        fs::read_to_string(&catalog_path).expect("tools/foreign_constructs.json should exist");
    let catalog: Value = serde_json::from_str(&raw).expect("valid foreign_constructs.json");
    assert_eq!(catalog["schema"], "execute.foreign_constructs.v1");

    let constructs = catalog["constructs"]
        .as_array()
        .expect("constructs must be an array");
    assert!(
        constructs.len() >= 20,
        "expected comprehensive foreign-construct catalog, found {}",
        constructs.len()
    );

    let registry = default_registry();
    let mut ids = BTreeSet::new();
    for entry in constructs {
        let id = entry["id"].as_str().expect("id string");
        let code = entry["code"].as_str().expect("code string");
        let message_contains = entry["message_contains"]
            .as_str()
            .expect("message_contains string");
        let example = entry["example"].as_str().expect("example string");
        let fixable = entry["fixable"].as_bool().expect("fixable bool");
        let checks_after_fix = entry["checks_after_fix"]
            .as_bool()
            .expect("checks_after_fix bool");

        assert!(ids.insert(id), "duplicate construct id {id:?}");
        assert!(
            code_info(code).is_some(),
            "catalog construct {id:?} references unpublished code {code:?}"
        );

        let diagnostics = analyze_source(example, &registry);
        let matched = diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code == code)
            .unwrap_or_else(|| {
                panic!("construct {id:?} did not emit {code:?} for {example:?}: {diagnostics:#?}")
            });
        assert!(
            matched.message.contains(message_contains),
            "construct {id:?} message {:?} did not contain {message_contains:?}",
            matched.message
        );

        if fixable {
            let expected_fix = entry["expected_fix"]
                .as_str()
                .expect("fixable construct must supply expected_fix");
            assert!(
                !matched.fixes.is_empty(),
                "fixable construct {id:?} produced no fixes: {matched:#?}"
            );
            let applied = apply_machine_fixes(example, &diagnostics);
            assert_eq!(
                applied.text, expected_fix,
                "construct {id:?} fix text mismatch"
            );
            if checks_after_fix {
                let after = analyze_source(&applied.text, &registry);
                assert!(
                    error_diagnostics(&after).is_empty(),
                    "construct {id:?} failed after fix: {:?}\n{after:#?}",
                    applied.text
                );
            }
        } else {
            assert!(
                matched.fixes.is_empty(),
                "non-fixable construct {id:?} unexpectedly emitted fixes: {matched:#?}"
            );
        }
    }
}

#[test]
fn repair_benchmark_and_ai_gauntlet_baselines_infrastructure_are_present() {
    let repair_bench = fs::read_to_string(repo_root().join("tools/repair_bench.py"))
        .expect("tools/repair_bench.py should exist");
    for marker in [
        "PROTOCOL = \"execute.repair-bench/1\"",
        "SCHEMA = \"execute.repair_bench.v1\"",
        "FOREIGN_CONSTRUCTS_SCHEMA = \"execute.foreign_constructs.v1\"",
        "TAXONOMY_VERSION = 2",
        "def load_foreign_constructs",
        "\"detection_rate\"",
        "\"localisation_rate\"",
        "\"specificity_rate\"",
        "\"fix_proposed_rate\"",
        "\"repair_rate\"",
        "\"diagnostics_per_mutation\"",
        "\"foreign_elif\"",
        "\"foreign_else\"",
        "\"foreign_for_in\"",
        "\"foreign_assignment_set\"",
        "\"foreign_assignment_let\"",
        "\"foreign_redirect_stdout_save\"",
        "\"foreign_pipe\"",
        "\"foreign_type_alias_string\"",
        "\"foreign_type_alias_int\"",
        "\"typo_applet\"",
        "\"typo_parameter\"",
    ] {
        assert!(
            repair_bench.contains(marker),
            "tools/repair_bench.py missing expected marker {marker}"
        );
    }

    let gauntlet_readme = fs::read_to_string(repo_root().join("examples/ai-gauntlet/README.md"))
        .expect("examples/ai-gauntlet/README.md should exist");
    assert!(gauntlet_readme.contains("## Measured Bash baselines (001–012)"));
    assert!(gauntlet_readme.contains("## Agent-written arm protocol"));
    assert!(gauntlet_readme.contains("tools/test_ai_gauntlet_baseline.py"));
    assert!(gauntlet_readme.contains(
        "| **Total (12 workflows)** | Bash baseline | 120 | 75 | 39 | 6 | 62.5% | 32.5% | 5.0% |"
    ));

    let expected_workflows = [
        "001-log-errors",
        "002-receipt-json",
        "003-wifi-pick",
        "004-audio-pick",
        "005-config-risk",
        "006-commit-message",
        "007-stderr-explain",
        "008-bug-duplicates",
        "009-todo-urgency",
        "010-download-tag",
        "011-manual-search",
        "012-command-danger",
    ];
    for workflow in expected_workflows {
        let row_prefix = format!("| `{workflow}` | Bash baseline |");
        assert!(
            gauntlet_readme.contains(&row_prefix),
            "examples/ai-gauntlet/README.md missing measured Bash baseline row for {workflow}"
        );
    }

    // Sanity check that the diagnostic registry itself contains every code family
    // needed by AI generation repair workflows.
    let published: BTreeSet<&str> = CODES.iter().map(|info| info.code).collect();
    for required in [
        "parse.foreign.elif",
        "parse.foreign.else",
        "parse.foreign.for_in",
        "parse.foreign.assignment",
        "parse.foreign.redirect_stdout",
        "parse.foreign.pipe",
        "parse.foreign.type_alias",
        "applet.unknown",
        "applet.parameter.unknown",
        "check.pointer.unknown",
    ] {
        assert!(published.contains(required), "CODES missing {required:?}");
    }
}
