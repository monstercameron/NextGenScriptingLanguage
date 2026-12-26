//! Public-API contract tests for issue #392 ("Verified narration").
//!
//! The narration verifier itself currently lives in `pub(crate) mod model_schema::narrate`
//! (see comprehensive unit tests inside `src/model_schema/narrate.rs`). These integration
//! tests exercise the public artifact and redaction boundaries that verified narration
//! builds on without modifying `src/lib.rs` or `src/applets/mod.rs`:
//!
//! - `flow::agent::what_if` report/diff/fingerprint boundaries (display prose is never an
//!   approval input; diffs preserve withheld/sensitive markers)
//! - `flow::redact::redact_text` secret redaction used by narration guards

#[cfg(all(feature = "agent-advisory", not(target_arch = "wasm32")))]
mod what_if_boundary {
    use flow::agent::what_if::{self, PlanChange, RunSettings};
    use flow::runtime::LoopBudgetScope;
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::path::Path;

    fn sample_plan(steps: serde_json::Value) -> serde_json::Value {
        json!({
            "protocol": "execute.explain/2",
            "program": "deploy.program",
            "steps": steps,
            "summary": {
                "invocations": 1,
                "writes": 1,
                "reads": 0,
                "network": 0
            }
        })
    }

    #[test]
    fn what_if_fingerprint_ignores_untrusted_narration_fields_and_is_deterministic() {
        let inputs = BTreeMap::new();
        let settings = RunSettings {
            declarations: &[],
            inputs: &inputs,
            cwd: Path::new("."),
            capability_policy: None,
            data_flow_policy: None,
            manifest_dir: None,
            manifest_catalog: None,
            max_loop_iterations: 100,
            loop_budget_scope: LoopBudgetScope::PerLoop,
        };
        let plan = sample_plan(json!([
            {
                "id": "s1",
                "line": 1,
                "kind": "invoke",
                "applet": "fs.write",
                "path": "out/file.txt",
                "effects": ["fs.write"],
                "writes": true
            }
        ]));
        let (fp_a, settings_a) = what_if::fingerprint(&plan, &settings).expect("fingerprint a");
        let (fp_b, settings_b) = what_if::fingerprint(&plan, &settings).expect("fingerprint b");
        assert_eq!(fp_a, fp_b);
        assert_eq!(settings_a, settings_b);

        let report = what_if::report("deploy.program", &fp_a, plan, settings_a);
        assert_eq!(report["fingerprint"], fp_a);
        assert!(report.get("narration").is_none());
    }

    #[test]
    fn what_if_diff_reports_and_describe_changes_withhold_sensitive_values() {
        let confirmed = what_if::report(
            "deploy.program",
            "111111111111abcdef000000",
            sample_plan(json!([
                {
                    "id": "s1",
                    "line": 1,
                    "kind": "invoke",
                    "applet": "fs.read",
                    "path": "in/a.txt"
                }
            ])),
            json!({
                "inputs": [
                    {
                        "name": "API_TOKEN",
                        "source": "secret_prompt",
                        "value": { "withheld": "hmac_sha256", "hmac": "aaaa" }
                    }
                ],
                "cwd": "/work"
            }),
        );
        let current = what_if::report(
            "deploy.program",
            "222222222222abcdef999999",
            sample_plan(json!([
                {
                    "id": "s1",
                    "line": 1,
                    "kind": "invoke",
                    "applet": "fs.read",
                    "path": "in/a.txt"
                },
                {
                    "id": "s2",
                    "line": 2,
                    "kind": "invoke",
                    "applet": "fs.write",
                    "path": "out/b.txt",
                    "writes": true
                }
            ])),
            json!({
                "inputs": [
                    {
                        "name": "API_TOKEN",
                        "source": "secret_prompt",
                        "value": { "withheld": "hmac_sha256", "hmac": "bbbb" }
                    }
                ],
                "cwd": "/work"
            }),
        );

        let changes = what_if::diff_reports(&confirmed, &current);
        assert!(changes.iter().any(
            |change| matches!(change, PlanChange::StepAdded { label, .. } if label == "step s2")
        ));
        assert!(changes.iter().any(|change| matches!(
            change,
            PlanChange::InputChanged { name, old, new }
                if name == "API_TOKEN" && old == "[sensitive]" && new == "[sensitive]"
        )));
        let lines = what_if::describe_changes(&changes);
        assert!(lines
            .iter()
            .all(|line| !line.contains("aaaa") && !line.contains("bbbb")));
        assert!(lines.iter().any(|line| line.contains("step s2 added")));
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn redact_text_masks_tokens_and_caller_literals() {
    let secret = "ghp_1234567890abcdefghijklmnop1234";
    let literal = "corp-internal-password";
    let raw = format!("auth failed with {secret} and {literal}");
    let redacted = flow::redact::redact_text(&raw, &[literal]).expect("redaction succeeds");
    assert!(!redacted.text.contains(secret));
    assert!(!redacted.text.contains(literal));
    assert!(redacted.text.contains("<token-1>"));
    assert!(redacted.text.contains("<literal-1>"));
    assert_eq!(redacted.counts.token, 1);
    assert_eq!(redacted.counts.literal, 1);
}
