//! Issue #420: the stability policy is linked from documentation, lists every
//! published JSON Schema (with matching `$id` and versioned filename), documents
//! pre-1.0 vs. 1.0 compatibility promises, deprecation/removal rules, and
//! migration hooks, and matches version/protocol constants in the source tree.

use std::path::Path;

fn project() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn read_repo_file(relative: &str) -> String {
    std::fs::read_to_string(project().join(relative))
        .unwrap_or_else(|error| panic!("reading {relative}: {error}"))
}

fn cargo_package_version() -> String {
    let cargo = read_repo_file("Cargo.toml");
    let mut in_package = false;
    for line in cargo.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_package = trimmed == "[package]";
            continue;
        }
        if in_package {
            if let Some(rest) = trimmed.strip_prefix("version = \"") {
                return rest
                    .split_once('"')
                    .expect("quoted package version in Cargo.toml")
                    .0
                    .to_string();
            }
        }
    }
    panic!("missing [package] version in Cargo.toml");
}

fn extract_const_u32(source: &str, name: &str) -> u32 {
    let needle = format!("const {name}: u32 = ");
    let line = source
        .lines()
        .find(|line| line.contains(&needle))
        .unwrap_or_else(|| panic!("missing `{needle}`"));
    let (_, rest) = line.split_once(&needle).expect("const u32 value");
    let digits: String = rest
        .trim_start()
        .chars()
        .take_while(|ch| ch.is_ascii_digit())
        .collect();
    digits
        .parse()
        .unwrap_or_else(|error| panic!("invalid u32 for {name} in `{line}`: {error}"))
}

fn extract_const_str<'a>(source: &'a str, name: &str) -> &'a str {
    let needle = format!("const {name}: &str = \"");
    let line = source
        .lines()
        .find(|line| line.contains(&needle))
        .unwrap_or_else(|| panic!("missing `{needle}`"));
    let (_, rest) = line.split_once(&needle).expect("const string value");
    rest.split_once('"')
        .unwrap_or_else(|| panic!("unterminated string for {name} in `{line}`"))
        .0
}

fn has_valid_schema_version(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".schema.json") else {
        return false;
    };
    let version = stem
        .rsplit_once(".v")
        .or_else(|| {
            // Existing desktop-v2.schema.json predates the `.vN` separator and
            // keeps its filename for `$id` stability.
            if name == "desktop-v2.schema.json" {
                stem.rsplit_once("-v")
            } else {
                None
            }
        })
        .map(|(_, version)| version);
    matches!(version, Some(v) if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
}

#[test]
fn policy_is_linked_from_readme_and_exists() {
    let readme = read_repo_file("README.md");
    assert!(
        readme.contains("docs/stability.md"),
        "README.md must link docs/stability.md"
    );
    let docs_index = read_repo_file("docs/README.md");
    assert!(
        docs_index.contains("stability.md"),
        "docs/README.md must link stability.md"
    );
    let language_doc = read_repo_file("docs/language.md");
    assert!(
        language_doc.contains("stability.md"),
        "docs/language.md must link stability.md"
    );
    assert!(project().join("docs/stability.md").is_file());
}

#[test]
fn every_published_schema_is_versioned_and_listed_in_the_policy() {
    let policy = read_repo_file("docs/stability.md");
    let mut checked = 0;
    for entry in std::fs::read_dir(project().join("docs/schemas")).expect("listing docs/schemas") {
        let path = entry.expect("reading a docs/schemas entry").path();
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .expect("UTF-8 schema file name")
            .to_string();
        if !name.ends_with(".json") {
            continue;
        }
        assert!(
            name.ends_with(".schema.json"),
            "{name}: schema file names end in .schema.json"
        );
        assert!(
            has_valid_schema_version(&name),
            "{name}: file name must carry a .vN version"
        );
        let text = std::fs::read_to_string(&path).expect("reading schema file");
        let schema: serde_json::Value =
            serde_json::from_str(&text).unwrap_or_else(|error| panic!("{name}: {error}"));
        let id = schema
            .get("$id")
            .and_then(|id| id.as_str())
            .unwrap_or_default();
        assert_eq!(
            id,
            format!("https://execute.invalid/schemas/{name}"),
            "{name}: $id must name the versioned file"
        );
        assert!(
            policy.contains(&name),
            "{name} is published but not listed in docs/stability.md"
        );
        checked += 1;
    }
    assert!(
        checked >= 35,
        "expected at least 35 published schemas in docs/schemas/, found {checked}"
    );

    let check_schema_text = read_repo_file("docs/check-result.schema.json");
    let check_schema: serde_json::Value =
        serde_json::from_str(&check_schema_text).expect("check-result.schema.json parses");
    let check_protocol = check_schema
        .pointer("/properties/protocol/const")
        .or_else(|| check_schema.pointer("/$defs/check_result/properties/protocol/const"))
        .and_then(|value| value.as_str())
        .expect("check-result.schema.json protocol const");
    assert!(
        policy.contains("check-result.schema.json") && policy.contains(check_protocol),
        "docs/stability.md must list check-result.schema.json and {check_protocol}"
    );
}

#[test]
fn policy_covers_required_sections_and_surfaces() {
    let policy = read_repo_file("docs/stability.md");
    for heading in [
        "## Status before 1.0",
        "## Promise levels",
        "## Pre-1.0 vs. 1.0 compatibility",
        "## Manifest and contract schemas",
        "## Published JSON protocols and schemas",
        "## Checkpoint journal and migration window",
        "## Run records",
        "## Deprecation",
        "## Experimental surfaces",
        "## Announcing breaking changes",
        "## Migration tooling hooks",
        "## Open decisions before 1.0",
    ] {
        assert!(
            policy.contains(heading),
            "docs/stability.md missing required section `{heading}`"
        );
    }
    for term in [
        ".program",
        "`execute N`",
        "Applet names and parameters",
        "applet-surface.json",
        "contract.version",
        "format_version",
        "interface_version",
        "Diagnostic codes",
        "Exit codes",
        "CLI flags and subcommands",
        "execute.check/1",
        "execute.live/1",
        "execute.model/1",
        "execute.applets-discovery/1",
        "execute.applet-matches/1",
        "execute.discover/1",
        "execute.record/1",
        "execute.show-run/1",
        "execute.plan_diff/1",
    ] {
        assert!(
            policy.contains(term),
            "docs/stability.md missing required surface term `{term}`"
        );
    }
}

#[test]
fn policy_documents_deprecation_timeline_and_breaking_change_rules() {
    let policy = read_repo_file("docs/stability.md");
    for phrase in [
        "at least one minor release",
        "machine-applicable fix",
        "`Breaking`",
        "CHANGELOG.md",
        "`check` warning",
        "experimental",
        "execute check --fix",
        "execute migrate",
        "EXECUTE_UPDATE_APPLET_SURFACE=1",
    ] {
        assert!(
            policy.contains(phrase),
            "docs/stability.md missing deprecation/migration rule `{phrase}`"
        );
    }
}

#[test]
fn policy_matches_repo_version_and_protocol_constants() {
    let policy = read_repo_file("docs/stability.md");
    let pkg_version = cargo_package_version();
    assert!(
        policy.contains(&pkg_version),
        "docs/stability.md must name current Cargo.toml version {pkg_version}"
    );

    let parser = read_repo_file("src/parser.rs");
    let language_version = extract_const_u32(&parser, "LANGUAGE_VERSION");
    assert!(
        policy.contains(&format!("`execute {language_version}`")),
        "docs/stability.md must document current LANGUAGE_VERSION {language_version}"
    );

    let checkpoint = read_repo_file("src/runtime/checkpoint.rs");
    let legacy_journal = extract_const_u32(&checkpoint, "LEGACY_JOURNAL_VERSION");
    let graph_journal = extract_const_u32(&checkpoint, "STEP_ID_JOURNAL_VERSION");
    let current_journal = extract_const_u32(&checkpoint, "JOURNAL_VERSION");
    assert!(
        policy.contains(&format!("write version:** `{current_journal}`")),
        "docs/stability.md must match JOURNAL_VERSION={current_journal}"
    );
    assert!(
        policy.contains(&format!(
            "versions `{legacy_journal}` through `{current_journal}`"
        )),
        "docs/stability.md must match program journal read window {legacy_journal}..={current_journal}"
    );
    assert!(
        policy.contains(&format!(
            "versions `{graph_journal}` and `{current_journal}`"
        )),
        "docs/stability.md must match graph journal read window {graph_journal}..={current_journal}"
    );

    let resolutions = read_repo_file("src/runtime/checkpoint/resolutions.rs");
    let resolution_version = extract_const_u32(&resolutions, "RESOLUTION_VERSION");
    assert!(
        policy.contains(&format!(
            "`resolutions.jsonl`: version `{resolution_version}`"
        )),
        "docs/stability.md must match RESOLUTION_VERSION={resolution_version}"
    );

    for (file, const_name) in [
        ("src/agent/errors.rs", "PROTOCOL"),
        ("src/agent/checkpoint.rs", "PROTOCOL"),
        ("src/agent/daemon.rs", "PROTOCOL"),
        ("src/agent/what_if.rs", "PROTOCOL"),
        ("src/agent/what_if.rs", "DIFF_PROTOCOL"),
        ("src/agent/gate.rs", "PROTOCOL"),
        ("src/agent/help.rs", "PROTOCOL"),
        ("src/record.rs", "PROTOCOL"),
    ] {
        let source = read_repo_file(file);
        let protocol = extract_const_str(&source, const_name);
        assert!(
            policy.contains(protocol),
            "docs/stability.md must list {protocol} from {file}::{const_name}"
        );
    }

    let live_doc = read_repo_file("docs/live-control.md");
    assert!(
        live_doc.contains("concurrent_clients") && live_doc.contains("general_clients"),
        "docs/live-control.md must still document the deprecated concurrent_clients alias"
    );
    assert!(
        policy.contains("concurrent_clients") && policy.contains("general_clients"),
        "docs/stability.md must cite the concurrent_clients -> general_clients alias"
    );
}
