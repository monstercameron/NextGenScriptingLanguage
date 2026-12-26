//! Validates GitHub issue #433 deliverables:
//! - `docs/omarchy-upstream-rfc.md` (sections, honest grounding against
//!   `docs/omarchy-inventory.json` and `examples/omarchy-ports/`, cross-references)
//! - `packaging/omarchy-opt-in/` (`PKGBUILD`, `execute-omarchy.install`, `README.md`,
//!   `demo-branch-checklist.md`, coexistence invariants, no destructive hooks)

use serde_json::Value;
use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read_repo_file(rel: &str) -> String {
    let path = repo_root().join(rel);
    fs::read_to_string(&path).unwrap_or_else(|err| panic!("failed to read {rel}: {err}"))
}

fn cargo_package_version() -> String {
    let cargo_toml = read_repo_file("Cargo.toml");
    let mut in_package = false;
    for line in cargo_toml.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_package = trimmed == "[package]";
            continue;
        }
        if in_package {
            if let Some(rest) = trimmed.strip_prefix("version = ") {
                return rest.trim().trim_matches('"').to_owned();
            }
        }
    }
    panic!("Cargo.toml missing [package] version");
}

fn arch_pkgver(semver: &str) -> String {
    match semver.split_once('-') {
        Some((core, pre)) => format!(
            "{core}{}",
            pre.chars()
                .filter(|ch| *ch != '-' && *ch != '.')
                .collect::<String>()
        ),
        None => semver.to_owned(),
    }
}

fn count_omarchy_ports() -> (usize, usize) {
    let ports_dir = repo_root().join("examples/omarchy-ports");
    let mut top_level = 0usize;
    let mut subdirs = 0usize;
    for entry in fs::read_dir(&ports_dir).expect("read examples/omarchy-ports") {
        let path = entry.expect("dir entry").path();
        if path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("program") {
            top_level += 1;
        } else if path.is_dir() && path.join("port.program").is_file() {
            subdirs += 1;
        }
    }
    (top_level, subdirs)
}

fn strip_fenced_code(markdown: &str) -> Vec<(usize, &str)> {
    let mut out = Vec::new();
    let mut fence: Option<char> = None;
    let mut fence_len = 0usize;
    for (idx, line) in markdown.lines().enumerate() {
        let trimmed = line.trim_start();
        let leading_backticks = trimmed.bytes().take_while(|b| *b == b'`').count();
        let leading_tildes = trimmed.bytes().take_while(|b| *b == b'~').count();
        if leading_backticks >= 3 || leading_tildes >= 3 {
            let (ch, len) = if leading_backticks >= 3 {
                ('`', leading_backticks)
            } else {
                ('~', leading_tildes)
            };
            match fence {
                None => {
                    fence = Some(ch);
                    fence_len = len;
                }
                Some(open_ch) if open_ch == ch && len >= fence_len => {
                    fence = None;
                    fence_len = 0;
                }
                _ => {}
            }
            continue;
        }
        if fence.is_none() {
            out.push((idx + 1, line));
        }
    }
    out
}

fn extract_markdown_links(markdown: &str) -> Vec<(usize, String)> {
    let mut links = Vec::new();
    for (line_no, line) in strip_fenced_code(markdown) {
        let bytes = line.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b']' && i + 1 < bytes.len() && bytes[i + 1] == b'(' {
                let start = i + 2;
                let mut j = start;
                while j < bytes.len() && bytes[j] != b')' {
                    j += 1;
                }
                if j < bytes.len() {
                    let raw = line[start..j].trim();
                    let target = raw
                        .split_whitespace()
                        .next()
                        .unwrap_or("")
                        .trim_matches(|ch| ch == '<' || ch == '>');
                    if !target.is_empty() {
                        links.push((line_no, target.to_owned()));
                    }
                    i = j + 1;
                    continue;
                }
            }
            i += 1;
        }
    }
    links
}

fn check_balanced_delimiters(text: &str, label: &str) {
    let mut parens = 0i32;
    let mut braces = 0i32;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if !in_single && !in_double && trimmed.starts_with('#') {
            continue;
        }
        for ch in line.chars() {
            if escaped {
                escaped = false;
                continue;
            }
            if ch == '\\' && !in_single {
                escaped = true;
                continue;
            }
            if ch == '\'' && !in_double {
                in_single = !in_single;
                continue;
            }
            if ch == '"' && !in_single {
                in_double = !in_double;
                continue;
            }
            if in_single || in_double {
                continue;
            }
            match ch {
                '(' => parens += 1,
                ')' => parens -= 1,
                '{' => braces += 1,
                '}' => braces -= 1,
                _ => {}
            }
            assert!(parens >= 0, "{label}: unmatched ')' in line: {line}");
            assert!(braces >= 0, "{label}: unmatched '}}' in line: {line}");
        }
    }
    assert!(!in_single, "{label}: unterminated single quote");
    assert!(!in_double, "{label}: unterminated double quote");
    assert_eq!(parens, 0, "{label}: unbalanced parentheses");
    assert_eq!(braces, 0, "{label}: unbalanced braces");
}

fn pkgbuild_assignment<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let prefix = format!("{key}=");
    text.lines()
        .find_map(|line| line.strip_prefix(&prefix).map(str::trim))
}

#[test]
fn rfc_exists_and_has_required_sections() {
    let rfc = read_repo_file("docs/omarchy-upstream-rfc.md");
    let required_sections = [
        "## 1. Summary",
        "## 2. Non-goals",
        "## 3. Motivation",
        "## 4. Measured Evidence and Current Status",
        "## 5. Compatibility Matrix and Hard Boundaries",
        "## 6. Proposed Adoption Plan",
        "### Phase 1:",
        "### Phase 2:",
        "### Phase 3:",
        "## 7. Packaging and Coexistence",
        "## 8. Security, Trust Model, and Operational Impact",
        "## 9. Risks and Mitigations",
        "## 10. Alternatives Considered",
        "## 11. Open Questions for Omarchy Maintainers",
        "## 12. Rollback Plan",
        "## 13. References",
    ];
    for heading in required_sections {
        assert!(
            rfc.contains(heading),
            "docs/omarchy-upstream-rfc.md missing section {heading:?}"
        );
    }
}

#[test]
fn rfc_grounding_matches_inventory_and_ports() {
    let rfc = read_repo_file("docs/omarchy-upstream-rfc.md");
    let inventory: Value = serde_json::from_str(&read_repo_file("docs/omarchy-inventory.json"))
        .expect("inventory json");

    let tag = inventory["release_tag"].as_str().expect("release_tag");
    let commit = inventory["commit"].as_str().expect("commit");
    let command_count = inventory["command_count"].as_u64().expect("command_count");
    let bash_count = inventory["interpreters"]["#!/bin/bash"]
        .as_u64()
        .expect("bash count");
    let python_count = inventory["interpreters"]["#!/usr/bin/python3"]
        .as_u64()
        .expect("python count");
    let sourcing_count = inventory["commands_with_lexical_signal"]["sourcing"]
        .as_u64()
        .expect("sourcing count");

    let (top_ports, subdir_ports) = count_omarchy_ports();
    let total_ports = top_ports + subdir_ports;
    assert_eq!(
        total_ports, 30,
        "expected 30 ports (10 top-level + 20 subdirs), got {top_ports} + {subdir_ports}"
    );

    for expected in [
        tag,
        commit,
        &command_count.to_string(),
        &bash_count.to_string(),
        &python_count.to_string(),
        &sourcing_count.to_string(),
        "30 / 150 (not met)",
        "quickshell_wayland_smoke",
        "255",
        "sample-150.json",
        "untagged",
    ] {
        assert!(
            rfc.contains(expected),
            "docs/omarchy-upstream-rfc.md missing grounded fact {expected:?}"
        );
    }
    assert!(
        rfc.contains(&format!("{total_ports}")),
        "RFC must cite total port count {total_ports}"
    );
}

#[test]
fn rfc_and_packaging_docs_cross_references_resolve() {
    let root = repo_root();
    let docs = [
        "docs/omarchy-upstream-rfc.md",
        "packaging/omarchy-opt-in/README.md",
        "packaging/omarchy-opt-in/demo-branch-checklist.md",
    ];
    let mut checked_links = 0usize;
    for rel in docs {
        let doc_path = root.join(rel);
        let parent = doc_path.parent().expect("doc parent");
        let text = read_repo_file(rel);
        for (line_no, target) in extract_markdown_links(&text) {
            if target.contains("://") || target.starts_with('#') || target.starts_with("mailto:") {
                continue;
            }
            let file_part = target.split('#').next().unwrap_or("");
            if file_part.is_empty() {
                continue;
            }
            let resolved = parent.join(file_part);
            assert!(
                resolved.exists(),
                "{rel}:{line_no}: broken relative link {target:?} -> {}",
                resolved.display()
            );
            checked_links += 1;
        }
    }
    assert!(
        checked_links >= 15,
        "expected >= 15 checked local links, found {checked_links}"
    );
}

#[test]
fn pkgbuild_fields_and_coexistence_invariants() {
    let pkgbuild = read_repo_file("packaging/omarchy-opt-in/PKGBUILD");
    check_balanced_delimiters(&pkgbuild, "packaging/omarchy-opt-in/PKGBUILD");

    let expected_tag = cargo_package_version();
    let expected_pkgver = arch_pkgver(&expected_tag);

    assert_eq!(
        pkgbuild_assignment(&pkgbuild, "pkgname"),
        Some("execute-omarchy")
    );
    assert_eq!(
        pkgbuild_assignment(&pkgbuild, "_tag"),
        Some(expected_tag.as_str())
    );
    assert_eq!(
        pkgbuild_assignment(&pkgbuild, "pkgver"),
        Some(expected_pkgver.as_str())
    );
    assert_eq!(pkgbuild_assignment(&pkgbuild, "pkgrel"), Some("1"));
    assert_eq!(pkgbuild_assignment(&pkgbuild, "arch"), Some("('any')"));
    assert_eq!(pkgbuild_assignment(&pkgbuild, "license"), Some("('MIT')"));
    assert_eq!(pkgbuild_assignment(&pkgbuild, "provides"), Some("()"));
    assert_eq!(pkgbuild_assignment(&pkgbuild, "conflicts"), Some("()"));
    assert_eq!(pkgbuild_assignment(&pkgbuild, "replaces"), Some("()"));
    assert_eq!(
        pkgbuild_assignment(&pkgbuild, "install"),
        Some("execute-omarchy.install")
    );
    assert!(pkgbuild_assignment(&pkgbuild, "pkgdesc").is_some());
    assert!(pkgbuild_assignment(&pkgbuild, "url").is_some());
    assert!(pkgbuild_assignment(&pkgbuild, "depends")
        .is_some_and(|v| v.contains("'execute'") && v.contains("'bash'")));
    assert!(pkgbuild_assignment(&pkgbuild, "source")
        .is_some_and(|v| v.contains("refs/tags/v${_tag}.tar.gz")));
    assert!(pkgbuild_assignment(&pkgbuild, "sha256sums").is_some());
    assert!(pkgbuild.contains("package() {"));

    // Must not overwrite existing Omarchy binaries, /etc, or user dotfiles.
    for forbidden in [
        "/usr/bin/omarchy",
        "/usr/share/omarchy",
        "/etc/",
        "/home/",
        "~/.config",
    ] {
        assert!(
            !pkgbuild.contains(forbidden),
            "PKGBUILD must not touch {forbidden}"
        );
    }

    // Every repository source path installed by package() must exist.
    let root = repo_root();
    let referenced_sources = [
        "docs/omarchy-upstream-rfc.md",
        "packaging/omarchy-opt-in/README.md",
        "packaging/omarchy-opt-in/demo-branch-checklist.md",
        "packaging/omarchy-opt-in/execute-omarchy.install",
        "examples/omarchy-ports/README.md",
        "examples/omarchy-ports/sample-150.json",
        "LICENSE",
    ];
    for rel in referenced_sources {
        assert!(root.join(rel).is_file(), "missing packaged source {rel}");
    }
}

#[test]
fn install_script_is_informational_and_safe() {
    let script = read_repo_file("packaging/omarchy-opt-in/execute-omarchy.install");
    check_balanced_delimiters(&script, "packaging/omarchy-opt-in/execute-omarchy.install");

    for hook in [
        "post_install() {",
        "post_upgrade() {",
        "pre_remove() {",
        "post_remove() {",
    ] {
        assert!(script.contains(hook), "install script missing {hook}");
    }
    for forbidden in [
        "rm -rf",
        "systemctl enable",
        "systemctl start",
        "curl ",
        "wget ",
        "chmod -R",
        "ln -sf",
        "mv ",
    ] {
        assert!(
            !script.contains(forbidden),
            "install script must not run {forbidden:?}"
        );
    }
}

#[test]
fn demo_branch_checklist_covers_gates_and_rollback() {
    let checklist = read_repo_file("packaging/omarchy-opt-in/demo-branch-checklist.md");
    let checkbox_count = checklist
        .lines()
        .filter(|l| l.starts_with("- [ ] "))
        .count();
    assert!(
        checkbox_count >= 15,
        "expected >= 15 checklist items, found {checkbox_count}"
    );
    for required in [
        "v4.0.4",
        "c668141e9c42b13c80c9ca4ea108e11708c5e8a5",
        "execute shim install",
        "execute shim verify",
        "execute shim uninstall",
        "tools/port_compare.py",
        "tests/omarchy_interfaces.py",
        "sample-150.json",
        "Quickshell",
        "extra-x86_64-build",
        "namcap",
        "git revert",
        "pacman -R execute-omarchy",
    ] {
        assert!(
            checklist.contains(required),
            "demo-branch-checklist.md missing {required:?}"
        );
    }
}

#[test]
fn coexists_with_existing_aur_pkgbuilds() {
    let mut names = BTreeSet::new();
    for (rel, expected) in [
        ("packaging/aur/execute/PKGBUILD", "execute"),
        ("packaging/aur/execute-bin/PKGBUILD", "execute-bin"),
        ("packaging/omarchy-opt-in/PKGBUILD", "execute-omarchy"),
    ] {
        let text = read_repo_file(rel);
        let name = pkgbuild_assignment(&text, "pkgname").expect("pkgname");
        assert_eq!(name, expected, "{rel} pkgname mismatch");
        assert!(names.insert(name.to_owned()), "duplicate pkgname {name}");
    }
    assert_eq!(names.len(), 3);
}
