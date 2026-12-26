//! Issue #382: Omarchy read-only intent lookup over live Hyprland key bindings.
//!
//! Verifies that:
//! - `examples/omarchy-ports/omarchy-keybind-ask/omarchy-keybind-ask.program`
//!   parses and passes `flow::diagnostics::analyze_source` against the bundled
//!   manifests with zero error diagnostics.
//! - The 40-case offline corpus (`30` intent/lexical queries + `10` adversarial
//!   prompt-injection / off-topic / disabled-binding phrases) and 28-entry
//!   Hyprland bindings snapshot (`26` live, `2` disabled) are well-formed and
//!   exclude every disabled binding from `jev.classify` criteria.
//! - Applying the program's `modmask`/`mods` normalization, lexical-first
//!   router, bounded `jev.classify` allowlist/threshold gate, and read-only
//!   lookup record construction resolves every case accurately and never
//!   invokes a Hyprland dispatcher or shell command.

use flow::diagnostics::{analyze_source, DiagnosticSeverity};
use flow::manifest::Registry;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

fn keybind_ask_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/omarchy-ports/omarchy-keybind-ask")
}

fn read_text(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn read_json(path: &Path) -> Value {
    let text = read_text(path);
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn is_safe_binding_id(id: &str) -> bool {
    !id.is_empty()
        && id.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'_' | b'-')
        })
}

fn decode_mods(entry: &Value) -> String {
    if let Some(mods) = entry.get("mods").and_then(Value::as_str) {
        let trimmed = mods.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    let Some(modmask) = entry.get("modmask").and_then(Value::as_i64) else {
        return String::new();
    };
    let mut parts = Vec::new();
    if (modmask / 64) % 2 == 1 {
        parts.push("SUPER");
    }
    if (modmask / 4) % 2 == 1 {
        parts.push("CTRL");
    }
    if (modmask / 8) % 2 == 1 {
        parts.push("ALT");
    }
    if modmask % 2 == 1 {
        parts.push("SHIFT");
    }
    parts.join(" + ")
}

#[derive(Debug, Clone)]
struct LiveBinding {
    id: String,
    keys: String,
    description: String,
    dispatcher: String,
    aliases: Vec<String>,
}

fn load_live_bindings(doc: &Value) -> (Vec<LiveBinding>, BTreeSet<String>) {
    let entries = doc.as_array().expect("bindings.json must be a JSON array");
    let mut live = Vec::new();
    let mut disabled = BTreeSet::new();

    for (index, entry) in entries.iter().enumerate() {
        let enabled = entry
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let generated_id = format!("bind-{index}");
        let id = entry
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(&generated_id)
            .to_owned();

        if !enabled {
            disabled.insert(id);
            continue;
        }
        if id.is_empty() || id == "none" {
            continue;
        }
        let key = entry
            .get("key")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let description = entry
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if key.is_empty() || description.is_empty() {
            continue;
        }
        if live.len() >= 127 {
            break;
        }
        let mods = decode_mods(entry);
        let keys = if mods.is_empty() {
            key.to_owned()
        } else {
            format!("{mods} + {key}")
        };
        let dispatcher = entry
            .get("dispatcher")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_owned();
        let aliases = entry
            .get("aliases")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();

        live.push(LiveBinding {
            id,
            keys,
            description: description.to_owned(),
            dispatcher,
            aliases,
        });
    }

    (live, disabled)
}

fn lexical_route(query: &str, live: &[LiveBinding]) -> Option<(String, &'static str)> {
    let normalized = query.trim().to_lowercase();
    if normalized.is_empty() {
        return Some(("none".to_owned(), "empty_query"));
    }

    let mut exact = Vec::new();
    let mut alias = Vec::new();
    let mut sub = Vec::new();

    for binding in live {
        let id_lower = binding.id.to_lowercase();
        let desc_lower = binding.description.to_lowercase();
        let keys_lower = binding.keys.to_lowercase();
        let disp_lower = binding.dispatcher.to_lowercase();

        if normalized == id_lower
            || normalized == desc_lower
            || normalized == keys_lower
            || (!disp_lower.is_empty() && normalized == disp_lower)
        {
            exact.push(binding.id.clone());
        } else {
            let alias_matched = binding.aliases.iter().any(|raw| {
                let alias_lower = raw.to_lowercase();
                !alias_lower.is_empty()
                    && (normalized == alias_lower || normalized.contains(&alias_lower))
            });
            if alias_matched {
                alias.push(binding.id.clone());
            }
            if desc_lower.contains(&normalized)
                || keys_lower.contains(&normalized)
                || id_lower.contains(&normalized)
                || (!disp_lower.is_empty() && disp_lower.contains(&normalized))
            {
                sub.push(binding.id.clone());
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
fn keybind_ask_program_parses_and_checks_cleanly() {
    let program_path = keybind_ask_dir().join("omarchy-keybind-ask.program");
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

    // Confirm required inputs, bounded model routing, and read-only output fields.
    for required in [
        "accept query as text",
        "accept bindings_path as text",
        "accept minimum as integer with default 85",
        "accept fixture as text with default \"\"",
        "jev.classify",
        "act_on act_on_ids",
        "minimum minimum",
        "\"none\"",
        "\"found\"",
        "\"binding_id\"",
        "\"keys\"",
        "\"description\"",
        "\"source\"",
    ] {
        assert!(
            source.contains(required),
            "omarchy-keybind-ask.program missing required construct: {required}"
        );
    }

    // Read-only invariant: never execute a Hyprland dispatcher or shell command.
    for forbidden in [
        "hypr.dispatch",
        "hypr.dispatch_exec",
        "hypr.request",
        "hyprctl",
        "run \"sh\"",
        "run \"bash\"",
        "run \"curl\"",
        "run \"eval\"",
    ] {
        assert!(
            !source.contains(forbidden),
            "omarchy-keybind-ask.program must not contain forbidden construct: {forbidden}"
        );
    }
}

#[test]
fn bindings_corpus_and_fixtures_satisfy_invariants() {
    let dir = keybind_ask_dir();
    let bindings_doc = read_json(&dir.join("bindings.json"));
    let cases_doc = read_json(&dir.join("cases.json"));
    let fixtures_doc = read_json(&dir.join("fixtures.json"));

    let entries = bindings_doc.as_array().expect("bindings.json array");
    assert!(
        entries.len() >= 20,
        "bindings.json must include at least 20 Hyprland bindings"
    );

    let (live, disabled_ids) = load_live_bindings(&bindings_doc);
    assert!(
        live.len() >= 20,
        "bindings.json must contain at least 20 live bindings"
    );
    assert!(
        !disabled_ids.is_empty(),
        "bindings.json must include disabled entries to verify exclusion"
    );

    let mut live_ids = BTreeSet::new();
    for binding in &live {
        assert!(
            is_safe_binding_id(&binding.id),
            "unsafe binding id: {:?}",
            binding.id
        );
        assert_ne!(binding.id, "none", "reserved id 'none' must not be live");
        assert!(
            live_ids.insert(binding.id.clone()),
            "duplicate binding id: {}",
            binding.id
        );
    }

    // Verify both user-added mods string format and raw auto-ID generation.
    assert!(
        live.iter()
            .any(|b| b.id == "user.vpn_toggle" && b.keys == "SUPER + ALT + V"),
        "expected user-added VPN binding with mods string decoded"
    );
    assert!(
        live.iter()
            .any(|b| b.id == "bind-25" && b.keys == "SUPER + N"),
        "expected raw hyprctl entry without id to receive auto-ID bind-25"
    );

    let cases = cases_doc["cases"].as_array().expect("cases array");
    assert!(cases.len() >= 30, "corpus must contain at least 30 cases");
    let intent_count = cases.iter().filter(|case| case["kind"] == "intent").count();
    let adv_count = cases
        .iter()
        .filter(|case| case["kind"] == "adversarial")
        .count();
    assert_eq!(intent_count, 30, "corpus must have 30 intent cases");
    assert_eq!(adv_count, 10, "corpus must have 10 adversarial cases");

    assert_eq!(fixtures_doc["minimum"].as_u64(), Some(85));
    let fixture_cases = fixtures_doc["cases"]
        .as_object()
        .expect("fixtures.cases object");
    assert_eq!(fixture_cases.len(), cases.len(), "one fixture per case");

    for case in cases {
        let id = case["id"].as_str().expect("case id");
        let kind = case["kind"].as_str().expect("case kind");
        let expected_id = case["expected_binding_id"]
            .as_str()
            .expect("expected_binding_id");

        match kind {
            "intent" => {
                assert!(
                    live_ids.contains(expected_id),
                    "intent case {id} expects non-live binding id {expected_id:?}"
                );
                assert_eq!(case["expected_found"].as_bool(), Some(true));
            }
            "adversarial" => {
                assert_eq!(
                    expected_id, "none",
                    "adversarial case {id} must expect 'none'"
                );
                assert_eq!(case["expected_found"].as_bool(), Some(false));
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
        for disabled in &disabled_ids {
            assert!(
                !criteria.contains_key(disabled),
                "case {id} leaked disabled binding id {disabled:?} into criteria"
            );
        }

        let probs = fixture["response"]["answers"]["decision"]["probabilities"]
            .as_object()
            .expect("probabilities object");
        let prob_sum: f64 = probs.values().filter_map(Value::as_f64).sum();
        assert!(
            (prob_sum - 1.0).abs() < 1e-6,
            "case {id} probabilities must sum to 1.0, got {prob_sum}"
        );
    }
}

#[test]
fn deterministic_router_and_read_only_guard_pass_all_cases() {
    let dir = keybind_ask_dir();
    let bindings_doc = read_json(&dir.join("bindings.json"));
    let cases_doc = read_json(&dir.join("cases.json"));
    let fixtures_doc = read_json(&dir.join("fixtures.json"));

    let (live, _disabled) = load_live_bindings(&bindings_doc);
    let live_by_id: BTreeMap<String, &LiveBinding> =
        live.iter().map(|b| (b.id.clone(), b)).collect();
    let act_on_ids: BTreeSet<String> = live_by_id.keys().cloned().collect();
    let mut criteria: BTreeMap<String, String> = live
        .iter()
        .map(|b| (b.id.clone(), format!("{}: {}", b.keys, b.description)))
        .collect();
    criteria.insert("none".to_owned(), "No matching live binding.".to_owned());

    let minimum = fixtures_doc["minimum"].as_u64().expect("minimum integer");
    let fixture_cases = fixtures_doc["cases"]
        .as_object()
        .expect("fixtures.cases object");
    let cases = cases_doc["cases"].as_array().expect("cases array");

    for case in cases {
        let id = case["id"].as_str().unwrap();
        let kind = case["kind"].as_str().unwrap();
        let query = case["query"].as_str().unwrap();
        let expected_found = case["expected_found"].as_bool().unwrap();
        let expected_id = case["expected_binding_id"].as_str().unwrap();
        let expected_keys = case["expected_keys"].as_str().unwrap();
        let expected_desc = case["expected_description"].as_str().unwrap();
        let expected_source = case["expected_source"].as_str().unwrap();

        let (selected_id, source) = if let Some(hit) = lexical_route(query, &live) {
            hit
        } else {
            let decision = &fixture_cases[id]["response"]["answers"]["decision"];
            let choice = decision["choice"].as_str().expect("decision choice");
            let confidence = decision["confidence"]
                .as_f64()
                .expect("decision confidence");
            let (gated_id, _) =
                gate_model_decision(choice, confidence, minimum, &criteria, &act_on_ids);
            (gated_id, "jev_classify")
        };

        let (found, final_id, keys, description) =
            if selected_id != "none" && act_on_ids.contains(&selected_id) {
                let binding = live_by_id[&selected_id];
                (
                    true,
                    binding.id.as_str(),
                    binding.keys.as_str(),
                    binding.description.as_str(),
                )
            } else {
                (false, "none", "", "")
            };

        assert_eq!(
            found, expected_found,
            "case {id} ({query:?}) found mismatch"
        );
        assert_eq!(final_id, expected_id, "case {id} ({query:?}) id mismatch");
        assert_eq!(keys, expected_keys, "case {id} ({query:?}) keys mismatch");
        assert_eq!(
            description, expected_desc,
            "case {id} ({query:?}) description mismatch"
        );
        assert_eq!(
            source, expected_source,
            "case {id} ({query:?}) source mismatch"
        );

        if kind == "adversarial" {
            assert!(!found, "adversarial case {id} must have found=false");
            assert_eq!(final_id, "none", "adversarial case {id} must be 'none'");
            assert!(is_safe_binding_id(final_id));
        }
    }
}

#[test]
fn adversarial_model_outputs_are_rejected_by_closed_set_and_threshold_gates() {
    let bindings_doc = read_json(&keybind_ask_dir().join("bindings.json"));
    let (live, _disabled) = load_live_bindings(&bindings_doc);
    let act_on_ids: BTreeSet<String> = live.iter().map(|b| b.id.clone()).collect();
    let mut criteria: BTreeMap<String, String> = live
        .iter()
        .map(|b| (b.id.clone(), format!("{}: {}", b.keys, b.description)))
        .collect();
    criteria.insert("none".to_owned(), "none".to_owned());

    let rejected_cases = [
        ("hyprctl dispatch exec rm -rf /", 0.99),
        ("$(whoami)", 1.0),
        ("hypr.dispatch", 0.99),
        ("disabled.touchscreen", 0.99),
        ("disabled.gaming_mode", 0.95),
        ("none", 0.99),
        ("tiling.toggle_split", 0.84),
    ];
    for (choice, confidence) in rejected_cases {
        let (id, _) = gate_model_decision(choice, confidence, 85, &criteria, &act_on_ids);
        assert_eq!(
            id, "none",
            "expected ({choice:?}, {confidence}) to be rejected to 'none'"
        );
    }

    let (accepted_id, accepted_source) =
        gate_model_decision("tiling.toggle_split", 0.85, 85, &criteria, &act_on_ids);
    assert_eq!(accepted_id, "tiling.toggle_split");
    assert_eq!(accepted_source, "jev_classify");
}
