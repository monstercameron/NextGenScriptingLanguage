//! The generated GBNF, Lark, and JSON grammars are built from the single table
//! `flow::parser::GRAMMAR_FORMS` and optional `flow::manifest::Registry` catalogs.
//! These tests check rule uniqueness, completeness, catalog coverage, determinism,
//! and that every referenced rule/terminal is defined.

use std::collections::BTreeSet;

use flow::grammar_export::{
    export_grammar, gbnf_with_catalog, json_grammar, lark_grammar, GrammarFormat, GRAMMAR_PROTOCOL,
    LANGUAGE_VERSION,
};
use flow::manifest::Registry;
use flow::parser::{gbnf_grammar, GRAMMAR_FORMS};

const DEMO_MANIFEST: &str = r#"{
  "name": "demo.tool",
  "description": "Demo tool for grammar export tests.",
  "binary": "printf",
  "accepts_stdin": false,
  "parameters": {
    "mode": {
      "type": "string",
      "enum": ["fast", "slow"],
      "required": true
    },
    "retries": {
      "type": "integer"
    },
    "threshold": {
      "type": "number"
    },
    "verbose": {
      "type": "boolean"
    },
    "tags": {
      "type": "list",
      "items": "string"
    }
  },
  "arguments": [
    { "literal": "ok" }
  ],
  "phrases": ["demo tool"]
}"#;

const ZERO_PARAM_MANIFEST: &str = r#"{
  "name": "demo.ping",
  "description": "Zero-parameter applet.",
  "binary": "true",
  "accepts_stdin": false,
  "parameters": {},
  "arguments": [],
  "phrases": []
}"#;

const COLLIDING_SLUG_A: &str = r#"{
  "name": "a",
  "binary": "true",
  "accepts_stdin": false,
  "parameters": {},
  "arguments": [],
  "phrases": []
}"#;

const COLLIDING_SLUG_B: &str = r#"{
  "name": "a.call",
  "binary": "true",
  "accepts_stdin": false,
  "parameters": {},
  "arguments": [],
  "phrases": []
}"#;

fn sample_registry() -> Registry {
    Registry::from_sources(&[
        include_str!("../manifests/core.text_concat.json"),
        include_str!("../manifests/core.text_trim_final_lf.json"),
        DEMO_MANIFEST,
        ZERO_PARAM_MANIFEST,
    ])
    .expect("sample registry")
}

/// (name, body) for each `name ::= body` line of the generated GBNF grammar.
fn rules(grammar: &str) -> Vec<(String, String)> {
    grammar
        .lines()
        .filter_map(|line| {
            let (name, body) = line.split_once(" ::= ")?;
            Some((name.to_owned(), body.to_owned()))
        })
        .collect()
}

/// (name, body) for each `name: body` rule/terminal line of a Lark grammar.
fn lark_rules(grammar: &str) -> Vec<(String, String)> {
    grammar
        .lines()
        .filter(|line| !line.trim().is_empty() && !line.trim_start().starts_with("//"))
        .filter_map(|line| {
            let (name, body) = line.split_once(": ")?;
            Some((name.to_owned(), body.to_owned()))
        })
        .collect()
}

/// The rule names a GBNF body refers to. Quoted literals and bracketed character
/// classes are skipped, including their escapes.
fn referenced_names(body: &str) -> BTreeSet<String> {
    let mut plain = String::new();
    let mut chars = body.chars();
    let mut in_quote = false;
    let mut in_class = false;
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                chars.next();
            }
            '"' if !in_class => {
                in_quote = !in_quote;
                plain.push(' ');
            }
            '[' if !in_quote => in_class = true,
            ']' if in_class => in_class = false,
            _ if in_quote || in_class => {}
            _ => plain.push(c),
        }
    }
    plain
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
        .filter(|word| word.starts_with(|c: char| c.is_ascii_alphabetic()))
        .map(str::to_owned)
        .collect()
}

/// The rule/terminal names a Lark body refers to. Quoted literals and `/.../`
/// regex literals are skipped, including their escapes.
fn lark_referenced_names(body: &str) -> BTreeSet<String> {
    let mut plain = String::new();
    let mut chars = body.chars();
    let mut in_quote = false;
    let mut in_regex = false;
    let mut in_class = false;
    while let Some(c) = chars.next() {
        match c {
            '\\' if in_quote || in_regex => {
                chars.next();
            }
            '"' if !in_regex => {
                in_quote = !in_quote;
                plain.push(' ');
            }
            '/' if !in_quote && !in_class => {
                in_regex = !in_regex;
                plain.push(' ');
            }
            '[' if !in_quote && in_regex => in_class = true,
            ']' if !in_quote && in_class => in_class = false,
            _ if in_quote || in_regex => {}
            _ => plain.push(c),
        }
    }
    plain
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|word| word.starts_with(|c: char| c.is_ascii_alphabetic()))
        .map(str::to_owned)
        .collect()
}

fn assert_gbnf_well_formed(grammar: &str) {
    let rules = rules(grammar);
    let names: BTreeSet<&str> = rules.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(
        names.len(),
        rules.len(),
        "a GBNF rule name is defined twice"
    );

    let statement = rules
        .iter()
        .find(|(name, _)| name == "statement")
        .expect("no statement rule");
    let alternatives: BTreeSet<&str> = statement.1.split(" | ").collect();
    let forms: BTreeSet<&str> = GRAMMAR_FORMS.iter().map(|form| form.rule).collect();
    assert_eq!(
        alternatives, forms,
        "the statement rule must list exactly the table's forms"
    );
    assert_eq!(forms.len(), GRAMMAR_FORMS.len(), "a form rule is repeated");
    for form in GRAMMAR_FORMS {
        assert!(names.contains(form.rule), "no rule for `{}`", form.rule);
    }
    assert!(names.contains("root"), "no root rule");

    for (name, body) in &rules {
        for reference in referenced_names(body) {
            assert!(
                names.contains(reference.as_str()),
                "GBNF rule `{name}` refers to undefined rule `{reference}`"
            );
        }
    }
}

fn assert_lark_well_formed(grammar: &str) {
    let rules = lark_rules(grammar);
    let names: BTreeSet<&str> = rules.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(
        names.len(),
        rules.len(),
        "a Lark rule name is defined twice"
    );
    assert!(names.contains("start"), "no Lark start rule");
    assert!(names.contains("root"), "no Lark root rule");

    let statement = rules
        .iter()
        .find(|(name, _)| name == "statement")
        .expect("no Lark statement rule");
    let alternatives: BTreeSet<&str> = statement.1.split(" | ").collect();
    let expected_forms: BTreeSet<String> = GRAMMAR_FORMS
        .iter()
        .map(|form| form.rule.replace('-', "_"))
        .collect();
    let expected_refs: BTreeSet<&str> = expected_forms.iter().map(String::as_str).collect();
    assert_eq!(
        alternatives, expected_refs,
        "the Lark statement rule must list every GRAMMAR_FORMS production"
    );

    for (name, body) in &rules {
        for reference in lark_referenced_names(body) {
            assert!(
                names.contains(reference.as_str()),
                "Lark rule `{name}` refers to undefined rule/terminal `{reference}`"
            );
        }
    }
}

#[test]
fn every_form_has_exactly_one_rule_and_the_statement_rule_lists_them_all() {
    assert_gbnf_well_formed(&gbnf_grammar());
}

#[test]
fn every_referenced_rule_is_defined() {
    let grammar = gbnf_grammar();
    let rules = rules(&grammar);
    let defined: BTreeSet<&str> = rules.iter().map(|(name, _)| name.as_str()).collect();
    for (name, body) in &rules {
        for reference in referenced_names(body) {
            assert!(
                defined.contains(reference.as_str()),
                "rule `{name}` refers to undefined rule `{reference}`"
            );
        }
    }
}

#[test]
fn the_reference_scanner_ignores_literals_and_classes() {
    let names = referenced_names(r#""run " text ("with" | "a-b") [A-Za-z] "\"" applet"#);
    let expected: BTreeSet<String> = ["text", "applet"].iter().map(|s| s.to_string()).collect();
    assert_eq!(names, expected);
}

#[test]
fn gbnf_with_catalog_extends_base_grammar_with_applets_and_params() {
    let registry = sample_registry();
    let grammar = gbnf_with_catalog(&registry);
    assert_gbnf_well_formed(&grammar);
    assert_eq!(
        grammar,
        export_grammar(GrammarFormat::Gbnf, Some(&registry))
    );
    assert_eq!(gbnf_grammar(), export_grammar(GrammarFormat::Gbnf, None));

    for applet in [
        "text.concat",
        "text.trim_final_lf",
        "demo.tool",
        "demo.ping",
    ] {
        assert!(
            grammar.contains(&format!("\"{applet}\"")),
            "catalog GBNF missing applet `{applet}`"
        );
    }
    for param in [
        "parts",
        "separator",
        "mode",
        "retries",
        "threshold",
        "verbose",
        "tags",
    ] {
        assert!(
            grammar.contains(&format!("\"{param} \"")),
            "catalog GBNF missing parameter `{param}`"
        );
    }
    assert!(
        grammar.contains(r#""\"fast\"" | "\"slow\"" | name"#),
        "enum parameter should constrain literal choices while allowing bindings"
    );
    assert!(
        grammar.contains("number ::= "),
        "number terminal should be emitted when a catalog parameter uses type number"
    );
    assert_eq!(
        grammar,
        gbnf_with_catalog(&registry),
        "catalog GBNF output must be deterministic"
    );
}

#[test]
fn gbnf_and_lark_handle_empty_registry_and_colliding_slugs() {
    let empty = Registry::default();
    assert_eq!(gbnf_with_catalog(&empty), gbnf_grammar());
    assert_lark_well_formed(&lark_grammar(Some(&empty)));
    let empty_json = json_grammar(Some(&empty));
    assert_eq!(empty_json["catalog"]["applet_count"], 0);
    assert_eq!(
        empty_json["catalog"]["applets"].as_array().unwrap().len(),
        0
    );

    let colliding = Registry::from_sources(&[COLLIDING_SLUG_A, COLLIDING_SLUG_B]).unwrap();
    let gbnf = gbnf_with_catalog(&colliding);
    assert_gbnf_well_formed(&gbnf);
    assert!(gbnf.contains("\"a\""));
    assert!(gbnf.contains("\"a.call\""));

    let lark = lark_grammar(Some(&colliding));
    assert_lark_well_formed(&lark);
    assert!(lark.contains("\"a\""));
    assert!(lark.contains("\"a.call\""));
}

#[test]
fn lark_grammar_is_complete_and_has_no_dangling_references() {
    let base = lark_grammar(None);
    assert_lark_well_formed(&base);
    assert_eq!(base, export_grammar(GrammarFormat::Lark, None));

    let registry = sample_registry();
    let with_catalog = lark_grammar(Some(&registry));
    assert_lark_well_formed(&with_catalog);
    assert_eq!(
        with_catalog,
        export_grammar(GrammarFormat::Lark, Some(&registry))
    );
    assert_eq!(with_catalog, lark_grammar(Some(&registry)));

    for applet in [
        "text.concat",
        "text.trim_final_lf",
        "demo.tool",
        "demo.ping",
    ] {
        assert!(
            with_catalog.contains(&format!("\"{applet}\"")),
            "catalog Lark grammar missing applet `{applet}`"
        );
    }
    for param in [
        "parts",
        "separator",
        "mode",
        "retries",
        "threshold",
        "verbose",
        "tags",
    ] {
        assert!(
            with_catalog.contains(&format!("\"{param} \"")),
            "catalog Lark grammar missing parameter `{param}`"
        );
    }
    assert!(with_catalog.contains(r#""\"fast\"" | "\"slow\"" | NAME"#));
}

#[test]
fn json_grammar_is_deterministic_complete_and_self_consistent() {
    let base = json_grammar(None);
    assert_eq!(base["protocol"], GRAMMAR_PROTOCOL);
    assert_eq!(base["language_version"], LANGUAGE_VERSION);
    assert_eq!(base["entry"], "root");
    assert!(base.get("catalog").is_none());
    assert_eq!(base["forms"].as_array().unwrap().len(), GRAMMAR_FORMS.len());
    let base_text = export_grammar(GrammarFormat::Json, None);
    let reparsed: serde_json::Value = serde_json::from_str(&base_text).unwrap();
    assert_eq!(reparsed, base);

    let registry = sample_registry();
    let with_catalog = json_grammar(Some(&registry));
    assert_eq!(with_catalog["protocol"], GRAMMAR_PROTOCOL);
    assert_eq!(with_catalog["language_version"], LANGUAGE_VERSION);
    assert_eq!(with_catalog["catalog"]["applet_count"], 4);

    let rules_obj = with_catalog["rules"].as_object().unwrap();
    for (name, body) in rules_obj {
        let body = body.as_str().expect("rule body string");
        for reference in referenced_names(body) {
            assert!(
                rules_obj.contains_key(&reference),
                "JSON rule `{name}` refers to undefined rule `{reference}`"
            );
        }
    }

    let applets = with_catalog["catalog"]["applets"].as_array().unwrap();
    let names: Vec<&str> = applets
        .iter()
        .map(|entry| entry["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        vec![
            "demo.ping",
            "demo.tool",
            "text.concat",
            "text.trim_final_lf"
        ]
    );
    for entry in applets {
        let rule = entry["rule"].as_str().unwrap();
        let call_rule = entry["call_rule"].as_str().unwrap();
        assert!(rules_obj.contains_key(rule), "missing rule `{rule}`");
        assert!(
            rules_obj.contains_key(call_rule),
            "missing call_rule `{call_rule}`"
        );
    }

    let demo = applets
        .iter()
        .find(|entry| entry["name"] == "demo.tool")
        .unwrap();
    assert_eq!(demo["required_parameters"], serde_json::json!(["mode"]));
    assert_eq!(
        demo["parameters"]["mode"]["enum"],
        serde_json::json!(["fast", "slow"])
    );
    assert_eq!(demo["parameters"]["retries"]["type"], "integer");
    assert_eq!(demo["parameters"]["threshold"]["type"], "number");
    assert_eq!(demo["parameters"]["verbose"]["type"], "boolean");
    assert_eq!(demo["parameters"]["tags"]["items"], "string");

    assert_eq!(
        export_grammar(GrammarFormat::Json, Some(&registry)),
        export_grammar(GrammarFormat::Json, Some(&registry)),
        "JSON grammar export must be deterministic"
    );
}
