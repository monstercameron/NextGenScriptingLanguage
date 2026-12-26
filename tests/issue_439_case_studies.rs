//! Keeps docs/case-studies/ honest: all three published migration case studies
//! and their index exist, cite real repository paths whose links resolve, contain
//! before/after evidence sections, and every ```program fence parses cleanly with
//! `flow::parser::parse`.

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

const STUDY_FILES: [&str; 3] = [
    "01-theme-set-vscode.md",
    "02-monitor-profile.md",
    "03-theme-refresh-checkpoint-resume.md",
];

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn case_studies_dir() -> PathBuf {
    repo_root().join("docs/case-studies")
}

fn read_study(name: &str) -> String {
    let path = case_studies_dir().join(name);
    fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// Extract `(opening_line, body)` for every ```program fence in `text`.
fn program_examples(text: &str) -> Vec<(usize, String)> {
    let mut examples = Vec::new();
    let mut current: Option<(usize, String)> = None;
    for (index, line) in text.lines().enumerate() {
        let trimmed = line.trim_end();
        match &mut current {
            None if trimmed == "```program" => current = Some((index + 1, String::new())),
            Some((start, body)) if trimmed == "```" => {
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
    assert!(current.is_none(), "unterminated ```program fence");
    examples
}

/// Extract `(opening_line, info_string)` for all code fences and assert balance.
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
                    "line {}: closing fence must not carry an info string: {trimmed}",
                    index + 1
                );
                open = false;
            }
        }
    }
    assert!(!open, "unterminated code fence");
    fences
}

/// Extract inline Markdown link targets from prose lines (ignoring fenced code).
fn markdown_links(text: &str) -> Vec<(usize, String)> {
    let mut links = Vec::new();
    let mut in_fence = false;
    for (index, line) in text.lines().enumerate() {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let bytes = line.as_bytes();
        let mut cursor = 0;
        while cursor < bytes.len() {
            let Some(rel_open) = line[cursor..].find("](") else {
                break;
            };
            let start = cursor + rel_open + 2;
            let Some(rel_close) = line[start..].find(')') else {
                break;
            };
            let target = line[start..start + rel_close]
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_matches(|ch| ch == '<' || ch == '>');
            if !target.is_empty() {
                links.push((index + 1, target.to_owned()));
            }
            cursor = start + rel_close + 1;
        }
    }
    links
}

#[test]
fn all_case_study_files_and_index_exist() {
    let dir = case_studies_dir();
    let readme = read_study("README.md");
    assert!(!readme.trim().is_empty());
    for file in STUDY_FILES {
        let path = dir.join(file);
        assert!(path.is_file(), "missing case study: {}", path.display());
        assert!(
            readme.contains(file),
            "docs/case-studies/README.md must link {file}"
        );
    }
}

#[test]
fn every_program_fence_in_case_studies_parses_cleanly() {
    let mut total_examples = 0;
    let mut failures = Vec::new();
    for file in ["README.md"].into_iter().chain(STUDY_FILES.iter().copied()) {
        let text = read_study(file);
        let allowed = ["program", "bash", "sh", "text", "json"];
        for (line, lang) in all_fences(&text) {
            assert!(
                allowed.contains(&lang.as_str()),
                "{file}:{line}: unexpected fence language `{lang}`"
            );
        }
        let examples = program_examples(&text);
        if file != "README.md" {
            assert!(
                !examples.is_empty(),
                "{file} must contain at least one ```program example"
            );
        }
        for (line, source) in &examples {
            total_examples += 1;
            if let Err(error) = flow::parser::parse(source) {
                failures.push(format!("{file}:{line}: {error:#}\n{source}"));
            }
        }
    }
    assert!(
        total_examples >= 5,
        "expected >= 5 parsed ```program examples across case studies, found {total_examples}"
    );
    assert!(
        failures.is_empty(),
        "{} failing ```program examples:\n{}",
        failures.len(),
        failures.join("\n---\n")
    );
}

#[test]
fn all_local_links_resolve_inside_the_repository() {
    let root = repo_root().canonicalize().unwrap();
    let dir = case_studies_dir();
    let mut checked = 0;
    for file in ["README.md"].into_iter().chain(STUDY_FILES.iter().copied()) {
        let source = read_study(file);
        for (line, target) in markdown_links(&source) {
            if target.starts_with("http://")
                || target.starts_with("https://")
                || target.starts_with("mailto:")
                || target.starts_with('#')
            {
                continue;
            }
            let path_part = target.split('#').next().unwrap_or("");
            if path_part.is_empty() {
                continue;
            }
            let candidate = dir.join(path_part);
            let resolved = candidate.canonicalize().unwrap_or_else(|error| {
                panic!("{file}:{line}: broken link `{target}`: {error}");
            });
            assert!(
                resolved.starts_with(&root),
                "{file}:{line}: link `{target}` escapes repository root"
            );
            checked += 1;
        }
    }
    assert!(
        checked >= 20,
        "expected >= 20 resolved local links across case studies, found {checked}"
    );
}

#[test]
fn each_case_study_cites_real_repo_paths_and_evidence_sections() {
    let root = repo_root();
    let required_sections = [
        "## Before and after comparison",
        "## Before and after code",
        "## Failure modes prevented",
        "checkpoint",
        "## Honest",
    ];
    let required_paths: [(&str, &[&str]); 3] = [
        (
            "01-theme-set-vscode.md",
            &[
                "tests/fixtures/omarchy-rewrites/10-theme-set-vscode/upstream/bin/omarchy-theme-set-vscode",
                "examples/omarchy-rewrites/10-theme-set-vscode.program",
                "tests/omarchy_rewrites/test_10_vscode_theme.py",
                "153 lines",
                "382 lines",
            ],
        ),
        (
            "02-monitor-profile.md",
            &[
                "examples/omarchy-ports/omarchy-monitor-profile/monitor-profile.program",
                "examples/omarchy-ports/omarchy-monitor-profile/profiles.json",
                "examples/omarchy-ports/omarchy-monitor-profile/fault-cases.json",
                "tests/issue_335_monitor_profile.rs",
                "105 lines",
            ],
        ),
        (
            "03-theme-refresh-checkpoint-resume.md",
            &[
                "examples/demo/theme-refresh.program",
                "examples/demo/walkthrough.sh",
                "examples/demo/fixtures/bin/hyprctl",
                "tests/demo_walkthrough.rs",
                "24 lines",
            ],
        ),
    ];

    let mut seen_studies = BTreeSet::new();
    for (file, markers) in required_paths {
        seen_studies.insert(file);
        let text = read_study(file);
        for section in required_sections {
            assert!(
                text.contains(section),
                "{file} missing required evidence section/topic `{section}`"
            );
        }
        for marker in markers {
            assert!(text.contains(marker), "{file} missing `{marker}`");
            if marker.contains('/') {
                assert!(
                    root.join(marker).exists(),
                    "{file} cites non-existent repository path `{marker}`"
                );
            }
        }
    }
    assert_eq!(seen_studies.len(), STUDY_FILES.len());
}
