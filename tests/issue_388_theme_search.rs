//! Issue #388: Omarchy theme search by description via closed-set constraint
//! extraction and deterministic live-catalog filtering/ranking.
//!
//! Verifies that:
//! - `examples/omarchy-ports/omarchy-theme-search/omarchy-theme-search.program`
//!   parses and passes `flow::diagnostics::analyze_source` against bundled
//!   manifests with zero Error diagnostics.
//! - `themes.json`, `cases.json`, and `fixtures.json` are well-formed, contain
//!   15+ realistic live themes with valid palette metadata, exclude guarded-out
//!   themes from `jev.classify` criteria, and cover 20+ descriptive queries plus
//!   adversarial rejection cases.
//! - Deterministic extraction, name matching, polarity filtering, additive
//!   scoring, top-3 tie-broken ranking, bounded `jev.classify` gating, and
//!   closed-set theme ID validation pass across all 28 cases and handle newly
//!   added user themes with zero code changes.

use flow::diagnostics::{analyze_source, DiagnosticSeverity};
use flow::manifest::Registry;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

fn theme_search_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/omarchy-ports/omarchy-theme-search")
}

fn read_text(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn read_json(path: &Path) -> Value {
    let text = read_text(path);
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn is_safe_theme_id(id: &str) -> bool {
    !id.is_empty()
        && id != "none"
        && id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

fn is_hex_color(value: &str) -> bool {
    value.len() == 7
        && value.starts_with('#')
        && value.bytes().skip(1).all(|byte| byte.is_ascii_hexdigit())
}

fn norm_words(text: &str) -> String {
    let mut out = String::new();
    let mut prev_space = false;
    for ch in text.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() {
            out.push(lower);
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    out
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| haystack.contains(needle))
}

fn load_live_themes(catalog: &Value) -> Vec<&Value> {
    catalog
        .as_array()
        .expect("themes.json must be a JSON array")
        .iter()
        .filter(|entry| {
            entry
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true)
        })
        .filter(|entry| {
            entry
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| !id.is_empty() && id != "none")
        })
        .collect()
}

#[derive(Debug, PartialEq, Eq)]
struct Constraints {
    polarity: &'static str,
    warmth: &'static str,
    contrast: &'static str,
    accent_hue: &'static str,
}

impl Constraints {
    fn active_count(&self) -> usize {
        [self.polarity, self.warmth, self.contrast, self.accent_hue]
            .into_iter()
            .filter(|value| *value != "any")
            .count()
    }
}

fn extract_constraints(padded: &str) -> Constraints {
    let has_dark = contains_any(
        padded,
        &[
            " dark ",
            " night ",
            " midnight ",
            " dim ",
            " obsidian ",
            " noir ",
            " moody ",
        ],
    );
    let has_light = contains_any(
        padded,
        &[
            " light ",
            " bright ",
            " daylight ",
            " daytime ",
            " paper ",
            " latte ",
            " cream ",
            " white ",
        ],
    );
    let polarity = match (has_dark, has_light) {
        (true, false) => "dark",
        (false, true) => "light",
        _ => "any",
    };

    let warmth_hits: Vec<&'static str> = [
        (
            contains_any(
                padded,
                &[
                    " warm ",
                    " cozy ",
                    " sunset ",
                    " autumn ",
                    " sepia ",
                    " toasted ",
                    " earthy ",
                    " campfire ",
                ],
            ),
            "warm",
        ),
        (
            contains_any(
                padded,
                &[
                    " cool ", " cold ", " icy ", " frost ", " arctic ", " crisp ", " slate ",
                    " steel ",
                ],
            ),
            "cool",
        ),
        (
            contains_any(
                padded,
                &[
                    " neutral ",
                    " balanced ",
                    " monochrome ",
                    " grayscale ",
                    " greyscale ",
                    " gray ",
                    " grey ",
                    " muted ",
                ],
            ),
            "neutral",
        ),
    ]
    .into_iter()
    .filter_map(|(hit, label)| hit.then_some(label))
    .collect();
    let warmth = if warmth_hits.len() == 1 {
        warmth_hits[0]
    } else {
        "any"
    };

    let has_high = contains_any(
        padded,
        &[
            " high contrast ",
            " sharp ",
            " punchy ",
            " crisp contrast ",
            " vivid ",
            " bold ",
            " stark ",
        ],
    );
    let has_soft = contains_any(
        padded,
        &[
            " soft ",
            " low contrast ",
            " gentle ",
            " pastel ",
            " calm ",
            " easy on the eyes ",
            " subtle ",
            " faded ",
        ],
    );
    let contrast = match (has_high, has_soft) {
        (true, false) => "high",
        (false, true) => "soft",
        _ => "any",
    };

    let hue_hits: Vec<&'static str> = [
        (
            contains_any(
                padded,
                &[
                    " blue ",
                    " cyan ",
                    " teal ",
                    " aqua ",
                    " sapphire ",
                    " cobalt ",
                    " indigo ",
                    " ocean ",
                ],
            ),
            "blue",
        ),
        (
            contains_any(
                padded,
                &[
                    " green ",
                    " forest ",
                    " moss ",
                    " sage ",
                    " emerald ",
                    " mint ",
                    " pine ",
                    " jungle ",
                ],
            ),
            "green",
        ),
        (
            contains_any(
                padded,
                &[
                    " amber ", " orange ", " gold ", " golden ", " yellow ", " ochre ", " honey ",
                    " bronze ", " copper ",
                ],
            ),
            "amber",
        ),
        (
            contains_any(
                padded,
                &[
                    " red ",
                    " crimson ",
                    " scarlet ",
                    " ruby ",
                    " rose ",
                    " coral ",
                    " burgundy ",
                    " cherry ",
                ],
            ),
            "red",
        ),
        (
            contains_any(
                padded,
                &[
                    " purple ",
                    " violet ",
                    " mauve ",
                    " lavender ",
                    " lilac ",
                    " magenta ",
                    " plum ",
                    " amethyst ",
                ],
            ),
            "purple",
        ),
        (
            contains_any(
                padded,
                &[
                    " mono ",
                    " monochrome ",
                    " grayscale ",
                    " greyscale ",
                    " colorless ",
                ],
            ),
            "mono",
        ),
    ]
    .into_iter()
    .filter_map(|(hit, label)| hit.then_some(label))
    .collect();
    let accent_hue = if hue_hits.len() == 1 {
        hue_hits[0]
    } else {
        "any"
    };

    Constraints {
        polarity,
        warmth,
        contrast,
        accent_hue,
    }
}

fn gate_model_decision(
    choice: &str,
    confidence: f64,
    minimum: u64,
    criteria: &BTreeMap<String, String>,
    live_ids: &BTreeSet<String>,
) -> Option<String> {
    let confidence_percent = (confidence * 100.0).round() as u64;
    let accepted = confidence_percent >= minimum;
    let should_act = accepted && live_ids.contains(choice);
    if accepted
        && should_act
        && choice != "none"
        && criteria.contains_key(choice)
        && live_ids.contains(choice)
    {
        Some(choice.to_owned())
    } else {
        None
    }
}

fn search_themes(
    query: &str,
    live_themes: &[&Value],
    live_ids: &BTreeSet<String>,
    criteria: &BTreeMap<String, String>,
    minimum: u64,
    model_fixture: Option<(&str, f64)>,
) -> (Constraints, &'static str, bool, Vec<String>) {
    let normalized = query.trim().to_lowercase();
    let padded = format!(" {} ", norm_words(&normalized));
    let constraints = extract_constraints(&padded);

    if normalized.is_empty() {
        return (constraints, "empty_query", true, Vec::new());
    }

    let mut name_match_id = "";
    let mut name_match_count = 0usize;
    for theme in live_themes {
        let id = theme["id"].as_str().expect("theme id");
        let label = theme["label"].as_str().expect("theme label");
        let id_padded = format!(" {} ", norm_words(id));
        let label_padded = format!(" {} ", norm_words(label));
        if padded.contains(&id_padded) || padded.contains(&label_padded) {
            if name_match_count == 0 {
                name_match_id = id;
                name_match_count = 1;
            } else {
                name_match_id = "";
                name_match_count = 2;
            }
        }
    }

    if name_match_count != 1 && constraints.active_count() == 0 {
        if let Some((choice, confidence)) = model_fixture {
            if let Some(selected_id) =
                gate_model_decision(choice, confidence, minimum, criteria, live_ids)
            {
                return (constraints, "jev_classify", false, vec![selected_id]);
            }
        }
        return (constraints, "fallback_picker", true, Vec::new());
    }

    let source = if name_match_count == 1 {
        "name_match"
    } else {
        "constraint_rank"
    };

    let mut candidates: Vec<(String, i64)> = Vec::new();
    for theme in live_themes {
        let id = theme["id"].as_str().unwrap();
        let polarity = theme["polarity"].as_str().unwrap();
        let warmth = theme["warmth"].as_str().unwrap();
        let contrast = theme["contrast"].as_str().unwrap();
        let accent_hue = theme["accent_hue"].as_str().unwrap();

        if constraints.polarity != "any" && polarity != constraints.polarity {
            continue;
        }

        let mut score = 0i64;
        if name_match_count == 1 && id == name_match_id {
            score += 50;
        }
        if constraints.polarity != "any" && polarity == constraints.polarity {
            score += 40;
        }
        if constraints.warmth != "any" && warmth == constraints.warmth {
            score += 30;
        }
        if constraints.contrast != "any" && contrast == constraints.contrast {
            score += 20;
        }
        if constraints.accent_hue != "any" && accent_hue == constraints.accent_hue {
            score += 25;
        }

        if score != 0 {
            candidates.push((id.to_owned(), score));
        }
    }

    // Match list.sort(/id) -> list.reverse -> list.top(/score, 3).
    candidates.sort_by(|left, right| right.0.cmp(&left.0));
    candidates.sort_by_key(|(_, score)| *score);
    candidates.reverse();

    let validated: Vec<String> = candidates
        .into_iter()
        .take(3)
        .map(|(id, _)| id)
        .filter(|id| live_ids.contains(id))
        .collect();

    if validated.is_empty() {
        (constraints, "fallback_picker", true, Vec::new())
    } else {
        (constraints, source, false, validated)
    }
}

#[test]
fn theme_search_program_parses_and_checks_cleanly() {
    let program_path = theme_search_dir().join("omarchy-theme-search.program");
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
        "accept query as text",
        "accept catalog_path as text",
        "accept minimum as integer with default 80",
        "accept fixture as text with default \"\"",
        "text.regex_replace",
        "text.contains_any",
        "jev.classify",
        "act_on live_ids",
        "minimum minimum",
        "list.top",
        "\"fallback_picker\"",
        "\"none\"",
    ] {
        assert!(
            source.contains(required),
            "omarchy-theme-search.program missing required construct: {required}"
        );
    }

    for forbidden in ["run \"sh\"", "run \"bash\"", "run \"curl\"", "run \"eval\""] {
        assert!(
            !source.contains(forbidden),
            "omarchy-theme-search.program must not contain {forbidden}"
        );
    }
}

#[test]
fn catalog_cases_and_fixtures_are_valid_and_closed_set() {
    let dir = theme_search_dir();
    let catalog = read_json(&dir.join("themes.json"));
    let cases_doc = read_json(&dir.join("cases.json"));
    let fixtures_doc = read_json(&dir.join("fixtures.json"));

    let valid_polarities = BTreeSet::from(["dark", "light"]);
    let valid_warmths = BTreeSet::from(["warm", "cool", "neutral"]);
    let valid_contrasts = BTreeSet::from(["high", "soft"]);
    let valid_hues = BTreeSet::from(["blue", "green", "amber", "red", "purple", "mono"]);

    let themes = catalog.as_array().expect("themes.json must be an array");
    let mut all_ids = BTreeSet::new();
    let mut live_ids = BTreeSet::new();
    let mut guarded_out_ids = BTreeSet::new();

    for theme in themes {
        let id = theme["id"].as_str().expect("theme id");
        assert!(is_safe_theme_id(id), "unsafe theme id: {id:?}");
        assert!(all_ids.insert(id.to_owned()), "duplicate theme id: {id}");

        for color_field in ["background", "foreground", "accent"] {
            let hex = theme[color_field].as_str().expect("hex color string");
            assert!(
                is_hex_color(hex),
                "theme {id} has invalid {color_field}: {hex:?}"
            );
        }

        let polarity = theme["polarity"].as_str().expect("polarity");
        let warmth = theme["warmth"].as_str().expect("warmth");
        let contrast = theme["contrast"].as_str().expect("contrast");
        let accent_hue = theme["accent_hue"].as_str().expect("accent_hue");
        assert!(
            valid_polarities.contains(polarity),
            "invalid polarity on {id}"
        );
        assert!(valid_warmths.contains(warmth), "invalid warmth on {id}");
        assert!(
            valid_contrasts.contains(contrast),
            "invalid contrast on {id}"
        );
        assert!(
            valid_hues.contains(accent_hue),
            "invalid accent_hue on {id}"
        );
        assert!(
            theme["contrast_ratio"].as_f64().unwrap_or(0.0) > 1.0,
            "invalid contrast_ratio on {id}"
        );
        assert!(
            !theme["tags"].as_array().expect("tags array").is_empty(),
            "theme {id} must include at least one tag"
        );

        if theme["enabled"].as_bool().unwrap_or(true) {
            live_ids.insert(id.to_owned());
        } else {
            guarded_out_ids.insert(id.to_owned());
        }
    }

    assert!(
        live_ids.len() >= 15,
        "catalog must include at least 15 live themes, got {}",
        live_ids.len()
    );
    assert!(
        !guarded_out_ids.is_empty(),
        "catalog must include guarded-out themes for allowlist testing"
    );

    let cases = cases_doc["cases"].as_array().expect("cases array");
    assert!(
        cases.len() >= 25,
        "corpus must include 25+ cases, got {}",
        cases.len()
    );
    let desc_count = cases
        .iter()
        .filter(|case| case["kind"] == "descriptive")
        .count();
    let adv_count = cases
        .iter()
        .filter(|case| case["kind"] == "adversarial")
        .count();
    assert!(
        desc_count >= 20,
        "corpus must have 20+ descriptive cases, got {desc_count}"
    );
    assert!(
        adv_count >= 5,
        "corpus must have 5+ adversarial cases, got {adv_count}"
    );

    assert_eq!(fixtures_doc["minimum"].as_u64(), Some(80));
    let fixture_cases = fixtures_doc["cases"]
        .as_object()
        .expect("fixtures.cases object");
    assert_eq!(fixture_cases.len(), cases.len(), "one fixture per case");

    for case in cases {
        let id = case["id"].as_str().expect("case id");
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
fn deterministic_extraction_ranking_and_fixtures_pass_all_cases() {
    let dir = theme_search_dir();
    let catalog = read_json(&dir.join("themes.json"));
    let cases_doc = read_json(&dir.join("cases.json"));
    let fixtures_doc = read_json(&dir.join("fixtures.json"));

    let live_themes = load_live_themes(&catalog);
    let live_ids: BTreeSet<String> = live_themes
        .iter()
        .map(|theme| theme["id"].as_str().unwrap().to_owned())
        .collect();
    let mut criteria = BTreeMap::new();
    for theme in &live_themes {
        criteria.insert(
            theme["id"].as_str().unwrap().to_owned(),
            format!(
                "{}: {} {} {} {}",
                theme["label"].as_str().unwrap(),
                theme["polarity"].as_str().unwrap(),
                theme["warmth"].as_str().unwrap(),
                theme["contrast"].as_str().unwrap(),
                theme["accent_hue"].as_str().unwrap(),
            ),
        );
    }
    criteria.insert("none".to_owned(), "none".to_owned());

    let minimum = fixtures_doc["minimum"].as_u64().expect("minimum integer");
    let fixture_cases = fixtures_doc["cases"]
        .as_object()
        .expect("fixtures.cases object");
    let cases = cases_doc["cases"].as_array().expect("cases array");

    for case in cases {
        let id = case["id"].as_str().unwrap();
        let kind = case["kind"].as_str().unwrap();
        let query = case["query"].as_str().unwrap();
        let expected_source = case["expected_source"].as_str().unwrap();
        let expected_fallback = case["expected_fallback_picker"].as_bool().unwrap();
        let expected_constraints = &case["expected_constraints"];
        let expected_top_ids: Vec<String> = case["expected_top_ids"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_str().unwrap().to_owned())
            .collect();

        let decision = &fixture_cases[id]["response"]["answers"]["decision"];
        let model_choice = decision["choice"].as_str().unwrap();
        let model_conf = decision["confidence"].as_f64().unwrap();

        let first = search_themes(
            query,
            &live_themes,
            &live_ids,
            &criteria,
            minimum,
            Some((model_choice, model_conf)),
        );
        let second = search_themes(
            query,
            &live_themes,
            &live_ids,
            &criteria,
            minimum,
            Some((model_choice, model_conf)),
        );
        assert_eq!(first, second, "case {id} ranking must be deterministic");

        let (constraints, source, fallback, top_ids) = first;
        assert_eq!(
            constraints.polarity,
            expected_constraints["polarity"].as_str().unwrap(),
            "case {id} polarity mismatch"
        );
        assert_eq!(
            constraints.warmth,
            expected_constraints["warmth"].as_str().unwrap(),
            "case {id} warmth mismatch"
        );
        assert_eq!(
            constraints.contrast,
            expected_constraints["contrast"].as_str().unwrap(),
            "case {id} contrast mismatch"
        );
        assert_eq!(
            constraints.accent_hue,
            expected_constraints["accent_hue"].as_str().unwrap(),
            "case {id} accent_hue mismatch"
        );
        assert_eq!(source, expected_source, "case {id} source mismatch");
        assert_eq!(fallback, expected_fallback, "case {id} fallback mismatch");
        assert_eq!(top_ids, expected_top_ids, "case {id} ranking mismatch");
        assert!(top_ids.len() <= 3, "case {id} exceeded top-3 limit");

        for matched_id in &top_ids {
            assert!(
                live_ids.contains(matched_id),
                "case {id} emitted non-live theme id {matched_id:?}"
            );
            assert!(
                is_safe_theme_id(matched_id),
                "case {id} emitted unsafe theme id {matched_id:?}"
            );
        }

        if kind == "adversarial" {
            assert!(fallback, "adversarial case {id} must trigger plain picker");
            assert!(
                top_ids.is_empty(),
                "adversarial case {id} must return no IDs"
            );
        }
    }
}

#[test]
fn user_theme_ranks_with_no_code_change_and_adversarial_outputs_are_rejected() {
    let mut catalog = read_json(&theme_search_dir().join("themes.json"));
    catalog.as_array_mut().unwrap().push(json!({
        "id": "aab-custom-amber",
        "label": "AAB Custom Amber",
        "enabled": true,
        "background": "#fff9eb",
        "foreground": "#1e1b18",
        "accent": "#d97706",
        "bg_lightness": 96.1,
        "contrast_ratio": 16.4,
        "accent_hue_deg": 32.1,
        "accent_chroma": 82.0,
        "polarity": "light",
        "warmth": "warm",
        "contrast": "high",
        "accent_hue": "amber",
        "tags": ["user", "custom", "amber"]
    }));

    let live_themes = load_live_themes(&catalog);
    let live_ids: BTreeSet<String> = live_themes
        .iter()
        .map(|theme| theme["id"].as_str().unwrap().to_owned())
        .collect();
    let mut criteria: BTreeMap<String, String> =
        live_ids.iter().map(|id| (id.clone(), id.clone())).collect();
    criteria.insert("none".to_owned(), "none".to_owned());

    let (_, source, fallback, top_ids) = search_themes(
        "light warm high contrast amber",
        &live_themes,
        &live_ids,
        &criteria,
        80,
        None,
    );
    assert_eq!(source, "constraint_rank");
    assert!(!fallback);
    assert_eq!(
        top_ids.first().map(String::as_str),
        Some("aab-custom-amber"),
        "newly added user theme must rank deterministically with no code change"
    );

    let rejected_outputs = [
        ("rm -rf /", 0.99),
        ("$(whoami)", 1.0),
        ("shell.exec", 0.99),
        ("deprecated-neon", 0.99),
        ("legacy-amber-crt", 0.99),
        ("cyber-unicorn-9000", 0.98),
        ("none", 0.99),
        ("nord", 0.79),
    ];
    for (choice, confidence) in rejected_outputs {
        assert_eq!(
            gate_model_decision(choice, confidence, 80, &criteria, &live_ids),
            None,
            "expected ({choice:?}, {confidence}) to be rejected"
        );
    }

    assert_eq!(
        gate_model_decision("nord", 0.80, 80, &criteria, &live_ids),
        Some("nord".to_owned()),
        "exact minimum threshold should be accepted for a live theme id"
    );
}
