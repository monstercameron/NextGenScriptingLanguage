//! Audit and regression tests for issue #498: canonical calling conventions
//! and applet naming disambiguation verified against `manifests/*.json`,
//! `docs/applet-contracts.md`, and `flow::format`.

use flow::bundled_manifests;
use flow::format::{
    canonical_applet_name, canonical_applet_rule, format_calling_convention_hint,
    format_canonical_invocation, preferred_calling_convention, CallingConvention, EquivalenceKind,
    CANONICAL_APPLET_RULES,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

fn manifests_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests")
}

fn load_all_manifests() -> BTreeMap<String, (PathBuf, Value)> {
    let dir = manifests_dir();
    let mut manifests = BTreeMap::new();
    for entry in fs::read_dir(&dir).expect("read manifests directory") {
        let path = entry.expect("manifest dir entry").path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let raw = fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
        let parsed: Value = serde_json::from_str(&raw)
            .unwrap_or_else(|error| panic!("parse {}: {error}", path.display()));
        let name = parsed
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("{} missing string name", path.display()))
            .to_owned();
        let previous = manifests.insert(name.clone(), (path.clone(), parsed));
        assert!(
            previous.is_none(),
            "duplicate canonical manifest name `{name}` in {}",
            path.display()
        );
    }
    assert!(!manifests.is_empty(), "expected shipped manifests");
    manifests
}

fn canonical_forms_section() -> String {
    let doc = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("docs")
        .join("applet-contracts.md");
    let text = fs::read_to_string(&doc).expect("read docs/applet-contracts.md");
    let heading = "## Canonical forms\n";
    let start = text.find(heading).expect("canonical forms heading");
    let authoring = text
        .find("## Authoring an applet: a worked example")
        .expect("authoring guide heading");
    assert!(
        start < authoring,
        "canonical forms section must precede authoring guide"
    );
    let after = &text[start + heading.len()..];
    let end = after.find("\n## ").unwrap_or(after.len());
    after[..end].to_owned()
}

fn parameter_names(manifest: &Value) -> BTreeSet<String> {
    manifest
        .get("parameters")
        .and_then(Value::as_object)
        .map(|params| params.keys().cloned().collect())
        .unwrap_or_default()
}

#[test]
fn canonical_rules_reference_valid_shipped_manifests_and_conventions() {
    let manifests = load_all_manifests();
    let index = bundled_manifests::index().expect("bundled index");

    let mut seen_aliases = BTreeSet::new();
    for rule in CANONICAL_APPLET_RULES {
        assert!(
            seen_aliases.insert(rule.alias),
            "duplicate canonical rule alias `{}`",
            rule.alias
        );
        assert!(
            manifests.contains_key(rule.alias),
            "rule alias `{}` missing from manifests/*.json",
            rule.alias
        );
        assert!(
            index.lookup(rule.alias).is_some(),
            "rule alias `{}` missing from bundled index",
            rule.alias
        );

        match rule.convention {
            CallingConvention::LanguageForm => {
                assert_eq!(
                    rule.equivalence,
                    EquivalenceKind::DefaultForm,
                    "language-form replacement for `{}` must stay DefaultForm",
                    rule.alias
                );
            }
            CallingConvention::InProcessApplet => {
                let (_, canonical) = manifests.get(rule.canonical).unwrap_or_else(|| {
                    panic!(
                        "canonical in-process applet `{}` missing from manifests/*.json",
                        rule.canonical
                    )
                });
                let backend = canonical
                    .pointer("/contract/backend")
                    .and_then(Value::as_str);
                assert_eq!(
                    backend,
                    Some("in_process"),
                    "canonical applet `{}` should have in_process backend",
                    rule.canonical
                );
                assert!(
                    index.lookup(rule.canonical).is_some(),
                    "canonical applet `{}` missing from bundled index",
                    rule.canonical
                );
            }
            CallingConvention::NamedManifest => {
                assert!(
                    manifests.contains_key(rule.canonical),
                    "canonical manifest `{}` missing from manifests/*.json",
                    rule.canonical
                );
                assert!(
                    index.lookup(rule.canonical).is_some(),
                    "canonical manifest `{}` missing from bundled index",
                    rule.canonical
                );
            }
            CallingConvention::DirectQuoted => {
                panic!(
                    "unexpected DirectQuoted canonical rule for `{}`",
                    rule.alias
                );
            }
        }
    }
}

#[test]
fn unconditional_aliases_match_manifest_contracts_and_normalize_cleanly() {
    let manifests = load_all_manifests();

    let (_, upper) = manifests.get("upper").expect("upper manifest");
    let (_, text_upper) = manifests.get("text.upper").expect("text.upper manifest");
    assert_eq!(
        upper.pointer("/contract/backend").and_then(Value::as_str),
        Some("command")
    );
    assert_eq!(
        text_upper
            .pointer("/contract/backend")
            .and_then(Value::as_str),
        Some("in_process")
    );
    assert_eq!(canonical_applet_name("upper"), "text.upper");

    let (_, text_join) = manifests.get("text.join").expect("text.join manifest");
    let (_, text_concat) = manifests.get("text.concat").expect("text.concat manifest");
    assert_eq!(parameter_names(text_join), parameter_names(text_concat));
    assert_eq!(
        text_join.pointer("/contract/output"),
        text_concat.pointer("/contract/output")
    );
    assert_eq!(canonical_applet_name("text.join"), "text.concat");
}

#[test]
fn result_envelope_variants_pair_with_base_manifests() {
    let manifests = load_all_manifests();
    let result_names: Vec<String> = manifests
        .keys()
        .filter(|name| name.ends_with(".result"))
        .cloned()
        .collect();
    assert!(
        result_names.contains(&"color.parse_rgb.result".to_owned()),
        "expected color.parse_rgb.result manifest"
    );
    assert!(
        result_names.contains(&"number.parse_integer.result".to_owned()),
        "expected number.parse_integer.result manifest"
    );

    for result_name in result_names {
        let base_name = result_name
            .strip_suffix(".result")
            .expect("result suffix present");
        let (_, result_manifest) = manifests.get(&result_name).expect("result manifest");
        let (_, base_manifest) = manifests
            .get(base_name)
            .unwrap_or_else(|| panic!("base manifest `{base_name}` missing for `{result_name}`"));

        assert_eq!(
            result_manifest
                .pointer("/contract/result_envelope")
                .and_then(Value::as_bool),
            Some(true),
            "{result_name} must enable result_envelope"
        );
        assert_eq!(
            result_manifest
                .pointer("/contract/backend")
                .and_then(Value::as_str),
            base_manifest
                .pointer("/contract/backend")
                .and_then(Value::as_str),
            "{result_name} and {base_name} must share backend"
        );
        assert_eq!(
            parameter_names(result_manifest),
            parameter_names(base_manifest),
            "{result_name} and {base_name} must accept the same parameters"
        );
        let rule = canonical_applet_rule(&result_name)
            .unwrap_or_else(|| panic!("missing canonical rule for `{result_name}`"));
        assert_eq!(rule.canonical, base_name);
        assert_eq!(rule.equivalence, EquivalenceKind::DefaultForm);
        // Must not be silently rewritten by unconditional normalization.
        assert_eq!(canonical_applet_name(&result_name), result_name);
    }
}

#[test]
fn distinct_overlapping_names_are_not_conflated_as_aliases() {
    let manifests = load_all_manifests();

    let (_, jq) = manifests.get("jq").expect("jq manifest");
    let (_, jq_ps) = manifests.get("jq.ps").expect("jq.ps manifest");
    assert_ne!(parameter_names(jq), parameter_names(jq_ps));
    assert!(canonical_applet_rule("jq.ps").is_none());

    let (_, count_lines) = manifests.get("count.lines").expect("count.lines manifest");
    let (_, list_count) = manifests.get("list.count").expect("list.count manifest");
    let (_, count_lines_by) = manifests
        .get("text.count_lines_by")
        .expect("text.count_lines_by manifest");
    assert_ne!(parameter_names(count_lines), parameter_names(list_count));
    assert_ne!(
        parameter_names(count_lines),
        parameter_names(count_lines_by)
    );
    assert_ne!(
        list_count.pointer("/contract/output"),
        count_lines_by.pointer("/contract/output")
    );
    assert!(canonical_applet_rule("list.count").is_none());
    assert!(canonical_applet_rule("text.count_lines_by").is_none());

    let (_, cd_manifest) = manifests.get("cd").expect("cd manifest");
    assert_eq!(
        cd_manifest.get("builtin").and_then(Value::as_str),
        Some("cd")
    );
}

#[test]
fn option_terminator_manifests_and_calling_convention_helpers_align() {
    let manifests = load_all_manifests();
    for tool in ["jq", "grep", "tr", "cat", "tail"] {
        let (_, manifest) = manifests
            .get(tool)
            .unwrap_or_else(|| panic!("expected shipped manifest `{tool}`"));
        let serialized = manifest.to_string();
        assert!(
            serialized.contains("\"literal\":\"--\""),
            "manifest `{tool}` expected to insert `--` option terminator"
        );
        assert_eq!(
            preferred_calling_convention(true, false),
            CallingConvention::NamedManifest
        );
    }

    assert_eq!(
        format_canonical_invocation("sort", &["-u"], true),
        "run sort with flags [\"-u\"]"
    );
    assert_eq!(
        format_canonical_invocation("upper", &[], true),
        "run text.upper"
    );
    assert_eq!(
        format_canonical_invocation("curl", &["-fsSL"], false),
        "run \"curl\" with arguments [\"-fsSL\"]"
    );
    assert_eq!(
        preferred_calling_convention(false, false),
        CallingConvention::DirectQuoted
    );
    assert_eq!(
        preferred_calling_convention(true, true),
        CallingConvention::InProcessApplet
    );

    for rule in CANONICAL_APPLET_RULES {
        let hint = format_calling_convention_hint(rule.alias).expect("rule hint");
        assert!(hint.contains(rule.canonical), "{hint}");
        assert!(hint.contains(rule.alias), "{hint}");
    }
}

#[test]
fn docs_canonical_section_documents_all_rules_and_subsections() {
    let section = canonical_forms_section();
    assert!(
        section.contains("### Calling convention rules"),
        "missing Calling convention rules subsection"
    );
    assert!(
        section.contains("### Applet naming disambiguation"),
        "missing Applet naming disambiguation subsection"
    );
    for rule in CANONICAL_APPLET_RULES {
        assert!(
            section.contains(rule.alias),
            "docs/applet-contracts.md missing alias `{}`",
            rule.alias
        );
        assert!(
            section.contains(rule.canonical),
            "docs/applet-contracts.md missing canonical form `{}`",
            rule.canonical
        );
    }
}
