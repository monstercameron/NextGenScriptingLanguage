//! Issue #327: effect reversibility, explain reporting, durable compensation
//! journal with crash/resume idempotency, timed confirmable holds, and
//! policy-header approval gating for irreversible effects.

use flow::agent::explain;
use flow::contracts::{
    compensation_plan, gate_irreversible_effects, policy_header_declares_irreversible,
    AppletContract, AppliedStep, CompensationEntry, CompensationJournal, CompensationPhase,
    CompensationRunOutcome, CompensationState, CompensationStepResult, ConfirmableDecision,
    ConfirmableHold, ConfirmableHoldState, RollbackBlockReason, IRREVERSIBLE_POLICY_CATEGORY,
};
use flow::manifest::Registry;
use flow::parser;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

fn applet(name: &str, effects: Value, reversibility: Value) -> String {
    json!({
        "name": name,
        "binary": env!("CARGO_BIN_EXE_execute"),
        "accepts_stdin": false,
        "parameters": {},
        "arguments": [{ "literal": "--version" }],
        "contract": {
            "version": 1,
            "backend": "command",
            "lifecycle": { "kind": "oneshot" },
            "capabilities": effects,
            "effects": effects,
            "reversibility": reversibility,
        }
    })
    .to_string()
}

fn plain_applet(name: &str, effects: Value) -> String {
    json!({
        "name": name,
        "binary": env!("CARGO_BIN_EXE_execute"),
        "accepts_stdin": false,
        "parameters": {},
        "arguments": [{ "literal": "--version" }],
        "contract": {
            "version": 1,
            "backend": "command",
            "lifecycle": { "kind": "oneshot" },
            "capabilities": effects,
            "effects": effects,
        }
    })
    .to_string()
}

fn contract_from(effects: &[&str], reversibility: Value) -> AppletContract {
    let contract: AppletContract = serde_json::from_value(json!({
        "version": 1,
        "capabilities": effects,
        "effects": effects,
        "reversibility": reversibility,
    }))
    .expect("contract parses");
    contract.validate().expect("contract validates");
    contract
}

fn plan_for(program: &str) -> Value {
    let sources = [
        applet(
            "mixed.helper",
            json!(["fs.write.workspace", "network.loopback"]),
            json!({
                "fs.write.workspace": {"kind": "reversible", "compensate": "fs.restore"},
                "network.loopback": {"kind": "irreversible"}
            }),
        ),
        applet(
            "reversible.helper",
            json!(["fs.write.workspace"]),
            json!({
                "fs.write.workspace": {"kind": "reversible", "compensate": "fs.restore"}
            }),
        ),
        applet(
            "confirmable.helper",
            json!(["network.loopback"]),
            json!({
                "network.loopback": {"kind": "confirmable", "confirm_within_ms": 120000}
            }),
        ),
        plain_applet("plain.helper", json!(["fs.write.workspace"])),
    ];
    let registry = Registry::from_sources(&sources).expect("embedded manifests load");
    let parsed = parser::parse(program).expect("program parses");
    explain::explain_json(&parsed, &registry, "reversibility.program").expect("plan")
}

#[test]
fn irreversible_effect_is_listed_on_its_step_and_in_the_summary() {
    let plan = plan_for("run mixed.helper\n");
    let steps = plan["steps"].as_array().expect("steps array");
    assert_eq!(steps.len(), 1, "{steps:?}");
    assert_eq!(steps[0]["applet"], "mixed.helper");
    assert_eq!(
        steps[0]["irreversible_effects"],
        json!(["network.loopback"]),
        "{steps:?}"
    );
    assert_eq!(
        plan["summary"]["irreversible_effects"],
        json!(["network.loopback"]),
        "{}",
        plan["summary"]
    );
}

#[test]
fn applet_with_only_reversible_effects_shows_no_irreversible_effects() {
    let plan = plan_for("run reversible.helper\n");
    let step = &plan["steps"][0];
    assert_eq!(step["applet"], "reversible.helper");
    assert!(
        step.get("irreversible_effects").is_none(),
        "no irreversible key on the row: {step}"
    );
    assert!(
        plan["summary"].get("irreversible_effects").is_none(),
        "no irreversible key in the summary: {}",
        plan["summary"]
    );
}

#[test]
fn summary_lists_irreversible_effects_from_every_step_once() {
    let plan = plan_for("run mixed.helper\nrun mixed.helper\nrun reversible.helper\n");
    assert_eq!(
        plan["summary"]["irreversible_effects"],
        json!(["network.loopback"]),
        "{}",
        plan["summary"]
    );
}

#[test]
fn explain_reports_reversible_confirmable_and_irreversible_and_omits_when_absent() {
    let plain = plan_for("run plain.helper\n");
    let plain_step = &plain["steps"][0];
    for key in [
        "irreversible_effects",
        "reversible_effects",
        "confirmable_effects",
        "reversibility",
    ] {
        assert!(
            plain_step.get(key).is_none(),
            "plain step must omit {key}: {plain_step}"
        );
    }
    for key in [
        "irreversible_effects",
        "reversible_effects",
        "confirmable_effects",
    ] {
        assert!(
            plain["summary"].get(key).is_none(),
            "plain summary must omit {key}: {}",
            plain["summary"]
        );
    }

    let mixed = plan_for("run mixed.helper\nrun confirmable.helper\n");
    let step0 = &mixed["steps"][0];
    let step1 = &mixed["steps"][1];
    assert_eq!(step0["reversible_effects"], json!(["fs.write.workspace"]));
    assert_eq!(step0["irreversible_effects"], json!(["network.loopback"]));
    assert!(step0.get("confirmable_effects").is_none());
    assert_eq!(
        step0["reversibility"]["fs.write.workspace"],
        json!({"kind": "reversible", "compensate": "fs.restore"})
    );
    assert_eq!(
        step0["reversibility"]["network.loopback"],
        json!({"kind": "irreversible"})
    );

    assert_eq!(step1["confirmable_effects"], json!(["network.loopback"]));
    assert_eq!(
        step1["reversibility"]["network.loopback"],
        json!({"kind": "confirmable", "confirm_within_ms": 120000})
    );

    assert_eq!(
        mixed["summary"]["reversible_effects"],
        json!(["fs.write.workspace"])
    );
    assert_eq!(
        mixed["summary"]["confirmable_effects"],
        json!(["network.loopback"])
    );
    assert_eq!(
        mixed["summary"]["irreversible_effects"],
        json!(["network.loopback"])
    );
}

#[test]
fn reverse_order_compensation_restores_two_reversible_steps_with_audit_record() {
    let dir = tempfile::tempdir().expect("tempdir");
    let journal_path = dir.path().join("recovery").join("journal.json");

    let mut state = BTreeMap::from([("first", "before-1"), ("second", "before-2")]);
    let mut journal = CompensationJournal::new("run-327-reverse").expect("journal");

    let file_contract = contract_from(
        &["fs.write"],
        json!({"fs.write": {"kind": "reversible", "compensate": "fs.restore"}}),
    );
    let net_contract = contract_from(
        &["net.up"],
        json!({"net.up": {"kind": "confirmable", "confirm_within_ms": 120000}}),
    );

    // Apply step 0, step 1 (confirmable), and step 2.
    state.insert("first", "after-1");
    journal
        .record_step(0, "file.one", &file_contract, &["fs.write".to_owned()])
        .expect("record step 0");
    journal
        .record_step(1, "net.apply", &net_contract, &["net.up".to_owned()])
        .expect("record step 1");
    state.insert("second", "after-2");
    journal
        .record_step(2, "file.two", &file_contract, &["fs.write".to_owned()])
        .expect("record step 2");
    journal.save_atomic(&journal_path).expect("persist journal");

    let mut order = Vec::new();
    let report = journal
        .compensate_all(Some(&journal_path), Some("verify failed"), |entry| {
            order.push((entry.step_index, entry.applet.clone()));
            match entry.step_index {
                0 => state.insert("first", "before-1"),
                2 => state.insert("second", "before-2"),
                other => panic!("unexpected compensation for step {other}"),
            };
            CompensationStepResult::Compensated
        })
        .expect("compensate_all");

    assert_eq!(report.outcome, CompensationRunOutcome::Completed);
    assert_eq!(
        order,
        vec![(2, "file.two".to_owned()), (0, "file.one".to_owned())]
    );
    assert_eq!(state["first"], "before-1");
    assert_eq!(state["second"], "before-2");
    assert_eq!(report.compensated.len(), 2);
    assert_eq!(report.platform_reverts.len(), 1);
    assert_eq!(report.platform_reverts[0].applet, "net.apply");
    assert_eq!(report.platform_reverts[0].confirm_within_ms, 120_000);
    assert!(!journal.blocks_forward_resume());

    let reloaded = CompensationJournal::load(&journal_path).expect("reload journal");
    assert_eq!(reloaded.phase, CompensationPhase::Compensated);
    assert_eq!(reloaded.failure_reason.as_deref(), Some("verify failed"));
    assert_eq!(reloaded.entries[0].state, CompensationState::Compensated);
    assert_eq!(
        reloaded.entries[1].state,
        CompensationState::PlatformRevertPending
    );
    assert_eq!(reloaded.entries[2].state, CompensationState::Compensated);
}

#[test]
fn crash_during_compensation_resumes_idempotently_without_repeating_completed_steps() {
    let dir = tempfile::tempdir().expect("tempdir");
    let journal_path = dir.path().join("crash-journal.json");

    let mut journal = CompensationJournal::new("run-327-crash").expect("journal");
    for (idx, applet, effect, comp) in [
        (0, "step.zero", "a.write", "a.restore"),
        (1, "step.one", "b.write", "b.restore"),
        (2, "step.two", "c.write", "c.restore"),
    ] {
        journal
            .record_applied(CompensationEntry::reversible(idx, applet, effect, comp))
            .expect("record");
    }
    journal.save_atomic(&journal_path).expect("initial save");

    // First attempt: step 2 succeeds, step 1 crashes after intent is persisted.
    let mut first_calls = Vec::new();
    let first_report = journal
        .compensate_all(Some(&journal_path), Some("post-check failed"), |entry| {
            first_calls.push((entry.step_index, entry.attempts));
            let on_disk = CompensationJournal::load(&journal_path).expect("read on-disk journal");
            let persisted = on_disk
                .entries
                .iter()
                .find(|e| e.step_index == entry.step_index)
                .expect("entry persisted");
            assert_eq!(
                persisted.state,
                CompensationState::Compensating,
                "intent must be persisted before callback runs"
            );
            if entry.step_index == 1 {
                CompensationStepResult::Interrupted {
                    message: "simulated crash".to_owned(),
                }
            } else {
                CompensationStepResult::Compensated
            }
        })
        .expect("first compensate_all");

    assert_eq!(first_calls, vec![(2, 1), (1, 1)]);
    assert_eq!(first_report.outcome, CompensationRunOutcome::Interrupted);
    assert_eq!(
        first_report.interrupted_at.as_ref().map(|c| c.step_index),
        Some(1)
    );

    // Reload after simulated crash: forward resume must be blocked.
    let mut resumed = CompensationJournal::load(&journal_path).expect("reload after crash");
    assert!(resumed.blocks_forward_resume());
    assert!(
        resumed
            .record_applied(CompensationEntry::reversible(
                3,
                "step.three",
                "d.write",
                "d.restore"
            ))
            .is_err(),
        "forward recording must be refused while rollback is pending"
    );
    assert_eq!(resumed.entries[2].state, CompensationState::Compensated);
    assert_eq!(resumed.entries[1].state, CompensationState::Compensating);
    assert_eq!(resumed.entries[0].state, CompensationState::Applied);

    // Resume: step 2 MUST NOT run again; step 1 retries (attempt 2); step 0 runs.
    let mut resume_calls = Vec::new();
    let resume_report = resumed
        .compensate_all(Some(&journal_path), None, |entry| {
            resume_calls.push((entry.step_index, entry.attempts));
            CompensationStepResult::Compensated
        })
        .expect("resume compensate_all");

    assert_eq!(resume_calls, vec![(1, 2), (0, 1)]);
    assert_eq!(resume_report.outcome, CompensationRunOutcome::Completed);
    assert_eq!(resume_report.skipped_already_compensated, 1);
    assert!(!resumed.blocks_forward_resume());

    // Third call after completion: completely idempotent no-op.
    let mut final_journal = CompensationJournal::load(&journal_path).expect("reload completed");
    let mut extra_calls = Vec::new();
    let final_report = final_journal
        .compensate_all(Some(&journal_path), None, |entry| {
            extra_calls.push(entry.step_index);
            CompensationStepResult::Compensated
        })
        .expect("idempotent compensate_all");

    assert!(extra_calls.is_empty());
    assert_eq!(
        final_report.outcome,
        CompensationRunOutcome::AlreadyComplete
    );
    assert_eq!(final_report.skipped_already_compensated, 3);
}

#[test]
fn compensation_failures_conflicts_and_irreversible_blocks_are_typed() {
    // Failure + conflict outcomes.
    let mut journal = CompensationJournal::new("run-327-failures").expect("journal");
    journal
        .record_applied(CompensationEntry::reversible(
            0,
            "a.step",
            "a.write",
            "a.restore",
        ))
        .expect("record 0");
    journal
        .record_applied(CompensationEntry::reversible(
            1,
            "b.step",
            "b.write",
            "b.restore",
        ))
        .expect("record 1");
    journal
        .record_applied(CompensationEntry::reversible(
            2,
            "c.step",
            "c.write",
            "c.restore",
        ))
        .expect("record 2");

    let report = journal
        .compensate_all(None, Some("check failed"), |entry| match entry.step_index {
            2 => CompensationStepResult::Failed {
                message: "restore denied".to_owned(),
            },
            1 => CompensationStepResult::Conflict {
                message: "file changed externally".to_owned(),
            },
            _ => CompensationStepResult::Compensated,
        })
        .expect("compensate_all");

    assert_eq!(
        report.outcome,
        CompensationRunOutcome::CompletedWithFailures
    );
    assert_eq!(report.failed.len(), 1);
    assert_eq!(report.failed[0].step_index, 2);
    assert_eq!(report.failed[0].message, "restore denied");
    assert_eq!(report.conflicts.len(), 1);
    assert_eq!(report.conflicts[0].step_index, 1);
    assert_eq!(report.compensated.len(), 1);
    assert_eq!(report.compensated[0].step_index, 0);
    assert!(journal.blocks_forward_resume());

    // Irreversible barrier stops rollback and leaves earlier step untouched.
    let mut blocked_journal = CompensationJournal::new("run-327-blocked").expect("journal");
    blocked_journal
        .record_applied(CompensationEntry::reversible(
            0,
            "fs.one",
            "fs.write",
            "fs.restore",
        ))
        .expect("record 0");
    blocked_journal
        .record_applied(CompensationEntry::irreversible(1, "msg.send", "msg.post"))
        .expect("record 1");
    blocked_journal
        .record_applied(CompensationEntry::reversible(
            2,
            "fs.two",
            "fs.write",
            "fs.restore",
        ))
        .expect("record 2");

    let mut calls = Vec::new();
    let blocked_report = blocked_journal
        .compensate_all(None, Some("verify failed"), |entry| {
            calls.push(entry.step_index);
            CompensationStepResult::Compensated
        })
        .expect("blocked compensate_all");

    assert_eq!(calls, vec![2]);
    assert_eq!(blocked_report.outcome, CompensationRunOutcome::Blocked);
    assert_eq!(
        blocked_report
            .blocked
            .as_ref()
            .map(|b| (b.step_index, b.reason)),
        Some((1, RollbackBlockReason::Irreversible))
    );
    assert_eq!(blocked_journal.phase, CompensationPhase::Blocked);
    assert_eq!(blocked_journal.entries[0].state, CompensationState::Applied);
    assert!(blocked_journal.blocks_forward_resume());
}

#[cfg(unix)]
#[test]
fn compensation_journal_is_written_with_private_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().expect("tempdir");
    let journal_path = dir.path().join("private.json");
    let mut journal = CompensationJournal::new("run-327-perms").expect("journal");
    journal
        .record_applied(CompensationEntry::reversible(
            0,
            "fs.one",
            "fs.write",
            "fs.restore",
        ))
        .expect("record");
    journal.save_atomic(&journal_path).expect("save");

    let mode = std::fs::metadata(&journal_path)
        .expect("metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(
        mode, 0o600,
        "recovery journal must be private (got {mode:o})"
    );
}

#[test]
fn confirmable_hold_evaluates_confirm_revert_and_deadline_expiry() {
    // Reject invalid deadlines and timestamp overflow.
    assert!(ConfirmableHold::new(0, "net.try", "net.up", 1_000, 0).is_err());
    assert!(ConfirmableHold::new(0, "net.try", "net.up", u64::MAX, 1_000).is_err());

    // Confirm before deadline succeeds and is idempotent.
    let mut hold =
        ConfirmableHold::new(0, "net.try", "net.up", 1_000, 120_000).expect("valid hold");
    assert_eq!(hold.deadline_ms, 121_000);
    assert_eq!(
        hold.evaluate(21_000, None),
        ConfirmableDecision::AwaitVerification {
            remaining_ms: 100_000
        }
    );
    assert_eq!(
        hold.evaluate(21_000, Some(Ok(()))),
        ConfirmableDecision::ConfirmNow {
            remaining_ms: 100_000
        }
    );
    assert_eq!(
        hold.confirm(21_000),
        ConfirmableDecision::ConfirmNow {
            remaining_ms: 100_000
        }
    );
    assert_eq!(hold.state, ConfirmableHoldState::Confirmed);
    assert_eq!(hold.resolved_at_ms, Some(21_000));
    assert_eq!(hold.confirm(22_000), ConfirmableDecision::AlreadyConfirmed);

    // Verification failure before deadline lets platform revert.
    let mut failing =
        ConfirmableHold::new(1, "net.try", "net.up", 1_000, 120_000).expect("valid hold");
    assert_eq!(
        failing.begin_revert(15_000, "ping failed"),
        ConfirmableDecision::LetRevert {
            reason: "ping failed".to_owned()
        }
    );
    assert_eq!(failing.state, ConfirmableHoldState::Reverting);
    failing.mark_reverted(121_500, Some("platform rolled back".to_owned()));
    assert_eq!(failing.state, ConfirmableHoldState::Reverted);

    // Verification passing at or after deadline is refused and treated as reverted.
    let mut expired =
        ConfirmableHold::new(2, "net.try", "net.up", 1_000, 120_000).expect("valid hold");
    assert_eq!(
        expired.evaluate(121_000, Some(Ok(()))),
        ConfirmableDecision::DeadlineExpired { overdue_ms: 0 }
    );
    assert_eq!(
        expired.confirm(125_000),
        ConfirmableDecision::DeadlineExpired { overdue_ms: 4_000 }
    );
    assert_eq!(expired.state, ConfirmableHoldState::Reverted);

    // Construct holds directly from a CompensationPlan.
    let net_contract = contract_from(
        &["net.up"],
        json!({"net.up": {"kind": "confirmable", "confirm_within_ms": 60000}}),
    );
    let effects = vec!["net.up".to_owned()];
    let plan = compensation_plan(&[AppliedStep {
        applet: "net.try",
        contract: &net_contract,
        performed_effects: &effects,
    }]);
    let holds = ConfirmableHold::from_plan(&plan, 5_000).expect("holds from plan");
    assert_eq!(holds.len(), 1);
    assert_eq!(holds[0].deadline_ms, 65_000);
}

#[test]
fn irreversible_effect_policy_header_and_approval_gating() {
    let mixed_plan = plan_for("run mixed.helper\n");
    let reversible_plan = plan_for("run reversible.helper\n");
    let empty = BTreeSet::new();
    let allow_irreversible = BTreeSet::from([IRREVERSIBLE_POLICY_CATEGORY.to_owned()]);
    let declare_writes_only = BTreeSet::from(["writes".to_owned()]);

    // Without explicit approval, irreversible step is blocked.
    let denied = gate_irreversible_effects(&mixed_plan, &empty, None);
    assert!(!denied.allowed);
    assert_eq!(denied.irreversible_effects, vec!["network.loopback"]);
    assert_eq!(denied.violations.len(), 1);
    assert_eq!(denied.violations[0].reason, "not_approved");

    // Policy header never approves by itself.
    let header_only = gate_irreversible_effects(&mixed_plan, &empty, Some(&allow_irreversible));
    assert!(!header_only.allowed);
    assert_eq!(header_only.violations[0].reason, "not_approved");

    // Explicit approval passes when no policy header restricts it.
    let approved_no_header = gate_irreversible_effects(&mixed_plan, &allow_irreversible, None);
    assert!(approved_no_header.allowed);
    assert!(approved_no_header.violations.is_empty());

    // Policy header omitting `irreversible` blocks even when approved.
    let not_declared =
        gate_irreversible_effects(&mixed_plan, &allow_irreversible, Some(&declare_writes_only));
    assert!(!not_declared.allowed);
    assert_eq!(not_declared.violations[0].reason, "not_declared");

    // Passing requires both approval and policy-header declaration.
    let allowed =
        gate_irreversible_effects(&mixed_plan, &allow_irreversible, Some(&allow_irreversible));
    assert!(allowed.allowed);

    // Plans without irreversible effects pass even with empty approvals/header.
    let reversible_verdict = gate_irreversible_effects(&reversible_plan, &empty, Some(&empty));
    assert!(reversible_verdict.allowed);
    assert!(reversible_verdict.irreversible_effects.is_empty());

    // Leading `# execute-policy:` parser checks.
    assert_eq!(
        policy_header_declares_irreversible("run mixed.helper\n").unwrap(),
        None
    );
    assert_eq!(
        policy_header_declares_irreversible("# execute-policy: allow none\nrun mixed.helper\n")
            .unwrap(),
        Some(false)
    );
    assert_eq!(
        policy_header_declares_irreversible(
            "# execute-policy: allow writes network\nrun mixed.helper\n"
        )
        .unwrap(),
        Some(false)
    );
    assert_eq!(
        policy_header_declares_irreversible(
            "### execute-policy: allow writes irreversible\nrun mixed.helper\n"
        )
        .unwrap(),
        Some(true)
    );
    assert!(policy_header_declares_irreversible(
        "# execute-policy: allow writes\n# execute-policy: allow irreversible\nrun mixed.helper\n"
    )
    .is_err());
    assert!(policy_header_declares_irreversible(
        "# execute-policy allow writes\nrun mixed.helper\n"
    )
    .is_err());
}
