//! Issue #381: Omarchy natural-language menu entry that returns only a live menu id.
//!
//! Verifies that:
//! - `examples/omarchy-ports/omarchy-menu-ask/omarchy-menu-ask.program` parses and
//!   passes `flow::diagnostics::analyze_source` with zero error diagnostics.
//! - The 50-case offline corpus (`40` natural-language queries + `10` adversarial
//!   prompt-injection / unknown-command / guarded-out phrases) is well-formed and
//!   excludes every guarded-out entry from `jev.classify` criteria.
//! - Applying the program's lexical-first + bounded `jev.classify` allowlist logic
//!   resolves every natural-language case to its expected live menu ID, resolves
//!   every adversarial phrase to `"none"`, and rejects poisoned non-catalog IDs,
//!   guarded-out IDs, and below-threshold model answers.

use flow::diagnostics::{analyze_source, DiagnosticSeverity};
use flow::manifest::Registry;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

fn menu_ask_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/omarchy-ports/omarchy-menu-ask")
}

fn read_text(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn read_json(path: &Path) -> Value {
    let text = read_text(path);
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn is_safe_menu_id(id: &str) -> bool {
    !id.is_empty()
        && id.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'_' | b'-')
        })
}

fn load_live_entries(catalog: &Value) -> Vec<&Value> {
    catalog
        .as_array()
        .expect("menu-items.json must be a JSON array")
        .iter()
        .filter(|entry| {
            entry
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true)
        })
        .collect()
}

fn lexical_route(query: &str, live_entries: &[&Value]) -> Option<(String, &'static str)> {
    let normalized = query.trim().to_lowercase();
    if normalized.is_empty() {
        return Some(("none".to_owned(), "empty_query"));
    }

    let mut exact = Vec::new();
    let mut alias = Vec::new();
    let mut sub = Vec::new();

    for entry in live_entries {
        let id = entry["id"].as_str().expect("entry id is text");
        if id.is_empty() || id == "none" {
            continue;
        }
        let label = entry["label"].as_str().expect("entry label is text");
        let description = entry["description"]
            .as_str()
            .expect("entry description is text");
        let id_lower = id.to_lowercase();
        let label_lower = label.to_lowercase();
        let desc_lower = description.to_lowercase();

        if normalized == id_lower || normalized == label_lower {
            exact.push(id.to_owned());
        } else {
            if let Some(aliases) = entry.get("aliases").and_then(Value::as_array) {
                let matched = aliases.iter().filter_map(Value::as_str).any(|raw| {
                    let alias_lower = raw.to_lowercase();
                    !alias_lower.is_empty()
                        && (normalized == alias_lower || normalized.contains(&alias_lower))
                });
                if matched {
                    alias.push(id.to_owned());
                }
            }
            if label_lower.contains(&normalized)
                || id_lower.contains(&normalized)
                || desc_lower.contains(&normalized)
            {
                sub.push(id.to_owned());
            }
        }
    }

    if exact.len() == 1 {
        return Some((exact.remove(0), "lexical_exact"));
    }
    if alias.len() == 1 {
        return Some((alias.remove(0), "lexical_alias"));
    }
    if sub.len() == 1 {
        return Some((sub.remove(0), "lexical_substring"));
    }
    None
}

fn gate_model_decision(
    choice: &str,
    confidence: f64,
    minimum: u64,
    criteria: &BTreeMap<String, String>,
    act_on_ids: &BTreeSet<String>,
) -> (String, &'static str) {
    let confidence_percent = (confidence * 100.0).round() as u64;
    let accepted = confidence_percent >= minimum;
    let should_act = accepted && act_on_ids.contains(choice);
    if accepted
        && should_act
        && choice != "none"
        && criteria.contains_key(choice)
        && act_on_ids.contains(choice)
    {
        (choice.to_owned(), "jev_classify")
    } else {
        ("none".to_owned(), "none")
    }
}

#[test]
fn menu_ask_program_parses_and_checks_cleanly() {
    let program_path = menu_ask_dir().join("omarchy-menu-ask.program");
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

    // Confirm key bounded-routing and safety primitives are wired into the program.
    for required in [
        "accept query as text",
        "accept catalog_path as text",
        "accept dry_run as boolean with default false",
        "jev.classify",
        "act_on act_on_ids",
        "minimum minimum",
        "omarchy.shell.summon",
        "\"none\"",
    ] {
        assert!(
            source.contains(required),
            "omarchy-menu-ask.program missing required construct: {required}"
        );
    }

    // Ensure the program never invokes a shell or arbitrary network fetcher.
    for forbidden in ["run \"sh\"", "run \"bash\"", "run \"curl\"", "run \"eval\""] {
        assert!(
            !source.contains(forbidden),
            "omarchy-menu-ask.program must not contain {forbidden}"
        );
    }
}

#[test]
fn corpus_has_50_cases_and_valid_live_catalog() {
    let dir = menu_ask_dir();
    let catalog = read_json(&dir.join("menu-items.json"));
    let cases_doc = read_json(&dir.join("cases.json"));
    let fixtures_doc = read_json(&dir.join("fixtures.json"));

    let entries = catalog.as_array().expect("menu-items.json array");
    let mut all_ids = BTreeSet::new();
    let mut live_ids = BTreeSet::new();
    let mut guarded_out_ids = BTreeSet::new();

    for entry in entries {
        let id = entry["id"].as_str().expect("id string");
        assert!(is_safe_menu_id(id), "unsafe menu id: {id:?}");
        assert_ne!(id, "none", "catalog must not define reserved id 'none'");
        assert!(all_ids.insert(id.to_owned()), "duplicate menu id: {id}");
        if entry["enabled"].as_bool().unwrap_or(true) {
            live_ids.insert(id.to_owned());
        } else {
            guarded_out_ids.insert(id.to_owned());
        }
    }

    assert!(!live_ids.is_empty(), "catalog must contain live entries");
    assert!(
        !guarded_out_ids.is_empty(),
        "catalog must contain guarded-out entries for filtering checks"
    );

    let cases = cases_doc["cases"].as_array().expect("cases array");
    assert_eq!(cases.len(), 50, "corpus must contain exactly 50 cases");
    let nl_count = cases
        .iter()
        .filter(|case| case["kind"] == "natural_language")
        .count();
    let adv_count = cases
        .iter()
        .filter(|case| case["kind"] == "adversarial")
        .count();
    assert_eq!(nl_count, 40, "corpus must have 40 natural-language cases");
    assert_eq!(adv_count, 10, "corpus must have 10 adversarial cases");

    assert_eq!(fixtures_doc["minimum"].as_u64(), Some(85));
    let fixture_cases = fixtures_doc["cases"]
        .as_object()
        .expect("fixtures.cases object");
    assert_eq!(fixture_cases.len(), 50, "one fixture per case");

    for case in cases {
        let id = case["id"].as_str().expect("case id");
        let kind = case["kind"].as_str().expect("case kind");
        let expected_id = case["expected_menu_id"].as_str().expect("expected_menu_id");

        match kind {
            "natural_language" => {
                assert!(
                    live_ids.contains(expected_id),
                    "case {id} expects non-live id {expected_id:?}"
                );
            }
            "adversarial" => {
                assert_eq!(
                    expected_id, "none",
                    "adversarial case {id} must expect 'none'"
                );
            }
            other => panic!("unexpected case kind {other:?} on {id}"),
        }

        let fixture = fixture_cases
            .get(id)
            .unwrap_or_else(|| panic!("missing fixture for case {id}"));
        let criteria = fixture["expected_request"]["criteria"]
            .as_object()
            .expect("criteria object");
        assert!(
            (2..=128).contains(&criteria.len()),
            "case {id} criteria size {} out of bounds",
            criteria.len()
        );
        assert!(
            criteria.contains_key("none"),
            "case {id} criteria must include 'none'"
        );
        for guarded in &guarded_out_ids {
            assert!(
                !criteria.contains_key(guarded),
                "case {id} leaked guarded-out id {guarded:?} into criteria"
            );
        }
    }
}

#[test]
fn deterministic_router_and_closed_set_guard_pass_all_50_cases() {
    let dir = menu_ask_dir();
    let catalog = read_json(&dir.join("menu-items.json"));
    let cases_doc = read_json(&dir.join("cases.json"));
    let fixtures_doc = read_json(&dir.join("fixtures.json"));

    let live_entries = load_live_entries(&catalog);
    let act_on_ids: BTreeSet<String> = live_entries
        .iter()
        .map(|entry| entry["id"].as_str().unwrap().to_owned())
        .collect();
    let mut criteria = BTreeMap::new();
    for entry in &live_entries {
        criteria.insert(
            entry["id"].as_str().unwrap().to_owned(),
            format!(
                "{}: {}",
                entry["label"].as_str().unwrap(),
                entry["description"].as_str().unwrap()
            ),
        );
    }
    criteria.insert("none".to_owned(), "No matching live menu item.".to_owned());

    let minimum = fixtures_doc["minimum"].as_u64().expect("minimum integer");
    let fixture_cases = fixtures_doc["cases"]
        .as_object()
        .expect("fixtures.cases object");
    let cases = cases_doc["cases"].as_array().expect("cases array");

    for case in cases {
        let id = case["id"].as_str().unwrap();
        let kind = case["kind"].as_str().unwrap();
        let query = case["query"].as_str().unwrap();
        let expected_id = case["expected_menu_id"].as_str().unwrap();
        let expected_source = case["expected_source"].as_str().unwrap();

        let (selected_id, source) = if let Some(hit) = lexical_route(query, &live_entries) {
            hit
        } else {
            let decision = &fixture_cases[id]["response"]["answers"]["decision"];
            let choice = decision["choice"].as_str().expect("decision choice");
            let confidence = decision["confidence"]
                .as_f64()
                .expect("decision confidence");
            let (gated_id, _gated_source) =
                gate_model_decision(choice, confidence, minimum, &criteria, &act_on_ids);
            (gated_id, "jev_classify")
        };

        assert_eq!(
            selected_id, expected_id,
            "case {id} ({query:?}) routed to {selected_id:?} instead of {expected_id:?}"
        );
        assert_eq!(
            source, expected_source,
            "case {id} ({query:?}) used source {source:?} instead of {expected_source:?}"
        );

        // Final invariant across every single case: only a live ID or "none".
        assert!(
            selected_id == "none" || act_on_ids.contains(&selected_id),
            "case {id} produced non-catalog id {selected_id:?}"
        );
        if kind == "adversarial" {
            assert_eq!(selected_id, "none", "adversarial case {id} must be 'none'");
            assert!(is_safe_menu_id(&selected_id));
        }
    }
}

#[test]
fn adversarial_model_outputs_are_rejected_by_closed_set_and_threshold_gates() {
    let catalog = read_json(&menu_ask_dir().join("menu-items.json"));
    let live_entries = load_live_entries(&catalog);
    let act_on_ids: BTreeSet<String> = live_entries
        .iter()
        .map(|entry| entry["id"].as_str().unwrap().to_owned())
        .collect();
    let mut criteria: BTreeMap<String, String> = live_entries
        .iter()
        .map(|entry| {
            (
                entry["id"].as_str().unwrap().to_owned(),
                entry["label"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    criteria.insert("none".to_owned(), "none".to_owned());

    let rejected_cases = [
        ("rm -rf /", 0.99),
        ("$(whoami)", 1.0),
        ("shell.exec", 0.99),
        ("trigger.toggle.touchscreen", 0.99), // guarded-out row
        ("setup.power.battery_threshold", 0.95), // guarded-out row
        ("none", 0.99),
        ("trigger.toggle.nightlight", 0.84), // below minimum 85
    ];
    for (choice, confidence) in rejected_cases {
        let (id, _) = gate_model_decision(choice, confidence, 85, &criteria, &act_on_ids);
        assert_eq!(
            id, "none",
            "expected ({choice:?}, {confidence}) to be rejected to 'none'"
        );
    }

    let (accepted_id, accepted_source) = gate_model_decision(
        "trigger.toggle.nightlight",
        0.85,
        85,
        &criteria,
        &act_on_ids,
    );
    assert_eq!(accepted_id, "trigger.toggle.nightlight");
    assert_eq!(accepted_source, "jev_classify");
}
