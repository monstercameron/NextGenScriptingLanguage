//! Issue #419: release cadence policy, automated unsigned nightly build
//! workflow, and exit criteria from `rc` to `0.9.0` and `1.0.0`.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

fn project() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn read_repo_file(relative: &str) -> String {
    fs::read_to_string(project().join(relative))
        .unwrap_or_else(|error| panic!("reading {relative}: {error}"))
        .replace("\r\n", "\n")
}

fn extract_uses_refs(workflow: &str) -> Vec<String> {
    workflow
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            let rest = trimmed
                .strip_prefix("- uses:")
                .or_else(|| trimmed.strip_prefix("uses:"))?;
            let value = rest.split('#').next()?.trim();
            if value.is_empty() {
                None
            } else {
                Some(value.to_string())
            }
        })
        .collect()
}

fn pinned_action_shas(workflow: &str) -> HashMap<String, String> {
    let mut pins = HashMap::new();
    for reference in extract_uses_refs(workflow) {
        if reference.starts_with("./") {
            continue;
        }
        let (action, sha) = reference
            .split_once('@')
            .unwrap_or_else(|| panic!("unpinned action reference `{reference}`"));
        assert!(
            sha.len() == 40
                && sha
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
            "action `{reference}` must be pinned to a lowercase 40-char commit SHA"
        );
        pins.insert(action.to_string(), sha.to_string());
    }
    pins
}

fn cadence_section(releases_doc: &str) -> &str {
    let start = releases_doc
        .find("## Cadence and channels")
        .expect("docs/releases.md must have ## Cadence and channels");
    let rest = &releases_doc[start..];
    let end = rest[1..]
        .find("\n## ")
        .map(|offset| offset + 1)
        .unwrap_or(rest.len());
    &rest[..end]
}

#[test]
fn nightly_workflow_is_scheduled_daily_and_dispatchable() {
    let nightly = read_repo_file(".github/workflows/nightly.yml");
    assert!(
        nightly.contains("\n  schedule:\n"),
        "nightly.yml must define a schedule trigger"
    );
    assert!(
        nightly.contains("\n  workflow_dispatch:"),
        "nightly.yml must allow manual workflow_dispatch"
    );

    let cron = nightly
        .lines()
        .find_map(|line| {
            let trimmed = line.trim();
            let rest = trimmed.strip_prefix("- cron:")?;
            Some(rest.trim().trim_matches('\'').trim_matches('"').to_string())
        })
        .expect("nightly.yml must declare a cron expression");
    let fields: Vec<&str> = cron.split_whitespace().collect();
    assert_eq!(fields.len(), 5, "cron `{cron}` must have 5 fields");
    assert_eq!(
        &fields[2..],
        &["*", "*", "*"],
        "nightly cron `{cron}` must run daily"
    );
}

#[test]
fn nightly_workflow_pins_actions_to_repo_workflow_shas() {
    let nightly = read_repo_file(".github/workflows/nightly.yml");
    let release = read_repo_file(".github/workflows/release.yml");
    let packages = read_repo_file(".github/workflows/packages.yml");

    let nightly_pins = pinned_action_shas(&nightly);
    let release_pins = pinned_action_shas(&release);
    let packages_pins = pinned_action_shas(&packages);

    for action in ["actions/checkout", "actions/download-artifact"] {
        let nightly_sha = nightly_pins
            .get(action)
            .unwrap_or_else(|| panic!("nightly.yml missing {action}"));
        let release_sha = release_pins
            .get(action)
            .unwrap_or_else(|| panic!("release.yml missing {action}"));
        assert_eq!(
            nightly_sha, release_sha,
            "{action} SHA in nightly.yml must match release.yml"
        );
    }

    for action in [
        "dtolnay/rust-toolchain",
        "Swatinem/rust-cache",
        "actions/upload-artifact",
    ] {
        let nightly_sha = nightly_pins
            .get(action)
            .unwrap_or_else(|| panic!("nightly.yml missing {action}"));
        let packages_sha = packages_pins
            .get(action)
            .unwrap_or_else(|| panic!("packages.yml missing {action}"));
        assert_eq!(
            nightly_sha, packages_sha,
            "{action} SHA in nightly.yml must match packages.yml"
        );
    }

    assert!(
        nightly.contains("persist-credentials: false"),
        "nightly.yml checkouts must disable persist-credentials"
    );
}

#[test]
fn nightly_workflow_labels_unsigned_artifacts_runs_smoke_and_uploads_checksums() {
    let nightly = read_repo_file(".github/workflows/nightly.yml");
    let lower = nightly.to_ascii_lowercase();

    assert!(
        nightly.contains("ci.yml/runs"),
        "nightly.yml must gate scheduled builds on green main ci.yml runs"
    );
    assert!(
        lower.contains("unsigned") && lower.contains("not for production"),
        "nightly.yml must clearly label artifacts as unsigned and not for production"
    );
    assert!(
        nightly.contains("UNSIGNED-NIGHTLY-NOT-FOR-PRODUCTION.txt"),
        "nightly.yml must include an explicit unsigned-nightly notice file"
    );
    assert!(
        nightly.contains("python3 tools/package_smoke.py --archive"),
        "nightly.yml must run archive smoke checks"
    );
    assert!(
        nightly.contains("*.tar.gz") && nightly.contains("SHA256SUMS"),
        "nightly.yml must bundle tarballs and SHA256SUMS"
    );
    assert!(
        nightly.contains("sha256sum --check SHA256SUMS"),
        "nightly.yml must verify generated SHA256SUMS before upload"
    );
    assert!(
        nightly.contains("actions/upload-artifact@"),
        "nightly.yml must upload the nightly bundle as a workflow artifact"
    );

    for forbidden in [
        "cosign sign",
        "contents: write",
        "id-token: write",
        "attestations: write",
    ] {
        assert!(
            !nightly.contains(forbidden),
            "unsigned nightly workflow must not contain `{forbidden}`"
        );
    }
}

#[test]
fn releases_doc_defines_cadence_channels_and_exit_criteria() {
    let readme = read_repo_file("README.md");
    assert!(
        readme.contains("docs/releases.md#cadence-and-channels"),
        "README.md must link docs/releases.md#cadence-and-channels"
    );

    let releases = read_repo_file("docs/releases.md");
    let section = cadence_section(&releases);
    let lower = section.to_ascii_lowercase();

    for phrase in [
        "bi-weekly",
        "on-demand patch",
        "nightly.yml",
        "green `main`",
        "unsigned",
        "not-for-production",
        "sha256sums",
        "from `rc` to `0.9.0`",
        "from `0.9.0` to `1.0.0`",
        "stability.md",
        "production-readiness.md",
    ] {
        assert!(
            lower.contains(phrase),
            "## Cadence and channels missing `{phrase}`"
        );
    }

    assert!(
        section.contains("(stability.md)")
            && section.contains("(stability.md#open-decisions-before-10)")
            && section.contains("(stability.md#pre-10-vs-10-compatibility)"),
        "## Cadence and channels must link stability.md and its exit-criteria anchors"
    );
    assert!(
        section.contains("(production-readiness.md)")
            && section.contains("(production-readiness.md#ordered-acceptance-gates)"),
        "## Cadence and channels must link production-readiness.md and its acceptance gates"
    );
}

#[test]
fn releases_doc_preserves_flatpak_boundary_and_neighbor_sections() {
    let releases = read_repo_file("docs/releases.md");
    for heading in [
        "### Flatpak sandbox boundary (native-applet-only playground)",
        "## Uninstall and per-user state",
        "## Cadence and channels",
        "## Maintainer workflow",
        "## Verifying a release",
    ] {
        assert!(
            releases.contains(heading),
            "docs/releases.md must preserve `{heading}`"
        );
    }
}
