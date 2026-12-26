//! Issue #421: verify that Flatpak sandbox boundaries, native-applet-only scope,
//! recommended host-scripting alternatives, and current CI/release status are
//! documented honestly and stay consistent with packaging/runtime sources.

use std::fs;
use std::path::Path;

fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn read(relative: &str) -> String {
    let path = root().join(relative);
    fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("reading {}: {error}", path.display()))
        .replace("\r\n", "\n")
}

#[test]
fn releases_md_explicitly_scopes_flatpak_sandbox_boundaries() {
    let releases = read("docs/releases.md");

    for required in [
        "sandboxed playground only",
        "native-applet-only playground",
        "deprecated as a primary installation channel",
        "../packaging/flatpak/README.md",
        "cannot run Omarchy or\nUbuntu host scripts",
        "--share=network",
        "--filesystem=home",
        "hyprctl",
        "systemctl",
        "pacman",
        "apt",
        "no hidden `flatpak-spawn --host`\n  escape",
        "execute-applet",
        "execute-model",
        "AUR (`packaging/aur/`)",
        "APT / DEB",
        "RPM",
        "static\n  Linux musl tarball",
        "continue-on-error: true",
        "immutable OSTree commits",
        "not published to Flathub",
        "twelve-package release asset set",
        "tools/release.py",
    ] {
        assert!(
            releases.contains(required),
            "docs/releases.md is missing expected Flatpak boundary text: {required:?}"
        );
    }
}

#[test]
fn packaging_flatpak_readme_exists_and_matches_tooling() {
    let readme = read("packaging/flatpak/README.md");
    let flatpak_py = read("tools/flatpak.py");
    let release_py = read("tools/release.py");
    let packages_yml = read(".github/workflows/packages.yml");
    let privilege_rs = read("src/privilege.rs");

    for required in [
        "isolated, native-applet-only playground use",
        "deprecated as a primary installation channel",
        "issue #421",
        "io.github.monstercameron.Execute",
        "org.freedesktop.Platform",
        "org.freedesktop.Sdk",
        "25.08",
        "--command=execute",
        "--share=network",
        "--filesystem=home",
        "`beta`",
        "`stable`",
        "hyprctl",
        "systemctl",
        "pacman",
        "apt",
        "flatpak-spawn --host",
        "execute-applet",
        "execute-model",
        "path.basename",
        "AUR templates",
        "APT repo tooling",
        ".rpm",
        "Static musl executables",
        "continue-on-error: true",
        "immutable OSTree commits",
        "tools/release.py",
        "not** published to Flathub",
        "../../docs/releases.md",
        "../../docs/install-channels.md",
    ] {
        assert!(
            readme.contains(required),
            "packaging/flatpak/README.md is missing expected text: {required:?}"
        );
    }

    // Keep README claims aligned with the actual packaging script.
    for token in [
        "io.github.monstercameron.Execute",
        "org.freedesktop.Platform",
        "org.freedesktop.Sdk",
        "25.08",
        "--command=execute",
        "--share=network",
        "--filesystem=home",
        "\"beta\"",
        "\"stable\"",
        "path.basename",
    ] {
        assert!(
            flatpak_py.contains(token),
            "tools/flatpak.py no longer matches documented token: {token:?}"
        );
    }

    // Keep status claims aligned with current release/CI config.
    assert!(
        release_py.contains(".flatpak"),
        "tools/release.py changed Flatpak release status; update docs/releases.md and packaging/flatpak/README.md"
    );
    assert!(
        packages_yml.contains("continue-on-error: true")
            && packages_yml.contains("platform_commit:")
            && packages_yml.contains("sdk_commit:"),
        ".github/workflows/packages.yml Flatpak pin/non-blocking status changed; update docs"
    );
    assert!(
        privilege_rs.contains("\"flatpak-spawn\"") && privilege_rs.contains("\"host-spawn\""),
        "src/privilege.rs must keep classifying flatpak-spawn and host-spawn as escape wrappers"
    );
}

#[test]
fn flatpak_bundler_does_not_add_host_escape_permissions() {
    let flatpak_py = read("tools/flatpak.py");

    for forbidden in [
        "flatpak-spawn",
        "--filesystem=host",
        "--talk-name=org.freedesktop.Flatpak",
        "--device=all",
        "--socket=system-bus",
    ] {
        assert!(
            !flatpak_py.contains(forbidden),
            "tools/flatpak.py must not grant host-escape permission/tool: {forbidden:?}"
        );
    }
}
