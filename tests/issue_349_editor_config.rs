//! Keeps the in-repo editor and GitHub language metadata for `.program` files in place:
//! the Linguist detectability override, the existing LF rule, the VS Code language
//! configuration for comments, brackets, raw blocks and Enter rules, the tree-sitter
//! package under `editors/tree-sitter-execute/`, and the ready-to-submit GitHub Linguist
//! stanza under `editors/linguist/languages.yml`.

const GITATTRIBUTES: &str = include_str!("../.gitattributes");
const LANGUAGE_CONFIGURATION: &str = include_str!("../editors/vscode/language-configuration.json");
const VSCODE_PACKAGE: &str = include_str!("../editors/vscode/package.json");
const VSCODE_GRAMMAR: &str = include_str!("../editors/vscode/syntaxes/execute.tmLanguage.json");
const LINGUIST_YAML: &str = include_str!("../editors/linguist/languages.yml");
const TS_PACKAGE: &str = include_str!("../editors/tree-sitter-execute/package.json");
const TS_GRAMMAR: &str = include_str!("../editors/tree-sitter-execute/grammar.js");
const TS_HIGHLIGHTS: &str = include_str!("../editors/tree-sitter-execute/queries/highlights.scm");
const TS_INDENTS: &str = include_str!("../editors/tree-sitter-execute/queries/indents.scm");
const TS_FOLDS: &str = include_str!("../editors/tree-sitter-execute/queries/folds.scm");
const TS_CORPUS: &str = include_str!("../editors/tree-sitter-execute/corpus/basic.txt");
const TS_README: &str = include_str!("../editors/tree-sitter-execute/README.md");

fn gitattributes_lines() -> Vec<&'static str> {
    GITATTRIBUTES.lines().map(str::trim_end).collect()
}

fn assert_balanced_sexp(source: &str, label: &str) {
    let mut depth: i32 = 0;
    let mut in_string = false;
    let mut escape = false;
    let mut in_comment = false;

    for ch in source.chars() {
        if in_comment {
            if ch == '\n' {
                in_comment = false;
            }
            continue;
        }
        if in_string {
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            ';' => in_comment = true,
            '"' => in_string = true,
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                assert!(depth >= 0, "{label} has an unmatched closing parenthesis");
            }
            _ => {}
        }
    }

    assert!(!in_string, "{label} has an unterminated string literal");
    assert_eq!(depth, 0, "{label} has unbalanced parentheses");
}

fn yaml_scalar<'a>(yaml: &'a str, key: &str) -> Option<&'a str> {
    let prefix = format!("  {key}:");
    for raw in yaml.lines() {
        let line = raw.trim_end();
        if let Some(rest) = line.strip_prefix(&prefix) {
            return Some(rest.trim().trim_matches('"'));
        }
    }
    None
}

fn yaml_list_items<'a>(yaml: &'a str, key: &str) -> Vec<&'a str> {
    let prefix = format!("  {key}:");
    let mut items = Vec::new();
    let mut in_list = false;
    for raw in yaml.lines() {
        let line = raw.trim_end();
        if line == prefix {
            in_list = true;
            continue;
        }
        if in_list {
            if let Some(item) = line.strip_prefix("    - ") {
                items.push(item.trim().trim_matches('"'));
            } else if line.trim().is_empty() || line.trim_start().starts_with('#') {
                continue;
            } else {
                break;
            }
        }
    }
    items
}

fn is_hex_color(value: &str) -> bool {
    let Some(hex) = value.strip_prefix('#') else {
        return false;
    };
    hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

#[test]
fn program_files_keep_lf_and_skip_linguist_guessing() {
    let lines = gitattributes_lines();
    assert!(
        lines.contains(&"*.program text eol=lf"),
        "the LF rule must stay"
    );
    assert!(
        lines.contains(&"*.program linguist-detectable=false"),
        "*.program must be excluded from the Linguist classifier"
    );
    assert!(
        lines.contains(&"* text=auto"),
        "the global text rule must stay in place"
    );
}

#[test]
fn language_configuration_covers_comments_brackets_and_raw_blocks() {
    let config: serde_json::Value =
        serde_json::from_str(LANGUAGE_CONFIGURATION).expect("language configuration is valid JSON");

    assert_eq!(config["comments"]["lineComment"], "#");

    let brackets = config["brackets"].as_array().expect("brackets is an array");
    for (open, close) in [("[", "]"), ("{", "}")] {
        assert!(
            brackets
                .iter()
                .any(|pair| pair[0] == open && pair[1] == close),
            "bracket pair {open}{close} is missing"
        );
    }

    let markers = &config["folding"]["markers"];
    assert_eq!(
        config["folding"]["offSide"], true,
        "offside folding must stay"
    );
    let start = markers["start"].as_str().expect("raw block start marker");
    let end = markers["end"].as_str().expect("raw block end marker");

    // The opener is a triple quote at the end of a line, preceded by a space and content,
    // and the closer is a line holding only the triple quote.
    assert_eq!(start, r#"\S.*[ \t]"""\s*$"#);
    assert_eq!(end, r#"^\s*"""\s*$"#);

    let on_enter = config["onEnterRules"]
        .as_array()
        .expect("onEnterRules is an array");
    assert!(!on_enter.is_empty(), "onEnterRules must not be empty");
    let before = on_enter[0]["beforeText"]
        .as_str()
        .expect("onEnterRules[0].beforeText is a string");
    for expected in [
        "if|while",
        "otherwise\\s+if",
        "parallel\\s+",
        "catch",
        "on\\s+(?:exit|interrupt|schedule",
        "spawn\\s+as",
        "with\\s+temporary",
        "graph\\s+",
        "define\\s+a\\s+program\\s+named",
        "whenever",
        "every\\s+",
    ] {
        assert!(
            before.contains(expected),
            "onEnterRules beforeText is missing {expected:?}"
        );
    }
}

#[test]
fn tree_sitter_package_and_metadata_match_vscode_scope() {
    let ts_pkg: serde_json::Value =
        serde_json::from_str(TS_PACKAGE).expect("tree-sitter package.json is valid JSON");
    let vscode_pkg: serde_json::Value =
        serde_json::from_str(VSCODE_PACKAGE).expect("vscode package.json is valid JSON");
    let vscode_grammar: serde_json::Value =
        serde_json::from_str(VSCODE_GRAMMAR).expect("vscode tmLanguage.json is valid JSON");

    let vscode_scope = vscode_grammar["scopeName"]
        .as_str()
        .expect("vscode grammar scopeName");
    assert_eq!(vscode_scope, "source.execute");
    assert_eq!(
        vscode_pkg["contributes"]["grammars"][0]["scopeName"],
        vscode_scope
    );

    assert_eq!(ts_pkg["name"], "tree-sitter-execute");
    assert_eq!(ts_pkg["license"], "MIT");

    let entry = &ts_pkg["tree-sitter"][0];
    assert_eq!(entry["scope"], vscode_scope);
    assert_eq!(entry["file-types"][0], "program");
    assert_eq!(entry["highlights"], "queries/highlights.scm");
    assert_eq!(entry["indents"], "queries/indents.scm");
    assert_eq!(entry["folds"], "queries/folds.scm");
    assert!(
        entry["first-line-regex"]
            .as_str()
            .is_some_and(|s| s.contains("execute")),
        "first-line-regex must match execute shebangs"
    );
}

#[test]
fn tree_sitter_grammar_covers_required_language_forms() {
    assert!(
        TS_GRAMMAR.contains("name: \"execute\""),
        "grammar name must be execute"
    );
    for rule in [
        "header_comment:",
        "comment:",
        "version_declaration:",
        "accept_declaration:",
        "produce_declaration:",
        "define_program_statement:",
        "use_statement:",
        "run_statement:",
        "then_statement:",
        "pipe_statement:",
        "with_arguments:",
        "if_statement:",
        "otherwise_if_statement:",
        "otherwise_statement:",
        "for_each_statement:",
        "parallel_for_each_statement:",
        "repeat_statement:",
        "while_statement:",
        "try_statement:",
        "catch_statement:",
        "finally_statement:",
        "on_lifecycle_statement:",
        "listen_statement:",
        "whenever_statement:",
        "on_schedule_statement:",
        "every_statement:",
        "stream_statement:",
        "screen_open_statement:",
        "graph_block:",
        "raw_string:",
        "string:",
        "list:",
        "record:",
        "number:",
        "boolean:",
        "null:",
    ] {
        assert!(
            TS_GRAMMAR.contains(rule),
            "grammar.js is missing rule {rule}"
        );
    }
    assert!(
        TS_GRAMMAR.contains("\"use\",\n          \"value\"")
            && TS_GRAMMAR.contains("\"use\", \"bytes\""),
        "grammar.js must cover use value and use bytes"
    );
    assert!(
        TS_GRAMMAR.contains("\"end\",\n        \"graph\""),
        "grammar.js must terminate graph blocks with end graph"
    );
}

#[test]
fn tree_sitter_queries_and_corpus_are_complete() {
    for (label, scm) in [
        ("highlights.scm", TS_HIGHLIGHTS),
        ("indents.scm", TS_INDENTS),
        ("folds.scm", TS_FOLDS),
    ] {
        assert!(!scm.trim().is_empty(), "{label} must not be empty");
        assert_balanced_sexp(scm, label);
    }

    for capture in [
        "@comment",
        "@keyword",
        "@keyword.control",
        "@string",
        "@number",
        "@boolean",
        "@constant.builtin",
        "@type.builtin",
    ] {
        assert!(
            TS_HIGHLIGHTS.contains(capture),
            "highlights.scm is missing capture {capture}"
        );
    }
    assert!(TS_INDENTS.contains("@indent.begin"));
    assert!(TS_INDENTS.contains("@indent.end"));
    assert!(TS_INDENTS.contains("@indent.branch"));
    assert!(TS_FOLDS.contains("@fold"));

    let separators = TS_CORPUS
        .lines()
        .filter(|line| line.trim() == "---")
        .count();
    assert!(
        separators >= 4,
        "corpus/basic.txt should include at least 4 test cases, found {separators}"
    );
    for needle in [
        "(version_declaration",
        "(accept_declaration",
        "(produce_declaration",
        "(raw_string)",
        "(record",
        "(if_statement",
        "(parallel_for_each_statement",
        "(on_lifecycle_statement)",
        "(define_program_statement",
        "(whenever_statement",
        "(stream_statement",
        "(screen_open_statement",
        "(graph_block",
    ] {
        assert!(
            TS_CORPUS.contains(needle),
            "corpus/basic.txt is missing expected node {needle}"
        );
    }

    assert!(
        TS_README.contains("grammar.js")
            && TS_README.contains("highlights.scm")
            && TS_README.contains("indents.scm")
            && TS_README.contains("folds.scm")
            && TS_README.contains("corpus/basic.txt"),
        "README.md must document the tree-sitter package layout"
    );
}

#[test]
fn linguist_stanza_matches_vscode_scope_and_metadata() {
    let vscode_grammar: serde_json::Value =
        serde_json::from_str(VSCODE_GRAMMAR).expect("vscode tmLanguage.json is valid JSON");
    let vscode_scope = vscode_grammar["scopeName"]
        .as_str()
        .expect("vscode grammar scopeName");

    assert!(
        LINGUIST_YAML
            .lines()
            .any(|line| line.trim_end() == "Execute:"),
        "languages.yml must define the top-level Execute entry"
    );
    assert_eq!(yaml_scalar(LINGUIST_YAML, "type"), Some("programming"));
    assert_eq!(yaml_scalar(LINGUIST_YAML, "tm_scope"), Some(vscode_scope));

    let color = yaml_scalar(LINGUIST_YAML, "color").expect("color field");
    assert!(
        is_hex_color(color),
        "Linguist color must be #RRGGBB hex, got {color:?}"
    );

    assert!(
        yaml_scalar(LINGUIST_YAML, "ace_mode").is_some_and(|s| !s.is_empty()),
        "ace_mode must be set"
    );
    assert!(
        yaml_scalar(LINGUIST_YAML, "codemirror_mode").is_some_and(|s| !s.is_empty()),
        "codemirror_mode must be set"
    );
    assert_eq!(
        yaml_list_items(LINGUIST_YAML, "extensions"),
        vec![".program"]
    );
    assert_eq!(
        yaml_list_items(LINGUIST_YAML, "interpreters"),
        vec!["execute"]
    );
}
