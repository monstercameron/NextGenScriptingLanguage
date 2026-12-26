//! Issue 505: AI gauntlet programs use the single-condition `act_on` / `/act`
//! gate (where supported by the manifest) with a single bound fallback record,
//! and `docs/models.md` documents the pattern.

use std::path::Path;

fn gauntlet_programs() -> Vec<(String, String)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/ai-gauntlet");
    let mut entries: Vec<_> = std::fs::read_dir(&root)
        .expect("read examples/ai-gauntlet")
        .map(|entry| entry.expect("dir entry").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "program"))
        .collect();
    entries.sort();
    entries
        .into_iter()
        .map(|path| {
            let name = path
                .file_name()
                .expect("program filename")
                .to_string_lossy()
                .into_owned();
            let source = std::fs::read_to_string(&path).expect("read program source");
            (name, source)
        })
        .collect()
}

#[test]
fn all_gauntlet_programs_parse_and_use_single_condition_act_on_gate() {
    let programs = gauntlet_programs();
    assert_eq!(programs.len(), 24, "expected 24 gauntlet programs");

    let mut act_on_count = 0;
    let mut ask_count = 0;

    for (name, source) in &programs {
        flow::parser::parse(source).unwrap_or_else(|error| {
            panic!("{name} failed to parse: {error}");
        });

        assert!(
            source.contains("use value ") && source.contains(" as fallback"),
            "{name} should bind its fallback record once"
        );
        assert_eq!(
            source.matches("needs-human-review").count(),
            1,
            "{name} should contain the needs-human-review fallback record literal only once"
        );
        assert!(
            source.contains("run record.make with fields fallback"),
            "{name} should emit its bound fallback via record.make"
        );

        if source.contains("jev.ask ") {
            ask_count += 1;
            assert!(
                source.contains("take boolean at \"/answers/route/accepted\" from verdict"),
                "{name} must check route acceptance for jev.ask"
            );
            assert!(
                source.contains("take boolean at \"/answers/actionable/accepted\" from verdict"),
                "{name} must check actionable acceptance for jev.ask"
            );
        } else {
            act_on_count += 1;
            assert_eq!(
                source.matches(" and act_on [").count(),
                2,
                "{name} should pass act_on on both live and fixture branches"
            );
            assert!(
                source.contains("take boolean at \"/act\" from verdict as act"),
                "{name} should take boolean /act from verdict"
            );
            assert!(
                source.contains("if act is true"),
                "{name} should gate on a single `if act is true` condition"
            );
            assert!(
                !source.contains("take boolean at \"/accepted\""),
                "{name} should not duplicate /accepted check alongside act_on"
            );
            assert!(
                !source.contains("take integer at \"/confidence_percent\""),
                "{name} should not extract unused confidence_percent alongside act_on"
            );
            assert!(
                !source.contains("run number.compare"),
                "{name} should not manually compare scores alongside act_on"
            );
        }
    }

    assert_eq!(
        act_on_count, 22,
        "all 22 classify/judge/score gauntlet programs should use act_on"
    );
    assert_eq!(
        ask_count, 2,
        "expected only 013 and 023 to use jev.ask (no act_on support yet)"
    );
}

#[test]
fn score_programs_gate_on_expected_level_and_keep_allowlist() {
    let programs = gauntlet_programs();
    let find = |prefix: &str| {
        programs
            .iter()
            .find(|(name, _)| name.starts_with(prefix))
            .map(|(_, source)| source.as_str())
            .expect("program exists")
    };

    let urgency = find("009-");
    assert!(urgency.contains("and act_on [\"high\"]"));

    let danger = find("012-");
    assert!(danger.contains("and act_on [\"low\"]"));
    assert!(danger.contains("if requested is \"pwd\""));
    assert!(danger.contains("if confirmed is true"));
}

#[test]
fn docs_models_documents_act_on_gate_pattern() {
    let docs_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/models.md");
    let docs = std::fs::read_to_string(&docs_path).expect("read docs/models.md");

    for snippet in [
        "act_on",
        "\"/act\"",
        "low_confidence",
        "other_label",
        "at_least",
        "jev.ask",
    ] {
        assert!(
            docs.contains(snippet),
            "docs/models.md should document `{snippet}`"
        );
    }
}
