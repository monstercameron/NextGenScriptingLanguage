//! Parity between the generated GBNF and the parser on the programs in `examples/`.
//! The grammar covers only the statement forms in `GRAMMAR_FORMS`. Every other
//! leading keyword in `examples/` is a known gap, listed in `UNCOVERED_KEYWORDS`,
//! so the gap can shrink but cannot grow without a visible change here.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use flow::grammar_export::{
    export_grammar, gbnf_with_catalog, json_grammar, lark_grammar, GrammarFormat,
};
use flow::manifest::Registry;
use flow::parser::{gbnf_grammar, parse, GRAMMAR_FORMS};

/// Leading keywords used by example statements that the generated grammar does
/// not encode yet (blocks, options and the other forms in docs/grammar.md).
/// Remove a keyword here when its form is added to `GRAMMAR_FORMS`.
const UNCOVERED_KEYWORDS: &[&str] = &[
    "connect",
    "define",
    "divide",
    "give",
    "end",
    "every",
    "execute",
    "exit",
    "finally",
    "for",
    "graph",
    "if",
    "listen",
    "on",
    "open",
    "otherwise",
    "parallel",
    "place",
    "race",
    "read",
    "repeat",
    "show",
    "stream",
    "take",
    "try",
    "catch",
    "whenever",
    "while",
];

/// Every `.program` file under `examples/`, sorted by path.
fn example_programs() -> Vec<(PathBuf, String)> {
    fn collect(directory: &Path, paths: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(directory).expect("examples directory") {
            let path = entry.expect("directory entry").path();
            if path.is_dir() {
                collect(&path, paths);
            } else if path
                .extension()
                .is_some_and(|extension| extension == "program")
            {
                paths.push(path);
            }
        }
    }
    let mut paths = Vec::new();
    collect(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("examples"),
        &mut paths,
    );
    paths.sort();
    paths
        .into_iter()
        .map(|path| {
            let text = fs::read_to_string(&path).expect("example program");
            (path, text)
        })
        .collect()
}

/// The first word of each unindented statement line. Blank lines, indented
/// block bodies and comment lines are not statements of their own.
fn statement_keywords(text: &str) -> Vec<&str> {
    text.lines()
        .filter(|line| line.starts_with(|c: char| c.is_ascii_alphabetic()))
        .filter_map(|line| line.split_whitespace().next())
        .collect()
}

/// True when the generated grammar has a literal that starts with `keyword`.
fn is_covered(grammar: &str, keyword: &str) -> bool {
    grammar.contains(&format!("\"{keyword} ")) || grammar.contains(&format!("\"{keyword}\""))
}

/// True when every non-blank line is an unindented statement whose first word
/// the grammar covers, so the whole file is within the grammar's reach.
fn fully_covered(grammar: &str, text: &str) -> bool {
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .all(|line| {
            line.starts_with(|c: char| c.is_ascii_alphabetic())
                && line
                    .split_whitespace()
                    .next()
                    .is_some_and(|keyword| is_covered(grammar, keyword))
        })
}

#[test]
fn every_example_statement_keyword_is_covered_or_a_known_gap() {
    let grammar = gbnf_grammar();
    let known: BTreeSet<&str> = UNCOVERED_KEYWORDS.iter().copied().collect();

    let mut unknown = BTreeSet::new();
    let mut seen_uncovered = BTreeSet::new();
    for (path, text) in example_programs() {
        for keyword in statement_keywords(&text) {
            if is_covered(&grammar, keyword) {
                continue;
            }
            seen_uncovered.insert(keyword.to_owned());
            if !known.contains(keyword) {
                unknown.insert(format!("{keyword} (first in {})", path.display()));
            }
        }
    }
    eprintln!(
        "example keywords not covered by the generated grammar: {}",
        seen_uncovered
            .iter()
            .cloned()
            .collect::<Vec<_>>()
            .join(", ")
    );
    assert!(
        unknown.is_empty(),
        "example statements start with keywords the grammar does not cover and \
         UNCOVERED_KEYWORDS does not list: {unknown:?}"
    );

    let stale: Vec<&str> = UNCOVERED_KEYWORDS
        .iter()
        .copied()
        .filter(|keyword| is_covered(&grammar, keyword))
        .collect();
    assert!(
        stale.is_empty(),
        "these keywords are now covered by the grammar; remove them from UNCOVERED_KEYWORDS: {stale:?}"
    );
}

#[test]
fn programs_made_only_of_covered_forms_are_accepted_by_the_parser() {
    let grammar = gbnf_grammar();
    let mut checked = 0;
    let mut rejected = Vec::new();
    for (path, text) in example_programs() {
        if !fully_covered(&grammar, &text) {
            continue;
        }
        checked += 1;
        if let Err(error) = parse(&text) {
            rejected.push(format!("{}: {error}", path.display()));
        }
    }
    assert!(
        checked > 0,
        "no example program is made only of covered forms"
    );
    assert!(
        rejected.is_empty(),
        "the parser rejects example programs the grammar covers: {rejected:#?}"
    );
}

#[test]
fn lark_and_json_cover_the_same_example_keywords_as_gbnf() {
    let gbnf = gbnf_grammar();
    let lark = lark_grammar(None);
    let json = json_grammar(None);
    let json_rules = json["rules"].as_object().expect("JSON rules object");

    let mut keywords = BTreeSet::new();
    for (_, text) in example_programs() {
        for keyword in statement_keywords(&text) {
            keywords.insert(keyword.to_owned());
        }
    }

    for keyword in &keywords {
        let in_gbnf = is_covered(&gbnf, keyword);
        let in_lark = is_covered(&lark, keyword);
        let in_json = json_rules
            .values()
            .any(|body| body.as_str().is_some_and(|text| is_covered(text, keyword)));
        assert_eq!(
            in_gbnf, in_lark,
            "GBNF and Lark disagree on coverage of keyword `{keyword}`"
        );
        assert_eq!(
            in_gbnf, in_json,
            "GBNF and JSON disagree on coverage of keyword `{keyword}`"
        );
    }

    let forms = json["forms"].as_array().expect("JSON forms array");
    assert_eq!(forms.len(), GRAMMAR_FORMS.len());
    for (entry, form) in forms.iter().zip(GRAMMAR_FORMS.iter()) {
        assert_eq!(entry["rule"], form.rule);
        assert_eq!(entry["lark_rule"], form.rule.replace('-', "_"));
        assert_eq!(entry["gbnf"], form.body);
        assert_eq!(entry["example"], form.example);
        assert!(
            parse(form.example).is_ok(),
            "example for `{}` failed to parse",
            form.rule
        );
    }
}

#[test]
fn catalog_exports_preserve_parity_across_formats() {
    let registry = Registry::from_sources(&[
        include_str!("../manifests/core.text_concat.json"),
        include_str!("../manifests/core.text_trim_final_lf.json"),
    ])
    .expect("sample registry");

    let gbnf = gbnf_with_catalog(&registry);
    let lark = lark_grammar(Some(&registry));
    let json = json_grammar(Some(&registry));
    let json_text = export_grammar(GrammarFormat::Json, Some(&registry));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&json_text).unwrap(),
        json
    );

    for applet in registry.applet_names() {
        assert!(
            gbnf.contains(&format!("\"{applet}\"")),
            "GBNF missing `{applet}`"
        );
        assert!(
            lark.contains(&format!("\"{applet}\"")),
            "Lark missing `{applet}`"
        );
        let in_json = json["catalog"]["applets"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["name"] == applet);
        assert!(in_json, "JSON catalog missing `{applet}`");
    }

    for manifest in registry.manifests().unwrap() {
        for example in &manifest.examples {
            assert!(
                parse(&example.program).is_ok(),
                "manifest example for `{}` failed to parse: {}",
                manifest.name,
                example.program
            );
        }
    }

    for form in GRAMMAR_FORMS {
        let gbnf_prefix = format!("{} ::= ", form.rule);
        let lark_prefix = format!("{}: ", form.rule.replace('-', "_"));
        assert!(
            gbnf.contains(&gbnf_prefix),
            "catalog GBNF missing `{}`",
            form.rule
        );
        assert!(
            lark.contains(&lark_prefix),
            "catalog Lark missing `{}`",
            form.rule
        );
        assert!(
            json["rules"].get(form.rule).is_some(),
            "catalog JSON missing `{}`",
            form.rule
        );
    }
}
