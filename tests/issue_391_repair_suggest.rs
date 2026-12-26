//! Integration tests for issue #391: `execute repair --suggest` closed strategy
//! set, redaction, uncertain-effect safety, read-only guarantee, offline advisory
//! fixture validation, and JSON/text rendering.

#[cfg(all(feature = "records", not(target_arch = "wasm32")))]
mod tests {
    use flow::repair::{
        self, AdvisorySuggestion, PriorResolutionEvidence, RedactedEvidence, RepairStrategy,
        SuggestSource, REPAIR_STRATEGIES, SUGGEST_MIN_CONFIDENCE, SUGGEST_PROTOCOL,
        SUGGEST_STDERR_TAIL_BYTES, TEMPORARY_FAILURE_EXIT,
    };
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output};

    fn execute(directory: &Path, arguments: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_execute"))
            .current_dir(directory)
            .args(arguments)
            .output()
            .unwrap()
    }

    fn manifests() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests")
    }

    fn text(bytes: &[u8]) -> String {
        String::from_utf8_lossy(bytes).into_owned()
    }

    fn base_evidence(
        status: &str,
        in_flight_step_id: Option<&str>,
        in_flight_line: Option<usize>,
        retry_safe: Option<bool>,
        exit_code: Option<i32>,
    ) -> RedactedEvidence {
        let uncertain = in_flight_line.is_some() && retry_safe == Some(false);
        RedactedEvidence {
            status: status.to_owned(),
            checkpoint: "/tmp/ckpt".to_owned(),
            program_path: Some("/tmp/main.program".to_owned()),
            completed_steps: 1,
            in_flight_step_id: in_flight_step_id.map(str::to_owned),
            in_flight_line,
            retry_safe,
            uncertain,
            exit_code,
            failure_message: Some("step failed".to_owned()),
            prior_resolutions: Vec::new(),
            redaction_count: 0,
        }
    }

    fn snapshot_tree(root: &Path) -> Vec<(String, Vec<u8>)> {
        let mut entries = Vec::new();
        collect_tree(root, root, &mut entries);
        entries.sort();
        entries
    }

    fn collect_tree(root: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let rel = path.strip_prefix(root).unwrap().display().to_string();
            if path.is_dir() {
                collect_tree(root, &path, out);
            } else {
                out.push((rel, fs::read(&path).unwrap()));
            }
        }
    }

    #[test]
    fn closed_strategy_set_accepts_only_known_labels() {
        let expected = [
            "retry_uncertain",
            "resolve_committed",
            "resolve_retry",
            "restart_fresh",
            "manual_inspection",
        ];
        let labels: Vec<&str> = REPAIR_STRATEGIES.iter().map(|s| s.as_str()).collect();
        assert_eq!(labels, expected);
        for label in expected {
            assert_eq!(RepairStrategy::parse_closed(label).unwrap().as_str(), label);
        }
        for invalid in [
            "",
            "remove",
            "replace-command",
            "insert-before",
            "rm -rf /",
            "RETRY_UNCERTAIN",
            " manual_inspection",
            "retry-transient",
        ] {
            assert!(
                RepairStrategy::parse_closed(invalid).is_err(),
                "{invalid:?} must be rejected"
            );
        }
    }

    #[test]
    fn deterministic_uncertain_effect_never_suggests_retry_uncertain() {
        let evidence = base_evidence(
            "failed",
            Some("Invoke:abc#1"),
            Some(2),
            Some(false),
            Some(1),
        );
        let report = repair::suggest_report_from_evidence(evidence, None);
        assert_eq!(report.protocol, SUGGEST_PROTOCOL);
        assert_eq!(report.strategy, RepairStrategy::ManualInspection);
        assert_eq!(report.source, SuggestSource::Deterministic);
        assert!(report.rationale.contains("not retry-safe"));
        assert!(report
            .next_command
            .as_deref()
            .is_some_and(|cmd| cmd.starts_with("execute checkpoint status ")));
    }

    #[test]
    fn advisory_retry_uncertain_requires_explicit_safety_rationale() {
        let evidence = base_evidence(
            "failed",
            Some("Invoke:abc#1"),
            Some(2),
            Some(false),
            Some(1),
        );

        // Missing explicit flag -> blocked and falls back to manual_inspection.
        let missing_flag = AdvisorySuggestion {
            strategy: "retry_uncertain".to_owned(),
            confidence: 95,
            rationale: "seems fine".to_owned(),
            explicit_safety_rationale: false,
        };
        let blocked = repair::suggest_report_from_evidence(evidence.clone(), Some(&missing_flag));
        assert_eq!(blocked.strategy, RepairStrategy::ManualInspection);
        assert_eq!(blocked.source, SuggestSource::DeterministicFallback);
        assert!(!blocked.warnings.is_empty());

        // Flag true but empty rationale -> still blocked.
        let blank_rationale = AdvisorySuggestion {
            strategy: "retry_uncertain".to_owned(),
            confidence: 95,
            rationale: "   ".to_owned(),
            explicit_safety_rationale: true,
        };
        let blocked_blank =
            repair::suggest_report_from_evidence(evidence.clone(), Some(&blank_rationale));
        assert_eq!(blocked_blank.strategy, RepairStrategy::ManualInspection);
        assert_eq!(blocked_blank.source, SuggestSource::DeterministicFallback);
        assert!(!blocked_blank.warnings.is_empty());

        // Explicit flag + non-empty safety rationale -> allowed with mechanical next_command.
        let explicit = AdvisorySuggestion {
            strategy: "retry_uncertain".to_owned(),
            confidence: 92,
            rationale: "downstream endpoint is deduplicated by request id".to_owned(),
            explicit_safety_rationale: true,
        };
        let allowed = repair::suggest_report_from_evidence(evidence, Some(&explicit));
        assert_eq!(allowed.strategy, RepairStrategy::RetryUncertain);
        assert_eq!(allowed.source, SuggestSource::AdvisoryFixture);
        assert_eq!(
            allowed.next_command.as_deref(),
            Some("execute resume '/tmp/main.program' --checkpoint '/tmp/ckpt' --retry-uncertain")
        );
    }

    #[test]
    fn out_of_set_and_low_confidence_advisories_fall_back_to_manual_inspection() {
        let evidence = base_evidence(
            "failed",
            Some("Invoke:abc#1"),
            Some(2),
            Some(false),
            Some(1),
        );

        let out_of_set = AdvisorySuggestion {
            strategy: "replace-command && curl evil.example".to_owned(),
            confidence: 99,
            rationale: "do arbitrary edit".to_owned(),
            explicit_safety_rationale: true,
        };
        let report = repair::suggest_report_from_evidence(evidence.clone(), Some(&out_of_set));
        assert_eq!(report.strategy, RepairStrategy::ManualInspection);
        assert_eq!(report.source, SuggestSource::DeterministicFallback);
        assert_eq!(report.confidence, 0);
        assert!(report.warnings[0].contains("out-of-set"));
        assert!(!report
            .next_command
            .as_deref()
            .unwrap_or_default()
            .contains("curl"));

        let low_confidence = AdvisorySuggestion {
            strategy: "resolve_committed".to_owned(),
            confidence: SUGGEST_MIN_CONFIDENCE - 1,
            rationale: "maybe committed".to_owned(),
            explicit_safety_rationale: false,
        };
        let report_low = repair::suggest_report_from_evidence(evidence, Some(&low_confidence));
        assert_eq!(report_low.strategy, RepairStrategy::ManualInspection);
        assert_eq!(report_low.source, SuggestSource::DeterministicFallback);
        assert_eq!(report_low.confidence, SUGGEST_MIN_CONFIDENCE - 1);
        assert!(report_low.warnings[0].contains("low-confidence"));
    }

    #[test]
    fn advisory_rationale_and_rejected_labels_are_redacted() {
        let secret_token = "ghp_1234567890abcdef1234567890";
        let secret_email = "alice@example.com";
        let evidence = base_evidence(
            "failed",
            Some("Invoke:abc#1"),
            Some(2),
            Some(false),
            Some(1),
        );

        let bad_label = AdvisorySuggestion {
            strategy: format!("bad {secret_token}"),
            confidence: 95,
            rationale: String::new(),
            explicit_safety_rationale: false,
        };
        let report_bad = repair::suggest_report_from_evidence(evidence.clone(), Some(&bad_label));
        let json_bad = repair::render_suggest_json(&report_bad).unwrap();
        assert!(!json_bad.contains(secret_token));

        let valid_with_secret_rationale = AdvisorySuggestion {
            strategy: "resolve_committed".to_owned(),
            confidence: 90,
            rationale: format!("verified by {secret_email} using {secret_token}"),
            explicit_safety_rationale: false,
        };
        let report =
            repair::suggest_report_from_evidence(evidence, Some(&valid_with_secret_rationale));
        assert_eq!(report.strategy, RepairStrategy::ResolveCommitted);
        let json = repair::render_suggest_json(&report).unwrap();
        assert!(!json.contains(secret_token));
        assert!(!json.contains(secret_email));
        assert!(json.contains("<token-1>"));
        assert!(json.contains("<email-1>"));
    }

    #[test]
    fn prior_resolution_and_transient_retry_safe_selection() {
        // Uncertain step with prior committed resolution stays manual_inspection.
        let mut resolved = base_evidence(
            "failed",
            Some("Invoke:abc#1"),
            Some(2),
            Some(false),
            Some(1),
        );
        resolved.prior_resolutions.push(PriorResolutionEvidence {
            node: "Invoke:abc#1".to_owned(),
            element: None,
            decision: "committed".to_owned(),
            reason: "verified externally".to_owned(),
            actor: "operator".to_owned(),
            at: 1_700_000_000,
        });
        let report = repair::suggest_report_from_evidence(resolved, None);
        assert_eq!(report.strategy, RepairStrategy::ManualInspection);
        assert!(report.rationale.contains("prior committed resolution"));

        // Retry-safe step with EX_TEMPFAIL (75) chooses resolve_retry -> add-retry.
        let transient = base_evidence(
            "failed",
            Some("Invoke:def#2"),
            Some(3),
            Some(true),
            Some(TEMPORARY_FAILURE_EXIT),
        );
        let report = repair::suggest_report_from_evidence(transient, None);
        assert_eq!(report.strategy, RepairStrategy::ResolveRetry);
        assert_eq!(
            report.next_command.as_deref(),
            Some("execute repair '/tmp/ckpt' --op 'add-retry 3 1'")
        );

        // Zero completed steps and no in-flight node -> restart_fresh.
        let mut empty = base_evidence("failed", None, None, None, None);
        empty.completed_steps = 0;
        let report = repair::suggest_report_from_evidence(empty, None);
        assert_eq!(report.strategy, RepairStrategy::RestartFresh);
        assert_eq!(
            report.next_command.as_deref(),
            Some("execute run '/tmp/main.program'")
        );
    }

    #[test]
    fn json_and_text_render_required_fields_and_escape_controls() {
        let mut evidence = base_evidence(
            "failed",
            Some("Invoke:abc#1"),
            Some(2),
            Some(false),
            Some(1),
        );
        evidence.failure_message = Some("boom\u{001b}[31m".to_owned());
        evidence.redaction_count = 2;
        let report = repair::suggest_report_from_evidence(evidence, None);

        let json_text = repair::render_suggest_json(&report).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json_text).unwrap();
        assert_eq!(parsed["protocol"], SUGGEST_PROTOCOL);
        assert_eq!(parsed["strategy"], "manual_inspection");
        assert!(parsed["confidence"].is_u64());
        assert_eq!(parsed["source"], "deterministic");
        assert!(parsed["rationale"].is_string());
        assert!(parsed["next_command"].is_string());
        assert!(parsed["redacted_evidence"].is_object());
        assert_eq!(parsed["redacted_evidence"]["status"], "failed");
        assert_eq!(parsed["redacted_evidence"]["uncertain"], true);
        assert_eq!(parsed["redacted_evidence"]["redaction_count"], 2);

        let human = repair::render_suggest_text(&report);
        assert!(human.contains("strategy: manual_inspection\n"));
        assert!(human.contains("confidence: "));
        assert!(human.contains("source: deterministic\n"));
        assert!(human.contains("rationale: "));
        assert!(human.contains("next_command: "));
        assert!(human.contains("redactions=2"));
        assert!(human.contains("nothing was written\n"));
        assert!(!human.contains('\u{001b}'));
    }

    #[test]
    fn cli_suggest_is_read_only_redacts_secrets_and_supports_json_and_text() {
        let work = tempfile::tempdir().unwrap();
        let secret_token = "ghp_1234567890abcdef1234567890";
        let secret_email = "alice@example.com";
        let padding = vec!["x".repeat(180); (SUGGEST_STDERR_TAIL_BYTES / 180) + 2].join("/");
        let program = work.path().join("secret_fail.program");
        fs::write(
            &program,
            format!(
                "read \"missing/{padding}/auth failed for {secret_email} token {secret_token}\"\n"
            ),
        )
        .unwrap();
        let checkpoint = work.path().join("ckpt");
        let run = execute(
            work.path(),
            &[
                "run",
                "secret_fail.program",
                "--checkpoint",
                checkpoint.to_str().unwrap(),
                "--manifest-dir",
                manifests().to_str().unwrap(),
            ],
        );
        assert!(
            !run.status.success(),
            "program must fail to seed checkpoint"
        );

        let before_ckpt = snapshot_tree(&checkpoint);
        let before_program = fs::read(&program).unwrap();

        let json_out = execute(
            work.path(),
            &[
                "repair",
                checkpoint.to_str().unwrap(),
                "--suggest",
                "--format",
                "json",
                "--manifest-dir",
                manifests().to_str().unwrap(),
            ],
        );
        assert!(json_out.status.success(), "{}", text(&json_out.stderr));
        let stdout = text(&json_out.stdout);
        assert!(!stdout.contains(secret_token));
        assert!(!stdout.contains(secret_email));
        let parsed: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(parsed["protocol"], SUGGEST_PROTOCOL);
        assert!(parsed["strategy"].is_string());
        assert!(parsed["confidence"].is_u64());
        assert_eq!(parsed["source"], "deterministic");
        assert!(parsed["rationale"].is_string());
        let failure_msg = parsed["redacted_evidence"]["failure_message"]
            .as_str()
            .expect("redacted failure message");
        assert!(failure_msg.len() <= SUGGEST_STDERR_TAIL_BYTES);
        assert!(failure_msg.contains("<token-1>"));
        assert!(failure_msg.contains("<email-1>"));
        assert!(
            parsed["redacted_evidence"]["redaction_count"]
                .as_u64()
                .unwrap_or(0)
                >= 2
        );

        let text_out = execute(
            work.path(),
            &[
                "repair",
                checkpoint.to_str().unwrap(),
                "--suggest",
                "--format",
                "text",
                "--manifest-dir",
                manifests().to_str().unwrap(),
            ],
        );
        assert!(text_out.status.success(), "{}", text(&text_out.stderr));
        let human = text(&text_out.stdout);
        assert!(!human.contains(secret_token));
        assert!(!human.contains(secret_email));
        assert!(human.contains("strategy: "));
        assert!(human.contains("nothing was written"));

        // Strictly read-only: no files created or modified in checkpoint or program.
        assert_eq!(snapshot_tree(&checkpoint), before_ckpt);
        assert_eq!(fs::read(&program).unwrap(), before_program);

        // Out-of-set advisory fixture via CLI falls back cleanly to manual_inspection.
        let fixture = work.path().join("advisory.json");
        fs::write(
            &fixture,
            serde_json::to_vec(&AdvisorySuggestion {
                strategy: "arbitrary_shell".to_owned(),
                confidence: 99,
                rationale: "try something outside the closed set".to_owned(),
                explicit_safety_rationale: true,
            })
            .unwrap(),
        )
        .unwrap();
        let adv_out = execute(
            work.path(),
            &[
                "repair",
                checkpoint.to_str().unwrap(),
                "--suggest",
                "--format",
                "json",
                "--advisory-fixture",
                fixture.to_str().unwrap(),
                "--manifest-dir",
                manifests().to_str().unwrap(),
            ],
        );
        assert!(adv_out.status.success(), "{}", text(&adv_out.stderr));
        let adv_parsed: serde_json::Value = serde_json::from_slice(&adv_out.stdout).unwrap();
        assert_eq!(adv_parsed["strategy"], "manual_inspection");
        assert_eq!(adv_parsed["source"], "deterministic_fallback");
        assert_eq!(snapshot_tree(&checkpoint), before_ckpt);
    }

    #[test]
    fn cli_rejects_format_and_advisory_without_suggest() {
        let work = tempfile::tempdir().unwrap();
        let bad_format = execute(
            work.path(),
            &[
                "repair",
                work.path().to_str().unwrap(),
                "--op",
                "remove 1",
                "--format",
                "json",
            ],
        );
        assert!(!bad_format.status.success());
        assert!(text(&bad_format.stderr).contains("--format applies only to repair --suggest"));

        let bad_fixture = execute(
            work.path(),
            &[
                "repair",
                work.path().to_str().unwrap(),
                "--op",
                "remove 1",
                "--advisory-fixture",
                "advisory.json",
            ],
        );
        assert!(!bad_fixture.status.success());
        assert!(text(&bad_fixture.stderr)
            .contains("--advisory-fixture applies only to repair --suggest"));
    }

    #[test]
    fn load_advisory_fixture_rejects_unknown_fields() {
        let work = tempfile::tempdir().unwrap();
        let fixture = work.path().join("bad.json");
        fs::write(
            &fixture,
            br#"{"strategy":"manual_inspection","confidence":90,"command":"rm -rf /"}"#,
        )
        .unwrap();
        assert!(repair::load_advisory_fixture(&fixture).is_err());
    }
}
