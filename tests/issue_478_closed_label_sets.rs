use flow::{diagnostics::analyze_source, manifest::Registry};
use serde_json::{json, Value as JsonValue};

fn classifier(enum_from_parameter: JsonValue) -> String {
    json!({
        "name": "typed.classify",
        "binary": "fixture",
        "arguments": [],
        "parameters": {
            "labels": { "type": "list", "items": "string", "min_items": 2 }
        },
        "contract": {
            "version": 1,
            "backend": "command",
            "lifecycle": { "kind": "oneshot" },
            "output": {
                "type": "record",
                "encoding": "json",
                "fields": {
                    "label": { "type": "text" },
                    "accepted": { "type": "boolean" }
                },
                "required": ["label", "accepted"],
                "enum_from_parameter": enum_from_parameter
            },
            "capabilities": [],
            "effects": []
        }
    })
    .to_string()
}

fn enum_output_manifest() -> String {
    json!({
        "name": "typed.status",
        "binary": "fixture",
        "arguments": [],
        "parameters": {},
        "contract": {
            "version": 1,
            "backend": "command",
            "lifecycle": { "kind": "oneshot" },
            "output": {
                "type": "record",
                "encoding": "json",
                "fields": {
                    "outcome": { "type": "text", "enum": ["ok", "planned", "failed"] },
                    "nested": {
                        "type": "record",
                        "fields": {
                            "mode": { "type": "text", "enum": ["fast", "safe"] }
                        },
                        "required": ["mode"]
                    }
                },
                "required": ["outcome", "nested"]
            },
            "capabilities": [],
            "effects": []
        }
    })
    .to_string()
}

fn program(compared: &str) -> String {
    format!(
        "run typed.classify with labels [\"billing\", \"other\"] as raw\n\
         then parse json as verdict\n\
         take text at \"/label\" from verdict as label\n\
         if label is \"{compared}\"\n  \
         run \"printf\" with arguments [\"billing\\n\"]\n"
    )
}

fn closed_set_diagnostics(source: &str, manifest: &str) -> Vec<flow::diagnostics::Diagnostic> {
    let registry = Registry::from_sources(&[manifest.to_owned()]).unwrap();
    analyze_source(source, &registry)
        .into_iter()
        .filter(|diagnostic| diagnostic.code == "check.literal_not_in_set")
        .collect()
}

fn closed_set_diagnostics_with_registry(
    source: &str,
    registry: &Registry,
) -> Vec<flow::diagnostics::Diagnostic> {
    analyze_source(source, registry)
        .into_iter()
        .filter(|diagnostic| diagnostic.code == "check.literal_not_in_set")
        .collect()
}

fn unreachable_diagnostics(
    source: &str,
    registry: &Registry,
) -> Vec<flow::diagnostics::Diagnostic> {
    analyze_source(source, registry)
        .into_iter()
        .filter(|diagnostic| diagnostic.code == "lint.unreachable")
        .collect()
}

#[test]
fn literal_outside_declared_label_set_fails_check_with_closest_fix() {
    let manifest = classifier(json!({ "label": "labels" }));
    let diagnostics = closed_set_diagnostics(&program("biling"), &manifest);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    let diagnostic = &diagnostics[0];
    assert!(
        diagnostic.message.contains("\"biling\" is not one of them"),
        "{}",
        diagnostic.message
    );
    assert_eq!(diagnostic.fixes.len(), 1, "{diagnostic:#?}");
    assert_eq!(diagnostic.fixes[0].edits[0].replacement, "\"billing\"");
}

#[test]
fn literal_inside_declared_label_set_passes_check() {
    let manifest = classifier(json!({ "label": "labels" }));
    assert!(closed_set_diagnostics(&program("billing"), &manifest).is_empty());
}

#[test]
fn fields_without_enum_declaration_are_not_closed_sets() {
    let manifest = classifier(json!({}));
    assert!(closed_set_diagnostics(&program("biling"), &manifest).is_empty());
}

#[test]
fn enum_declaration_must_name_a_text_output_field() {
    let registry = Registry::from_sources(&[classifier(json!({ "missing": "labels" }))]);
    let error = registry.err().map(|error| format!("{error:#}"));
    assert!(
        error
            .as_deref()
            .is_some_and(|message| message.contains("not an output field")),
        "{error:?}"
    );
}

#[test]
fn jev_classify_labels_flag_typos_in_if_otherwise_if_while_and_negated_checks() {
    let registry = Registry::default();
    let source = "\
run jev.classify with question \"Which team?\" and labels [\"billing\", \"support\", \"sales\"] and minimum 80 as raw\n\
then parse json as verdict\n\
take text at \"/label\" from verdict as label\n\
if label is \"biling\"\n  \
run \"printf\" with arguments [\"b\\n\"]\n\
otherwise if label is \"supprt\"\n  \
run \"printf\" with arguments [\"s\\n\"]\n\
if label is not \"sals\"\n  \
run \"printf\" with arguments [\"not sales\\n\"]\n\
while label is \"biling\"\n  \
run \"printf\" with arguments [\"loop\\n\"]\n";
    let diagnostics = closed_set_diagnostics_with_registry(source, &registry);
    assert_eq!(diagnostics.len(), 4, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].fixes[0].edits[0].replacement, "\"billing\"");
    assert_eq!(diagnostics[1].fixes[0].edits[0].replacement, "\"support\"");
    assert!(
        diagnostics[2].message.contains("always matches"),
        "{}",
        diagnostics[2].message
    );
    assert_eq!(diagnostics[2].fixes[0].edits[0].replacement, "\"sales\"");
    assert_eq!(diagnostics[3].fixes[0].edits[0].replacement, "\"billing\"");
}

#[test]
fn jev_classify_criteria_keys_propagate_as_closed_label_set() {
    let registry = Registry::default();
    let source = "\
run jev.classify with question \"Route?\" and criteria {\"billing\": \"invoices\", \"support\": \"help\"} and minimum 80 as raw\n\
then parse json as verdict\n\
take boolean at \"/accepted\" from verdict as accepted\n\
take text at \"/label\" from verdict as label\n\
if accepted is true\n  \
if label is \"supprt\"\n    \
run \"printf\" with arguments [\"support\\n\"]\n";
    let diagnostics = closed_set_diagnostics_with_registry(source, &registry);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].fixes[0].edits[0].replacement, "\"support\"");
}

#[test]
fn jev_classify_direct_binding_and_valid_branches_have_zero_false_positives() {
    let registry = Registry::default();
    let source = "\
run jev.classify with question \"Which team?\" and labels [\"billing\", \"support\", \"sales\"] and minimum 80 as verdict\n\
take boolean at \"/accepted\" from verdict as accepted\n\
take text at \"/label\" from verdict as label\n\
if accepted is true\n  \
if label is \"billing\"\n    \
run \"printf\" with arguments [\"b\\n\"]\n  \
otherwise if label is \"support\"\n    \
run \"printf\" with arguments [\"s\\n\"]\n  \
otherwise\n    \
run \"printf\" with arguments [\"x\\n\"]\n";
    assert!(closed_set_diagnostics_with_registry(source, &registry).is_empty());
    assert!(unreachable_diagnostics(source, &registry).is_empty());
}

#[test]
fn jev_score_levels_propagate_to_level_binding() {
    let registry = Registry::default();
    let source = "\
run jev.score with question \"Severity?\" and levels [\"low\", \"medium\", \"high\"] and minimum 80 as raw\n\
then parse json as verdict\n\
take text at \"/level\" from verdict as level\n\
if level is \"hgh\"\n  \
run \"printf\" with arguments [\"high\\n\"]\n\
otherwise if level is \"medium\"\n  \
run \"printf\" with arguments [\"med\\n\"]\n";
    let diagnostics = closed_set_diagnostics_with_registry(source, &registry);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].fixes[0].edits[0].replacement, "\"high\"");
}

#[test]
fn jev_judge_decision_tracks_closed_text_and_boolean_values() {
    let registry = Registry::default();
    let text_source = "\
run jev.judge with question \"Urgent?\" and minimum 80 as raw\n\
then parse json as verdict\n\
take text at \"/decision\" from verdict as decision\n\
if decision is \"ture\"\n  \
run \"printf\" with arguments [\"yes\\n\"]\n";
    let diagnostics = closed_set_diagnostics_with_registry(text_source, &registry);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].fixes[0].edits[0].replacement, "\"true\"");

    let bool_source = "\
run jev.judge with question \"Urgent?\" and minimum 80 as verdict\n\
take boolean at \"/decision\" from verdict as decision\n\
if decision is true\n  \
run \"printf\" with arguments [\"yes\\n\"]\n\
otherwise if decision is false\n  \
run \"printf\" with arguments [\"no\\n\"]\n\
otherwise\n  \
run \"printf\" with arguments [\"impossible\\n\"]\n";
    let unreachable = unreachable_diagnostics(bool_source, &registry);
    assert_eq!(unreachable.len(), 1, "{unreachable:#?}");
}

#[test]
fn accept_one_of_choices_flag_typos_and_propagate_through_aliases() {
    let registry = Registry::default();
    let source = "\
accept mode as text one of [\"light\", \"dark\"]\n\
use value mode as selected\n\
if selected is \"drak\"\n  \
run \"printf\" with arguments [\"dark\\n\"]\n";
    let diagnostics = closed_set_diagnostics_with_registry(source, &registry);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].fixes[0].edits[0].replacement, "\"dark\"");

    let valid = "\
accept mode as text one of [\"light\", \"dark\"]\n\
if mode is \"light\"\n  \
run \"printf\" with arguments [\"light\\n\"]\n\
otherwise if mode is \"dark\"\n  \
run \"printf\" with arguments [\"dark\\n\"]\n";
    assert!(closed_set_diagnostics_with_registry(valid, &registry).is_empty());
    assert!(unreachable_diagnostics(valid, &registry).is_empty());
}

#[test]
fn manifest_output_enum_fields_propagate_including_nested_records() {
    let registry = Registry::from_sources(&[enum_output_manifest()]).unwrap();
    let source = "\
run typed.status as raw\n\
then parse json as resp\n\
take text at \"/outcome\" from resp as outcome\n\
take json at \"/nested\" from resp as nested\n\
take text at \"/mode\" from nested as mode\n\
if outcome is \"plannd\"\n  \
run \"printf\" with arguments [\"planned\\n\"]\n\
if mode is \"fats\"\n  \
run \"printf\" with arguments [\"fast\\n\"]\n";
    let diagnostics = closed_set_diagnostics_with_registry(source, &registry);
    assert_eq!(diagnostics.len(), 2, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].fixes[0].edits[0].replacement, "\"planned\"");
    assert_eq!(diagnostics[1].fixes[0].edits[0].replacement, "\"fast\"");
}

#[test]
fn ambiguous_closest_match_omits_auto_fix_but_still_errors() {
    let registry = Registry::default();
    let source = "\
accept choice as text one of [\"bat\", \"hat\"]\n\
if choice is \"cat\"\n  \
run \"printf\" with arguments [\"match\\n\"]\n";
    let diagnostics = closed_set_diagnostics_with_registry(source, &registry);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert!(
        diagnostics[0].fixes.is_empty(),
        "ambiguous tie must not emit a fix: {diagnostics:#?}"
    );
}

#[test]
fn duplicate_and_exhausted_branches_warn_unreachable() {
    let registry = Registry::default();
    let duplicate = "\
accept team as text one of [\"billing\", \"support\", \"sales\"]\n\
if team is \"billing\"\n  \
run \"printf\" with arguments [\"b1\\n\"]\n\
otherwise if team is \"billing\"\n  \
run \"printf\" with arguments [\"b2\\n\"]\n";
    let dup_warnings = unreachable_diagnostics(duplicate, &registry);
    assert_eq!(dup_warnings.len(), 1, "{dup_warnings:#?}");
    assert!(
        dup_warnings[0].message.contains("already matched"),
        "{}",
        dup_warnings[0].message
    );

    let exhausted = "\
accept team as text one of [\"billing\", \"support\", \"sales\"]\n\
if team is \"billing\"\n  \
run \"printf\" with arguments [\"b\\n\"]\n\
otherwise if team is \"support\"\n  \
run \"printf\" with arguments [\"s\\n\"]\n\
otherwise if team is \"sales\"\n  \
run \"printf\" with arguments [\"x\\n\"]\n\
otherwise\n  \
run \"printf\" with arguments [\"none\\n\"]\n";
    let exh_warnings = unreachable_diagnostics(exhausted, &registry);
    assert_eq!(exh_warnings.len(), 1, "{exh_warnings:#?}");
    assert!(
        exh_warnings[0].message.contains("all declared values"),
        "{}",
        exh_warnings[0].message
    );
}

#[test]
fn sequential_classifiers_do_not_bleed_label_sets_across_calls() {
    let registry = Registry::default();
    let source = "\
run jev.classify with question \"First?\" and labels [\"alpha\", \"beta\"] and minimum 80 as raw1\n\
run jev.classify with question \"Second?\" and labels [\"gamma\", \"delta\"] and minimum 80 as raw2\n\
then parse json as v2\n\
take text at \"/label\" from v2 as l2\n\
if l2 is \"gamma\"\n  \
run \"printf\" with arguments [\"ok\\n\"]\n\
if l2 is \"alpha\"\n  \
run \"printf\" with arguments [\"wrong\\n\"]\n";
    let diagnostics = closed_set_diagnostics_with_registry(source, &registry);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert!(
        diagnostics[0]
            .message
            .contains("\"alpha\" is not one of them"),
        "{}",
        diagnostics[0].message
    );
}
