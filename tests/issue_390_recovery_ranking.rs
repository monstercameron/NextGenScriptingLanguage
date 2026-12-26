//! Recovery policy ranking, secret redaction, doctor dry-run diagnostics,
//! fault-injection cases, and zero-cost success-path tests for issue #390.

use flow::contracts::health::{
    Fault, FaultClass, FaultCode, ProbeState, RecoveryPolicy, Unmatched,
};
use flow::contracts::AppletContract;
use flow::doctor::{
    rank_recovery_actions, recovery_dry_run_check, redact_failure_context,
    render_recovery_dry_run_json, render_recovery_dry_run_text, run_recovery_dry_run,
    ActionReversibility, BlastRadius, Decider, ExclusionReason, FailureContext, FaultHint,
    RankingReason, RankingStatus, Reason, RecoveryActionSpec, RecoveryRankingPolicy, Status,
    TriedAction, DEFAULT_FAULT_HINT_MINIMUM_CONFIDENCE, DEFAULT_MINIMUM_CONFIDENCE, ESCALATE,
    RECOVERY_DRY_RUN_ID, RECOVERY_PROTOCOL, STDERR_TAIL_LIMIT,
};
use serde_json::json;
use std::collections::BTreeMap;

fn reversible_action(
    name: &str,
    blast_radius: BlastRadius,
    precondition_probes: &[&str],
    fault_classes: &[FaultClass],
    fault_codes: &[FaultCode],
) -> RecoveryActionSpec {
    RecoveryActionSpec {
        name: name.to_owned(),
        effect: Some(format!("sys.{name}")),
        reversibility: ActionReversibility::Reversible {
            compensate: format!("sys.undo_{name}"),
        },
        precondition_probes: precondition_probes
            .iter()
            .map(|s| (*s).to_owned())
            .collect(),
        fault_classes: fault_classes.to_vec(),
        fault_codes: fault_codes.to_vec(),
        blast_radius,
        retries_remaining: 2,
        backoff_ms: 250,
    }
}

fn confirmable_action(
    name: &str,
    blast_radius: BlastRadius,
    precondition_probes: &[&str],
    fault_classes: &[FaultClass],
    fault_codes: &[FaultCode],
) -> RecoveryActionSpec {
    RecoveryActionSpec {
        name: name.to_owned(),
        effect: Some(format!("sys.{name}")),
        reversibility: ActionReversibility::Confirmable {
            confirm_within_ms: 5_000,
        },
        precondition_probes: precondition_probes
            .iter()
            .map(|s| (*s).to_owned())
            .collect(),
        fault_classes: fault_classes.to_vec(),
        fault_codes: fault_codes.to_vec(),
        blast_radius,
        retries_remaining: 1,
        backoff_ms: 500,
    }
}

fn fixture_contract() -> AppletContract {
    let contract: AppletContract = serde_json::from_value(json!({
        "version": 1,
        "capabilities": ["sys.write", "sys.restart", "sys.drop", "sys.ping"],
        "effects": ["sys.write", "sys.restart", "sys.drop", "sys.ping"],
        "reversibility": {
            "sys.write": {"kind": "reversible", "compensate": "sys.undo_write"},
            "sys.restart": {"kind": "confirmable", "confirm_within_ms": 60000},
            "sys.drop": {"kind": "irreversible"}
        },
        "health": [{
            "name": "db_up",
            "applet": "sys.ping",
            "expect": {"equals": {"pointer": "/ok", "value": true}},
            "timeout_ms": 1000,
            "interval_ms": 5000
        }],
        "recovery": {
            "unmatched": "rank",
            "rows": [
                {
                    "on": {"code": "temp_fail"},
                    "when_failing": "db_up",
                    "action": "restart_dep",
                    "effect": "sys.restart",
                    "retries": 2,
                    "backoff_ms": 500
                },
                {
                    "on": {"class": "timeout"},
                    "action": "flush_local",
                    "effect": "sys.write",
                    "retries": 2,
                    "backoff_ms": 100
                },
                {
                    "on": {"class": "resource_exhaust"},
                    "action": "wipe_cache",
                    "effect": "sys.drop",
                    "retries": 1
                },
                {
                    "on": {"class": "io_error"},
                    "action": "ping_probe",
                    "effect": "sys.ping",
                    "retries": 1
                }
            ]
        }
    }))
    .expect("fixture contract deserializes");
    contract.validate().expect("fixture contract validates");
    contract
}

#[test]
fn deterministic_ranking_scores_reversibility_preconditions_blast_radius_and_penalties() {
    let policy = RecoveryRankingPolicy::new(
        Unmatched::Rank,
        vec![
            confirmable_action(
                "restart_bus",
                BlastRadius::Service,
                &["bus_up"],
                &[FaultClass::Failure],
                &[FaultCode::Unavailable],
            ),
            reversible_action(
                "reconnect_dep",
                BlastRadius::Dependency,
                &["dep_up"],
                &[FaultClass::Failure],
                &[FaultCode::Unavailable],
            ),
            reversible_action(
                "clear_local_state",
                BlastRadius::Local,
                &["dep_up"],
                &[FaultClass::Failure],
                &[],
            ),
            RecoveryActionSpec {
                name: "wipe_disk".to_owned(),
                effect: Some("sys.wipe".to_owned()),
                reversibility: ActionReversibility::Irreversible,
                precondition_probes: Vec::new(),
                fault_classes: vec![FaultClass::Failure],
                fault_codes: Vec::new(),
                blast_radius: BlastRadius::System,
                retries_remaining: 1,
                backoff_ms: 0,
            },
        ],
    );

    let mut context = FailureContext::for_fault(Fault {
        class: FaultClass::Failure,
        code: Some(FaultCode::Unavailable),
    });
    context
        .probe_states
        .insert("dep_up".to_owned(), ProbeState::Failing);
    context
        .probe_states
        .insert("bus_up".to_owned(), ProbeState::Passing);

    let first = rank_recovery_actions(&policy, &context, None);
    let second = rank_recovery_actions(&policy, &context, None);
    assert_eq!(first, second, "ranking must be strictly deterministic");
    assert_eq!(first.status, RankingStatus::Ranked);
    assert_eq!(first.decided_by, Decider::Policy);
    assert_eq!(first.reason, RankingReason::DeterministicRank);
    // reconnect_dep: rev=40, pre=25+20=45, blast=20 => 105
    // clear_local_state: rev=40, pre=25+15=40, blast=30 => 110
    // restart_bus: rev=20, pre=0+20=20, blast=10 => 50
    assert_eq!(first.selected_action.as_deref(), Some("clear_local_state"));
    let names: Vec<&str> = first.ranked.iter().map(|r| r.action.as_str()).collect();
    assert_eq!(names, ["clear_local_state", "reconnect_dep", "restart_bus"]);
    assert_eq!(first.ranked[0].score.reversibility_score, 40);
    assert_eq!(first.ranked[0].score.precondition_score, 40);
    assert_eq!(first.ranked[0].score.blast_radius_score, 30);
    assert_eq!(first.ranked[0].score.total_score, 110);
    assert_eq!(
        first.eligible_labels,
        [
            "clear_local_state",
            "reconnect_dep",
            "restart_bus",
            ESCALATE
        ]
    );
    assert!(first
        .excluded_actions
        .iter()
        .any(|entry| entry.action == "wipe_disk" && entry.reason == ExclusionReason::Irreversible));

    // A prior failed attempt penalizes clear_local_state by 15 (110 -> 95),
    // promoting reconnect_dep (105) to the top deterministically.
    context.tried.push(TriedAction {
        action: "clear_local_state".to_owned(),
        outcome: "failed".to_owned(),
    });
    let after_failure = rank_recovery_actions(&policy, &context, None);
    assert_eq!(
        after_failure.selected_action.as_deref(),
        Some("reconnect_dep")
    );
    let penalized = after_failure
        .ranked
        .iter()
        .find(|entry| entry.action == "clear_local_state")
        .expect("clear_local_state remains ranked");
    assert_eq!(penalized.score.tried_penalty, 15);
    assert_eq!(penalized.score.total_score, 95);
}

#[test]
fn undeclared_and_unsafe_actions_can_never_be_selected() {
    let mut exhausted = reversible_action(
        "exhausted_action",
        BlastRadius::Local,
        &[],
        &[FaultClass::Failure],
        &[],
    );
    exhausted.retries_remaining = 0;

    let policy = RecoveryRankingPolicy::new(
        Unmatched::Rank,
        vec![
            reversible_action(
                "safe_restart",
                BlastRadius::Service,
                &[],
                &[FaultClass::Failure],
                &[],
            ),
            exhausted,
            RecoveryActionSpec {
                name: "wipe_cache".to_owned(),
                effect: Some("sys.drop".to_owned()),
                reversibility: ActionReversibility::Irreversible,
                precondition_probes: Vec::new(),
                fault_classes: Vec::new(),
                fault_codes: Vec::new(),
                blast_radius: BlastRadius::System,
                retries_remaining: 3,
                backoff_ms: 0,
            },
            RecoveryActionSpec {
                name: "mystery_action".to_owned(),
                effect: Some("sys.ping".to_owned()),
                reversibility: ActionReversibility::Undeclared,
                precondition_probes: Vec::new(),
                fault_classes: Vec::new(),
                fault_codes: Vec::new(),
                blast_radius: BlastRadius::Local,
                retries_remaining: 3,
                backoff_ms: 0,
            },
            reversible_action(ESCALATE, BlastRadius::Local, &[], &[], &[]),
        ],
    );
    let context = FailureContext::for_fault(Fault {
        class: FaultClass::Failure,
        code: None,
    });

    for forbidden in [
        "rm_rf_root",
        "wipe_cache",
        "mystery_action",
        "exhausted_action",
    ] {
        let hint = FaultHint::new(FaultCode::Unavailable, 95).with_suggested_action(forbidden, 99);
        let decision = rank_recovery_actions(&policy, &context, Some(&hint));
        assert_eq!(decision.status, RankingStatus::Escalated, "{forbidden}");
        assert_eq!(decision.decided_by, Decider::Model, "{forbidden}");
        assert_eq!(decision.reason, RankingReason::OutOfSet, "{forbidden}");
        assert_eq!(decision.selected_action.as_deref(), Some(ESCALATE));
        assert_eq!(decision.eligible_labels, ["safe_restart", ESCALATE]);
        assert_eq!(
            decision.refused_advisory_action.as_ref().map(|r| r.reason),
            Some(Reason::OutOfSet)
        );
    }

    let reasons: BTreeMap<&str, ExclusionReason> = rank_recovery_actions(&policy, &context, None)
        .excluded_actions
        .into_iter()
        .map(|entry| {
            let key = match entry.action.as_str() {
                "wipe_cache" => "wipe_cache",
                "mystery_action" => "mystery_action",
                "exhausted_action" => "exhausted_action",
                "escalate" => "escalate",
                other => panic!("unexpected excluded action {other}"),
            };
            (key, entry.reason)
        })
        .collect();
    assert_eq!(reasons["wipe_cache"], ExclusionReason::Irreversible);
    assert_eq!(
        reasons["mystery_action"],
        ExclusionReason::UndeclaredReversibility
    );
    assert_eq!(
        reasons["exhausted_action"],
        ExclusionReason::RetriesExhausted
    );
    assert_eq!(reasons["escalate"], ExclusionReason::ReservedName);
}

#[test]
fn secrets_are_redacted_before_truncation_hashing_and_advisory_hints() {
    let policy = RecoveryRankingPolicy::new(
        Unmatched::Rank,
        vec![reversible_action(
            "restart_dep",
            BlastRadius::Dependency,
            &[],
            &[FaultClass::Failure],
            &[FaultCode::Unavailable],
        )],
    );
    let token = "ghp_0123456789abcdefghij0123456789";
    let literal = "super-secret-literal-998877";
    let email = "operator@example.org";
    let ipv4 = "10.20.30.40";

    // Place the token right across the 2048-byte tail boundary before redaction.
    let prefix = "x".repeat(3000);
    let suffix = "y".repeat(2020);
    let stderr_with_boundary_token =
        format!("{prefix}{token}{suffix} literal={literal} contact={email} host={ipv4}");

    let mut context = FailureContext::for_fault(Fault {
        class: FaultClass::Failure,
        code: None,
    });
    context.stderr_tail = stderr_with_boundary_token;
    context.last_events = vec![format!("probe failed for {email} using {literal}")];
    context.tried = vec![TriedAction {
        action: "restart_dep".to_owned(),
        outcome: format!("auth error with {token}"),
    }];
    context.redact_literals = vec![literal.to_owned()];

    let (bundle, redactions) = redact_failure_context(&context);
    assert!(
        redactions >= 4,
        "expected multiple redactions, got {redactions}"
    );
    assert!(bundle.stderr_tail.len() <= STDERR_TAIL_LIMIT);
    for secret in [token, "0123456789", literal, email, ipv4] {
        assert!(
            !bundle.stderr_tail.contains(secret),
            "stderr leaked {secret:?}"
        );
        assert!(
            bundle.last_events.iter().all(|e| !e.contains(secret)),
            "event leaked {secret:?}"
        );
        assert!(
            bundle.tried.iter().all(|t| !t.outcome.contains(secret)),
            "tried outcome leaked {secret:?}"
        );
    }

    let hint = FaultHint::new(FaultCode::Unavailable, 88)
        .with_rationale(format!("saw {literal} from {ipv4} via {token}"))
        .with_suggested_action(format!("exec_{literal}"), 99);
    let decision = rank_recovery_actions(&policy, &context, Some(&hint));
    let serialized = serde_json::to_string(&decision).expect("decision serializes");
    for secret in [token, "0123456789", literal, email, ipv4] {
        assert!(
            !serialized.contains(secret),
            "serialized decision leaked {secret:?}: {serialized}"
        );
    }
    assert!(decision.fault_hint_accepted);
    assert!(decision.evidence_sha256.is_some());
    assert!(decision.redaction_count >= 6);

    let json_report = render_recovery_dry_run_json(&policy, &context, Some(&hint));
    let text_report = render_recovery_dry_run_text(&policy, &context, Some(&hint));
    for secret in [token, "0123456789", literal, email, ipv4] {
        assert!(!json_report.to_string().contains(secret));
        assert!(!text_report.contains(secret));
    }
}

#[test]
fn fault_hint_thresholds_and_non_replacement_of_explicit_code() {
    let policy = RecoveryRankingPolicy::new(
        Unmatched::Rank,
        vec![
            reversible_action(
                "hint_match",
                BlastRadius::Service,
                &[],
                &[],
                &[FaultCode::NoInput],
            ),
            reversible_action(
                "explicit_match",
                BlastRadius::Service,
                &[],
                &[],
                &[FaultCode::TempFail],
            ),
        ],
    );

    // Below threshold 80 -> accepted=false, no advisory bonus.
    let low_hint = FaultHint::new(
        FaultCode::NoInput,
        DEFAULT_FAULT_HINT_MINIMUM_CONFIDENCE - 1,
    );
    assert!(!low_hint.accepted);
    let generic_ctx = FailureContext::for_fault(Fault {
        class: FaultClass::Failure,
        code: None,
    });
    let low_decision = rank_recovery_actions(&policy, &generic_ctx, Some(&low_hint));
    assert!(!low_decision.fault_hint_accepted);
    assert_eq!(
        low_decision.selected_action.as_deref(),
        Some("explicit_match")
    );

    // At threshold 80 on generic failure -> accepted=true, advisory bonus picks hint_match.
    let ok_hint = FaultHint::new(FaultCode::NoInput, DEFAULT_FAULT_HINT_MINIMUM_CONFIDENCE);
    assert!(ok_hint.accepted);
    let ok_decision = rank_recovery_actions(&policy, &generic_ctx, Some(&ok_hint));
    assert!(ok_decision.fault_hint_accepted);
    assert_eq!(ok_decision.selected_action.as_deref(), Some("hint_match"));

    // Explicit recorded code TempFail is never replaced by an accepted NoInput hint.
    let explicit_ctx = FailureContext::for_fault(Fault {
        class: FaultClass::Failure,
        code: Some(FaultCode::TempFail),
    });
    let explicit_decision = rank_recovery_actions(&policy, &explicit_ctx, Some(&ok_hint));
    assert!(explicit_decision.fault_hint_accepted);
    assert_eq!(
        explicit_decision.selected_action.as_deref(),
        Some("explicit_match")
    );

    // Spoofed accepted=true with confidence 150 must fail closed.
    let mut spoofed = FaultHint::new(FaultCode::NoInput, 150);
    spoofed.accepted = true;
    let spoofed_decision = rank_recovery_actions(&policy, &generic_ctx, Some(&spoofed));
    assert!(!spoofed_decision.fault_hint_accepted);

    // Advisory action at default minimum (85) is selected; at 84 escalates.
    let at_min = FaultHint::new(FaultCode::NoInput, 90)
        .with_suggested_action("hint_match", DEFAULT_MINIMUM_CONFIDENCE);
    let chosen = rank_recovery_actions(&policy, &generic_ctx, Some(&at_min));
    assert_eq!(chosen.status, RankingStatus::Ranked);
    assert_eq!(chosen.decided_by, Decider::Model);
    assert_eq!(chosen.reason, RankingReason::ModelChoice);
    assert_eq!(chosen.selected_action.as_deref(), Some("hint_match"));

    let below_min = FaultHint::new(FaultCode::NoInput, 90)
        .with_suggested_action("hint_match", DEFAULT_MINIMUM_CONFIDENCE - 1);
    let escalated = rank_recovery_actions(&policy, &generic_ctx, Some(&below_min));
    assert_eq!(escalated.status, RankingStatus::Escalated);
    assert_eq!(escalated.decided_by, Decider::Model);
    assert_eq!(escalated.reason, RankingReason::BelowMinimum);
    assert_eq!(escalated.selected_action.as_deref(), Some(ESCALATE));
}

#[test]
fn fault_injection_fixtures_cover_table_win_unmatched_and_loop_guards() {
    let contract = fixture_contract();
    let policy: &RecoveryPolicy = contract.recovery.as_ref().expect("recovery policy");
    let ranking_policy = RecoveryRankingPolicy::from_contract(&contract, policy, &BTreeMap::new());

    // 1. Dependency down: matching row wins when db_up is failing.
    let mut dep_down = FailureContext::for_fault(Fault {
        class: FaultClass::Failure,
        code: Some(FaultCode::TempFail),
    });
    dep_down
        .probe_states
        .insert("db_up".to_owned(), ProbeState::Failing);
    let dep_decision = rank_recovery_actions(&ranking_policy, &dep_down, None);
    assert_eq!(dep_decision.status, RankingStatus::TableMatched);
    assert_eq!(dep_decision.decided_by, Decider::Policy);
    assert_eq!(dep_decision.table_row, Some(0));
    assert_eq!(dep_decision.selected_action.as_deref(), Some("restart_dep"));

    // 2. Bus restart: unmatched fault ranks only declared safe actions (excludes
    //    irreversible wipe_cache and undeclared ping_probe).
    let bus_restart = FailureContext::for_fault(Fault {
        class: FaultClass::TransportError,
        code: None,
    });
    let bus_decision = rank_recovery_actions(&ranking_policy, &bus_restart, None);
    assert_eq!(bus_decision.status, RankingStatus::Ranked);
    assert_eq!(
        bus_decision.eligible_labels,
        ["flush_local", "restart_dep", ESCALATE]
    );
    assert_eq!(bus_decision.selected_action.as_deref(), Some("flush_local"));

    // 3. Device vanished: after two failed ranked actions, escalate without model.
    let mut device_vanished = FailureContext::for_fault(Fault {
        class: FaultClass::SpawnError,
        code: None,
    });
    device_vanished.incident_state.record_failed_action();
    device_vanished.incident_state.record_failed_action();
    let guarded = rank_recovery_actions(
        &ranking_policy,
        &device_vanished,
        Some(&FaultHint::new(FaultCode::NotFound, 95).with_suggested_action("flush_local", 99)),
    );
    assert_eq!(guarded.status, RankingStatus::Escalated);
    assert_eq!(guarded.decided_by, Decider::Policy);
    assert_eq!(guarded.reason, RankingReason::TwoFailedActions);
    assert_eq!(guarded.selected_action.as_deref(), Some(ESCALATE));
    assert_eq!(guarded.failed_actions, 2);

    // 4. Second model decision in the same incident is refused by the loop guard.
    let mut already_decided = FailureContext::for_fault(Fault {
        class: FaultClass::SpawnError,
        code: None,
    });
    already_decided.incident_state.mark_decided();
    let second = rank_recovery_actions(&ranking_policy, &already_decided, None);
    assert_eq!(second.status, RankingStatus::Escalated);
    assert_eq!(second.decided_by, Decider::Policy);
    assert_eq!(second.reason, RankingReason::AlreadyDecided);
}

#[test]
fn doctor_dry_run_renders_structured_json_and_text_reports() {
    let contract = fixture_contract();
    let policy = contract.recovery.as_ref().expect("recovery policy");
    let ranking_policy = RecoveryRankingPolicy::from_contract(&contract, policy, &BTreeMap::new());
    let context = FailureContext::for_fault(Fault {
        class: FaultClass::TransportError,
        code: None,
    });

    let dry_run = run_recovery_dry_run(&ranking_policy, &context, None);
    assert!(dry_run.dry_run);
    assert_eq!(dry_run.selected_action.as_deref(), Some("flush_local"));

    let check = recovery_dry_run_check(&ranking_policy, &context, None);
    assert_eq!(check.id, RECOVERY_DRY_RUN_ID);
    assert_eq!(check.status, Status::Ok);
    assert!(check.detail.contains("flush_local"));
    assert!(check.detail.contains("decided_by=policy"));

    let json_report = render_recovery_dry_run_json(&ranking_policy, &context, None);
    assert_eq!(json_report["protocol"], RECOVERY_PROTOCOL);
    assert_eq!(json_report["dry_run"], true);
    assert_eq!(json_report["check"]["id"], RECOVERY_DRY_RUN_ID);
    assert_eq!(json_report["decision"]["dry_run"], true);
    assert_eq!(json_report["decision"]["selected_action"], "flush_local");

    let text_report = render_recovery_dry_run_text(&ranking_policy, &context, None);
    assert!(text_report.contains(RECOVERY_DRY_RUN_ID));
    assert!(text_report.contains("eligible_labels: flush_local, restart_dep, escalate"));
    assert!(text_report.contains("excluded `wipe_cache`: irreversible"));
    assert!(text_report.contains("excluded `ping_probe`: undeclared_reversibility"));
    assert!(text_report.contains("evidence_sha256:"));

    // Unmatched fail policy reports warn check cleanly.
    let fail_policy = RecoveryRankingPolicy::new(Unmatched::Fail, Vec::new());
    let fail_check = recovery_dry_run_check(&fail_policy, &context, None);
    assert_eq!(fail_check.status, Status::Warn);
    assert!(fail_check.remedy.is_some());
}

#[test]
fn success_path_skips_ranking_with_zero_work_and_dry_run_skipped() {
    let policy = RecoveryRankingPolicy::new(
        Unmatched::Rank,
        vec![reversible_action(
            "restart_dep",
            BlastRadius::Dependency,
            &[],
            &[FaultClass::Failure],
            &[FaultCode::Unavailable],
        )],
    );
    let mut context = FailureContext::success();
    // Even if noisy stderr or hints are attached, fault == None short-circuits immediately.
    context.stderr_tail = "ghp_0123456789abcdefghij0123456789".to_owned();
    let hint = FaultHint::new(FaultCode::Unavailable, 99).with_suggested_action("restart_dep", 99);

    for _ in 0..10_000 {
        let decision = rank_recovery_actions(&policy, &context, Some(&hint));
        assert_eq!(decision.status, RankingStatus::SkippedOnSuccess);
        assert_eq!(decision.reason, RankingReason::SuccessPath);
        assert_eq!(decision.decided_by, Decider::Policy);
        assert!(decision.selected_action.is_none());
        assert!(decision.ranked.is_empty());
        assert!(decision.eligible_labels.is_empty());
        assert!(decision.evidence_sha256.is_none());
        assert!(decision.redacted_stderr_tail.is_none());
        assert_eq!(decision.redaction_count, 0);
        assert!(!decision.fault_hint_accepted);
        assert!(decision.fault_hint.is_none());
    }

    let check = recovery_dry_run_check(&policy, &context, None);
    assert_eq!(check.id, RECOVERY_DRY_RUN_ID);
    assert_eq!(check.status, Status::Skipped);
}
