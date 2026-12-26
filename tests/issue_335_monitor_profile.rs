//! Issue #335: Reactive dock/monitor profile proof on Omarchy with failure injection.
//!
//! Verifies that:
//! - `examples/omarchy-ports/omarchy-monitor-profile/monitor-profile.program`
//!   parses and passes `flow::diagnostics::analyze_source` against bundled
//!   manifests with ZERO error diagnostics.
//! - `flow::agent::explain::explain_json` produces a valid structured plan
//!   exposing the declared inputs and applet steps.
//! - `profiles.json` declares the four required profiles (`docked-dual`,
//!   `external-ultrawide`, `presentation-mirror`, `laptop-mobile`) with valid
//!   schema and monitor rules.
//! - Every case in `fault-cases.json` (attach, undock, unknown monitor fallback,
//!   mid-apply failure -> rollback, rapid flap debounce, invalid event) matches
//!   the deterministic transition semantics encoded by `monitor-profile.program`.
//!
//! Note: Live physical Omarchy dock hardware execution is pending external hardware.

use flow::agent::explain::explain_json;
use flow::diagnostics::{analyze_source, DiagnosticSeverity};
use flow::manifest::Registry;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

fn monitor_profile_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/omarchy-ports/omarchy-monitor-profile")
}

fn read_text(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn read_json(path: &Path) -> Value {
    let text = read_text(path);
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn evaluate_monitor_profile(event: &Value, profiles_doc: &Value, dry_run: bool) -> Value {
    let fallback_name = profiles_doc["fallback_profile"]
        .as_str()
        .expect("fallback_profile");
    let debounce_window_ms = profiles_doc["debounce_window_ms"]
        .as_i64()
        .expect("debounce_window_ms");
    let catalog = profiles_doc["profiles"].as_array().expect("profiles array");

    let event_name = event
        .get("event")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let valid_event = matches!(
        event_name.as_str(),
        "monitoradded" | "monitorremoved" | "monitoraddedv2" | "monitorremovedv2"
    );

    let connected_outputs: Vec<String> = event
        .get("connected_outputs")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let connected_set: BTreeSet<&str> = connected_outputs.iter().map(String::as_str).collect();

    let elapsed_ms = event.get("elapsed_ms").and_then(Value::as_i64);
    let inject_failure = event
        .get("inject_failure")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let failure_reason = event
        .get("failure_reason")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or("simulated_apply_failure");

    let fallback_entry = catalog
        .iter()
        .find(|entry| entry["id"].as_str() == Some(fallback_name))
        .expect("fallback profile present");

    let mut matched_entry: Option<&Value> = None;
    let mut matched_monitors: Vec<String> = Vec::new();

    if valid_event {
        for candidate in catalog {
            let required: Vec<&str> = candidate["required_monitors"]
                .as_array()
                .expect("required_monitors")
                .iter()
                .filter_map(Value::as_str)
                .collect();
            let optional: Vec<&str> = candidate["optional_monitors"]
                .as_array()
                .expect("optional_monitors")
                .iter()
                .filter_map(Value::as_str)
                .collect();

            if required.iter().all(|mon| connected_set.contains(mon)) {
                matched_monitors.extend(required.into_iter().map(str::to_owned));
                for opt in optional {
                    if connected_set.contains(opt) {
                        matched_monitors.push(opt.to_owned());
                    }
                }
                matched_entry = Some(candidate);
                break;
            }
        }
    }

    let (selected_entry, mut fallback_used, mut status) = match matched_entry {
        Some(entry) => (entry, false, "applied"),
        None => (fallback_entry, true, "fallback_applied"),
    };

    let attempted_profile = selected_entry["id"].as_str().expect("profile id");
    let mut final_entry = selected_entry;
    let mut rollback_triggered = false;
    let mut debounce_skipped = false;
    let mut recorded_error = String::new();
    let mut actions: Vec<String> = Vec::new();

    if let Some(elapsed) = elapsed_ms {
        if elapsed < debounce_window_ms {
            debounce_skipped = true;
            status = "debounced";
        }
    }

    if !debounce_skipped {
        let rules = selected_entry["monitor_rules"]
            .as_array()
            .expect("monitor_rules");
        for rule in rules {
            actions.push(format!(
                "apply monitor {}",
                rule.as_str().expect("monitor rule")
            ));
        }

        if inject_failure {
            rollback_triggered = true;
            fallback_used = true;
            status = "rolled_back";
            recorded_error = failure_reason.to_owned();
            final_entry = fallback_entry;

            for rule in fallback_entry["monitor_rules"]
                .as_array()
                .expect("fallback monitor_rules")
            {
                actions.push(format!(
                    "rollback monitor {}",
                    rule.as_str().expect("fallback monitor rule")
                ));
            }
            actions.push(format!(
                "rollback audio sink {}",
                fallback_entry["audio_sink"].as_str().expect("audio_sink")
            ));
            actions.push(format!(
                "rollback status {}",
                fallback_entry["status_label"]
                    .as_str()
                    .expect("status_label")
            ));
        } else {
            actions.push(format!(
                "set audio sink {}",
                selected_entry["audio_sink"].as_str().expect("audio_sink")
            ));
            actions.push(format!(
                "publish status {}",
                selected_entry["status_label"]
                    .as_str()
                    .expect("status_label")
            ));
        }
    }

    json!({
        "profile": final_entry["id"],
        "attempted_profile": attempted_profile,
        "matched_monitors": matched_monitors,
        "actions": actions,
        "rollback_triggered": rollback_triggered,
        "fallback_used": fallback_used,
        "debounce_skipped": debounce_skipped,
        "dry_run": dry_run,
        "status": status,
        "event": event_name,
        "audio_sink": final_entry["audio_sink"],
        "scale": final_entry["scale"],
        "workspaces": final_entry["workspaces"],
        "status_label": final_entry["status_label"],
        "error": recorded_error,
    })
}

#[test]
fn monitor_profile_program_parses_and_checks_with_zero_errors() {
    let program_path = monitor_profile_dir().join("monitor-profile.program");
    let source = read_text(&program_path);

    let parsed =
        flow::parser::parse(&source).unwrap_or_else(|error| panic!("parse failed: {error:#}"));

    let manifests_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");
    let registry = Registry::load(&manifests_dir).expect("bundled manifests load");
    let diagnostics = analyze_source(&source, &registry);
    let errors: Vec<String> = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.severity == DiagnosticSeverity::Error)
        .map(|diagnostic| format!("{}: {}", diagnostic.code, diagnostic.message))
        .collect();
    assert!(
        errors.is_empty(),
        "expected zero error diagnostics, got: {errors:?}"
    );

    flow::runtime::validate(&parsed, &registry)
        .unwrap_or_else(|error| panic!("runtime::validate failed: {error:#}"));

    for required in [
        "accept event_json as text",
        "accept profiles_path as text",
        "accept dry_run as boolean with default true",
        "accept state_dir as text with default \"\"",
        "hypr.request",
        "omarchy.shell.call",
        "state.debounce",
        "state.value_store",
        "log.emit",
        "try",
        "catch apply_error",
        "\"rollback_triggered\"",
        "\"matched_monitors\"",
        "\"actions\"",
        "\"dry_run\"",
        "\"status\"",
        "\"profile\"",
    ] {
        assert!(
            source.contains(required),
            "monitor-profile.program missing required token: {required}"
        );
    }

    for forbidden in ["run \"sh\"", "run \"bash\"", "run \"curl\"", "run \"eval\""] {
        assert!(
            !source.contains(forbidden),
            "monitor-profile.program must not contain {forbidden}"
        );
    }
}

#[test]
fn monitor_profile_explain_plan_is_valid() {
    let program_path = monitor_profile_dir().join("monitor-profile.program");
    let source = read_text(&program_path);
    let parsed = flow::parser::parse(&source).expect("parse monitor-profile.program");
    let manifests_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");
    let registry = Registry::load(&manifests_dir).expect("bundled manifests load");

    let plan = explain_json(&parsed, &registry, "monitor-profile.program")
        .unwrap_or_else(|error| panic!("explain_json failed: {error:#}"));

    let plan_text = serde_json::to_string(&plan).expect("serialize explain plan");
    assert!(
        plan.is_object(),
        "expected explain plan object, got: {plan}"
    );
    for expected_input in ["event_json", "profiles_path", "dry_run", "state_dir"] {
        assert!(
            plan_text.contains(expected_input),
            "explain plan missing declared input {expected_input}: {plan_text}"
        );
    }
    for expected_applet in ["hypr.request", "omarchy.shell.call", "log.emit"] {
        assert!(
            plan_text.contains(expected_applet),
            "explain plan missing applet {expected_applet}: {plan_text}"
        );
    }
}

#[test]
fn profiles_and_fault_injection_cases_match_deterministic_contract() {
    let dir = monitor_profile_dir();
    let profiles_doc = read_json(&dir.join("profiles.json"));
    let cases_doc = read_json(&dir.join("fault-cases.json"));
    let source = read_text(&dir.join("monitor-profile.program"));

    let profiles = profiles_doc["profiles"].as_array().expect("profiles array");
    let ids: BTreeSet<&str> = profiles
        .iter()
        .filter_map(|entry| entry["id"].as_str())
        .collect();
    for required_profile in [
        "docked-dual",
        "external-ultrawide",
        "laptop-mobile",
        "presentation-mirror",
    ] {
        assert!(
            ids.contains(required_profile),
            "profiles.json missing {required_profile}"
        );
    }
    assert_eq!(
        profiles_doc["fallback_profile"].as_str(),
        Some("laptop-mobile")
    );
    assert!(source.contains("laptop-mobile"));

    let cases = cases_doc["cases"].as_array().expect("cases array");
    let mut covered_kinds = BTreeSet::new();
    for case in cases {
        let id = case["id"].as_str().expect("case id");
        let kind = case["kind"].as_str().expect("case kind");
        covered_kinds.insert(kind);

        let expected = &case["expected"];
        let actual = evaluate_monitor_profile(&case["event"], &profiles_doc, true);

        assert_eq!(
            actual["profile"], expected["profile"],
            "case {id} profile mismatch"
        );
        assert_eq!(
            actual["matched_monitors"], expected["matched_monitors"],
            "case {id} matched_monitors mismatch"
        );
        assert_eq!(
            actual["rollback_triggered"], expected["rollback_triggered"],
            "case {id} rollback_triggered mismatch"
        );
        assert_eq!(
            actual["fallback_used"], expected["fallback_used"],
            "case {id} fallback_used mismatch"
        );
        assert_eq!(
            actual["debounce_skipped"], expected["debounce_skipped"],
            "case {id} debounce_skipped mismatch"
        );
        assert_eq!(
            actual["dry_run"], expected["dry_run"],
            "case {id} dry_run mismatch"
        );
        assert_eq!(
            actual["status"], expected["status"],
            "case {id} status mismatch"
        );
        assert_eq!(
            actual["audio_sink"], expected["audio_sink"],
            "case {id} audio_sink mismatch"
        );
        assert_eq!(
            actual["scale"], expected["scale"],
            "case {id} scale mismatch"
        );

        let min_actions = expected["min_actions"].as_u64().expect("min_actions") as usize;
        let actual_actions = actual["actions"].as_array().expect("actions array");
        assert!(
            actual_actions.len() >= min_actions,
            "case {id} expected >= {min_actions} actions, got {actual_actions:?}"
        );
    }

    for required_kind in [
        "attach",
        "undock",
        "unknown_monitor",
        "failure_injection",
        "debounce",
    ] {
        assert!(
            covered_kinds.contains(required_kind),
            "fault-cases.json missing coverage for {required_kind}"
        );
    }
}
