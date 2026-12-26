// Issue 427: the Omarchy quickstart exists, covers the six steps, is registered with the
// documentation link checker, is linked from the README, and every ```program example
// parses, validates, and explains cleanly against the bundled manifests.
use serde_json::Value;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

fn read(relative: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(relative);
    fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn bundled_registry(directory: &Path) -> flow::manifest::Registry {
    let index = flow::bundled_manifests::index().expect("bundled index");
    for (position, entry) in index.entries().iter().enumerate() {
        let body = index.body(position).expect("bundled manifest body");
        fs::write(directory.join(entry.file()), body).expect("write bundled manifest");
    }
    flow::manifest::Registry::from_bundled(directory).expect("bundled registry")
}

/// Extract the body and opening 1-based line number of every fenced block matching `lang`.
fn fenced_blocks(text: &str, lang: &str) -> Vec<(usize, String)> {
    let opening = format!("```{lang}");
    let mut blocks = Vec::new();
    let mut current: Option<(usize, String)> = None;
    let mut in_other_fence = false;
    for (index, line) in text.lines().enumerate() {
        let trimmed = line.trim_end();
        if let Some((start, body)) = &mut current {
            if trimmed == "```" {
                blocks.push((*start, std::mem::take(body)));
                current = None;
            } else {
                body.push_str(line);
                body.push('\n');
            }
        } else if in_other_fence {
            if trimmed == "```" {
                in_other_fence = false;
            }
        } else if trimmed == opening {
            current = Some((index + 1, String::new()));
        } else if trimmed.starts_with("```") {
            in_other_fence = true;
        }
    }
    assert!(current.is_none(), "unterminated ```{lang} fence");
    assert!(!in_other_fence, "unterminated code fence");
    blocks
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
        "unterminated code fence in docs/omarchy-quickstart.md"
    );
    fences
}

/// The first fenced `program` block in section 2 is the toggle program the guide asks
/// the reader to save as `toggle-floating.program`.
fn toggle_program_source(guide: &str) -> String {
    let section = guide
        .split("## 2. Write a toggle")
        .nth(1)
        .and_then(|rest| rest.split("\n## ").next())
        .expect("section 2 of the quickstart");
    section
        .split("```program\n")
        .nth(1)
        .and_then(|rest| rest.split("```").next())
        .expect("a program block in section 2")
        .to_string()
}

#[test]
fn omarchy_quickstart_covers_the_six_steps() {
    let guide = read("docs/omarchy-quickstart.md");
    for heading in [
        "## 1. Install",
        "## 2. Write a toggle",
        "## 3. Bind it in Hyprland",
        "## 4. Test it with a fake hyprctl",
        "## 5. Run a hook when the theme changes",
        "## 6. Run a monitor listener as a user service",
        "## Entry-point compatibility",
        "## Not yet available",
    ] {
        assert!(guide.contains(heading), "missing heading: {heading}");
    }
}

#[test]
fn omarchy_quickstart_covers_the_user_journey_and_drops_stale_shim_claim() {
    let guide = read("docs/omarchy-quickstart.md");
    for needle in [
        "packaging/aur/execute/PKGBUILD",
        "packaging/aur/execute-bin/PKGBUILD",
        "makepkg -si",
        "execute doctor --json",
        "execute check toggle-floating.program",
        "execute explain toggle-floating.program",
        "--what-if",
        "--confirm FINGERPRINT",
        "hyprland.conf",
        "bind = SUPER, F, exec,",
        "hyprctl reload",
        "tests/fixtures/bin/hyprctl",
        "tests/toggle-floating.test.program",
        "tests/toggle-floating.test.json",
        "execute test tests/",
        "execute shim install",
        "execute shim verify",
        "execute shim list",
        "execute shim uninstall",
        "Execute-Shim-SHA256",
        "hypr.events",
    ] {
        assert!(
            guide.contains(needle),
            "docs/omarchy-quickstart.md is missing expected content: {needle}"
        );
    }
    assert!(
        !guide.contains("has no command-line entry point"),
        "docs/omarchy-quickstart.md still claims the hook installer has no CLI entry point"
    );
}

#[test]
fn omarchy_quickstart_is_registered_and_linked() {
    let checker = read("tools/check_docs.py");
    assert!(
        checker.contains("\"docs/omarchy-quickstart.md\""),
        "tools/check_docs.py does not list the quickstart"
    );
    let readme = read("README.md");
    assert!(
        readme.contains("(docs/omarchy-quickstart.md)"),
        "README.md does not link the quickstart"
    );
}

#[test]
fn omarchy_quickstart_fences_are_balanced_and_use_known_languages() {
    let allowed = ["program", "sh", "json", "conf", "text"];
    let fences = all_fences(&read("docs/omarchy-quickstart.md"));
    assert!(
        !fences.is_empty(),
        "expected fenced blocks in the quickstart"
    );
    for (line, lang) in fences {
        assert!(
            allowed.contains(&lang.as_str()),
            "line {line}: unexpected fence language `{lang}` (expected one of {allowed:?})"
        );
    }
}

#[test]
fn omarchy_quickstart_toggle_program_validates_against_bundled_registry() {
    let guide = read("docs/omarchy-quickstart.md");
    let source = toggle_program_source(&guide);
    assert!(
        source.contains("run hypr.dispatch with arguments [\"togglefloating\"]"),
        "unexpected quickstart program:\n{source}"
    );
    let directory = tempfile::tempdir().expect("temp directory");
    let registry = bundled_registry(directory.path());
    let program = flow::parser::parse(&source).expect("quickstart toggle parses");
    flow::runtime::ExecutionPlan::prepare(&program, &registry)
        .expect("quickstart toggle validates against the bundled registry");

    // The guide says a dispatcher that is not on the allowlist is refused before hyprctl starts.
    let refused = source.replace("togglefloating", "keyword");
    let program = flow::parser::parse(&refused).expect("refused variant parses");
    assert!(
        flow::runtime::ExecutionPlan::prepare(&program, &registry).is_err(),
        "a dispatcher outside the allowlist must fail validation"
    );
}

#[test]
fn every_program_block_in_quickstart_parses_validates_and_explains() {
    let guide = read("docs/omarchy-quickstart.md");
    let blocks = fenced_blocks(&guide, "program");
    assert!(
        blocks.len() >= 7,
        "expected at least 7 ```program blocks in docs/omarchy-quickstart.md, found {}",
        blocks.len()
    );
    let directory = tempfile::tempdir().expect("temp directory");
    let registry = bundled_registry(directory.path());
    let mut finite_count = 0usize;
    let mut triggered_count = 0usize;
    let mut failures = Vec::new();

    for (line, source) in &blocks {
        let program = match flow::parser::parse(source) {
            Ok(program) => program,
            Err(error) => {
                failures.push(format!("line {line} parse error: {error:#}\n{source}"));
                continue;
            }
        };
        if let Err(error) = flow::runtime::validate(&program, &registry) {
            failures.push(format!("line {line} validate error: {error:#}\n{source}"));
            continue;
        }
        if program.trigger.is_some() {
            triggered_count += 1;
        } else {
            finite_count += 1;
            if let Err(error) = flow::runtime::ExecutionPlan::prepare(&program, &registry) {
                failures.push(format!("line {line} prepare error: {error:#}\n{source}"));
                continue;
            }
        }
        if let Err(error) =
            flow::agent::explain::explain_json(&program, &registry, "omarchy-quickstart.program")
        {
            failures.push(format!("line {line} explain error: {error:#}\n{source}"));
        }
    }

    assert!(
        failures.is_empty(),
        "{} failing ```program blocks:\n{}",
        failures.len(),
        failures.join("\n---\n")
    );
    assert!(
        finite_count >= 6,
        "expected at least 6 finite blocks, got {finite_count}"
    );
    assert!(
        triggered_count >= 1,
        "expected at least 1 triggered listener block, got {triggered_count}"
    );
}

#[test]
fn omarchy_quickstart_sidecar_json_blocks_are_valid() {
    let guide = read("docs/omarchy-quickstart.md");
    let blocks = fenced_blocks(&guide, "json");
    assert!(!blocks.is_empty(), "expected a ```json sidecar block");
    let allowed_top: BTreeSet<&str> = ["inputs", "arguments", "now", "expect"]
        .into_iter()
        .collect();
    let allowed_expect: BTreeSet<&str> = ["status", "stdout", "files"].into_iter().collect();

    for (line, source) in blocks {
        let value: Value = serde_json::from_str(&source)
            .unwrap_or_else(|error| panic!("line {line}: invalid JSON sidecar: {error}\n{source}"));
        let object = value
            .as_object()
            .unwrap_or_else(|| panic!("line {line}: sidecar must be a JSON object"));
        for key in object.keys() {
            assert!(
                allowed_top.contains(key.as_str()),
                "line {line}: unexpected sidecar field `{key}`"
            );
        }
        if let Some(expect) = object.get("expect") {
            let expect_obj = expect
                .as_object()
                .unwrap_or_else(|| panic!("line {line}: expect must be a JSON object"));
            for key in expect_obj.keys() {
                assert!(
                    allowed_expect.contains(key.as_str()),
                    "line {line}: unexpected sidecar expect field `{key}`"
                );
            }
        }
    }
}
