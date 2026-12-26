//! Keeps docs/migrating-from-bash.md honest: every ```program example in the guide
//! parses with the real parser, the guide maps at least forty idioms, and every
//! major Bash idiom section and Wave 5-10 capability is covered.

use std::fs;
use std::path::Path;

fn guide() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/migrating-from-bash.md");
    fs::read_to_string(path).unwrap()
}

/// The bodies of ```program fences, with the line where each fence opens.
fn program_examples(text: &str) -> Vec<(usize, String)> {
    let mut examples = Vec::new();
    let mut current: Option<(usize, String)> = None;
    for (index, line) in text.lines().enumerate() {
        match &mut current {
            None if line.trim_end() == "```program" => current = Some((index + 1, String::new())),
            Some((start, body)) if line.trim_end() == "```" => {
                examples.push((*start, std::mem::take(body)));
                current = None;
            }
            Some((_, body)) => {
                body.push_str(line);
                body.push('\n');
            }
            None => {}
        }
    }
    assert!(current.is_none(), "an unterminated ```program fence");
    examples
}

/// Returns `(line_number, info_string)` for every opening code fence and asserts
/// that all fences in the document are closed cleanly.
fn all_fences(text: &str) -> Vec<(usize, String)> {
    let mut fences = Vec::new();
    let mut open = false;
    for (index, line) in text.lines().enumerate() {
        let trimmed = line.trim_end();
        if let Some(rest) = trimmed.strip_prefix("```") {
            if !open {
                fences.push((index + 1, rest.trim().to_owned()));
                open = true;
            } else {
                assert!(
                    rest.trim().is_empty(),
                    "line {}: closing fence must not have an info string: {trimmed}",
                    index + 1
                );
                open = false;
            }
        }
    }
    assert!(
        !open,
        "unterminated code fence in docs/migrating-from-bash.md"
    );
    fences
}

#[test]
fn every_program_example_in_the_guide_parses() {
    let examples = program_examples(&guide());
    assert!(
        examples.len() >= 35,
        "expected the expanded guide's examples, found {}",
        examples.len()
    );
    let mut failures = Vec::new();
    for (line, source) in &examples {
        if let Err(error) = flow::parser::parse(source) {
            failures.push(format!("example at line {line}: {error:#}\n{source}"));
        }
    }
    assert!(
        failures.is_empty(),
        "{} failing examples: {}",
        failures.len(),
        failures.join(" ### ").replace('\n', " | ")
    );
}

#[test]
fn all_fences_are_balanced_and_use_known_languages() {
    let allowed = ["program", "bash", "text"];
    let fences = all_fences(&guide());
    assert!(!fences.is_empty(), "expected fenced examples in the guide");
    for (line, lang) in fences {
        assert!(
            allowed.contains(&lang.as_str()),
            "line {line}: unexpected fence language `{lang}` (expected one of {allowed:?})"
        );
    }
}

#[test]
fn the_guide_maps_at_least_forty_idioms() {
    // Each idiom is one table row with four cells: idiom, Execute form, status, notes.
    // The status cell must be one of the five status words the guide defines.
    let statuses = ["supported", "applet", "partial", "missing", "by design"];
    let rows = guide()
        .lines()
        .filter(|line| {
            let inner = line.trim().trim_start_matches('|').trim_end_matches('|');
            let cells: Vec<&str> = inner.split(" | ").map(str::trim).collect();
            cells.len() == 4 && statuses.contains(&cells[2])
        })
        .count();
    assert!(
        rows >= 80,
        "the expanded guide maps {rows} idioms, expected at least 80"
    );
}

#[test]
fn the_guide_covers_all_major_idiom_sections() {
    let text = guide();
    let required_sections = [
        "## Strict mode, status, exit and error handling",
        "## Quoting, words and globs",
        "## Inputs, variables, defaults and flags",
        "## Arrays, lists and associative arrays",
        "## Tests, conditionals, regex and glob matching",
        "## Loops, lines and concurrency",
        "## Functions and reusable modules",
        "## Strings and numbers",
        "## Command substitution and temporary files",
        "## Redirection and pipes",
        "## Structured data and configuration formats",
        "## Working directory",
        "## Processes, jobs, waits and signals",
        "## Traps and cleanup",
        "## System and desktop idioms",
        "## Sourcing, eval, locks and privilege",
        "## Sourced shell boundaries",
        "## Idioms without a form",
        "## Walkthroughs",
    ];
    let missing: Vec<&str> = required_sections
        .into_iter()
        .filter(|heading| !text.contains(heading))
        .collect();
    assert!(
        missing.is_empty(),
        "docs/migrating-from-bash.md is missing required sections: {missing:?}"
    );
}

#[test]
fn the_guide_covers_wave_5_to_10_capabilities() {
    let text = guide();
    let required_tokens = [
        "use value",
        "execute env",
        "otherwise if",
        "number.compare",
        "text.regex_match",
        "text.regex_find_all",
        "text.regex_replace",
        "text.regex_split",
        "text.glob_match",
        "for each",
        "parallel for each",
        "list.make",
        "list.append",
        "list.count",
        "list.sort",
        "list.unique",
        "record.make",
        "record.set",
        "json.get",
        "json.set",
        "json.has",
        "json.keys",
        "json.merge",
        "json.delete",
        "then save to",
        "then append to",
        "and stderr to",
        "and discard stderr",
        "with temporary directory",
        "try",
        "catch",
        "finally",
        "and keep status as",
        "and kill after",
        "define a program named",
        "# execute-modules:",
        "jsonl.parse",
        "tsv.parse",
        "csv.parse",
        "toml.parse",
        "yaml.parse",
        "ini.parse",
        "jsonc.edit_content",
        "env.load",
        "systemd.unit_state",
        "apt.ensure",
        "snap.list",
        "pkg.ensure",
        "dbus.call",
        "gsettings.get",
        "hypr.request",
        "http.get",
        "inhibit.acquire",
        "app.launch",
        "sudo.status",
        "state.flag_set",
        "proc.find",
        "wait.until",
        "sourced-shell.md",
    ];
    let missing: Vec<&str> = required_tokens
        .into_iter()
        .filter(|token| !text.contains(token))
        .collect();
    assert!(
        missing.is_empty(),
        "docs/migrating-from-bash.md is missing Wave 5-10 idioms: {missing:?}"
    );
}

#[test]
fn the_extractor_finds_each_fence_once() {
    let sample = "text\n```program\nrun \"true\"\n```\n```bash\nnot a program\n```\n";
    let examples = program_examples(sample);
    assert_eq!(examples, vec![(2, "run \"true\"\n".to_owned())]);
}
