//! Issue #443: verify platform tier documentation, links, and consistency.

const PLATFORMS: &str = include_str!("../docs/platforms.md");
const README: &str = include_str!("../README.md");
const CONTRIBUTING: &str = include_str!("../CONTRIBUTING.md");

#[test]
fn platform_tiers_are_documented() {
    for heading in ["Tier 1: Linux", "Tier 2: macOS", "Tier 3: Windows"] {
        assert!(PLATFORMS.contains(heading), "missing heading: {heading}");
    }
}

#[test]
fn readme_and_contributing_link_platform_tiers() {
    assert!(
        README.contains("(docs/platforms.md)"),
        "README.md must link docs/platforms.md"
    );
    assert!(
        CONTRIBUTING.contains("(docs/platforms.md)"),
        "CONTRIBUTING.md must link docs/platforms.md"
    );
}

#[test]
fn support_matrix_covers_required_targets() {
    for required in [
        "## Support matrix",
        "x86_64",
        "aarch64",
        "Arch",
        "Omarchy",
        "Ubuntu",
        "Debian",
        "static musl",
        "x86_64-unknown-linux-musl",
        "aarch64-unknown-linux-musl",
        "aarch64-apple-darwin",
        "x86_64-apple-darwin",
        "x86_64-pc-windows-msvc",
        "aarch64-pc-windows-msvc",
        "windows.md",
    ] {
        assert!(
            PLATFORMS.contains(required),
            "docs/platforms.md missing support matrix detail: {required}"
        );
    }
}

#[test]
fn ci_cadence_table_covers_current_and_target_state() {
    for required in [
        "## CI cadence",
        "Current trigger",
        "Target tier cadence",
        "ci.yml",
        "platforms.yml",
        "flaky.yml",
        "packages.yml",
        "PR-blocking",
        "Merge to `main`",
        "Nightly",
        "#441",
    ] {
        assert!(
            PLATFORMS.contains(required),
            "docs/platforms.md missing CI cadence detail: {required}"
        );
    }
}

#[test]
fn linux_only_applets_and_tier_availability_are_documented() {
    for required in [
        "## Applet availability by tier",
        "hypr.*",
        "systemd.*",
        "dbus.*",
        "gsettings.*",
        "inhibit.*",
        "apt.*",
        "snap.*",
        "omarchy.*",
        "desktop.quickshell",
        "sandbox-exec",
        "bubblewrap",
        "launchd",
    ] {
        assert!(
            PLATFORMS.contains(required),
            "docs/platforms.md missing applet availability detail: {required}"
        );
    }
}

#[test]
fn triage_and_deprecation_expectations_are_documented() {
    for required in [
        "## Bug-triage and deprecation expectations",
        "### Bug triage by tier",
        "### Deprecation and tier changes",
        "stability.md",
        "SECURITY.md",
        "best effort",
        "release-blocking",
    ] {
        assert!(
            PLATFORMS.contains(required),
            "docs/platforms.md missing triage/deprecation detail: {required}"
        );
    }
}

#[test]
fn tier_names_are_consistent_across_docs() {
    for doc_label in [
        ("docs/platforms.md", PLATFORMS),
        ("CONTRIBUTING.md", CONTRIBUTING),
    ] {
        for tier_name in ["Tier 1 (Linux)", "Tier 2 (macOS)", "Tier 3 (Windows)"] {
            let colon_form = tier_name.replace(" (", ": ").replace(')', "");
            assert!(
                doc_label.1.contains(tier_name) || doc_label.1.contains(&colon_form),
                "{} missing consistent tier name {tier_name}",
                doc_label.0
            );
        }
    }
}
