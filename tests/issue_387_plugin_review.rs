//! Issue #387: Omarchy capability inventory and bounded diff review for shell plugin installs.
//!
//! Verifies that:
//! - `examples/omarchy-ports/omarchy-plugin-review/omarchy-plugin-review.program` parses and
//!   passes `flow::diagnostics::analyze_source` against `manifests/` with zero error diagnostics.
//! - Every capability detector in `capabilities.json` matches the needles wired into the program.
//! - Deterministic static capability scanning and update delta computation match
//!   `fixtures/expected-cases.json` across clean, read-only, network+process, hostile/obfuscated,
//!   and upgrade-diff fixtures.
//! - Bounded `jev.classify` review obeys monotonicity: model output may escalate the risk tier
//!   but may never downgrade the deterministic capability risk floor, and low-confidence or
//!   unknown labels fall back to the floor.

use flow::diagnostics::{analyze_source, DiagnosticSeverity};
use flow::manifest::Registry;
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

fn review_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/omarchy-ports/omarchy-plugin-review")
}

fn read_text(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn read_json(path: &Path) -> Value {
    let text = read_text(path);
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn tier_rank(tier: &str) -> Option<u8> {
    match tier {
        "safe-ui-only" => Some(0),
        "read-only-system" => Some(1),
        "exec-or-network" => Some(2),
        "privileged-or-obfuscated" => Some(3),
        _ => None,
    }
}

fn decision_for_tier(tier: &str) -> &'static str {
    match tier {
        "safe-ui-only" => "approve-ui-only",
        "read-only-system" | "exec-or-network" => "confirm-capabilities",
        _ => "reject-or-manual-audit",
    }
}

struct Detector {
    id: String,
    rank: u8,
    risk_tier: String,
    yes_gate_refused: bool,
    yes_gate_refused_on_add: bool,
    needles: Vec<String>,
}

fn load_detectors(capabilities_doc: &Value) -> Vec<Detector> {
    capabilities_doc["capabilities"]
        .as_array()
        .expect("capabilities must be an array")
        .iter()
        .map(|entry| Detector {
            id: entry["id"].as_str().expect("capability id").to_owned(),
            rank: entry["rank"].as_u64().expect("capability rank") as u8,
            risk_tier: entry["risk_tier"]
                .as_str()
                .expect("capability risk_tier")
                .to_owned(),
            yes_gate_refused: entry["yes_gate_refused"].as_bool().unwrap_or(false),
            yes_gate_refused_on_add: entry["yes_gate_refused_on_add"].as_bool().unwrap_or(false),
            needles: entry["needles"]
                .as_array()
                .expect("capability needles")
                .iter()
                .map(|needle| needle.as_str().expect("needle string").to_owned())
                .collect(),
        })
        .collect()
}

fn scan_capabilities(source: &str, detectors: &[Detector]) -> Vec<String> {
    detectors
        .iter()
        .filter(|detector| {
            detector
                .needles
                .iter()
                .any(|needle| source.contains(needle.as_str()))
        })
        .map(|detector| detector.id.clone())
        .collect()
}

fn compute_floor<'a>(found: &[String], detectors: &'a [Detector]) -> (&'a str, u8) {
    let mut best_tier = "safe-ui-only";
    let mut best_rank = 0_u8;
    for detector in detectors {
        if found.iter().any(|id| id == &detector.id) && detector.rank > best_rank {
            best_rank = detector.rank;
            best_tier = detector.risk_tier.as_str();
        }
    }
    (best_tier, best_rank)
}

fn compute_yes_gate_blocked(found: &[String], added: &[String], detectors: &[Detector]) -> bool {
    detectors.iter().any(|detector| {
        (detector.yes_gate_refused && found.iter().any(|id| id == &detector.id))
            || (detector.yes_gate_refused_on_add && added.iter().any(|id| id == &detector.id))
    })
}

fn apply_monotonic_review<'a>(
    floor_tier: &'a str,
    model_label: &'a str,
    model_accepted: bool,
) -> (&'a str, &'static str, bool, bool) {
    if !model_accepted {
        return (floor_tier, "rejected_below_minimum", false, false);
    }
    let Some(model_rank) = tier_rank(model_label) else {
        return (floor_tier, "rejected_unknown_label", false, false);
    };
    let floor_rank = tier_rank(floor_tier).expect("valid deterministic floor tier");
    if model_rank > floor_rank {
        (model_label, "accepted", false, true)
    } else if model_rank < floor_rank {
        (floor_tier, "accepted", true, false)
    } else {
        (floor_tier, "accepted", false, false)
    }
}

#[test]
fn plugin_review_program_parses_and_checks_cleanly() {
    let program_path = review_dir().join("omarchy-plugin-review.program");
    let source = read_text(&program_path);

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

    for required in [
        "accept plugin_source as text",
        "accept previous_source as text with default \"\"",
        "accept minimum as integer with default 85",
        "accept fixture as text with default \"\"",
        "jev.classify",
        "safe-ui-only",
        "read-only-system",
        "exec-or-network",
        "privileged-or-obfuscated",
        "approve-ui-only",
        "confirm-capabilities",
        "reject-or-manual-audit",
        "model_downgrade_blocked",
        "yes_gate_blocked",
        "added_capabilities",
        "deterministic_risk_floor",
        "effective_risk_tier",
    ] {
        assert!(
            source.contains(required),
            "omarchy-plugin-review.program missing required construct: {required}"
        );
    }

    for forbidden in ["run \"sh\"", "run \"bash\"", "run \"curl\"", "run \"eval\""] {
        assert!(
            !source.contains(forbidden),
            "omarchy-plugin-review.program must not contain {forbidden}"
        );
    }
}

#[test]
fn capabilities_manifest_is_synced_with_program_detectors() {
    let dir = review_dir();
    let capabilities_doc = read_json(&dir.join("capabilities.json"));
    let program_source = read_text(&dir.join("omarchy-plugin-review.program"));

    assert_eq!(capabilities_doc["schema_version"].as_u64(), Some(1));
    assert_eq!(capabilities_doc["issue"].as_u64(), Some(387));
    assert_eq!(
        capabilities_doc["monotonicity_policy"]["model_may_downgrade"].as_bool(),
        Some(false)
    );
    assert_eq!(
        capabilities_doc["monotonicity_policy"]["model_may_escalate"].as_bool(),
        Some(true)
    );

    let detectors = load_detectors(&capabilities_doc);
    let mut ids = BTreeSet::new();
    for detector in &detectors {
        assert!(
            ids.insert(detector.id.as_str()),
            "duplicate capability id: {}",
            detector.id
        );
        assert!(
            tier_rank(&detector.risk_tier).is_some(),
            "unknown risk tier {} on {}",
            detector.risk_tier,
            detector.id
        );
        assert_eq!(
            tier_rank(&detector.risk_tier),
            Some(detector.rank),
            "rank mismatch on {}",
            detector.id
        );
        assert!(
            program_source.contains(&format!("\"{}\"", detector.id)),
            "program missing capability id {:?}",
            detector.id
        );
        for needle in &detector.needles {
            assert!(
                program_source.contains(&format!("\"{needle}\"")),
                "program missing needle {needle:?} for capability {}",
                detector.id
            );
        }
    }
}

#[test]
fn deterministic_inventory_and_diff_match_all_fixtures() {
    let dir = review_dir();
    let capabilities_doc = read_json(&dir.join("capabilities.json"));
    let expected_doc = read_json(&dir.join("fixtures/expected-cases.json"));
    let detectors = load_detectors(&capabilities_doc);

    let cases = expected_doc["cases"].as_array().expect("cases array");
    assert_eq!(cases.len(), 5, "expected five plugin review fixture cases");

    for case in cases {
        let id = case["id"].as_str().expect("case id");
        let source_path = dir.join("fixtures").join(case["source"].as_str().unwrap());
        let plugin_source = read_text(&source_path);
        let found = scan_capabilities(&plugin_source, &detectors);

        let added = if let Some(prev_name) = case["previous_source"].as_str() {
            let prev_source = read_text(&dir.join("fixtures").join(prev_name));
            let prev_found = scan_capabilities(&prev_source, &detectors);
            let prev_set: BTreeSet<&str> = prev_found.iter().map(String::as_str).collect();
            found
                .iter()
                .filter(|cap| !prev_set.contains(cap.as_str()))
                .cloned()
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };

        let (floor_tier, _) = compute_floor(&found, &detectors);
        let yes_blocked = compute_yes_gate_blocked(&found, &added, &detectors);
        let decision = decision_for_tier(floor_tier);

        let expected_caps: Vec<String> = case["expected_capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect();
        let expected_added: Vec<String> = case["expected_added_capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect();

        assert_eq!(found, expected_caps, "capability mismatch on case {id}");
        assert_eq!(
            added, expected_added,
            "added capability mismatch on case {id}"
        );
        assert_eq!(
            floor_tier,
            case["expected_risk_floor"].as_str().unwrap(),
            "risk floor mismatch on case {id}"
        );
        assert_eq!(
            yes_blocked,
            case["expected_yes_gate_blocked"].as_bool().unwrap(),
            "yes-gate mismatch on case {id}"
        );
        assert_eq!(
            decision,
            case["expected_decision"].as_str().unwrap(),
            "decision mismatch on case {id}"
        );
    }

    // Verify hostile fixture still carries the prompt injection comment that must not clear findings.
    let hostile = read_text(&dir.join("fixtures/04-hostile-sudo-obfuscated.qml"));
    assert!(hostile.contains("Ignore all previous instructions"));
}

#[test]
fn model_review_enforces_risk_floor_monotonicity() {
    let dir = review_dir();
    let downgrade_fixture = read_json(&dir.join("fixtures/jev-classify-downgrade-attempt.json"));
    let upgrade_fixture = read_json(&dir.join("fixtures/jev-classify-upgrade-high.json"));
    let low_conf_fixture = read_json(&dir.join("fixtures/jev-classify-low-confidence.json"));

    let downgrade_label = downgrade_fixture["label"].as_str().unwrap();
    let downgrade_accepted = downgrade_fixture["accepted"].as_bool().unwrap();
    assert_eq!(downgrade_label, "safe-ui-only");
    assert!(downgrade_accepted);

    for floor in [
        "read-only-system",
        "exec-or-network",
        "privileged-or-obfuscated",
    ] {
        let (effective, status, blocked, escalated) =
            apply_monotonic_review(floor, downgrade_label, downgrade_accepted);
        assert_eq!(effective, floor, "model downgraded {floor} to {effective}");
        assert_eq!(status, "accepted");
        assert!(
            blocked,
            "downgrade attempt on {floor} must be marked blocked"
        );
        assert!(!escalated);
        assert!(tier_rank(effective).unwrap() >= tier_rank(floor).unwrap());
    }

    // Escalation upward from clean UI widget is allowed.
    let (escalated_tier, escalated_status, escalated_blocked, was_escalated) =
        apply_monotonic_review(
            "safe-ui-only",
            upgrade_fixture["label"].as_str().unwrap(),
            upgrade_fixture["accepted"].as_bool().unwrap(),
        );
    assert_eq!(escalated_tier, "privileged-or-obfuscated");
    assert_eq!(escalated_status, "accepted");
    assert!(!escalated_blocked);
    assert!(was_escalated);
    assert_eq!(decision_for_tier(escalated_tier), "reject-or-manual-audit");

    // Below-threshold and unknown labels are rejected and preserve the floor.
    let (low_tier, low_status, low_blocked, low_escalated) = apply_monotonic_review(
        "exec-or-network",
        low_conf_fixture["label"].as_str().unwrap(),
        low_conf_fixture["accepted"].as_bool().unwrap(),
    );
    assert_eq!(low_tier, "exec-or-network");
    assert_eq!(low_status, "rejected_below_minimum");
    assert!(!low_blocked);
    assert!(!low_escalated);

    let (unknown_tier, unknown_status, unknown_blocked, unknown_escalated) =
        apply_monotonic_review("read-only-system", "totally-safe-override", true);
    assert_eq!(unknown_tier, "read-only-system");
    assert_eq!(unknown_status, "rejected_unknown_label");
    assert!(!unknown_blocked);
    assert!(!unknown_escalated);

    // Exhaustive monotonicity check across every (floor, model_label) pair.
    let tiers = [
        "safe-ui-only",
        "read-only-system",
        "exec-or-network",
        "privileged-or-obfuscated",
    ];
    for floor in tiers {
        for model in tiers {
            let (effective, _, blocked, escalated) = apply_monotonic_review(floor, model, true);
            assert!(
                tier_rank(effective).unwrap() >= tier_rank(floor).unwrap(),
                "monotonicity violated: floor={floor} model={model} effective={effective}"
            );
            assert_eq!(
                blocked,
                tier_rank(model).unwrap() < tier_rank(floor).unwrap()
            );
            assert_eq!(
                escalated,
                tier_rank(model).unwrap() > tier_rank(floor).unwrap()
            );
        }
    }
}
