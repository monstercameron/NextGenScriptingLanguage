//! Issue #255: verifies `docs/refinement-scorecard.json` schema, preserved
//! historical rounds, existence of cited repository evidence paths, and
//! alignment with `docs/language-quality-rubric.md`.

use serde_json::Value;
use std::collections::BTreeSet;
use std::path::Path;

const RUBRIC_DIMENSIONS: [(&str, u64); 12] = [
    ("Readability", 8),
    ("AI generation efficiency", 15),
    ("Declarative expressiveness", 12),
    ("Reactive programming", 10),
    ("Composability", 10),
    ("Type safety", 10),
    ("Error handling", 7),
    ("Scalability", 7),
    ("Determinism", 7),
    ("Security", 6),
    ("Developer experience", 5),
    ("Runtime efficiency", 3),
];

fn project() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn read_repo_file(relative: &str) -> String {
    std::fs::read_to_string(project().join(relative))
        .unwrap_or_else(|error| panic!("reading {relative}: {error}"))
}

fn load_scorecard() -> Value {
    let raw = read_repo_file("docs/refinement-scorecard.json");
    serde_json::from_str(&raw).expect("docs/refinement-scorecard.json must parse as valid JSON")
}

fn assert_dimensions_and_weights(round: &Value, label: &str) -> (f64, f64) {
    let dimensions = round["dimensions"]
        .as_array()
        .unwrap_or_else(|| panic!("{label}: dimensions must be an array"));
    assert_eq!(
        dimensions.len(),
        RUBRIC_DIMENSIONS.len(),
        "{label}: expected 12 rubric dimensions"
    );

    let mut weight_sum = 0_u64;
    let mut initial_sum = 0_u64;
    let mut final_sum = 0_u64;
    for (entry, (expected_name, expected_weight)) in dimensions.iter().zip(RUBRIC_DIMENSIONS) {
        let name = entry["name"]
            .as_str()
            .unwrap_or_else(|| panic!("{label}: dimension name must be a string"));
        assert_eq!(
            name, expected_name,
            "{label}: dimension name/order mismatch"
        );
        let weight = entry["weight_percent"]
            .as_u64()
            .unwrap_or_else(|| panic!("{label}/{name}: weight_percent must be an integer"));
        assert_eq!(
            weight, expected_weight,
            "{label}/{name}: unexpected weight_percent"
        );
        let initial = entry["initial_score"]
            .as_u64()
            .unwrap_or_else(|| panic!("{label}/{name}: initial_score must be an integer"));
        let final_score = entry["final_score"]
            .as_u64()
            .unwrap_or_else(|| panic!("{label}/{name}: final_score must be an integer"));
        assert!(initial <= 10, "{label}/{name}: initial_score out of 0..=10");
        assert!(
            final_score <= 10,
            "{label}/{name}: final_score out of 0..=10"
        );
        weight_sum += weight;
        initial_sum += initial * weight;
        final_sum += final_score * weight;
    }

    assert_eq!(weight_sum, 100, "{label}: weights must sum to 100");
    let expected_initial = initial_sum as f64 / 100.0;
    let expected_final = final_sum as f64 / 100.0;

    let recorded_initial = round["weighted_initial"]
        .as_f64()
        .unwrap_or_else(|| panic!("{label}: weighted_initial must be a number"));
    let recorded_final = round["weighted_final"]
        .as_f64()
        .unwrap_or_else(|| panic!("{label}: weighted_final must be a number"));
    assert!(
        (recorded_initial - expected_initial).abs() < 1e-9,
        "{label}: weighted_initial {recorded_initial} != computed {expected_initial}"
    );
    assert!(
        (recorded_final - expected_final).abs() < 1e-9,
        "{label}: weighted_final {recorded_final} != computed {expected_final}"
    );
    (recorded_initial, recorded_final)
}

fn assert_non_empty_string_array(value: &Value, label: &str) -> Vec<String> {
    let items = value
        .as_array()
        .unwrap_or_else(|| panic!("{label} must be an array"));
    assert!(!items.is_empty(), "{label} must not be empty");
    items
        .iter()
        .map(|item| {
            let text = item
                .as_str()
                .unwrap_or_else(|| panic!("{label} entries must be strings"));
            assert!(!text.trim().is_empty(), "{label} entries must not be blank");
            text.to_owned()
        })
        .collect()
}

fn extract_relative_markdown_links(markdown: &str) -> Vec<String> {
    let mut links = Vec::new();
    let mut in_fence = false;
    for line in markdown.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let mut rest = line;
        while let Some(open) = rest.find("](") {
            let after = &rest[open + 2..];
            let Some(close) = after.find(')') else {
                break;
            };
            let target = after[..close].split_whitespace().next().unwrap_or("");
            if !target.is_empty()
                && !target.starts_with("http://")
                && !target.starts_with("https://")
                && !target.starts_with('#')
            {
                let path_only = target.split('#').next().unwrap_or("");
                if !path_only.is_empty() {
                    links.push(path_only.to_owned());
                }
            }
            rest = &after[close + 1..];
        }
    }
    links
}

#[test]
fn scorecard_schema_and_weights_are_valid() {
    let scorecard = load_scorecard();
    for field in [
        "date",
        "release",
        "reviewer_model",
        "review_stage",
        "rubric",
        "scope_choice",
        "status",
    ] {
        let value = scorecard[field]
            .as_str()
            .unwrap_or_else(|| panic!("top-level {field} must be a string"));
        assert!(
            !value.trim().is_empty(),
            "top-level {field} must not be blank"
        );
    }
    assert_eq!(
        scorecard["review_stage"].as_str(),
        Some("pre_adversarial_neon_self_assessment")
    );
    assert_eq!(
        scorecard["rubric"].as_str(),
        Some("language-quality-rubric.md")
    );
    assert_eq!(
        scorecard["evidence_required_before_any_10"].as_bool(),
        Some(true)
    );
    assert!(
        scorecard["rounds"].as_u64().unwrap_or(0) >= 1,
        "rounds must be a positive integer"
    );

    let (weighted_initial, weighted_final) = assert_dimensions_and_weights(&scorecard, "current");
    assert!(
        (weighted_initial - 4.7).abs() < 1e-9,
        "current round must chain from 2026-10-18 weighted_final 4.7"
    );
    assert!(weighted_final >= weighted_initial && weighted_final < 8.0);

    for entry in scorecard["dimensions"].as_array().unwrap() {
        let name = entry["name"].as_str().unwrap();
        let score = entry["final_score"].as_u64().unwrap();
        assert!(
            score < 8,
            "{name}: pre-adversarial self-assessment must not claim 8+"
        );
    }

    let gates = assert_non_empty_string_array(
        &scorecard["pending_external_gates"],
        "pending_external_gates",
    );
    let combined_gates = gates.join(" ").to_ascii_lowercase();
    for required in ["omarchy", "aur", "flathub", "musl", "neon"] {
        assert!(
            combined_gates.contains(required),
            "pending_external_gates must mention {required}"
        );
    }
}

#[test]
fn scorecard_preserves_all_historical_rounds() {
    let scorecard = load_scorecard();
    let history = scorecard["history"]
        .as_array()
        .expect("history must be an array");
    assert!(
        history.len() >= 2,
        "history must preserve both 2026-10-13 and 2026-10-18 rounds"
    );

    let current_date = scorecard["date"].as_str().unwrap();
    let mut previous_date = "";
    for (index, round) in history.iter().enumerate() {
        let date = round["date"]
            .as_str()
            .unwrap_or_else(|| panic!("history[{index}].date must be a string"));
        assert!(
            date >= previous_date,
            "history dates must be in non-decreasing chronological order"
        );
        assert!(
            date < current_date,
            "history[{index}].date ({date}) must precede current date ({current_date})"
        );
        previous_date = date;
        assert_dimensions_and_weights(round, &format!("history[{index}] ({date})"));
        assert_eq!(
            round["evidence_required_before_any_10"].as_bool(),
            Some(true)
        );
    }

    let r0 = &history[0];
    assert_eq!(r0["date"].as_str(), Some("2026-10-13"));
    assert_eq!(r0["release"].as_str(), Some("execute 0.4.5"));
    assert_eq!(r0["reviewer_model"].as_str(), Some("gpt-6-luna"));
    assert_eq!(r0["tests_passed"].as_u64(), Some(142));
    assert_eq!(r0["known_regressions_resolved"].as_u64(), Some(5));
    assert!((r0["weighted_final"].as_f64().unwrap() - 4.12).abs() < 1e-9);

    let r1 = &history[1];
    assert_eq!(r1["date"].as_str(), Some("2026-10-18"));
    assert_eq!(r1["release"].as_str(), Some("4e27d85 (execute 0.9.0-rc.5)"));
    assert_eq!(
        r1["reviewer_model"].as_str(),
        Some("claude-opus-5-5 (independent subagent)")
    );
    assert!((r1["weighted_final"].as_f64().unwrap() - 4.7).abs() < 1e-9);
    let filed: BTreeSet<u64> = r1["issues_filed_this_round"]
        .as_array()
        .expect("history[1].issues_filed_this_round must be preserved")
        .iter()
        .map(|value| value.as_u64().expect("issue number must be integer"))
        .collect();
    let expected_filed: BTreeSet<u64> = (256..=263).collect();
    assert_eq!(filed, expected_filed);
    for entry in r1["dimensions"].as_array().unwrap() {
        let name = entry["name"].as_str().unwrap();
        assert_non_empty_string_array(&entry["evidence"], &format!("history[1]/{name}.evidence"));
    }
}

#[test]
fn scorecard_cited_evidence_paths_exist() {
    let scorecard = load_scorecard();
    let rubric_name = scorecard["rubric"].as_str().unwrap();
    assert!(
        project().join("docs").join(rubric_name).is_file(),
        "rubric file docs/{rubric_name} must exist"
    );

    let mut verified_count = 0_usize;
    for entry in scorecard["dimensions"].as_array().unwrap() {
        let name = entry["name"].as_str().unwrap();
        assert_non_empty_string_array(&entry["evidence"], &format!("{name}.evidence"));
        assert_non_empty_string_array(&entry["remaining_gaps"], &format!("{name}.remaining_gaps"));
        let paths = assert_non_empty_string_array(
            &entry["evidence_paths"],
            &format!("{name}.evidence_paths"),
        );
        for relative in paths {
            assert!(
                !relative.starts_with('/') && !relative.contains(".."),
                "{name}: evidence path must stay inside repository: {relative}"
            );
            assert!(
                project().join(&relative).is_file(),
                "{name}: cited evidence path does not exist: {relative}"
            );
            verified_count += 1;
        }
    }
    assert!(verified_count >= RUBRIC_DIMENSIONS.len());
}

#[test]
fn rubric_doc_aligns_with_scorecard_dimensions_and_links_exist() {
    let scorecard = load_scorecard();
    let rubric_doc = read_repo_file("docs/language-quality-rubric.md");

    let section_marker = "## Current evidence ledger";
    let (_, ledger) = rubric_doc
        .split_once(section_marker)
        .expect("docs/language-quality-rubric.md must include Current evidence ledger section");

    for (name, _) in RUBRIC_DIMENSIONS {
        assert!(
            rubric_doc.contains(name),
            "rubric doc missing dimension {name}"
        );
        assert!(
            ledger.contains(name),
            "current evidence ledger missing dimension {name}"
        );
    }

    let weighted_final = format!("{:.2}/10", scorecard["weighted_final"].as_f64().unwrap());
    assert!(
        ledger.contains(&weighted_final),
        "evidence ledger must match scorecard weighted_final {weighted_final}"
    );
    assert!(
        ledger.contains("pre-adversarial-Neon-review"),
        "evidence ledger must label baseline as pre-adversarial-Neon-review"
    );
    assert!(
        ledger.contains("refinement-scorecard.json"),
        "evidence ledger must link refinement-scorecard.json"
    );

    let docs_dir = project().join("docs");
    let links = extract_relative_markdown_links(&rubric_doc);
    assert!(
        !links.is_empty(),
        "rubric doc must contain valid local links"
    );
    for link in links {
        assert!(
            docs_dir.join(&link).exists(),
            "broken relative link in docs/language-quality-rubric.md: {link}"
        );
    }
}
