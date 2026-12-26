//! Keeps the applet authoring guide (`docs/writing-applets.md`), the worked-applet
//! section of `docs/applet-contracts.md`, and the starter template under
//! `examples/applet-template/` in step with the manifest parser.

use flow::manifest::Registry;

const CONTRACTS: &str = include_str!("../docs/applet-contracts.md");
const WRITING_GUIDE: &str = include_str!("../docs/writing-applets.md");
const TEMPLATE_MANIFEST: &str = include_str!("../examples/applet-template/manifest.json");
const TEMPLATE_CASES: &str = include_str!("../examples/applet-template/cases.json");
const HEADING: &str = "## Authoring an applet: a worked example";

fn authoring_section() -> &'static str {
    let start = CONTRACTS
        .find(HEADING)
        .expect("docs/applet-contracts.md has the authoring section heading");
    &CONTRACTS[start..]
}

/// Bodies of the ```json fences in `section`. Other fenced languages are skipped.
fn json_blocks(section: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut in_json = false;
    let mut current = String::new();
    for line in section.lines() {
        if in_json {
            if line == "```" {
                blocks.push(std::mem::take(&mut current));
                in_json = false;
            } else {
                current.push_str(line);
                current.push('\n');
            }
        } else if line == "```json" {
            in_json = true;
        }
    }
    assert!(
        !in_json,
        "unterminated ```json fence in the authoring section"
    );
    blocks
}

fn manifest_name(block: &str) -> String {
    let value: serde_json::Value = serde_json::from_str(block).expect("block is JSON");
    value["name"]
        .as_str()
        .expect("manifest block has a string name")
        .to_owned()
}

#[test]
fn authoring_section_manifests_load_through_the_parser() {
    let blocks = json_blocks(authoring_section());
    assert_eq!(blocks.len(), 1, "the worked example has one manifest block");
    for block in &blocks {
        let registry = Registry::from_sources(&[block.as_str()])
            .unwrap_or_else(|error| panic!("guide manifest rejected: {error:#}"));
        let name = manifest_name(block);
        assert_eq!(name, "example.clock_format");
        registry
            .resolve(&name)
            .unwrap_or_else(|error| panic!("guide manifest {name} not resolvable: {error:#}"));
    }
}

#[test]
fn authoring_section_manifest_loads_from_a_directory() {
    let block = json_blocks(authoring_section())
        .into_iter()
        .next()
        .expect("worked example manifest");
    let dir = tempfile::tempdir().expect("temporary manifest directory");
    std::fs::write(dir.path().join("example.clock_format.json"), &block)
        .expect("write guide manifest");
    let registry = Registry::load(dir.path())
        .unwrap_or_else(|error| panic!("guide manifest directory rejected: {error:#}"));
    registry
        .resolve("example.clock_format")
        .unwrap_or_else(|error| panic!("loaded guide manifest not resolvable: {error:#}"));
}

#[test]
fn contracts_doc_links_to_writing_applets_guide() {
    assert!(
        CONTRACTS.contains("writing-applets.md"),
        "docs/applet-contracts.md should link to docs/writing-applets.md"
    );
}

#[test]
fn writing_applets_guide_covers_required_sections_and_valid_json() {
    for heading in [
        "## Choosing a backend",
        "## Naming conventions",
        "## Manifest checklist",
        "## Parameter and port parity",
        "## Effects and capabilities checklist",
        "## Worker protocol v1 and v2",
        "## Testing with `execute test`",
        "## Conformance verification",
    ] {
        assert!(
            WRITING_GUIDE.contains(heading),
            "docs/writing-applets.md is missing section heading: {heading}"
        );
    }
    let blocks = json_blocks(WRITING_GUIDE);
    assert!(
        !blocks.is_empty(),
        "docs/writing-applets.md should contain JSON wire/fixture examples"
    );
    for block in &blocks {
        let value: serde_json::Value = serde_json::from_str(block)
            .unwrap_or_else(|error| panic!("invalid JSON block in writing-applets.md: {error}"));
        if value.get("binary").is_some() && value.get("arguments").is_some() {
            Registry::from_sources(&[block.as_str()])
                .unwrap_or_else(|error| panic!("guide manifest rejected: {error:#}"));
        }
    }
}

#[test]
fn template_manifest_loads_through_parser_and_directory() {
    let registry = Registry::from_sources(&[TEMPLATE_MANIFEST])
        .unwrap_or_else(|error| panic!("template manifest rejected: {error:#}"));
    let manifest = registry
        .resolve("example.template_echo")
        .unwrap_or_else(|error| panic!("template manifest not resolvable: {error:#}"));
    assert_eq!(manifest.name, "example.template_echo");
    registry
        .resolve("template echo")
        .unwrap_or_else(|error| panic!("template phrase not resolvable: {error:#}"));

    let dir = tempfile::tempdir().expect("temporary template manifest directory");
    std::fs::write(
        dir.path().join("example.template_echo.json"),
        TEMPLATE_MANIFEST,
    )
    .expect("write template manifest");
    let loaded = Registry::load(dir.path())
        .unwrap_or_else(|error| panic!("template manifest directory rejected: {error:#}"));
    loaded
        .resolve("example.template_echo")
        .unwrap_or_else(|error| panic!("loaded template manifest not resolvable: {error:#}"));
}

#[test]
fn template_directory_contains_valid_cases_and_supporting_files() {
    let parsed: serde_json::Value =
        serde_json::from_str(TEMPLATE_CASES).expect("cases.json is valid JSON");
    assert_eq!(parsed["applet"].as_str(), Some("example.template_echo"));
    let cases = parsed["cases"].as_array().expect("cases is an array");
    assert!(
        !cases.is_empty(),
        "cases.json must contain at least one case"
    );

    let template_dir = std::path::Path::new("examples/applet-template");
    assert!(template_dir.join("worker.py").is_file());
    assert!(template_dir.join("README.md").is_file());
}
