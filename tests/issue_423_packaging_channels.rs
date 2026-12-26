//! Issue #423: validate the in-repo Nix flake, Homebrew formula template,
//! and install channels guide against Cargo.toml and repository assets.

use std::fs;
use std::path::Path;
use std::process::Command;

fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn read(relative: &str) -> String {
    let path = root().join(relative);
    fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("reading {}: {error}", path.display()))
        .replace("\r\n", "\n")
}

fn cargo_package_version() -> String {
    let cargo_toml = read("Cargo.toml");
    let mut in_package = false;
    for line in cargo_toml.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_package = trimmed == "[package]";
            continue;
        }
        if in_package {
            if let Some(rest) = trimmed.strip_prefix("version") {
                let rest = rest.trim_start();
                if let Some(value) = rest.strip_prefix('=') {
                    let value = value.trim();
                    if let Some(stripped) =
                        value.strip_prefix('"').and_then(|s| s.strip_suffix('"'))
                    {
                        return stripped.to_owned();
                    }
                }
            }
        }
    }
    panic!("could not locate [package].version in Cargo.toml");
}

fn extract_quoted_value(text: &str, key: &str, terminator: char) -> String {
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix(key) {
            let rest = rest.trim_start();
            let rest = if terminator == ';' {
                rest.strip_prefix('=').map(str::trim_start)
            } else {
                Some(rest)
            };
            if let Some(rest) = rest {
                let rest = rest
                    .strip_prefix('"')
                    .and_then(|s| s.split_once('"'))
                    .map(|(value, _)| value);
                if let Some(value) = rest {
                    return value.to_owned();
                }
            }
        }
    }
    panic!("could not locate {key} in file");
}

#[test]
fn flake_nix_structure_assets_and_version_parity() {
    let flake = read("flake.nix");
    let expected_version = cargo_package_version();
    let flake_version = extract_quoted_value(&flake, "version", ';');
    assert_eq!(
        flake_version, expected_version,
        "flake.nix version must match Cargo.toml [package].version"
    );

    for system in [
        "x86_64-linux",
        "aarch64-linux",
        "x86_64-darwin",
        "aarch64-darwin",
    ] {
        assert!(
            flake.contains(&format!("\"{system}\"")),
            "flake.nix must support system {system}"
        );
    }

    for required in [
        "rustPlatform.buildRustPackage",
        "lockFile = ./Cargo.lock;",
        "buildFeatures = [ \"full\" ];",
        "packages =",
        "inherit execute;",
        "default = execute;",
        "apps =",
        "devShells =",
        "rustc",
        "cargo",
        "clippy",
        "rustfmt",
        "python3",
        "pkg-config",
        "sha256sum",
        "$out/share/execute/manifests",
        "$out/share/bash-completion/completions/execute",
        "$out/share/zsh/site-functions/_execute",
        "$out/share/fish/vendor_completions.d/execute.fish",
        "$out/share/man/man1/execute.1",
    ] {
        assert!(
            flake.contains(required),
            "flake.nix is missing expected snippet: {required}"
        );
    }

    for asset in [
        "Cargo.lock",
        "manifests",
        "README.md",
        "LICENSE",
        "docs/language.md",
        "docs/grammar.md",
        "docs/windows.md",
        "docs/releases.md",
        "editors/vscode/syntaxes/execute.tmLanguage.json",
        "editors/vscode/language-configuration.json",
        "completions/execute.bash",
        "completions/_execute",
        "completions/execute.fish",
        "docs/man/execute.1",
    ] {
        assert!(
            root().join(asset).exists(),
            "asset referenced by flake.nix does not exist: {asset}"
        );
    }
}

#[test]
fn homebrew_formula_structure_version_parity_and_ruby_syntax() {
    let formula_path = root().join("packaging/homebrew/execute.rb");
    let formula = read("packaging/homebrew/execute.rb");
    let expected_version = cargo_package_version();
    let formula_version = extract_quoted_value(&formula, "version", ' ');
    assert_eq!(
        formula_version, expected_version,
        "packaging/homebrew/execute.rb version must match Cargo.toml [package].version"
    );

    for required in [
        "class Execute < Formula",
        "license \"MIT\"",
        "execute-#{version}-macos-arm64.tar.gz",
        "execute-#{version}-macos-x64.tar.gz",
        "execute-#{version}-linux-arm64.tar.gz",
        "execute-#{version}-linux-x64.tar.gz",
        "REPLACE_WITH_SHA256_MACOS_ARM64",
        "REPLACE_WITH_SHA256_MACOS_X64",
        "REPLACE_WITH_SHA256_LINUX_ARM64",
        "REPLACE_WITH_SHA256_LINUX_X64",
        "bin.install \"bin/execute\", \"bin/execute-model\", \"bin/execute-applet\"",
        "pkgshare.install \"manifests\"",
        "bash_completion.install \"completions/execute.bash\" => \"execute\"",
        "zsh_completion.install \"completions/_execute\" => \"_execute\"",
        "fish_completion.install \"completions/execute.fish\" => \"execute.fish\"",
        "man1.install \"man/execute.1\"",
        "test do",
        "execute --version",
    ] {
        assert!(
            formula.contains(required),
            "packaging/homebrew/execute.rb is missing expected snippet: {required}"
        );
    }

    match Command::new("ruby").arg("-c").arg(&formula_path).output() {
        Ok(output) => {
            assert!(
                output.status.success(),
                "ruby -c failed for {}:\nstdout: {}\nstderr: {}",
                formula_path.display(),
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // ruby is optional on environments (such as Windows runners) without Ruby installed.
        }
        Err(error) => panic!("failed to run ruby -c: {error}"),
    }
}

#[test]
fn install_channels_guide_covers_all_channels_and_honest_limits() {
    let guide = read("docs/install-channels.md");
    let expected_version = cargo_package_version();

    for required in [
        "AUR",
        "execute-bin",
        "Debian `.deb`",
        "Nix flake",
        "flake.nix",
        "nixpkgs",
        "Homebrew tap",
        "packaging/homebrew/execute.rb",
        "monstercameron/homebrew-tap",
        "REPLACE_WITH_SHA256_",
        "OCI containers",
        "GitHub Releases",
        "crates.io",
        "cargo install execute",
        "taken",
        "(releases.md)",
        "not submitted to AUR",
        "external publishing steps",
        "unsigned and not notarized",
        expected_version.as_str(),
    ] {
        assert!(
            guide.contains(required),
            "docs/install-channels.md is missing expected content: {required}"
        );
    }
}
