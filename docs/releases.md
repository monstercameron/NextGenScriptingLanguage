# Releases and installation

Native runtime builds target macOS, Linux and Windows on x64 and ARM64.
Windows is a native port, without WSL. The initial multi-platform release is a
release candidate: platform packaging does not establish complete Bash or
Omarchy compatibility. See [Windows semantics](windows.md) and the
[production proof gates](production-readiness.md).

| Platform | Download | Contents / requirements |
| --- | --- | --- |
| macOS Intel / Apple Silicon | `execute-VERSION-macos-x64.tar.gz` / `macos-arm64.tar.gz` | Both binaries, manifests, license and docs. macOS 15 or newer is the tested release baseline. Unsigned and not notarized. |
| Linux x64 / ARM64 | `execute-VERSION-linux-x64.tar.gz` / `linux-arm64.tar.gz` | Static musl executables; native host tools are separate dependencies. |
| Debian / Ubuntu | `execute_VERSION_amd64.deb` / `arm64.deb` | `/usr/bin` binaries and `/usr/share/execute/manifests`; from the next release, also bash, zsh and fish completions, a man page, the editor grammar and docs. |
| Fedora / RHEL family | `execute-VERSION-1.x86_64.rpm` / `aarch64.rpm` | Same layout; payload validated on Ubuntu, with Fedora installation validation in CI. |
| Windows x64 / ARM64 | `execute-VERSION-windows-x64.zip` / `windows-arm64.zip` | Real `.exe` binaries with a static CRT, without a separate VC++ redistributable. Extract the complete directory; add its `bin` directory to PATH. Not Authenticode signed. |
| Flatpak x64 / ARM64 (sandboxed playground only) | `execute-VERSION-linux-x64.flatpak` / `linux-arm64.flatpak` | Deprecated for host scripting; isolated Freedesktop 25.08 CLI sandbox (`--share=network`, `--filesystem=home`). Host tools (`hyprctl`, `systemctl`, `pacman`, `apt`) are unreachable. See [Flatpak sandbox boundary](../packaging/flatpak/README.md). |

Every archive contains `execute-VERSION/bin/execute`, `execute-model` and
`execute-applet` (with `.exe` on Windows). Keep all three binaries together in
`bin`, with the `manifests` directory beside `bin`. Current packages also place
`execute-model.sha256` and `execute-applet.sha256` beside their helpers; the
interpreter compares a helper with its sidecar when one is present and refuses
a malformed sidecar. The published `v0.9.0-rc.4` archives predate
`execute-applet` and contain only `execute` and `execute-model`, so for that
release keep those two together. Native packages put the manifests under
`/usr/share/execute`; the binary looks for `manifests` beside its `bin` directory,
then for `share/execute/manifests`, and never searches the working directory. Do not
copy the historical repository `bin/execute` into release assets. The pipeline builds
source with `cargo build --locked --profile dist --features full`, so packages include
the terminal UI, model helper, live control, remote backend, desktop renderer, debug
adapter and language server. A plain `cargo build --locked --release` produces the
smaller lean build without them; see [build features](../CONTRIBUTING.md#build-features).

Arch Linux packaging (`packaging/aur/execute-bin` for the release tarball and
`packaging/aur/execute` for a source build) is in the repository, with
`tools/aur.py` to render the version and checksums. It is not submitted to the AUR
automatically, and the Arch build job in the packages workflow runs on tags.

Download from [GitHub Releases](https://github.com/monstercameron/NextGenScriptingLanguage/releases).
Which verification files to download depends on the release; check its asset
list first. Releases published by the current workflow include `SHA256SUMS`
and its Sigstore bundle `SHA256SUMS.sigstore.json`. The published
`v0.9.0-rc.4` candidate predates that asset set: it has the twelve packages
and `SHA256SUMS` only, with no `SHA256SUMS.sigstore.json` and no
`execute-0.9.0-rc.4.cdx.json` SBOM attached, so the `cosign` commands below
cannot be used for it. For `v0.9.0-rc.4`, follow the checksum and
build-provenance steps in [Verifying a release](#verifying-a-release) instead.

For a release that does publish the bundle, verify the signature on
`SHA256SUMS`, then the checksum, before extracting or installing anything.
These are different guarantees: the signature provides authenticity (that the
checksum file came from this repository's release workflow); the checksum
provides integrity only (that a downloaded artifact matches the listed digest
and was not corrupted or truncated). A checksum alone does not prove who
produced the file. This step requires
[cosign](https://docs.sigstore.dev/cosign/system_config/installation/); replace
`VERSION` with the release version. See [Verifying a release](#verifying-a-release)
for the full procedure, including build provenance.

```sh
cosign verify-blob --bundle SHA256SUMS.sigstore.json \
  --certificate-identity "https://github.com/monstercameron/NextGenScriptingLanguage/.github/workflows/release.yml@refs/tags/vVERSION" \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com SHA256SUMS
sha256sum --check SHA256SUMS --ignore-missing
# macOS: shasum -a 256 execute-VERSION-macos-arm64.tar.gz
# Compare with that exact filename in SHA256SUMS.
```

PowerShell, for a release that publishes the bundle (verify first, extract
only after both checks pass; for `v0.9.0-rc.4`, skip the `cosign` line and use
the provenance step in [Verifying a release](#verifying-a-release)):

```powershell
cosign verify-blob --bundle SHA256SUMS.sigstore.json --certificate-identity "https://github.com/monstercameron/NextGenScriptingLanguage/.github/workflows/release.yml@refs/tags/vVERSION" --certificate-oidc-issuer https://token.actions.githubusercontent.com SHA256SUMS
Get-FileHash .\execute-VERSION-windows-arm64.zip -Algorithm SHA256
# Compare with that exact filename in SHA256SUMS.
Expand-Archive .\execute-VERSION-windows-arm64.zip -DestinationPath .
.\execute-VERSION\bin\execute.exe --version
```

After downloading the matching Linux package:

```sh
sudo apt install ./execute_VERSION_amd64.deb
sudo dnf install ./execute-VERSION-1.x86_64.rpm
flatpak install --user ./execute-VERSION-linux-x64.flatpak
flatpak run io.github.monstercameron.Execute check_weather.program
```

These are alternative formats; install the one appropriate for your system.
Prerelease DEB/RPM metadata versions replace the SemVer hyphen with `~` (for example
`0.9.0~rc.1`) so package managers order them before `0.9.0`. Download filenames and executable versions retain the original SemVer spelling;
GitHub normalizes tildes in asset filenames, so `~` appears only inside package metadata. Flatpak uses `beta` for prereleases
and `stable` for normal releases. Bundles do not configure an automatic update
repository. This pipeline publishes downloads to GitHub, not to Flathub or a
public apt/yum repository.

### Flatpak sandbox boundary (native-applet-only playground)

Flatpak is **scoped to isolated, native-applet-only playground use** and is
**deprecated as a primary installation channel** — it cannot run Omarchy or
Ubuntu host scripts. The bundle built by `tools/flatpak.py` grants only
`--share=network` and `--filesystem=home` inside the Freedesktop 25.08
runtime:

- **Unreachable inside the sandbox:** host binaries and system services such as
  `hyprctl`, `systemctl`, `pacman`, `apt`, `apt-get`, `dpkg`, `dnf`, `rpm`, and
  host D-Bus/compositor sockets. There is no hidden `flatpak-spawn --host`
  escape (and `src/privilege.rs` classifies `flatpak-spawn`, `host-spawn`,
  `dbus-send`, `gdbus`, and `busctl` as denied escape/D-Bus wrappers).
- **Works inside the sandbox:** the `execute` CLI (`check`, `explain`,
  `--what-if`, and self-contained `run`), the bundled `execute-applet` helper
  and in-process typed applets (`path.*`, `text.*`, `json.*`, `csv.*`),
  home-directory file workflows, and bundled `execute-model` (via
  `--share=network` or offline fixtures). Platform applets such as `gh`, `jq`
  and `ps` still need to exist where the runtime invokes them.
- **Recommended for host scripting:** use AUR (`packaging/aur/`), APT / DEB
  (`execute_VERSION_*.deb`), RPM (`execute-VERSION-1.*.rpm`), or the static
  Linux musl tarball (`execute-VERSION-linux-*.tar.gz`).
- **Current release status:** `.github/workflows/packages.yml` pins the
  Freedesktop 25.08 runtime/SDK to immutable OSTree commits and runs the
  Flatpak jobs with `continue-on-error: true`. `.github/workflows/release.yml`
  and `tools/release.py` still include both `.flatpak` bundles in the
  twelve-package release asset set today (not published to Flathub, no update
  repository, no GPG key). Dropping `.flatpak` from the release asset set is
  not part of this documentation scoping change.

See [packaging/flatpak/README.md](../packaging/flatpak/README.md) for full
details.

GitHub build provenance is recorded for release artifacts (including
`v0.9.0-rc.4`); it is stored by GitHub, not as a release asset file:

```sh
gh attestation verify execute-VERSION-linux-x64.tar.gz \
  --repo monstercameron/NextGenScriptingLanguage
```

Checksums provide integrity (detecting corruption); attestation and the
Sigstore bundle provide authenticity (identifying the repository workflow that
built an artifact or signed the checksum file). They do not replace OS code signing or a platform acceptance
study. Signing certificates, Apple notarization and Flatpak repository GPG keys
are not configured.

## Uninstall and per-user state

Packages install program files only: the DEB and RPM place binaries and
manifests under `/usr/bin` and `/usr/share/execute`, and an archive or Windows
zip is a directory you extract. Execute also writes per-user state outside those
files, so removing the program does not remove that state. A clean uninstall
needs both steps.

Remove the program:

```sh
sudo apt remove execute      # Debian / Ubuntu DEB
sudo dnf remove execute      # Fedora / RHEL family RPM
flatpak uninstall --user io.github.monstercameron.Execute
```

For the archive or Windows zip, delete the extracted directory. Flatpak keeps
the application's home data under `~/.var/app`; that location belongs to
Flatpak, not to Execute.

Per-user state paths, as the code defines them:

| Path | Contents | Where the path is defined |
| --- | --- | --- |
| `$XDG_STATE_HOME/execute/` (absolute), otherwise `~/.local/state/execute/`; Windows `%LOCALAPPDATA%\execute\` | `what-if.key`: the 32-byte HMAC key for the what-if digest, created on first use. Named state in `flags/`, `values/` and `debounce/`. | `key_path` in `src/agent/what_if_key.rs`; `state_dir` in `src/applets/state.rs`; subdirectories in `src/named_state.rs` |
| `$XDG_RUNTIME_DIR/execute-<uid>/daemon.sock` (falls back to the temporary directory when `XDG_RUNTIME_DIR` is unset or empty) | Socket of `execute daemon serve`. | `default_socket` in `src/agent/daemon.rs` |
| `$XDG_RUNTIME_DIR/execute-locks-<uid>/` (falls back to the temporary directory when `XDG_RUNTIME_DIR` is not an absolute path) | Named lock files. | `named_lock_directory` in `src/agent/instance.rs` |
| Cache directory | None by default. `--cache-dir` names one for each run, so remove only a directory you created for that purpose. | `cache_dir` in `src/cli/parse.rs`; `src/doctor.rs` module notes |
| Checkpoint directories | None by default. The directory is the one you name when you run a program with a checkpoint or inspect it with `execute checkpoint status DIR`. Remove one only when no run is using it. | `src/agent/checkpoint.rs` |

The what-if key is the only key in the program. A checkpoint that records keyed
inputs cannot resume without it, and the resume path refuses to create a
replacement. Back up the key with the checkpoints it protects, and do not
delete it while any such checkpoint is still needed.

Upgrades and compatibility:

- Installing a new package replaces program files. The state paths above are not
  part of any package, so an upgrade leaves them in place.
- Checkpoint journals are versioned. This build writes journal version 6 and
  reads versions 1 through 6; it migrates older journals when it loads them.
  A build that meets a version it does not know refuses the checkpoint. A
  checkpoint written by a newer build therefore cannot be resumed after a
  downgrade. Finish or resolve such checkpoints before downgrading.
- The what-if key carries no version number. Keep the same key file across
  versions.
- No upgrade or downgrade test runs in CI yet. The version rules above come from
  the source; they have not been exercised across published packages.

## Cadence and channels

Current state, as of this section's last edit:

- `main` is `0.9.0-rc.5` (`Cargo.toml`) and has no tag.
- `v0.9.0-rc.4` (2026-10-14) is the only published release. Tags `v0.9.0-rc.1`
  through `v0.9.0-rc.3` exist, but their draft releases were cleaned up (see
  [Maintainer workflow](#maintainer-workflow)).
- About 1,556 commits lie between `v0.9.0-rc.4` and `main`, and the
  `Unreleased` section of [CHANGELOG.md](../CHANGELOG.md) has 74 entries.

### Release cadence

- **Bi-weekly release candidates (pre-1.0).** While Execute is pre-1.0, the
  target cadence is a release candidate (`v0.X.Y-rc.N`) cut every two weeks from
  green `main`. Candidates are built and verified through
  [release.yml](../.github/workflows/release.yml) on pushed `v*` tags (manual
  dispatch must also select an existing tag).
- **On-demand patch releases.** Critical security fixes, data-loss or
  checkpoint-recovery defects, and Tier 1 packaging regressions may be cut on
  demand outside the bi-weekly schedule using `tools/release.py bump patch` or
  an explicit candidate tag. Published versions are immutable; tags are never
  moved or overwritten.
- **Release gate.** In [release.yml](../.github/workflows/release.yml), the
  `checks` job calls the reusable native checks in
  [ci.yml](../.github/workflows/ci.yml), `build` needs `checks` and calls
  [packages.yml](../.github/workflows/packages.yml), and `publish` needs
  `build`. A failing check stops publication. The AUR templates under
  `packaging/aur/` point at the existing tag `v0.9.0-rc.4`; `tools/aur.py`
  renders their version and checksums.

### Channels

- **Tagged releases.** Immutable SemVer releases published on GitHub Releases
  after the workflow's checks, package builds, SBOM generation, Sigstore
  signing of `SHA256SUMS`, and build provenance pass (see
  [Maintainer workflow](#maintainer-workflow) and
  [Verifying a release](#verifying-a-release)).
- **Automated nightly build channel (unsigned, not for production).**
  [nightly.yml](../.github/workflows/nightly.yml) runs daily (`27 6 * * *` UTC)
  and on `workflow_dispatch`. Scheduled runs proceed only when the latest
  completed [ci.yml](../.github/workflows/ci.yml) push run on `main` for the
  target commit succeeded (red or incomplete commits are skipped). It builds
  static Linux musl x64/arm64 and macOS arm64 tarballs, verifies each archive
  with `tools/package_smoke.py --archive`, generates integrity-only
  `SHA256SUMS`, includes `UNSIGNED-NIGHTLY-NOT-FOR-PRODUCTION.txt`, and uploads
  the bundle as **unsigned, not-for-production pre-release workflow
  artifacts** (retained for 14 days). Nightly builds do **not** run `cosign`,
  do **not** produce `SHA256SUMS.sigstore.json`, do **not** create an immutable
  `v*` GitHub Release, and are **not** OS code-signed or notarized.
- **Package validation.** The [packages.yml](../.github/workflows/packages.yml)
  workflow can be started by hand to build the full multi-platform package
  matrix for a chosen ref. Its output is workflow run artifacts, not a release.
- **Nightly checks.** Several workflows run on a schedule (fuzzing, sanitizers,
  crash consistency, soak, flaky-test detection). They test the code and publish
  no installable build. [CONTRIBUTING.md](../CONTRIBUTING.md#continuous-integration-and-nightly-checks)
  lists them.

### Exit criteria

#### From `rc` to `0.9.0`

- All Tier 1 (Linux) checks in [ci.yml](../.github/workflows/ci.yml) pass on the
  release commit, including `make check`, security checks, and release-contract
  and workflow lint ([platforms.md](platforms.md)).
- No open release-blocking regressions remain in Tier 1 core execution,
  checkpoint recovery, or security boundaries tracked in
  [production-readiness.md](production-readiness.md).
- Full multi-platform package validation
  ([packages.yml](../.github/workflows/packages.yml)) passes, including the
  reproducible `x86_64` musl binary comparison, and the release attaches the
  verified asset set (`SHA256SUMS`, `SHA256SUMS.sigstore.json`, and
  `execute-0.9.0.cdx.json`) described in
  [Verifying a release](#verifying-a-release).
- [CHANGELOG.md](../CHANGELOG.md) and the release notes move shipped changes
  out of `Unreleased`, call out known limits (including unsigned macOS/Windows
  binaries and the Flatpak sandbox boundary), and match the versioned surfaces
  in [stability.md](stability.md).
- At least one bi-weekly release candidate cycle completes with no unresolved
  regressions in the nightly checks that have passed on the candidate line (see
  [production-readiness.md](production-readiness.md#ci-evidence-and-its-status)).

#### From `0.9.0` to `1.0.0`

- Every open compatibility decision in
  [stability.md](stability.md#open-decisions-before-10) is resolved and
  enforced, including deprecation notice windows, `Breaking` changelog
  headings, `experimental` surface labeling, a published schema for
  `execute.plan_diff/1`, and `$id` alignment for `execute.check/1`.
- All acceptance gates for the declared 1.0 scope in
  [production-readiness.md](production-readiness.md#ordered-acceptance-gates)
  pass with retained evidence (command contracts, shell control, jobs and
  terminal ownership, reuse and data, real Omarchy ports, live desktop
  acceptance, safety/recovery, distribution, performance, and readability),
  with any intentionally out-of-scope items stated explicitly.
- Automated upgrade and downgrade tests covering checkpoints and `what-if.key`
  across published releases run in CI (closing the gap noted in
  [Uninstall and per-user state](#uninstall-and-per-user-state) and
  [stability.md](stability.md#open-decisions-before-10)).
- The versioned language, applet surface snapshot
  (`tests/fixtures/applet-surface.json`), diagnostic codes, CLI flags, and
  published JSON schemas satisfy the 1.0 guarantees in
  [stability.md](stability.md#pre-10-vs-10-compatibility).
- Scheduled nightly quality checks and the automated nightly build channel run
  reliably with no open release-blocking failures.

## Maintainer workflow

`Cargo.toml` is the canonical runtime version; root `Cargo.lock` and the
root dependency entry in `browser/Cargo.lock` must agree. The release helper
validates and updates all three together. Both native runtime binaries embed that
version. The private browser wrapper and VS Code extension version separately.

```sh
python3 tools/release.py version
python3 tools/release.py bump patch
# Or explicitly prepare a candidate:
python3 tools/release.py set-version 0.9.0-rc.5
make check
git add Cargo.toml Cargo.lock browser/Cargo.lock
git commit -m "Prepare Execute 0.9.0-rc.5"
git push origin main
# Wait for native checks and a manually dispatched Package validation run.
python3 tools/release.py verify-tag v0.9.0-rc.5
git tag -a v0.9.0-rc.5 -m "Execute 0.9.0-rc.5"
git push origin v0.9.0-rc.5
```

Release tags use strict SemVer without build metadata. Leading zeros, malformed
prereleases and source/tag mismatches fail before builds. Once published, a
version's contents must not change; fix defects in a new version. Do not move
published tags. A manually dispatched release must select an existing tag.

The release workflow runs the reusable native checks, builds six native targets,
executes extracted packages, installs DEBs, verifies RPM installation, runs both
non-blocking Flatpak sandboxes (`continue-on-error: true`, pinned Freedesktop
25.08 OSTree commits), and checks the exact twelve-package asset set (which
currently still includes both `.flatpak` bundles via `tools/release.py`). Only
then does it generate `SHA256SUMS`, attest the artifacts and create a draft
release.
After signing, `tools/release.py verify-publication-assets dist` must find the
documented artifacts (`SHA256SUMS`, `SHA256SUMS.sigstore.json` and
`execute-<version>.cdx.json`) in the publication set, or publication stops.
It checks uploaded server SHA-256 digests before publication. A retry may repair
an owned draft; a published release is only accepted unchanged, byte for byte.

Actions are pinned to commit SHAs. Build jobs have read-only tokens; only the
publication job receives release and OIDC attestation permissions. Release
builds use locked Rust dependencies, `SOURCE_DATE_EPOCH` from the source commit,
and path-remapping flags on native hosted runners. Archive timestamps and
ownership are normalized to the source commit. The reproducibility comparison
builds the x86_64 musl binaries from two checkouts with those settings; it does
not establish byte-for-byte reproducibility for other targets, packages, or
independent toolchains, and signatures can differ between builds.

The first published multi-platform candidate is **[0.9.0-rc.4](https://github.com/monstercameron/NextGenScriptingLanguage/releases/tag/v0.9.0-rc.4)**. Its complete [validation receipt](release-validation-0.9.0-rc.4.json)
records the source commit, every package digest, native test cohorts and verified
GitHub signing identity. That release attaches the twelve packages and
`SHA256SUMS` only; it has no Sigstore bundle or CycloneDX SBOM asset (see
[Verifying a release](#verifying-a-release)). Earlier unpublished candidate tags retain the fixes and
failed-attempt evidence; their draft release was cleaned up.

For interrupted publication, rerun failed jobs so they reuse the tested artifacts.
A fresh rebuild may differ and must never replace a published version.

The native checks use Unix utility suites on Linux/macOS and real PE fixtures
on Windows. Package validation is also available through GitHub's **Package
validation** workflow before tagging. Inspect the linked run for the exact
source commit, platform results, artifacts and any known limitations.

## Verifying a release

Verification has two separate parts. Checksum integrity (`SHA256SUMS`) shows
a downloaded file matches the listed digest; it does not show who produced
it. Authenticity comes from the Sigstore bundle signing `SHA256SUMS`, or from
GitHub build provenance identifying the workflow that built a package.

What each published candidate actually has:

| Release | Packages | `SHA256SUMS` | `SHA256SUMS.sigstore.json` | `execute-<version>.cdx.json` | Build provenance |
| --- | --- | --- | --- | --- | --- |
| `v0.9.0-rc.4` (only published candidate) | 12 attached | Attached | Not attached | Not attached | Recorded with GitHub |
| Future releases from the current workflow | 12 attached | Attached | Attached | Attached | Recorded with GitHub |

The release workflow now checks that set with
`tools/release.py verify-publication-assets dist` after signing and before
publishing, so a future release missing a documented artifact is not
published. Published releases are not modified to add missing files.

For `v0.9.0-rc.4`, use the supported path its assets allow: integrity from
`SHA256SUMS`, authenticity from build provenance. Download the package and
`SHA256SUMS` from the release page, then, before installing:

```sh
sha256sum -c SHA256SUMS --ignore-missing
gh attestation verify ./execute-0.9.0-rc.4-linux-x64.tar.gz --repo monstercameron/NextGenScriptingLanguage
```

On Windows, compare `Get-FileHash <package> -Algorithm SHA256` with that exact
filename in `SHA256SUMS`, then run the same `gh attestation verify` command
for the downloaded package. There is no `cosign verify-blob` step for this
release, and no SBOM asset to inspect; that is a limitation of this candidate,
not a step to skip silently on releases that do publish those files.

For a future release that publishes the bundle and SBOM, verify the signature,
then the checksums, before installing:

```sh
cosign verify-blob --bundle SHA256SUMS.sigstore.json \
  --certificate-identity "https://github.com/monstercameron/NextGenScriptingLanguage/.github/workflows/release.yml@refs/tags/vVERSION" \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com SHA256SUMS
sha256sum -c SHA256SUMS
gh attestation verify ./execute-VERSION-linux-x64.tar.gz --repo monstercameron/NextGenScriptingLanguage
```

Replace `VERSION` with the release version. The reproducibility job compares
the three x86_64 Linux musl binaries from two fresh checkouts with the binaries
in the uploaded Linux x64 tarball. It fails on any byte difference under the
release build's path remapping and source epoch. The Linux ARM64, macOS, and
Windows binaries and the deb, RPM, ZIP, and Flatpak packages are not covered
by this byte comparison. macOS releases remain unsigned and unnotarized, and
Windows releases are not Authenticode signed.

The `set-version` release helper also updates `fuzz/Cargo.lock` alongside the
workspace version files.
