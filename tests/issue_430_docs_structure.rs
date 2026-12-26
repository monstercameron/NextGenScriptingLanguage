//! Issue #430: docs are structured around the four Diátaxis quadrants, with
//! evidence and history separated outside the main adopter onboarding path.

use std::fs;
use std::path::PathBuf;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read(rel: &str) -> String {
    let path = repo_root().join(rel);
    fs::read_to_string(&path).unwrap_or_else(|err| panic!("failed to read {rel}: {err}"))
}

fn heading_pos(text: &str, heading: &str) -> usize {
    text.find(heading)
        .unwrap_or_else(|| panic!("missing expected heading/marker: {heading}"))
}

fn local_markdown_links(markdown: &str) -> Vec<String> {
    let mut links = Vec::new();
    let mut in_fence = false;
    for line in markdown.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let mut rest = line;
        while let Some(mid) = rest.find("](") {
            let after = &rest[mid + 2..];
            let Some(end) = after.find(')') else {
                break;
            };
            let raw = after[..end].trim();
            let target = raw
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_matches(|c| c == '<' || c == '>');
            if !target.is_empty()
                && !target.starts_with("http://")
                && !target.starts_with("https://")
                && !target.starts_with("mailto:")
            {
                links.push(target.to_string());
            }
            rest = &after[end + 1..];
        }
    }
    links
}

fn assert_links_exist(rel: &str) {
    let root = repo_root();
    let doc_path = root.join(rel);
    let doc_dir = doc_path.parent().unwrap_or(&root);
    let text = read(rel);
    for target in local_markdown_links(&text) {
        let path_part = target.split('#').next().unwrap_or("");
        if path_part.is_empty() {
            continue;
        }
        let resolved: PathBuf = doc_dir.join(path_part);
        assert!(
            resolved.exists(),
            "{rel} contains broken local link target `{target}` (resolved to {})",
            resolved.display()
        );
    }
}

#[test]
fn readme_is_concise_and_follows_diataxis_navigation() {
    let readme = read("README.md");
    let line_count = readme.lines().count();
    assert!(
        line_count < 200,
        "README.md must stay under 200 lines (got {line_count})"
    );

    for marker in [
        "## Quickstart",
        "## Documentation",
        "**Tutorials**",
        "**How-to guides**",
        "**Reference**",
        "**Explanation**",
        "Evidence and history (outside the main path)",
        "docs/README.md#historical-evidence",
        "## Scope and current limits",
        "<a id=\"release-and-source-status\"></a>",
        "<a id=\"bring-another-cli\"></a>",
        "<a id=\"150-useful-programs-with-inputs-and-outputs\"></a>",
        "<a id=\"explicit-ai-decisions-ordinary-program-control-flow\"></a>",
    ] {
        assert!(
            readme.contains(marker),
            "README.md is missing required marker: {marker}"
        );
    }

    let docs_pos = heading_pos(&readme, "## Documentation");
    let scope_pos = heading_pos(&readme, "## Scope and current limits");
    assert!(
        docs_pos < scope_pos,
        "README.md should place Documentation navigation before Scope and current limits"
    );

    assert_links_exist("README.md");
}

#[test]
fn docs_index_separates_diataxis_quadrants_from_evidence() {
    let index = read("docs/README.md");
    let tutorials = heading_pos(&index, "## Tutorials");
    let how_to = heading_pos(&index, "## How-to guides");
    let reference = heading_pos(&index, "## Reference");
    let explanation = heading_pos(&index, "## Explanation");
    let evidence_anchor = heading_pos(&index, "<a id=\"historical-evidence\"></a>");
    let evidence = heading_pos(&index, "## Evidence");

    assert!(
        tutorials < how_to && how_to < reference && reference < explanation,
        "docs/README.md must order Tutorials, How-to guides, Reference, Explanation"
    );
    assert!(
        explanation < evidence_anchor && evidence_anchor < evidence,
        "docs/README.md must place Evidence (with historical-evidence anchor) after the four Diátaxis quadrants"
    );
    assert!(
        index.contains("Outside the main onboarding path"),
        "docs/README.md must label Evidence as outside the main onboarding path"
    );

    assert_links_exist("docs/README.md");
}

#[test]
fn landing_page_has_diataxis_docs_and_trailing_evidence() {
    let html = read("docs/index.html");
    let docs_pos = heading_pos(&html, "id=\"docs\"");
    let tutorials = heading_pos(&html, "id=\"tutorials\"");
    let how_to = heading_pos(&html, "id=\"how-to\"");
    let reference = heading_pos(&html, "id=\"reference\"");
    let explanation = heading_pos(&html, "id=\"explanation\"");
    let start_pos = heading_pos(&html, "id=\"start\"");
    let evidence_pos = heading_pos(&html, "id=\"evidence\"");
    let benchmarks_pos = heading_pos(&html, "id=\"benchmarks\"");

    assert!(
        docs_pos < tutorials && tutorials < how_to && how_to < reference && reference < explanation,
        "docs/index.html must order tutorials, how-to, reference, explanation inside #docs"
    );
    assert!(
        explanation < start_pos && start_pos < evidence_pos && evidence_pos < benchmarks_pos,
        "docs/index.html must place Evidence and Benchmarks after the main adopter path"
    );

    for hook in [
        "id=\"hero-source\"",
        "id=\"example-list\"",
        "id=\"benchmark-run\"",
        "id=\"benchmark-bars\"",
        "id=\"control-bars\"",
        "id=\"copy-status\"",
        "href=\"#docs\"",
        "href=\"#evidence\"",
    ] {
        assert!(html.contains(hook), "docs/index.html missing hook: {hook}");
    }
}

#[test]
fn check_docs_lists_existing_maintained_docs() {
    let script = read("tools/check_docs.py");
    let start = script
        .find("MAINTAINED = [")
        .expect("tools/check_docs.py must define MAINTAINED");
    let end = script[start..]
        .find(']')
        .expect("unterminated MAINTAINED list");
    let list_block = &script[start..start + end];

    let entries: Vec<&str> = list_block
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.starts_with('"') {
                trimmed.split('"').nth(1)
            } else {
                None
            }
        })
        .collect();

    for required in [
        "README.md",
        "docs/README.md",
        "docs/guide.md",
        "docs/omarchy-quickstart.md",
        "docs/migrating-from-bash.md",
        "docs/language.md",
        "docs/platforms.md",
        "docs/stability.md",
        "docs/threat-model.md",
        "docs/production-readiness.md",
        "docs/thesis-progress.md",
    ] {
        assert!(
            entries.contains(&required),
            "tools/check_docs.py MAINTAINED missing {required}"
        );
    }

    let root = repo_root();
    for entry in entries {
        assert!(
            root.join(entry).is_file(),
            "tools/check_docs.py MAINTAINED points to missing file: {entry}"
        );
    }
}
