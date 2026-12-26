//! Issue #434: the community files exist and carry the structure GitHub requires.
//!
//! These checks read the repository files as text. They do not parse YAML, because the
//! crate has no YAML dependency; the forms are also validated with a YAML parser in CI
//! and checked by GitHub when they load.

use std::collections::HashSet;
use std::fs;
use std::path::Path;

fn read_repo_file(relative: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(relative);
    fs::read_to_string(&path).unwrap_or_else(|error| panic!("cannot read {relative}: {error}"))
}

const COMMUNITY_FORMS: [&str; 3] = [
    ".github/ISSUE_TEMPLATE/port-command.yml",
    ".github/ISSUE_TEMPLATE/new-applet.yml",
    ".github/ISSUE_TEMPLATE/docs-gap.yml",
];

const ALL_FORMS: [&str; 5] = [
    ".github/ISSUE_TEMPLATE/port-command.yml",
    ".github/ISSUE_TEMPLATE/new-applet.yml",
    ".github/ISSUE_TEMPLATE/docs-gap.yml",
    ".github/ISSUE_TEMPLATE/bug_report.yml",
    ".github/ISSUE_TEMPLATE/feature_request.yml",
];

const VALID_FIELD_TYPES: [&str; 5] = ["markdown", "textarea", "input", "dropdown", "checkboxes"];

#[test]
fn issue_forms_declare_name_description_and_body() {
    for form in ALL_FORMS {
        let text = read_repo_file(form);
        assert!(text.starts_with("name: "), "{form} must start with name:");
        assert!(
            text.contains("\ndescription: "),
            "{form} needs a description"
        );
        assert!(text.contains("\nbody:\n"), "{form} needs a body list");
        assert!(!text.contains('\t'), "{form} must not contain tabs");
    }
    for form in COMMUNITY_FORMS {
        let text = read_repo_file(form);
        assert!(text.contains("\ntitle: "), "{form} needs a title prefix");
        assert!(text.contains("\nlabels: "), "{form} needs default labels");
    }
}

#[test]
fn every_issue_form_field_has_valid_type_and_unique_id() {
    for form in ALL_FORMS {
        let text = read_repo_file(form);
        let lines: Vec<&str> = text.lines().collect();
        let mut fields = 0;
        let mut seen_ids = HashSet::new();
        for (index, line) in lines.iter().enumerate() {
            let Some(field_type) = line.strip_prefix("  - type: ") else {
                continue;
            };
            let field_type = field_type.trim();
            assert!(
                VALID_FIELD_TYPES.contains(&field_type),
                "{form} field at line {} uses unknown type {field_type:?}",
                index + 1
            );
            if field_type == "markdown" {
                continue;
            }
            fields += 1;
            let id = lines
                .get(index + 1)
                .and_then(|next| next.strip_prefix("    id: "))
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .unwrap_or_else(|| {
                    panic!("{form} field at line {} has no id", index + 1);
                });
            assert!(
                seen_ids.insert(id.to_owned()),
                "{form} duplicates field id {id:?}"
            );
            if matches!(field_type, "dropdown" | "checkboxes") {
                let block_end = lines[index + 1..]
                    .iter()
                    .position(|next| next.starts_with("  - type: "))
                    .map_or(lines.len(), |offset| index + 1 + offset);
                let block = &lines[index..block_end];
                let has_option = block.iter().any(|entry| entry.starts_with("        - "));
                assert!(
                    has_option,
                    "{form} {field_type} field {id:?} must declare at least one option"
                );
            }
        }
        assert!(fields > 0, "{form} declares no fields");
    }
}

#[test]
fn issue_template_chooser_links_discussions_and_guides() {
    let text = read_repo_file(".github/ISSUE_TEMPLATE/config.yml");
    assert!(!text.contains('\t'), "config.yml must not contain tabs");
    assert!(
        text.starts_with("blank_issues_enabled: "),
        "config.yml must declare blank_issues_enabled"
    );
    assert!(
        text.contains("\ncontact_links:\n"),
        "config.yml must declare contact_links"
    );

    let names = text.matches("\n  - name: ").count();
    let urls = text.matches("\n    url: https://").count();
    let abouts = text.matches("\n    about: ").count();
    assert!(
        names >= 3,
        "config.yml should list at least 3 contact links"
    );
    assert_eq!(names, urls, "every contact link needs an https url");
    assert_eq!(names, abouts, "every contact link needs an about line");

    assert!(
        text.contains("/NextGenScriptingLanguage/discussions"),
        "config.yml must link GitHub Discussions"
    );
    assert!(
        text.contains("/blob/main/docs/README.md"),
        "config.yml must link documentation"
    );
    assert!(
        text.contains("/playground/"),
        "config.yml must link the browser playground"
    );
}

#[test]
fn code_of_conduct_follows_contributor_covenant_without_placeholders() {
    let text = read_repo_file("CODE_OF_CONDUCT.md");
    assert!(
        text.starts_with("# Contributor Covenant Code of Conduct\n"),
        "CODE_OF_CONDUCT.md must use the Contributor Covenant title"
    );
    for heading in [
        "\n## Our Pledge\n",
        "\n## Our Standards\n",
        "\n## Enforcement Responsibilities\n",
        "\n## Scope\n",
        "\n## Enforcement\n",
        "\n## Enforcement Guidelines\n",
        "\n## Attribution\n",
    ] {
        assert!(
            text.contains(heading),
            "CODE_OF_CONDUCT.md missing section {heading:?}"
        );
    }
    assert!(
        text.contains("version 2.1"),
        "CODE_OF_CONDUCT.md should cite Contributor Covenant version 2.1"
    );
    assert!(
        text.contains("@monstercameron"),
        "CODE_OF_CONDUCT.md must name the enforcement maintainer"
    );
    assert!(
        !text.contains("[INSERT"),
        "CODE_OF_CONDUCT.md must not retain unfilled template placeholders"
    );
}

#[test]
fn codeowners_covers_repository_areas() {
    let text = read_repo_file(".github/CODEOWNERS");
    assert!(!text.contains('\t'), "CODEOWNERS must not contain tabs");
    let owner_lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim_start().starts_with('#') && !line.trim().is_empty())
        .collect();
    for line in &owner_lines {
        let mut parts = line.split_whitespace();
        let pattern = parts.next().unwrap_or("");
        let owner = parts.next().unwrap_or("");
        assert!(!pattern.is_empty(), "CODEOWNERS has empty pattern: {line}");
        assert!(
            owner.starts_with('@'),
            "CODEOWNERS rule must assign an @owner: {line}"
        );
    }
    for path in [
        "/src/",
        "/manifests/",
        "/src/bundled_manifests/",
        "/tests/",
        "/fuzz/",
        "/examples/",
        "/examples/omarchy-ports/",
        "/tools/",
        "/browser/",
        "/web/",
        "/editors/",
        "/docs/",
        "/.github/",
        "/Cargo.toml",
        "/Cargo.lock",
        "/browser/Cargo.toml",
        "/browser/Cargo.lock",
        "/deny.toml",
        "/CONTRIBUTING.md",
        "/CODE_OF_CONDUCT.md",
        "/SECURITY.md",
    ] {
        assert!(
            owner_lines.iter().any(|line| {
                line.starts_with(&format!("{path} ")) && line.contains("@monstercameron")
            }),
            "CODEOWNERS must assign {path} to @monstercameron"
        );
    }
    assert!(
        owner_lines
            .iter()
            .any(|line| line.starts_with("* @monstercameron")),
        "CODEOWNERS needs a default owner"
    );
}

#[test]
fn contributing_documents_review_policy_sla_and_community_files() {
    let text = read_repo_file("CONTRIBUTING.md");
    for required in [
        "\n## Review and merge\n",
        "\n### Maintainers and merge authority\n",
        "\n### Review expectations (best-effort targets)\n",
        "\n### Checks expected before merge\n",
        "\n## Starting points\n",
        ".github/CODEOWNERS",
        ".github/ISSUE_TEMPLATE/config.yml",
        ".github/ISSUE_TEMPLATE/port-command.yml",
        ".github/ISSUE_TEMPLATE/new-applet.yml",
        ".github/ISSUE_TEMPLATE/docs-gap.yml",
        "CODE_OF_CONDUCT.md",
        "SECURITY.md",
        "docs/platforms.md",
        "/NextGenScriptingLanguage/discussions",
        "good first issue",
    ] {
        assert!(
            text.contains(required),
            "CONTRIBUTING.md must mention {required:?}"
        );
    }
    for referenced in [
        ".github/CODEOWNERS",
        ".github/ISSUE_TEMPLATE/config.yml",
        ".github/ISSUE_TEMPLATE/port-command.yml",
        ".github/ISSUE_TEMPLATE/new-applet.yml",
        ".github/ISSUE_TEMPLATE/docs-gap.yml",
        "CODE_OF_CONDUCT.md",
        "SECURITY.md",
        "docs/platforms.md",
    ] {
        assert!(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join(referenced)
                .is_file(),
            "referenced community file does not exist: {referenced}"
        );
    }
}
