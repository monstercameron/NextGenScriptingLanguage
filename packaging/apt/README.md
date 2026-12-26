# Execute APT repository and Launchpad PPA

This directory provides the in-repo tooling to build and verify a signed
Debian/Ubuntu APT repository for `execute` (`amd64` and `arm64`), addressing
[issue #417](https://github.com/monstercameron/NextGenScriptingLanguage/issues/417).

## Current status

- **In-repo and verified locally/in CI**:
  - `packaging/apt/build_apt_repo.py` — stdlib-only Python generator and
    verifier for `pool/main/e/execute/*.deb`, `Packages`, `Packages.gz`,
    `Release` (`MD5Sum`, `SHA256`, `SHA512`), optional GPG signing
    (`Release.gpg`, `InRelease`, `execute-archive-keyring.asc`), and
    `execute.sources` validation.
  - `packaging/apt/execute.sources` — modern DEB822 source definition pinned
    with `Signed-By: /usr/share/keyrings/execute-archive-keyring.gpg` (never
    deprecated `apt-key` or `trusted=yes`).
  - `.github/workflows/release.yml` — `apt-repo` staging job that builds and
    verifies the APT metadata from the release `.deb` artifacts (`stable` for
    final releases, `prerelease` for `-rc.N`/prerelease tags) and signs with
    `APT_GPG_PRIVATE_KEY` when that secret is configured (skipping signing
    cleanly when absent).
- **Requires external provisioning / follow-up**:
  - Generating and storing a dedicated release GPG signing key in repository
    secrets (`APT_GPG_PRIVATE_KEY`, optional `APT_GPG_KEY_ID` and
    `APT_GPG_PASSPHRASE`).
  - Hosting the generated `apt-repo/` directory at
    `https://monstercameron.github.io/NextGenScriptingLanguage/apt` (for
    example via GitHub Pages or an object storage bucket).
  - External Launchpad PPA account, upload keys, and source package build
    infrastructure.
  - Live CI container matrix tests (`apt install`, `apt upgrade`, `apt remove`,
    `apt purge`) across Ubuntu 22.04, Ubuntu 24.04, Debian 12, and Debian 13.

## Repository layout

```text
apt/
├── execute-archive-keyring.asc      # Exported public GPG key (when signed)
├── execute.sources                  # DEB822 source template
├── pool/
│   └── main/e/execute/
│       ├── execute_<ver>_amd64.deb
│       └── execute_<ver>_arm64.deb
└── dists/
    ├── stable/
    │   ├── InRelease                # Clearsigned Release (when signed)
    │   ├── Release
    │   ├── Release.gpg              # Detached signature (when signed)
    │   └── main/
    │       ├── binary-amd64/{Packages,Packages.gz}
    │       └── binary-arm64/{Packages,Packages.gz}
    └── prerelease/
        └── ...
```

## User installation (once hosted and signed)

Do **not** use deprecated `apt-key`. Install the archive key into
`/usr/share/keyrings/` and configure the DEB822 source file with `Signed-By:`:

```bash
curl -fsSL https://monstercameron.github.io/NextGenScriptingLanguage/apt/execute-archive-keyring.asc \
  | sudo gpg --dearmor -o /usr/share/keyrings/execute-archive-keyring.gpg

sudo curl -fsSL https://monstercameron.github.io/NextGenScriptingLanguage/apt/execute.sources \
  -o /etc/apt/sources.list.d/execute.sources

sudo apt update
sudo apt install execute
```

To upgrade, remove, or purge:

```bash
sudo apt upgrade execute
sudo apt remove execute
sudo apt purge execute
```

To track release candidates instead of stable releases, edit
`/etc/apt/sources.list.d/execute.sources` and change `Suites: stable` to
`Suites: prerelease`.

### Unattended upgrades

After adding the signed repository, Debian/Ubuntu `unattended-upgrades` can
pick up updates automatically with an entry matching `Origin=Execute`:

```text
// /etc/apt/apt.conf.d/51execute-unattended-upgrades
Unattended-Upgrade::Origins-Pattern {
    "origin=Execute,suite=stable";
};
```

## Local generation and verification

Unsigned dry-run staging (for local testing or CI without private keys):

```bash
python3 packaging/apt/build_apt_repo.py build \
  --deb-dir dist \
  --out apt-repo \
  --suite stable \
  --arches amd64,arm64 \
  --allow-unsigned \
  --sources-template packaging/apt/execute.sources

python3 packaging/apt/build_apt_repo.py verify apt-repo \
  --suite stable \
  --sources apt-repo/execute.sources
```

Signed build with a dedicated GPG key:

```bash
python3 packaging/apt/build_apt_repo.py build \
  --deb-dir dist \
  --out apt-repo \
  --suite stable \
  --arches amd64,arm64 \
  --gpg-key "$APT_GPG_KEY_ID" \
  --gpg-passphrase-env APT_GPG_PASSPHRASE \
  --sources-template packaging/apt/execute.sources

python3 packaging/apt/build_apt_repo.py verify apt-repo \
  --suite stable \
  --sources apt-repo/execute.sources \
  --require-signed
```

## Launchpad PPA (external)

A Launchpad PPA cannot be created or uploaded solely from this repository; it
requires an external Launchpad account, a registered PPA (for example
`ppa:<owner>/execute`), a GPG key uploaded to Launchpad, and `dput` upload
access.

Unlike the static APT repository above (which indexes the prebuilt static musl
`.deb` release assets), a Launchpad PPA builds from a Debian source package in
an offline builder:

1. Vendor all Rust crates into the source tarball (Launchpad builders have no
   network access during `dpkg-buildpackage`).
2. Supply a newer Rust toolchain (via a toolchain PPA dependency or vendored
   `rustc`), because Execute requires Rust 1.89.0+ (`README.md`), which is
   newer than the default `rustc` in Ubuntu 24.04.
3. Build from `packaging/debian/` with `debuild -S -sa` and upload with `dput`
   for each target Ubuntu series (`jammy`, `noble`).

## Official Debian/Ubuntu archive gap

Official Debian and Ubuntu archive inclusion is deferred past 1.0:

- Minimum supported Rust version is `1.89.0` (`README.md`), above the default
  `rustc` in Ubuntu 24.04 and Debian 13.
- Debian policy prefers individually packaged Rust crate dependencies rather
  than vendored tarballs, which is a large separate packaging effort.
