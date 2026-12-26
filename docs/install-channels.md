# Install channels

This page summarizes every distribution channel for Execute, what exists in this
repository today, and what still requires external publishing steps outside the
repository. For checksum verification, Sigstore signatures, GitHub build
provenance, uninstall paths, and per-user state, see
[Releases and installation](releases.md).

## Channel status matrix

| Channel | Status | Platforms / architectures | Repository files |
| --- | --- | --- | --- |
| GitHub Releases | Published (`v0.9.0-rc.4`; `0.9.0-rc.5` untagged) | Linux, macOS, Windows (x64, ARM64) | `.github/workflows/release.yml`, `.github/workflows/packages.yml` |
| Debian `.deb` | Release asset & packaging files (no public apt repo yet) | Linux `amd64`, `arm64` | `packaging/debian/` |
| Fedora / RHEL `.rpm` | Release asset (no public yum/dnf repo yet) | Linux `x86_64`, `aarch64` | `tools/package.py` |
| Flatpak `.flatpak` | Release asset bundle (not on Flathub) | Linux `x86_64`, `aarch64` | `tools/flatpak.py` |
| AUR (`execute`, `execute-bin`) | Templates in repo; not submitted to AUR | Arch Linux `x86_64`, `aarch64` | `packaging/aur/`, `tools/aur.py` |
| Nix flake | In repo (`flake.nix`); not in `nixpkgs` | Linux & macOS (`x86_64`, `aarch64`) | `flake.nix` |
| Homebrew tap | Formula template in repo; external tap repo not published | macOS & Linux (`x86_64`, `arm64`) | `packaging/homebrew/execute.rb` |
| OCI containers | Not available (no image or Dockerfile in repo) | — | — |
| `cargo` / crates.io | Blocked: `execute` crate name is taken on crates.io | All Rust targets (via git/source build) | `Cargo.toml`, `Cargo.lock` |

## GitHub Releases

[GitHub Releases](https://github.com/monstercameron/NextGenScriptingLanguage/releases)
is the primary published channel today. Each release ships native tarballs/zips
for Linux (static musl), macOS, and Windows on x64 and ARM64, plus `.deb`,
`.rpm`, and `.flatpak` bundles for Linux.

- `v0.9.0-rc.4` is the currently published release candidate. It ships the
  twelve packages and `SHA256SUMS` (with GitHub build provenance) and predates
  `execute-applet`, `SHA256SUMS.sigstore.json`, and the CycloneDX SBOM.
- `main` is at `0.9.0-rc.5` in [`Cargo.toml`](../Cargo.toml) and has not been
  tagged yet. Future tagged releases built by the current workflow include
  `execute`, `execute-model`, `execute-applet`, helper `.sha256` sidecars,
  `SHA256SUMS.sigstore.json`, and `execute-<VERSION>.cdx.json`.
- macOS archives are unsigned and not notarized; Windows zips are not
  Authenticode signed.

See [Verifying a release](releases.md#verifying-a-release) before installing
any downloaded asset.

## Debian `.deb` (and RPM / Flatpak)

Release builds produce `execute_<VERSION>_amd64.deb` and
`execute_<VERSION>_arm64.deb`, and the repository also carries standard Debian
packaging metadata in [`packaging/debian/`](../packaging/debian/control). Both
paths are exercised in CI.

```sh
sudo apt install ./execute_VERSION_amd64.deb
```

Packages install `execute`, `execute-model`, and `execute-applet` into
`/usr/bin`, bundled manifests and docs into `/usr/share/execute`, shell
completions for bash/zsh/fish, and the man page into `/usr/share/man/man1`.

Prerelease versions replace the SemVer hyphen with `~` inside DEB/RPM metadata
(for example `0.9.0~rc.5`) so package managers sort them before the final
release.

There is no public apt repository, dnf/yum repository, or Flathub listing yet;
users install the downloaded files directly.

## AUR (Arch Linux)

Two PKGBUILD templates live in the repository:

- [`packaging/aur/execute/PKGBUILD`](../packaging/aur/execute/PKGBUILD) — builds
  from tagged source with Cargo (`--locked --profile dist --features full --bins`).
- [`packaging/aur/execute-bin/PKGBUILD`](../packaging/aur/execute-bin/PKGBUILD)
  — installs the prebuilt Linux musl release tarball.

Use [`tools/aur.py`](../tools/aur.py) to render `_tag`, `pkgver`, and real
SHA-256 checksums for a release. The templates currently target `0.9.0-rc.5`
with `SKIP` checksums because `v0.9.0-rc.5` is untagged. They have not been
submitted to the Arch User Repository.

External publishing step: push rendered `PKGBUILD` and `.SRCINFO` files to the
`execute` and `execute-bin` repositories on `aur.archlinux.org` after a release
tag is published.

## Nix flake

[`flake.nix`](../flake.nix) defines reproducible builds using
`rustPlatform.buildRustPackage` with `cargoLock.lockFile = ./Cargo.lock` across
`x86_64-linux`, `aarch64-linux`, `x86_64-darwin`, and `aarch64-darwin`.

```sh
# Run Execute directly from GitHub
nix run github:monstercameron/NextGenScriptingLanguage -- --version

# Build the package (installs binaries, sidecars, manifests, completions, man page)
nix build github:monstercameron/NextGenScriptingLanguage

# Enter a development shell (rustc, cargo, clippy, rustfmt, python3, pkg-config)
nix develop
```

The flake exports `packages.execute`, `packages.default`, `apps.execute`,
`apps.default`, and `devShells.default`.

External publishing step: submitting `execute` to `nixpkgs` is deferred until
the project's stability policy ([`docs/stability.md`](stability.md)) and
release cadence settle.

## Homebrew tap

[`packaging/homebrew/execute.rb`](../packaging/homebrew/execute.rb) is a
formula template for an external Homebrew tap (`monstercameron/homebrew-tap`).
It selects the matching macOS or Linux tarball for `arm64` or `x64`, installs
all three binaries (plus `.sha256` sidecars when present), manifests under
`pkgshare`, bash/zsh/fish completions, and the man page, and includes a
`test do` check.

Once the external tap is published with real release checksums, installation
will be:

```sh
brew install monstercameron/tap/execute
```

Today the template carries `REPLACE_WITH_SHA256_*` placeholders targeting
`v0.9.0-rc.5`, and `monstercameron/homebrew-tap` is not published by this
repository's CI.

External publishing steps:

1. Create and maintain the external `monstercameron/homebrew-tap` repository
   with `Formula/execute.rb`.
2. After a release tag is published on GitHub Releases, substitute the real
   SHA-256 digests from the verified `SHA256SUMS` file (replacing every
   `REPLACE_WITH_SHA256_*` placeholder).
3. Wire an automated tap-update step into `.github/workflows/release.yml` once
   the tap repository and credentials exist.

## OCI containers

There is no `Dockerfile`, `Containerfile`, or published OCI image (for example
on `ghcr.io`) in this repository today. The release workflow does not build or
push container images. See [`docs/cloud-init.md`](cloud-init.md) for the same
current-state note on unattended Linux hosts.

External publishing steps (not yet implemented): add a container definition
using the verified static musl release archives or a reproducible Cargo build,
publish multi-arch (`linux/amd64`, `linux/arm64`) images to a registry such as
`ghcr.io`, and sign/attest them in CI.

## `cargo` and crates.io

`cargo install execute` **cannot** install this project: the crate name
`execute` on crates.io belongs to an unrelated library for extending
`std::process::Command`.

To build and install from source with Cargo today:

```sh
# From a tagged Git revision (replace vVERSION with a published tag)
cargo install --git https://github.com/monstercameron/NextGenScriptingLanguage \
  --tag v0.9.0-rc.4 --locked --features full --bins

# Or from a local checkout
cargo build --locked --profile dist --features full --bins
```

External publishing step: publishing to crates.io is blocked on choosing a
published crate name (tracked in issue #40) and establishing a release cadence
(tracked in issue #419). Any crates.io release will also need to account for
the `[patch.crates-io]` entry in [`Cargo.toml`](../Cargo.toml) (crates.io does
not allow path patches).

## Summary of external publishing steps

The following actions happen outside this repository and are **not** automated
by current workflows:

- **AUR**: submit rendered `execute` and `execute-bin` packages to
  `aur.archlinux.org`.
- **Homebrew**: publish `Formula/execute.rb` with verified SHA-256 digests to
  `monstercameron/homebrew-tap` (and eventually automate updates on tag).
- **`nixpkgs`**: open a PR adding `execute` once the stability policy lands.
- **crates.io**: pick an available crate name (issue #40), resolve the local
  patch in `Cargo.toml`, and publish after release cadence (issue #419) is set.
- **OCI registry**: create and publish signed multi-arch images (for example to
  `ghcr.io`).
- **Apt / RPM / Flathub repositories**: host signed package repositories if
  direct file downloads are later complemented by repo-managed updates.
