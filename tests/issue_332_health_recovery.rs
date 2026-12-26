//! Integration tests for health-probe evaluation, report aggregation, and
//! deterministic recovery loop execution (issue #332).

use flow::contracts::health::{
    evaluate_probe_output, execute_recovery_loop, run_health_probes, Fault, FaultClass, FaultCode,
    HealthProbe, ProbeExpectation, ProbeInvocationError, ProbeInvocationOutput, ProbeState,
    RecoveryDecisionRecord, RecoveryInvoker, RecoveryOutcome, RecoveryPolicy,
};
use flow::contracts::AppletContract;
use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};

fn make_probe(name: &str, expect: ProbeExpectation, timeout_ms: u64) -> HealthProbe {
    HealthProbe {
        name: name.to_owned(),
        applet: "sys.probe".to_owned(),
        arguments: serde_json::Map::new(),
        expect,
        timeout_ms,
        interval_ms: 30_000,
    }
}

fn db_probe() -> HealthProbe {
    make_probe(
        "db_up",
        ProbeExpectation::Equals {
            pointer: "/service/state".to_owned(),
            value: json!("up"),
        },
        5_000,
    )
}

fn queue_probe() -> HealthProbe {
    make_probe(
        "queue_depth",
        ProbeExpectation::Present {
            pointer: "/metrics/depth".to_owned(),
        },
        5_000,
    )
}

fn test_contract(recovery: Value) -> AppletContract {
    let contract: AppletContract = serde_json::from_value(json!({
        "version": 1,
        "capabilities": ["sys.write", "sys.drop", "sys.restart", "sys.ping"],
        "effects": ["sys.write", "sys.drop", "sys.restart", "sys.ping"],
        "reversibility": {
            "sys.write": {"kind": "reversible", "compensate": "sys.undo_write"},
            "sys.restart": {"kind": "confirmable", "confirm_within_ms": 60000},
            "sys.drop": {"kind": "irreversible"}
        },
        "health": [
            {
                "name": "db_up",
                "applet": "sys.probe",
                "expect": {"equals": {"pointer": "/service/state", "value": "up"}},
                "timeout_ms": 5000,
                "interval_ms": 30000
            },
            {
                "name": "queue_depth",
                "applet": "sys.probe",
                "expect": {"present": {"pointer": "/metrics/depth"}},
                "timeout_ms": 5000,
                "interval_ms": 30000
            }
        ],
        "recovery": recovery,
    }))
    .expect("valid contract JSON");
    contract.validate().expect("contract validates");
    contract
}

fn policy_of(contract: &AppletContract) -> &RecoveryPolicy {
    contract
        .recovery
        .as_ref()
        .expect("contract declares recovery policy")
}

fn temp_fail() -> Fault {
    Fault {
        class: FaultClass::Failure,
        code: Some(FaultCode::TempFail),
    }
}

fn timeout_fault() -> Fault {
    Fault {
        class: FaultClass::Timeout,
        code: None,
    }
}

struct ScriptedInvoker {
    probe_results: BTreeMap<String, VecDeque<Result<ProbeInvocationOutput, ProbeInvocationError>>>,
    action_results: VecDeque<Result<(), Fault>>,
    action_calls: Vec<(String, usize, u32, u64)>,
    probe_calls: Vec<String>,
}

impl ScriptedInvoker {
    fn new() -> Self {
        Self {
            probe_results: BTreeMap::new(),
            action_results: VecDeque::new(),
            action_calls: Vec::new(),
            probe_calls: Vec::new(),
        }
    }

    fn push_probe(
        &mut self,
        name: &str,
        result: Result<ProbeInvocationOutput, ProbeInvocationError>,
    ) {
        self.probe_results
            .entry(name.to_owned())
            .or_default()
            .push_back(result);
    }

    fn push_action(&mut self, result: Result<(), Fault>) {
        self.action_results.push_back(result);
    }
}

impl RecoveryInvoker for ScriptedInvoker {
    fn run_probe(
        &mut self,
        probe: &HealthProbe,
    ) -> Result<ProbeInvocationOutput, ProbeInvocationError> {
        self.probe_calls.push(probe.name.clone());
        let queue = self
            .probe_results
            .get_mut(&probe.name)
            .expect("scripted probe configured");
        if queue.len() > 1 {
            queue.pop_front().expect("non-empty queue")
        } else {
            queue.front().cloned().expect("at least one scripted reply")
        }
    }

    fn run_action(
        &mut self,
        action: &str,
        row: usize,
        attempt: u32,
        backoff_ms: u64,
    ) -> Result<(), Fault> {
        self.action_calls
            .push((action.to_owned(), row, attempt, backoff_ms));
        self.action_results.pop_front().unwrap_or(Ok(()))
    }
}

#[test]
fn evaluate_equals_matches_scalars_and_rfc6901_escaped_pointers() {
    let probe = make_probe(
        "escaped",
        ProbeExpectation::Equals {
            pointer: "/a~1b/c~0d".to_owned(),
            value: json!(true),
        },
        1_000,
    );
    let eval = evaluate_probe_output(&probe, &json!({"a/b": {"c~d": true}}));
    assert_eq!(eval.state, ProbeState::Passing);
    assert_eq!(eval.pointer, "/a~1b/c~0d");
    assert!(eval.detail.contains("equals true"), "{}", eval.detail);

    let root_probe = make_probe(
        "root_num",
        ProbeExpectation::Equals {
            pointer: "".to_owned(),
            value: json!(42),
        },
        1_000,
    );
    let root_eval = evaluate_probe_output(&root_probe, &json!(42));
    assert_eq!(root_eval.state, ProbeState::Passing);
}

#[test]
fn evaluate_equals_reports_missing_value_and_type_mismatches() {
    let probe = make_probe(
        "count_ok",
        ProbeExpectation::Equals {
            pointer: "/status/code".to_owned(),
            value: json!(200),
        },
        1_000,
    );

    let missing = evaluate_probe_output(&probe, &json!({"status": {}}));
    assert_eq!(missing.state, ProbeState::Failing);
    assert!(missing.detail.contains("missing"), "{}", missing.detail);

    let value_mismatch = evaluate_probe_output(&probe, &json!({"status": {"code": 503}}));
    assert_eq!(value_mismatch.state, ProbeState::Failing);
    assert!(
        value_mismatch.detail.contains("503") && value_mismatch.detail.contains("200"),
        "{}",
        value_mismatch.detail
    );

    let type_mismatch = evaluate_probe_output(&probe, &json!({"status": {"code": "200"}}));
    assert_eq!(type_mismatch.state, ProbeState::Failing);
    assert!(
        type_mismatch.detail.contains("type string")
            && type_mismatch.detail.contains("expected number"),
        "{}",
        type_mismatch.detail
    );
}

#[test]
fn evaluate_present_handles_present_null_and_missing_paths() {
    let probe = queue_probe();

    let present = evaluate_probe_output(&probe, &json!({"metrics": {"depth": 0}}));
    assert_eq!(present.state, ProbeState::Passing);
    assert!(present.detail.contains("present"), "{}", present.detail);

    let present_null = evaluate_probe_output(&probe, &json!({"metrics": {"depth": null}}));
    assert_eq!(present_null.state, ProbeState::Passing);
    assert!(
        present_null.detail.contains("null"),
        "{}",
        present_null.detail
    );

    let missing = evaluate_probe_output(&probe, &json!({"metrics": {}}));
    assert_eq!(missing.state, ProbeState::Failing);
    assert!(missing.detail.contains("missing"), "{}", missing.detail);
}

#[test]
fn evaluate_invalid_pointer_or_non_scalar_literal_returns_unknown() {
    let bad_pointer = make_probe(
        "bad_ptr",
        ProbeExpectation::Present {
            pointer: "not_a_pointer".to_owned(),
        },
        1_000,
    );
    assert_eq!(
        evaluate_probe_output(&bad_pointer, &json!({"a": 1})).state,
        ProbeState::Unknown
    );

    let bad_escape = make_probe(
        "bad_esc",
        ProbeExpectation::Equals {
            pointer: "/a~2b".to_owned(),
            value: json!("ok"),
        },
        1_000,
    );
    assert_eq!(
        evaluate_probe_output(&bad_escape, &json!({})).state,
        ProbeState::Unknown
    );

    let non_scalar = make_probe(
        "bad_lit",
        ProbeExpectation::Equals {
            pointer: "/items".to_owned(),
            value: json!([1, 2]),
        },
        1_000,
    );
    assert_eq!(
        evaluate_probe_output(&non_scalar, &json!({"items": [1, 2]})).state,
        ProbeState::Unknown
    );
}

#[test]
fn run_health_probes_aggregates_passing_failing_timeout_error_and_unknown() {
    let probes = vec![
        db_probe(),
        queue_probe(),
        make_probe(
            "cache_up",
            ProbeExpectation::Equals {
                pointer: "/ready".to_owned(),
                value: json!(true),
            },
            100,
        ),
        make_probe(
            "slow_probe",
            ProbeExpectation::Equals {
                pointer: "/ok".to_owned(),
                value: json!(true),
            },
            50,
        ),
        make_probe(
            "ambiguous_probe",
            ProbeExpectation::Present {
                pointer: "/state".to_owned(),
            },
            1_000,
        ),
    ];

    let report = run_health_probes(&probes, |probe| match probe.name.as_str() {
        "db_up" => Ok(ProbeInvocationOutput {
            output: json!({"service": {"state": "up"}}),
            duration_ms: 12,
        }),
        "queue_depth" => Err(ProbeInvocationError::Timeout {
            message: "deadline exceeded".to_owned(),
            duration_ms: 5_000,
        }),
        "cache_up" => Err(ProbeInvocationError::Error {
            message: "connection refused".to_owned(),
            duration_ms: 8,
        }),
        "slow_probe" => Ok(ProbeInvocationOutput {
            output: json!({"ok": true}),
            duration_ms: 75,
        }),
        "ambiguous_probe" => Err(ProbeInvocationError::Unknown {
            message: "daemon starting".to_owned(),
            duration_ms: 3,
        }),
        other => panic!("unexpected probe {other}"),
    });

    assert!(!report.overall_healthy);
    assert_eq!(report.passing_count, 1);
    assert_eq!(report.failing_count, 3);
    assert_eq!(report.unknown_count, 1);
    assert_eq!(report.total_duration_ms, 5_098);

    let states = report.probe_states();
    assert_eq!(states.get("db_up"), Some(&ProbeState::Passing));
    assert_eq!(states.get("queue_depth"), Some(&ProbeState::Failing));
    assert_eq!(states.get("cache_up"), Some(&ProbeState::Failing));
    assert_eq!(states.get("slow_probe"), Some(&ProbeState::Failing));
    assert_eq!(states.get("ambiguous_probe"), Some(&ProbeState::Unknown));
    assert!(
        report.probes[3].details.contains("exceeded timeout_ms"),
        "{}",
        report.probes[3].details
    );
}

#[test]
fn run_health_probes_marks_report_healthy_only_when_all_pass() {
    let probes = vec![db_probe(), queue_probe()];
    let healthy = run_health_probes(&probes, |probe| match probe.name.as_str() {
        "db_up" => Ok(ProbeInvocationOutput {
            output: json!({"service": {"state": "up"}}),
            duration_ms: 10,
        }),
        "queue_depth" => Ok(ProbeInvocationOutput {
            output: json!({"metrics": {"depth": 4}}),
            duration_ms: 5,
        }),
        other => panic!("unexpected probe {other}"),
    });
    assert!(healthy.overall_healthy);
    assert_eq!(healthy.passing_count, 2);
    assert_eq!(healthy.failing_count, 0);
    assert_eq!(healthy.unknown_count, 0);
    assert_eq!(healthy.total_duration_ms, 15);
}

#[test]
fn recovery_loop_converges_after_retry_with_backoff_tracking() {
    let contract = test_contract(json!({
        "unmatched": "escalate",
        "rows": [
            {
                "on": {"code": "temp_fail"},
                "when_failing": "db_up",
                "action": "restart",
                "effect": "sys.restart",
                "retries": 3,
                "backoff_ms": 250
            }
        ]
    }));

    let mut invoker = ScriptedInvoker::new();
    // Initial check: db_up failing. After attempt 1: still failing. After attempt 2: passing.
    invoker.push_probe(
        "db_up",
        Ok(ProbeInvocationOutput {
            output: json!({"service": {"state": "down"}}),
            duration_ms: 10,
        }),
    );
    invoker.push_probe(
        "db_up",
        Ok(ProbeInvocationOutput {
            output: json!({"service": {"state": "starting"}}),
            duration_ms: 12,
        }),
    );
    invoker.push_probe(
        "db_up",
        Ok(ProbeInvocationOutput {
            output: json!({"service": {"state": "up"}}),
            duration_ms: 9,
        }),
    );
    invoker.push_probe(
        "queue_depth",
        Ok(ProbeInvocationOutput {
            output: json!({"metrics": {"depth": 1}}),
            duration_ms: 4,
        }),
    );
    invoker.push_action(Ok(()));
    invoker.push_action(Ok(()));

    let report = execute_recovery_loop(
        &contract,
        policy_of(&contract),
        &contract.health,
        temp_fail(),
        &mut invoker,
        5,
    );

    assert_eq!(
        report.outcome,
        RecoveryOutcome::Recovered { actions_taken: 2 }
    );
    assert_eq!(report.total_backoff_ms, 500);
    assert_eq!(report.attempts_by_row, BTreeMap::from([(0, 2)]));
    assert!(report.final_health.overall_healthy);
    assert_eq!(report.steps.len(), 2);
    assert_eq!(
        invoker.action_calls,
        vec![
            ("restart".to_owned(), 0, 1, 250),
            ("restart".to_owned(), 0, 2, 250),
        ]
    );
    // Initial check + 2 post-recovery checks (no redundant re-probe between steps).
    assert_eq!(invoker.probe_calls.len(), 6);
    assert!(matches!(
        &report.steps[0].decision,
        RecoveryDecisionRecord::Act {
            attempt: 1,
            backoff_ms: 250,
            action_fault: None,
            ..
        }
    ));
    assert!(matches!(
        &report.steps[1].decision,
        RecoveryDecisionRecord::Act {
            attempt: 2,
            backoff_ms: 250,
            action_fault: None,
            ..
        }
    ));
}

#[test]
fn recovery_loop_escalates_when_retries_are_exhausted() {
    let contract = test_contract(json!({
        "unmatched": "escalate",
        "rows": [
            {
                "on": {"code": "temp_fail"},
                "when_failing": "db_up",
                "action": "restart",
                "effect": "sys.restart",
                "retries": 2,
                "backoff_ms": 100
            }
        ]
    }));

    let mut invoker = ScriptedInvoker::new();
    invoker.push_probe(
        "db_up",
        Ok(ProbeInvocationOutput {
            output: json!({"service": {"state": "down"}}),
            duration_ms: 5,
        }),
    );
    invoker.push_probe(
        "queue_depth",
        Ok(ProbeInvocationOutput {
            output: json!({"metrics": {"depth": 1}}),
            duration_ms: 5,
        }),
    );

    let report = execute_recovery_loop(
        &contract,
        policy_of(&contract),
        &contract.health,
        temp_fail(),
        &mut invoker,
        10,
    );

    assert_eq!(
        report.outcome,
        RecoveryOutcome::Escalated {
            reason: "retries_exhausted".to_owned(),
            row: Some(0),
            action: Some("restart".to_owned()),
            effect: None,
            rank_candidates: Vec::new(),
            fault: temp_fail(),
        }
    );
    assert_eq!(report.total_backoff_ms, 200);
    assert_eq!(report.attempts_by_row, BTreeMap::from([(0, 2)]));
    assert_eq!(invoker.action_calls.len(), 2);
    assert!(!report.final_health.overall_healthy);
}

#[test]
fn recovery_loop_respects_when_failing_probe_precondition() {
    let contract = test_contract(json!({
        "unmatched": "escalate",
        "rows": [
            {
                "on": {"code": "temp_fail"},
                "when_failing": "db_up",
                "action": "restart",
                "effect": "sys.restart",
                "retries": 2,
                "backoff_ms": 100
            }
        ]
    }));

    // When db_up is Passing, the row requiring when_failing: db_up must NOT fire.
    let mut passing_invoker = ScriptedInvoker::new();
    passing_invoker.push_probe(
        "db_up",
        Ok(ProbeInvocationOutput {
            output: json!({"service": {"state": "up"}}),
            duration_ms: 5,
        }),
    );
    passing_invoker.push_probe(
        "queue_depth",
        Ok(ProbeInvocationOutput {
            output: json!({"metrics": {"depth": 1}}),
            duration_ms: 5,
        }),
    );

    let report = execute_recovery_loop(
        &contract,
        policy_of(&contract),
        &contract.health,
        temp_fail(),
        &mut passing_invoker,
        5,
    );
    assert!(passing_invoker.action_calls.is_empty());
    assert_eq!(
        report.outcome,
        RecoveryOutcome::Escalated {
            reason: "unmatched".to_owned(),
            row: None,
            action: None,
            effect: None,
            rank_candidates: Vec::new(),
            fault: temp_fail(),
        }
    );

    // When db_up is Unknown, the conservative guard also refuses to trigger when_failing.
    let mut unknown_invoker = ScriptedInvoker::new();
    unknown_invoker.push_probe(
        "db_up",
        Err(ProbeInvocationError::Unknown {
            message: "probe unavailable".to_owned(),
            duration_ms: 5,
        }),
    );
    unknown_invoker.push_probe(
        "queue_depth",
        Ok(ProbeInvocationOutput {
            output: json!({"metrics": {"depth": 1}}),
            duration_ms: 5,
        }),
    );

    let unknown_report = execute_recovery_loop(
        &contract,
        policy_of(&contract),
        &contract.health,
        temp_fail(),
        &mut unknown_invoker,
        5,
    );
    assert!(unknown_invoker.action_calls.is_empty());
    assert!(matches!(
        unknown_report.outcome,
        RecoveryOutcome::Escalated { ref reason, .. } if reason == "unmatched"
    ));
}

#[test]
fn recovery_loop_escalates_immediately_on_irreversible_or_undeclared_effects() {
    let irreversible_contract = test_contract(json!({
        "unmatched": "fail",
        "rows": [
            {
                "on": {"class": "timeout"},
                "action": "drop_data",
                "effect": "sys.drop",
                "retries": 3
            }
        ]
    }));
    let mut invoker = ScriptedInvoker::new();
    invoker.push_probe(
        "db_up",
        Ok(ProbeInvocationOutput {
            output: json!({"service": {"state": "down"}}),
            duration_ms: 5,
        }),
    );
    invoker.push_probe(
        "queue_depth",
        Ok(ProbeInvocationOutput {
            output: json!({"metrics": {"depth": 0}}),
            duration_ms: 5,
        }),
    );

    let report = execute_recovery_loop(
        &irreversible_contract,
        policy_of(&irreversible_contract),
        &irreversible_contract.health,
        timeout_fault(),
        &mut invoker,
        5,
    );
    assert!(invoker.action_calls.is_empty());
    assert_eq!(
        report.outcome,
        RecoveryOutcome::Escalated {
            reason: "irreversible".to_owned(),
            row: Some(0),
            action: Some("drop_data".to_owned()),
            effect: Some("sys.drop".to_owned()),
            rank_candidates: Vec::new(),
            fault: timeout_fault(),
        }
    );

    let undeclared_contract = test_contract(json!({
        "unmatched": "fail",
        "rows": [
            {
                "on": {"class": "timeout"},
                "action": "ping_once",
                "effect": "sys.ping",
                "retries": 2
            }
        ]
    }));
    let report = execute_recovery_loop(
        &undeclared_contract,
        policy_of(&undeclared_contract),
        &undeclared_contract.health,
        timeout_fault(),
        &mut invoker,
        5,
    );
    assert!(invoker.action_calls.is_empty());
    assert_eq!(
        report.outcome,
        RecoveryOutcome::Escalated {
            reason: "undeclared".to_owned(),
            row: Some(0),
            action: Some("ping_once".to_owned()),
            effect: Some("sys.ping".to_owned()),
            rank_candidates: Vec::new(),
            fault: timeout_fault(),
        }
    );
}

#[test]
fn recovery_loop_propagates_action_faults_and_honors_max_steps_and_fail_policy() {
    let contract = test_contract(json!({
        "unmatched": "fail",
        "rows": [
            {
                "on": {"code": "temp_fail"},
                "action": "restart",
                "effect": "sys.restart",
                "retries": 2,
                "backoff_ms": 50
            },
            {
                "on": {"class": "timeout"},
                "action": "escalate"
            }
        ]
    }));

    let mut invoker = ScriptedInvoker::new();
    invoker.push_probe(
        "db_up",
        Ok(ProbeInvocationOutput {
            output: json!({"service": {"state": "up"}}),
            duration_ms: 5,
        }),
    );
    invoker.push_probe(
        "queue_depth",
        Ok(ProbeInvocationOutput {
            output: json!({"metrics": {"depth": 1}}),
            duration_ms: 5,
        }),
    );
    invoker.push_action(Err(timeout_fault()));

    let report = execute_recovery_loop(
        &contract,
        policy_of(&contract),
        &contract.health,
        temp_fail(),
        &mut invoker,
        5,
    );
    assert_eq!(
        report.outcome,
        RecoveryOutcome::Escalated {
            reason: "declared".to_owned(),
            row: Some(1),
            action: None,
            effect: None,
            rank_candidates: Vec::new(),
            fault: timeout_fault(),
        }
    );
    assert!(matches!(
        &report.steps[0].decision,
        RecoveryDecisionRecord::Act {
            action_fault: Some(fault),
            ..
        } if *fault == timeout_fault()
    ));

    // max_steps = 0 stops without executing any recovery action.
    let zero_step = execute_recovery_loop(
        &contract,
        policy_of(&contract),
        &contract.health,
        temp_fail(),
        &mut invoker,
        0,
    );
    assert!(zero_step.steps.is_empty());
    assert!(matches!(
        zero_step.outcome,
        RecoveryOutcome::Escalated { ref reason, .. } if reason == "max_steps_exhausted"
    ));

    // Unmatched fault under unmatched: fail returns RecoveryOutcome::Failed.
    let usage_fault = Fault {
        class: FaultClass::Failure,
        code: Some(FaultCode::Usage),
    };
    let failed = execute_recovery_loop(
        &contract,
        policy_of(&contract),
        &contract.health,
        usage_fault,
        &mut invoker,
        5,
    );
    assert_eq!(
        failed.outcome,
        RecoveryOutcome::Failed {
            reason: "unmatched_fail".to_owned(),
            fault: usage_fault,
        }
    );
}

#[test]
fn recovery_and_health_reports_serialize_deterministically_to_json() {
    let contract = test_contract(json!({
        "unmatched": "escalate",
        "rows": [
            {
                "on": {"code": "temp_fail"},
                "when_failing": "db_up",
                "action": "restart",
                "effect": "sys.restart",
                "retries": 2,
                "backoff_ms": 150
            }
        ]
    }));

    let run_once = || {
        let mut invoker = ScriptedInvoker::new();
        invoker.push_probe(
            "db_up",
            Ok(ProbeInvocationOutput {
                output: json!({"service": {"state": "down"}}),
                duration_ms: 11,
            }),
        );
        invoker.push_probe(
            "db_up",
            Ok(ProbeInvocationOutput {
                output: json!({"service": {"state": "up"}}),
                duration_ms: 9,
            }),
        );
        invoker.push_probe(
            "queue_depth",
            Ok(ProbeInvocationOutput {
                output: json!({"metrics": {"depth": 2}}),
                duration_ms: 7,
            }),
        );
        invoker.push_action(Ok(()));

        execute_recovery_loop(
            &contract,
            policy_of(&contract),
            &contract.health,
            temp_fail(),
            &mut invoker,
            4,
        )
    };

    let first = serde_json::to_string(&run_once()).expect("serialize first run");
    let second = serde_json::to_string(&run_once()).expect("serialize second run");
    assert_eq!(first, second, "recovery loop JSON must be deterministic");

    let parsed: Value = serde_json::from_str(&first).expect("valid JSON");
    assert_eq!(parsed["outcome"]["outcome"], json!("recovered"));
    assert_eq!(parsed["total_backoff_ms"], json!(150));
    assert_eq!(parsed["final_health"]["overall_healthy"], json!(true));
    assert_eq!(
        parsed["steps"][0]["probes_before"]["overall_healthy"],
        json!(false)
    );
    assert_eq!(
        parsed["steps"][0]["probes_after"]["overall_healthy"],
        json!(true)
    );
}

#[test]
fn recovery_loop_reports_rank_required_and_fail_retry_exhaustion() {
    let rank_contract = test_contract(json!({
        "unmatched": "rank",
        "rows": [
            {
                "on": {"code": "temp_fail"},
                "action": "restart",
                "effect": "sys.restart",
                "retries": 1,
                "backoff_ms": 25
            }
        ]
    }));
    let mut invoker = ScriptedInvoker::new();
    invoker.push_probe(
        "db_up",
        Ok(ProbeInvocationOutput {
            output: json!({"service": {"state": "down"}}),
            duration_ms: 5,
        }),
    );
    invoker.push_probe(
        "queue_depth",
        Ok(ProbeInvocationOutput {
            output: json!({"metrics": {"depth": 1}}),
            duration_ms: 5,
        }),
    );

    let rank_report = execute_recovery_loop(
        &rank_contract,
        policy_of(&rank_contract),
        &rank_contract.health,
        temp_fail(),
        &mut invoker,
        5,
    );
    assert_eq!(
        rank_report.outcome,
        RecoveryOutcome::Escalated {
            reason: "rank_required".to_owned(),
            row: Some(0),
            action: Some("restart".to_owned()),
            effect: None,
            rank_candidates: Vec::new(),
            fault: temp_fail(),
        }
    );

    let unmatched_rank = execute_recovery_loop(
        &rank_contract,
        policy_of(&rank_contract),
        &rank_contract.health,
        Fault {
            class: FaultClass::Failure,
            code: Some(FaultCode::Usage),
        },
        &mut invoker,
        5,
    );
    assert_eq!(
        unmatched_rank.outcome,
        RecoveryOutcome::Escalated {
            reason: "rank_required".to_owned(),
            row: None,
            action: None,
            effect: None,
            rank_candidates: vec!["restart".to_owned()],
            fault: Fault {
                class: FaultClass::Failure,
                code: Some(FaultCode::Usage),
            },
        }
    );

    let fail_contract = test_contract(json!({
        "unmatched": "fail",
        "rows": [
            {
                "on": {"code": "temp_fail"},
                "action": "restart",
                "effect": "sys.restart",
                "retries": 1,
                "backoff_ms": 10
            }
        ]
    }));
    let fail_report = execute_recovery_loop(
        &fail_contract,
        policy_of(&fail_contract),
        &fail_contract.health,
        temp_fail(),
        &mut invoker,
        5,
    );
    assert_eq!(
        fail_report.outcome,
        RecoveryOutcome::Failed {
            reason: "retries_exhausted".to_owned(),
            fault: temp_fail(),
        }
    );
}
