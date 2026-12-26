//! Issue #492: safe reusable `.program` discovery with descriptions, reusable
//! definitions, declared inputs/outputs, module headers, static effects,
//! filtering, deterministic JSON (`execute.discover/1`), and table output.

#[cfg(all(not(target_arch = "wasm32"), feature = "tooling"))]
mod discovery_tests {
    use flow::{
        discovery::{
            discover_programs, render_program_discovery_json, render_program_discovery_table,
            run_discover_programs_cli, ProgramDiscoveryFilter, ProgramDiscoveryOptions,
            PROGRAM_DISCOVERY_PROTOCOL,
        },
        manifest::Registry,
        program_files::{ProgramKind, ProgramWalkLimits},
    };
    use std::fs;
    use std::path::Path;

    const THEME_PROGRAM: &str = r#"# execute-description: Switch the active desktop theme
# omarchy:summary=Apply desktop theme
# omarchy:group=themes
# execute-modules: ./catalog
# execute-policy: allow writes
accept theme as text described as "Theme name"
accept dry_run as boolean with default false described as "Preview changes"
produce json described as "Applied theme report"
run test.write_file with path theme
"#;

    const LIBRARY_PROGRAM: &str = r#"# execute-description: Reusable JSON helpers
define a program named echo_record
  # execute-description: Echo a JSON payload unchanged
  accept payload as json described as "Record to echo"
  use value payload
"#;

    const STREAM_PROGRAM: &str = r#"# execute-description: Stream log lines
accept service_path as text with default "service.jsonl"
stream from test.read_stream with path service_path
show each line
"#;

    const TRIGGER_PROGRAM: &str = r#"# execute-description: Periodic heartbeat
every 5 seconds
  run test.read_stream with path "heartbeat.txt"
"#;

    const BROKEN_PROGRAM: &str = "accept theme as no-such-type\n";

    fn fixture_registry() -> Registry {
        let writer = serde_json::json!({
            "name": "test.write_file",
            "binary": "cat",
            "parameters": {
                "path": { "type": "string", "required": true }
            },
            "arguments": [],
            "contract": {
                "version": 1,
                "backend": "command",
                "lifecycle": { "kind": "oneshot" },
                "effects": ["file.write"],
                "capabilities": ["process.exec", "file.write"],
                "output": { "type": "json", "encoding": "json" }
            }
        });
        let reader = serde_json::json!({
            "name": "test.read_stream",
            "binary": "cat",
            "accepts_stdin": true,
            "parameters": {
                "path": { "type": "string", "required": true }
            },
            "arguments": [],
            "contract": {
                "version": 1,
                "backend": "command",
                "lifecycle": { "kind": "oneshot" },
                "effects": ["file.read"],
                "capabilities": ["process.exec", "file.read"],
                "output": { "type": "text", "encoding": "raw" }
            }
        });
        Registry::from_sources(&[writer.to_string(), reader.to_string()]).unwrap()
    }

    fn write_file(path: &Path, content: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    #[test]
    fn discovers_metadata_inputs_outputs_definitions_effects_and_skips_ignored_dirs() {
        let dir = tempfile::tempdir().unwrap();
        write_file(&dir.path().join("theme.program"), THEME_PROGRAM);
        write_file(&dir.path().join("lib/records.program"), LIBRARY_PROGRAM);
        write_file(&dir.path().join("logs/stream.program"), STREAM_PROGRAM);
        write_file(&dir.path().join("jobs/heartbeat.program"), TRIGGER_PROGRAM);
        write_file(&dir.path().join("notes.txt"), "not a program");
        // Ignored directories must not be entered.
        write_file(&dir.path().join(".hidden/secret.program"), THEME_PROGRAM);
        write_file(&dir.path().join("target/generated.program"), THEME_PROGRAM);
        write_file(
            &dir.path().join("node_modules/pkg/index.program"),
            THEME_PROGRAM,
        );

        let registry = fixture_registry();
        let report = discover_programs(
            &ProgramDiscoveryOptions {
                roots: vec![dir.path().to_path_buf()],
                recursive: true,
                ..ProgramDiscoveryOptions::default()
            },
            Some(&registry),
        )
        .unwrap();

        assert_eq!(report.protocol, PROGRAM_DISCOVERY_PROTOCOL);
        assert!(report.errors.is_empty(), "{:#?}", report.errors);
        assert_eq!(report.total_scanned, 4);
        assert_eq!(report.matched, 4);
        assert!(!report.truncated);

        let paths: Vec<&str> = report.programs.iter().map(|p| p.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "jobs/heartbeat.program",
                "lib/records.program",
                "logs/stream.program",
                "theme.program",
            ]
        );

        let theme = report
            .programs
            .iter()
            .find(|p| p.path == "theme.program")
            .unwrap();
        assert_eq!(theme.kind, ProgramKind::Finite);
        assert_eq!(
            theme.description.as_deref(),
            Some("Switch the active desktop theme")
        );
        assert_eq!(
            theme.omarchy_summary.as_deref(),
            Some("Apply desktop theme")
        );
        assert_eq!(theme.omarchy_group.as_deref(), Some("themes"));
        assert_eq!(theme.modules_dir.as_deref(), Some("./catalog"));
        assert_eq!(theme.policy_categories, vec!["writes"]);
        assert!(theme.root.is_none());
        assert_eq!(theme.inputs.len(), 2);
        assert_eq!(theme.inputs[0].name, "theme");
        assert_eq!(theme.inputs[0].kind, "text");
        assert!(theme.inputs[0].required);
        assert_eq!(theme.inputs[0].description.as_deref(), Some("Theme name"));
        assert_eq!(theme.inputs[1].name, "dry_run");
        assert_eq!(theme.inputs[1].kind, "boolean");
        assert!(!theme.inputs[1].required);
        assert_eq!(theme.inputs[1].default, Some(serde_json::json!(false)));
        let output = theme.output.as_ref().unwrap();
        assert_eq!(output.kind, "json");
        assert_eq!(output.description.as_deref(), Some("Applied theme report"));
        let effects = theme.effects.as_ref().unwrap();
        assert!(effects.writes);
        assert!(effects.effects.contains(&"file.write".to_owned()));
        assert!(effects.capabilities.contains(&"file.write".to_owned()));

        let library = report
            .programs
            .iter()
            .find(|p| p.path == "lib/records.program")
            .unwrap();
        assert_eq!(library.kind, ProgramKind::ModuleLibrary);
        assert_eq!(library.definitions.len(), 1);
        assert_eq!(library.definitions[0].name, "echo_record");
        assert_eq!(
            library.definitions[0].description.as_deref(),
            Some("Echo a JSON payload unchanged")
        );
        assert_eq!(library.definitions[0].inputs.len(), 1);
        assert_eq!(library.definitions[0].inputs[0].name, "payload");
        assert_eq!(library.definitions[0].inputs[0].kind, "json");

        let stream = report
            .programs
            .iter()
            .find(|p| p.path == "logs/stream.program")
            .unwrap();
        assert_eq!(stream.kind, ProgramKind::Stream);
        assert_eq!(stream.inputs.len(), 1);
        assert_eq!(stream.inputs[0].name, "service_path");
        let stream_effects = stream.effects.as_ref().unwrap();
        assert!(stream_effects.effects.contains(&"file.read".to_owned()));

        let trigger = report
            .programs
            .iter()
            .find(|p| p.path == "jobs/heartbeat.program")
            .unwrap();
        assert_eq!(trigger.kind, ProgramKind::Trigger);
    }

    #[test]
    fn isolates_broken_invalid_utf8_and_oversized_files() {
        let dir = tempfile::tempdir().unwrap();
        write_file(&dir.path().join("good.program"), THEME_PROGRAM);
        write_file(&dir.path().join("broken.program"), BROKEN_PROGRAM);
        fs::write(dir.path().join("invalid_utf8.program"), [0xff, 0xfe, 0xfd]).unwrap();
        write_file(&dir.path().join("huge.program"), &"a".repeat(512));

        let report = discover_programs(
            &ProgramDiscoveryOptions {
                roots: vec![dir.path().to_path_buf()],
                recursive: true,
                limits: ProgramWalkLimits {
                    max_file_bytes: 400,
                    ..ProgramWalkLimits::default()
                },
                ..ProgramDiscoveryOptions::default()
            },
            None,
        )
        .unwrap();

        assert_eq!(report.matched, 1);
        assert_eq!(report.programs[0].path, "good.program");
        assert!(report.programs[0].effects.is_none());

        let error_paths: Vec<&str> = report.errors.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(
            error_paths,
            ["broken.program", "huge.program", "invalid_utf8.program"]
        );
    }

    #[test]
    fn filters_by_query_kind_tag_and_effect() {
        let dir = tempfile::tempdir().unwrap();
        write_file(&dir.path().join("theme.program"), THEME_PROGRAM);
        write_file(&dir.path().join("records.program"), LIBRARY_PROGRAM);
        write_file(&dir.path().join("stream.program"), STREAM_PROGRAM);

        let registry = fixture_registry();
        let run = |filter: ProgramDiscoveryFilter| {
            discover_programs(
                &ProgramDiscoveryOptions {
                    roots: vec![dir.path().to_path_buf()],
                    filter,
                    ..ProgramDiscoveryOptions::default()
                },
                Some(&registry),
            )
            .unwrap()
            .programs
            .into_iter()
            .map(|p| p.path)
            .collect::<Vec<_>>()
        };

        assert_eq!(
            run(ProgramDiscoveryFilter {
                query: Some("dry_run".to_owned()),
                ..ProgramDiscoveryFilter::default()
            }),
            vec!["theme.program"]
        );
        assert_eq!(
            run(ProgramDiscoveryFilter {
                query: Some("echo_record".to_owned()),
                ..ProgramDiscoveryFilter::default()
            }),
            vec!["records.program"]
        );
        assert_eq!(
            run(ProgramDiscoveryFilter {
                kind: Some(ProgramKind::ModuleLibrary),
                ..ProgramDiscoveryFilter::default()
            }),
            vec!["records.program"]
        );
        assert_eq!(
            run(ProgramDiscoveryFilter {
                tag: Some("themes".to_owned()),
                ..ProgramDiscoveryFilter::default()
            }),
            vec!["theme.program"]
        );
        assert_eq!(
            run(ProgramDiscoveryFilter {
                tag: Some("writes".to_owned()),
                ..ProgramDiscoveryFilter::default()
            }),
            vec!["theme.program"]
        );
        assert_eq!(
            run(ProgramDiscoveryFilter {
                effect: Some("file.read".to_owned()),
                ..ProgramDiscoveryFilter::default()
            }),
            vec!["stream.program"]
        );
    }

    #[test]
    fn enforces_walk_limits_and_reports_truncation() {
        let dir = tempfile::tempdir().unwrap();
        write_file(&dir.path().join("a.program"), THEME_PROGRAM);
        write_file(&dir.path().join("b.program"), THEME_PROGRAM);
        write_file(&dir.path().join("nested/deeper/c.program"), THEME_PROGRAM);

        let limited_depth = discover_programs(
            &ProgramDiscoveryOptions {
                roots: vec![dir.path().to_path_buf()],
                limits: ProgramWalkLimits {
                    max_depth: 1,
                    ..ProgramWalkLimits::default()
                },
                ..ProgramDiscoveryOptions::default()
            },
            None,
        )
        .unwrap();
        assert_eq!(limited_depth.matched, 2);
        assert!(!limited_depth.truncated);

        let limited_files = discover_programs(
            &ProgramDiscoveryOptions {
                roots: vec![dir.path().to_path_buf()],
                limits: ProgramWalkLimits {
                    max_files: 1,
                    ..ProgramWalkLimits::default()
                },
                ..ProgramDiscoveryOptions::default()
            },
            None,
        )
        .unwrap();
        assert_eq!(limited_files.matched, 1);
        assert!(limited_files.truncated);
    }

    #[test]
    fn json_and_table_outputs_are_deterministic_and_cli_helper_parses_flags() {
        let dir = tempfile::tempdir().unwrap();
        write_file(&dir.path().join("b_theme.program"), THEME_PROGRAM);
        write_file(&dir.path().join("a_records.program"), LIBRARY_PROGRAM);

        let registry = fixture_registry();
        let options = ProgramDiscoveryOptions {
            roots: vec![dir.path().to_path_buf()],
            ..ProgramDiscoveryOptions::default()
        };
        let first = discover_programs(&options, Some(&registry)).unwrap();
        let second = discover_programs(&options, Some(&registry)).unwrap();

        let json_first = render_program_discovery_json(&first, true).unwrap();
        let json_second = render_program_discovery_json(&second, true).unwrap();
        assert_eq!(json_first, json_second);
        let parsed: serde_json::Value = serde_json::from_str(&json_first).unwrap();
        assert_eq!(parsed["protocol"], PROGRAM_DISCOVERY_PROTOCOL);
        assert_eq!(parsed["matched"], 2);

        let table = render_program_discovery_table(&first);
        assert!(table.contains("PATH"));
        assert!(table.contains("a_records.program"));
        assert!(table.contains("b_theme.program"));
        assert!(table.contains("def echo_record"));
        assert!(table.contains("2 program(s) matched (2 scanned)"));

        let cli_args = vec![
            "--dir".to_owned(),
            dir.path().to_string_lossy().into_owned(),
            "--kind".to_owned(),
            "finite".to_owned(),
            "--query".to_owned(),
            "desktop theme".to_owned(),
            "--effect".to_owned(),
            "file.write".to_owned(),
            "--json=compact".to_owned(),
        ];
        let cli_output = run_discover_programs_cli(&cli_args, Some(&registry)).unwrap();
        assert_eq!(cli_output.lines().count(), 1);
        let cli_json: serde_json::Value = serde_json::from_str(&cli_output).unwrap();
        assert_eq!(cli_json["protocol"], PROGRAM_DISCOVERY_PROTOCOL);
        assert_eq!(cli_json["matched"], 1);
        assert_eq!(cli_json["programs"][0]["path"], "b_theme.program");

        let bad_kind = vec!["--kind".to_owned(), "not-a-kind".to_owned()];
        assert!(run_discover_programs_cli(&bad_kind, None).is_err());
    }

    #[test]
    fn multiple_roots_populate_root_field() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        write_file(&first.path().join("shared.program"), THEME_PROGRAM);
        write_file(&second.path().join("shared.program"), LIBRARY_PROGRAM);

        let report = discover_programs(
            &ProgramDiscoveryOptions {
                roots: vec![first.path().to_path_buf(), second.path().to_path_buf()],
                ..ProgramDiscoveryOptions::default()
            },
            None,
        )
        .unwrap();
        assert_eq!(report.matched, 2);
        assert!(report.programs.iter().all(|program| program.root.is_some()));
    }

    #[cfg(unix)]
    #[test]
    fn refuses_escaping_and_dangling_symlinks_and_breaks_cycles() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        write_file(&root.path().join("safe.program"), THEME_PROGRAM);
        write_file(&outside.path().join("secret.program"), THEME_PROGRAM);

        std::os::unix::fs::symlink(
            outside.path().join("secret.program"),
            root.path().join("escape.program"),
        )
        .unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("escape-dir")).unwrap();
        std::os::unix::fs::symlink(
            root.path().join("missing.program"),
            root.path().join("dangling.program"),
        )
        .unwrap();
        // In-root alias and cycle must terminate cleanly without duplicating safe.program.
        std::os::unix::fs::symlink(
            root.path().join("safe.program"),
            root.path().join("alias.program"),
        )
        .unwrap();
        fs::create_dir_all(root.path().join("nested")).unwrap();
        std::os::unix::fs::symlink(root.path(), root.path().join("nested/loop")).unwrap();

        let report = discover_programs(
            &ProgramDiscoveryOptions {
                roots: vec![root.path().to_path_buf()],
                recursive: true,
                ..ProgramDiscoveryOptions::default()
            },
            None,
        )
        .unwrap();

        assert_eq!(report.matched, 1);
        assert_eq!(report.programs[0].path, "safe.program");
        assert!(report
            .errors
            .iter()
            .any(|e| e.path == "escape.program" && e.error.contains("escaping")));
        assert!(report
            .errors
            .iter()
            .any(|e| e.path == "escape-dir" && e.error.contains("escaping")));
        assert!(report
            .errors
            .iter()
            .any(|e| e.path == "dangling.program" && e.error.contains("dangling")));
    }

    #[cfg(feature = "screens")]
    #[test]
    fn classifies_screen_programs() {
        let dir = tempfile::tempdir().unwrap();
        let screen = r#"open a screen titled "Sample"
place app on the left
define a program named app
  show a heading named title with text "Hello"
"#;
        write_file(&dir.path().join("sample.program"), screen);

        let report = discover_programs(
            &ProgramDiscoveryOptions {
                roots: vec![dir.path().to_path_buf()],
                ..ProgramDiscoveryOptions::default()
            },
            None,
        )
        .unwrap();
        assert_eq!(report.matched, 1);
        assert_eq!(report.programs[0].kind, ProgramKind::Screen);
    }

    #[cfg(feature = "graph")]
    #[test]
    fn classifies_graph_programs_and_extracts_inputs_and_effects() {
        let dir = tempfile::tempdir().unwrap();
        let graph = r#"# execute-description: Sample graph workflow
accept target as text described as "Target path"
graph sample_graph
  run test.write_file with path target as out
end graph
"#;
        write_file(&dir.path().join("sample.graph.program"), graph);
        let registry = fixture_registry();
        let report = discover_programs(
            &ProgramDiscoveryOptions {
                roots: vec![dir.path().to_path_buf()],
                ..ProgramDiscoveryOptions::default()
            },
            Some(&registry),
        )
        .unwrap();
        assert_eq!(report.matched, 1);
        assert_eq!(report.programs[0].kind, ProgramKind::Graph);
        assert_eq!(
            report.programs[0].description.as_deref(),
            Some("Sample graph workflow")
        );
        assert_eq!(report.programs[0].inputs.len(), 1);
        assert_eq!(report.programs[0].inputs[0].name, "target");
        let effects = report.programs[0].effects.as_ref().unwrap();
        assert!(effects.writes);
        assert!(effects.effects.contains(&"file.write".to_owned()));
    }
}
