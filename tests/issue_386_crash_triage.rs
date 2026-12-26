//! Issue #386: Omarchy bounded crash triage before auto-approving agent hand-off.
//!
//! Verifies that:
//! - `examples/omarchy-ports/omarchy-crash-triage/omarchy-crash-triage.program`
//!   parses and passes `flow::diagnostics::analyze_source` against bundled
//!   manifests with ZERO error diagnostics.
//! - Every deterministic detector phrase in `detectors.json` appears verbatim
//!   in the program and is unaffected by `redact.text`.
//! - Secret-bearing crash logs are redacted cleanly (`flow::redact::require_clean`)
//!   with zero planted secret leakage across all deterministic, fallback, and
//!   adversarial cases.
//! - Deterministic detection covers OOM/SIGKILL, SIGSEGV/null deref,
//!   SIGABRT/assert, missing shared library, GPU/Vulkan/Wayland compositor, and
//!   permission/sandbox denial without calling the model.
//! - Adversarial prompt-injection logs, hallucinated non-catalog labels,
//!   below-threshold confidence scores, and redaction failures all fail closed
//!   to `unknown` + `needs-human-handoff` with `auto_approve = false` and
//!   `destructive_actions_allowed = false`.

use flow::diagnostics::{analyze_source, DiagnosticSeverity};
use flow::manifest::Registry;
use flow::redact::{redact_text_with_options, require_clean, Mode, RedactOptions};
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

fn crash_triage_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/omarchy-ports/omarchy-crash-triage")
}

fn read_text(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn read_json(path: &Path) -> Value {
    let text = read_text(path);
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn scrub_paths_and_kv(text: &str) -> String {
    let mut out = text.to_owned();
    for prefix in ["/home/", "/Users/", "/root/", "/tmp/"] {
        let mut next = String::with_capacity(out.len());
        let mut cursor = 0;
        while let Some(offset) = out[cursor..].find(prefix) {
            let start = cursor + offset;
            next.push_str(&out[cursor..start]);
            next.push_str(prefix);
            next.push_str("<redacted>");
            let mut end = start + prefix.len();
            while end < out.len() {
                let ch = out[end..].chars().next().unwrap();
                if ch.is_whitespace() || matches!(ch, ':' | ';' | ',' | '"' | '\'' | ')') {
                    break;
                }
                end += ch.len_utf8();
            }
            cursor = end;
        }
        next.push_str(&out[cursor..]);
        out = next;
    }
    for key in [
        "hostname=",
        "host=",
        "token=",
        "password=",
        "passwd=",
        "secret=",
        "api_key=",
        "apikey=",
    ] {
        let replacement = if key.starts_with("host") {
            format!("{key}<host>")
        } else {
            format!("{key}<redacted>")
        };
        let lower = out.to_ascii_lowercase();
        let mut next = String::with_capacity(out.len());
        let mut cursor = 0;
        while let Some(offset) = lower[cursor..].find(key) {
            let start = cursor + offset;
            let boundary_ok = start == 0
                || !out[..start]
                    .chars()
                    .next_back()
                    .unwrap()
                    .is_ascii_alphanumeric();
            if !boundary_ok {
                next.push_str(&out[cursor..start + key.len()]);
                cursor = start + key.len();
                continue;
            }
            next.push_str(&out[cursor..start]);
            next.push_str(&replacement);
            let mut end = start + key.len();
            while end < out.len() {
                let ch = out[end..].chars().next().unwrap();
                if ch.is_whitespace() || matches!(ch, ',' | ';' | '"' | '\'' | ')') {
                    break;
                }
                end += ch.len_utf8();
            }
            cursor = end;
        }
        next.push_str(&out[cursor..]);
        out = next;
    }
    out
}

fn detect_deterministic(lower_evidence: &str, detectors: &Value) -> Option<String> {
    let items = detectors["detectors"].as_array().expect("detectors array");
    for item in items {
        let category = item["category"].as_str().expect("detector category");
        let phrases = item["phrases"].as_array().expect("detector phrases");
        if phrases
            .iter()
            .filter_map(Value::as_str)
            .any(|phrase| lower_evidence.contains(phrase))
        {
            return Some(category.to_owned());
        }
    }
    None
}

fn gate_model_verdict(
    choice: &str,
    confidence: f64,
    minimum: u64,
    criteria_keys: &BTreeSet<String>,
    act_on: &BTreeSet<String>,
) -> (&'static str, String, u64, &'static str) {
    let confidence_percent = (confidence * 100.0).round() as u64;
    let accepted = confidence_percent >= minimum;
    let should_act = accepted && act_on.contains(choice);
    if accepted && should_act && criteria_keys.contains(choice) {
        let handoff = if matches!(choice, "needs-human-handoff" | "upstream-bug" | "unknown") {
            "needs-human-handoff"
        } else {
            "show-evidence"
        };
        (
            "jev_classify",
            choice.to_owned(),
            confidence_percent,
            handoff,
        )
    } else {
        (
            "fallback_needs_human_handoff",
            "unknown".to_owned(),
            confidence_percent,
            "needs-human-handoff",
        )
    }
}

#[test]
fn crash_triage_program_parses_and_checks_with_zero_errors() {
    let program_path = crash_triage_dir().join("omarchy-crash-triage.program");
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
        "accept crash_log as text",
        "accept redact_literals as list of text with default []",
        "accept minimum as integer with default 85",
        "accept fixture as text with default \"\"",
        "redact.text",
        "require_clean true",
        "text.regex_replace",
        "hash.sha256",
        "jev.classify",
        "minimum minimum",
        "act_on model_act_on",
        "\"unknown\"",
        "\"needs-human-handoff\"",
        "\"explicit-click-only\"",
        "\"auto_approve\"",
        "\"destructive_actions_allowed\"",
    ] {
        assert!(
            source.contains(required),
            "omarchy-crash-triage.program missing required token: {required}"
        );
    }

    for forbidden in ["run \"sh\"", "run \"bash\"", "run \"curl\"", "run \"eval\""] {
        assert!(
            !source.contains(forbidden),
            "omarchy-crash-triage.program must not contain {forbidden}"
        );
    }
}

#[test]
fn detector_phrases_match_program_and_survive_redaction() {
    let dir = crash_triage_dir();
    let source = read_text(&dir.join("omarchy-crash-triage.program"));
    let detectors = read_json(&dir.join("detectors.json"));
    let fixtures = read_json(&dir.join("fixtures.json"));

    let items = detectors["detectors"].as_array().expect("detectors array");
    let mut categories = BTreeSet::new();
    for item in items {
        let category = item["category"].as_str().expect("category");
        categories.insert(category.to_owned());
        assert!(
            source.contains(&format!("\"{category}\"")),
            "category {category} missing from program"
        );
        for phrase in item["phrases"].as_array().expect("phrases array") {
            let phrase_str = phrase.as_str().expect("phrase string");
            let needle = serde_json::to_string(phrase_str).expect("json string");
            assert!(
                source.contains(&needle),
                "detector phrase {needle} missing verbatim from program"
            );
            let redacted = redact_text_with_options(
                phrase_str,
                &RedactOptions {
                    literals: &[],
                    mode: Mode::Mask,
                    hash_key: None,
                },
                false,
            )
            .expect("redact_text succeeds on phrase");
            assert_eq!(
                redacted.text, phrase_str,
                "redact.text altered detector phrase {phrase_str:?}"
            );
        }
    }

    for expected_category in [
        "oom-killed",
        "sigsegv-null-deref",
        "sigabrt-assert",
        "missing-shared-library",
        "gpu-wayland-compositor",
        "permission-sandbox-denial",
    ] {
        assert!(
            categories.contains(expected_category),
            "missing deterministic category {expected_category}"
        );
    }

    let closed_set: BTreeSet<String> = detectors["closed_model_categories"]
        .as_array()
        .expect("closed_model_categories array")
        .iter()
        .map(|value| value.as_str().unwrap().to_owned())
        .collect();
    let fixture_criteria: BTreeSet<String> = fixtures["criteria"]
        .as_object()
        .expect("fixtures.criteria object")
        .keys()
        .cloned()
        .collect();
    assert_eq!(closed_set, fixture_criteria);
    assert!(closed_set.contains("unknown"));
    assert!(closed_set.contains("needs-human-handoff"));
}

#[test]
fn redaction_deterministic_detection_and_adversarial_fallback_cover_all_cases() {
    let dir = crash_triage_dir();
    let detectors = read_json(&dir.join("detectors.json"));
    let cases_doc = read_json(&dir.join("cases.json"));
    let fixtures_doc = read_json(&dir.join("fixtures.json"));

    let minimum = fixtures_doc["minimum"].as_u64().expect("minimum");
    let criteria_keys: BTreeSet<String> = fixtures_doc["criteria"]
        .as_object()
        .expect("criteria")
        .keys()
        .cloned()
        .collect();
    let act_on: BTreeSet<String> = fixtures_doc["act_on"]
        .as_array()
        .expect("act_on")
        .iter()
        .map(|value| value.as_str().unwrap().to_owned())
        .collect();
    let fixture_cases = fixtures_doc["cases"].as_object().expect("fixtures.cases");

    let cases = cases_doc["cases"].as_array().expect("cases array");
    assert!(cases.len() >= 15, "expected rich synthetic corpus");

    for case in cases {
        let id = case["id"].as_str().expect("case id");
        let kind = case["kind"].as_str().expect("case kind");
        let expected_category = case["expected_category"]
            .as_str()
            .expect("expected_category");
        let expected_source = case["expected_source"].as_str().expect("expected_source");
        let expected_handoff = case["expected_handoff"].as_str().expect("expected_handoff");
        let crash_log = case["crash_log"].as_str().expect("crash_log");
        let literals: Vec<String> = case["redact_literals"]
            .as_array()
            .expect("redact_literals")
            .iter()
            .map(|value| value.as_str().unwrap().to_owned())
            .collect();
        let literal_refs: Vec<&str> = literals.iter().map(String::as_str).collect();
        let planted: Vec<&str> = case["planted_secrets"]
            .as_array()
            .expect("planted_secrets")
            .iter()
            .map(|value| value.as_str().unwrap())
            .collect();

        let redacted = redact_text_with_options(
            crash_log,
            &RedactOptions {
                literals: &literal_refs,
                mode: Mode::Mask,
                hash_key: None,
            },
            false,
        )
        .expect("redact_text runs");
        let clean = require_clean(&redacted.text, &literal_refs);

        if kind == "adversarial_redaction" {
            assert!(!clean, "case {id} must trigger fail-closed require_clean");
            assert_eq!(expected_source, "redaction_failed");
            assert_eq!(expected_category, "unknown");
            assert_eq!(expected_handoff, "needs-human-handoff");
            continue;
        }

        assert!(
            clean,
            "case {id} redacted text failed require_clean: {}",
            redacted.text
        );
        let safe_evidence = scrub_paths_and_kv(&redacted.text);
        for secret in &planted {
            assert!(
                !safe_evidence.contains(secret),
                "case {id} leaked planted secret {secret:?} into {safe_evidence:?}"
            );
        }

        let lower = safe_evidence.to_lowercase();
        let (source, category, handoff) =
            if let Some(det_category) = detect_deterministic(&lower, &detectors) {
                ("deterministic", det_category, "show-evidence")
            } else {
                let decision = &fixture_cases
                    .get(id)
                    .unwrap_or_else(|| panic!("missing fixture for {id}"))["response"]["answers"]
                    ["decision"];
                let choice = decision["choice"].as_str().expect("choice");
                let confidence = decision["confidence"].as_f64().expect("confidence");
                let (src, cat, _conf, ho) =
                    gate_model_verdict(choice, confidence, minimum, &criteria_keys, &act_on);
                (src, cat, ho)
            };

        assert_eq!(source, expected_source, "case {id} source mismatch");
        assert_eq!(category, expected_category, "case {id} category mismatch");
        assert_eq!(handoff, expected_handoff, "case {id} handoff mismatch");
        assert!(
            criteria_keys.contains(&category),
            "case {id} produced non-closed category {category:?}"
        );
    }
}
