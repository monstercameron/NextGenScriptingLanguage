//! Keeps the agent onboarding pack honest: every ```program / ```execute snippet
//! in docs/agents/execute.md and docs/agents/execute-port-skill.md parses with
//! flow::parser::parse, every path linked in llms.txt exists, required onboarding
//! sections are present, and the card and AGENTS.md snippet stay within budget.

use std::fs;
use std::path::Path;

fn repo_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn read_repo(relative: &str) -> String {
    let path = repo_root().join(relative);
    fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// Extract bodies of ```program and ```execute fences, with opening line numbers.
fn program_examples(text: &str) -> Vec<(usize, String)> {
    let mut examples = Vec::new();
    let mut current: Option<(usize, String)> = None;
    for (index, line) in text.lines().enumerate() {
        let trimmed = line.trim_end();
        match &mut current {
            None if matches!(trimmed, "```program" | "```execute") => {
                current = Some((index + 1, String::new()));
            }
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
    assert!(current.is_none(), "an unterminated code fence");
    examples
}

/// Extract every local Markdown link target from inline links outside code fences.
fn markdown_links(text: &str) -> Vec<(usize, String)> {
    let mut links = Vec::new();
    let mut in_fence = false;
    for (index, line) in text.lines().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let mut rest = line;
        while let Some(open) = rest.find("](") {
            let after = &rest[open + 2..];
            let Some(close) = after.find(')') else {
                break;
            };
            let target = after[..close].trim().to_string();
            rest = &after[close + 1..];
            if target.is_empty()
                || target.starts_with("http://")
                || target.starts_with("https://")
                || target.starts_with("mailto:")
                || target.starts_with('#')
            {
                continue;
            }
            let path = target.split('#').next().unwrap_or(&target).to_string();
            if !path.is_empty() {
                links.push((index + 1, path));
            }
        }
    }
    links
}

#[test]
fn every_agent_pack_example_parses_with_the_real_parser() {
    let mut total = 0;
    for doc in [
        "docs/agents/execute.md",
        "docs/agents/execute-port-skill.md",
    ] {
        let examples = program_examples(&read_repo(doc));
        assert!(
            !examples.is_empty(),
            "expected at least one ```program or ```execute example in {doc}"
        );
        total += examples.len();
        let mut failures = Vec::new();
        for (line, source) in &examples {
            if let Err(error) = flow::parser::parse(source) {
                failures.push(format!("{doc}:{line}: {error:#}\n{source}"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n---\n"));
    }
    assert!(
        total >= 10,
        "expected rich agent pack examples across both docs, found {total}"
    );
}

#[test]
fn agent_card_and_agents_md_snippet_stay_within_size_budgets() {
    // Roughly four characters per token; the issue asks for under 4k tokens.
    let card = read_repo("docs/agents/execute.md");
    assert!(
        card.len() < 4 * 4000,
        "docs/agents/execute.md is {} bytes, over the 16000-byte budget",
        card.len()
    );

    let heading = "## Drop-in AGENTS.md snippet";
    let start = card
        .find(heading)
        .expect("docs/agents/execute.md must include a drop-in AGENTS.md snippet section");
    let section = &card[start..];
    let fence_open = section
        .find("```markdown\n")
        .expect("drop-in AGENTS.md snippet must be inside a ```markdown fence");
    let body = &section[fence_open + "```markdown\n".len()..];
    let fence_close = body
        .find("\n```")
        .expect("drop-in AGENTS.md snippet fence must close");
    let snippet = &body[..fence_close];
    let snippet_lines = snippet.lines().count();
    assert!(
        snippet_lines > 0 && snippet_lines < 120,
        "drop-in AGENTS.md snippet must be concise (1..120 lines), found {snippet_lines}"
    );
}

#[test]
fn required_onboarding_sections_and_topics_are_present() {
    let card = read_repo("docs/agents/execute.md");
    for required in [
        "## Drop-in AGENTS.md snippet",
        "## File shape and headers",
        "## Native commands and suffix order",
        "## Control, errors, reuse, and labels",
        "## Results, JSON, and model gates (`act_on`)",
        "## Parameter, port, and binding conventions",
        "## Key applet families",
        "## CLI review and test commands",
        "## Pitfalls",
        "# execute-modules:",
        "act_on",
        "execute check --fix",
        "execute test",
        "execute compare",
        "execute env",
        "execute doctor",
        "check.duplicate_name",
    ] {
        assert!(
            card.contains(required),
            "docs/agents/execute.md is missing required content: {required}"
        );
    }

    let skill = read_repo("docs/agents/execute-port-skill.md");
    for required in [
        "scan -> port -> check -> test -> compare -> shim",
        "### 1. Scan",
        "### 2. Port",
        "### 3. Check",
        "### 4. Test",
        "### 5. Compare",
        "### 6. Shim",
    ] {
        assert!(
            skill.contains(required),
            "docs/agents/execute-port-skill.md is missing required section: {required}"
        );
    }

    let measurement = read_repo("docs/agents/measurement.md");
    for required in [
        "Model-free static baseline",
        "Reproducible agent-authoring evaluation protocol",
        "pending",
    ] {
        assert!(
            measurement.contains(required),
            "docs/agents/measurement.md is missing required section: {required}"
        );
    }
}

#[test]
fn every_path_linked_in_llms_txt_exists() {
    let llms = read_repo("llms.txt");
    let links = markdown_links(&llms);
    assert!(
        links.len() >= 30,
        "expected curated llms.txt linking docs, schemas, and examples, found {} links",
        links.len()
    );

    let mut missing = Vec::new();
    for (line, target) in &links {
        if !repo_root().join(target).exists() {
            missing.push(format!("llms.txt:{line}: missing target `{target}`"));
        }
    }
    assert!(missing.is_empty(), "{}", missing.join("\n"));

    for required in [
        "docs/agents/execute.md",
        "docs/agents/execute-port-skill.md",
        "docs/agents/measurement.md",
        "docs/language.md",
        "docs/grammar.md",
    ] {
        assert!(
            links.iter().any(|(_, target)| target == required),
            "llms.txt must link {required}"
        );
    }
}
