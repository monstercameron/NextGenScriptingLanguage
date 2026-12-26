# Opt-in `[omarchy]` Repository Package (`execute-omarchy`)

This directory specifies an opt-in companion package for the Arch `[omarchy]`
repository, supporting the upstream adoption proposal in
[`docs/omarchy-upstream-rfc.md`](../../docs/omarchy-upstream-rfc.md).

## Status

- **Not yet published** to `[omarchy]` or the AUR.
- Targets source version `0.9.0-rc.5` (currently **untagged and unpublished**;
  latest published release is `v0.9.0-rc.4`).
- `sha256sums=('SKIP')` in [`PKGBUILD`](PKGBUILD) is a pre-tag placeholder and
  **must** be replaced with the verified SHA-256 digest of a tagged release tarball
  before publishing.

## Files in this directory

| File | Purpose |
| --- | --- |
| [`PKGBUILD`](PKGBUILD) | Arch package specification for `execute-omarchy` (`arch=('any')`) |
| [`execute-omarchy.install`](execute-omarchy.install) | Informational pacman lifecycle hooks (no filesystem mutations) |
| [`demo-branch-checklist.md`](demo-branch-checklist.md) | Step-by-step verification checklist for the upstream demonstration branch |
| [`README.md`](README.md) | This guide |

## How it relates to existing AUR packages

| Package | Location | Installs |
| --- | --- | --- |
| `execute` | [`packaging/aur/execute/PKGBUILD`](../aur/execute/PKGBUILD) | Runtime binaries (`/usr/bin/execute`, `execute-model`, `execute-applet`), manifests, completions, man page (source build, `--features full`) |
| `execute-bin` | [`packaging/aur/execute-bin/PKGBUILD`](../aur/execute-bin/PKGBUILD) | Same runtime layout from prebuilt release tarballs (with `.sha256` helper sidecars) |
| `execute-omarchy` | [`packaging/omarchy-opt-in/PKGBUILD`](PKGBUILD) | Opt-in RFC, checklist, and reference Omarchy `.program` files under `/usr/share/execute-omarchy/` |

`execute-omarchy` declares `depends=('execute' 'bash')`, which is satisfied by
either `execute` or `execute-bin` (both set `provides=('execute')`).

## Coexistence guarantees

Installing or removing `execute-omarchy`:

- **Installs only under:**
  - `/usr/share/execute-omarchy/`
  - `/usr/share/licenses/execute-omarchy/LICENSE`
- **Never touches:**
  - `/usr/bin/omarchy*` or any existing Omarchy script
  - `/usr/share/omarchy/`
  - `/etc/` or `/etc/profile.d/`
  - `~/.config/omarchy/` or any other user dotfiles
  - Systemd user or system units
- **Declares empty `conflicts=()` and `replaces=()`** so it never shadows `omarchy`,
  `bash`, `execute`, or `execute-bin`.

## Publishing workflow for `[omarchy]` maintainers

Before adding `execute-omarchy` to `[omarchy]`:

1. Cut and verify a tagged Execute release (do not package untagged `main`).
2. Mirror or build `execute` (or `execute-bin`) in `[omarchy]` using the existing
   PKGBUILDs under `packaging/aur/` and `tools/aur.py`.
3. Update `_tag` and `pkgver` in [`PKGBUILD`](PKGBUILD) (using Arch normalization,
   for example `0.9.0-rc.5` -> `0.9.0rc5`).
4. Replace `sha256sums=('SKIP')` with the SHA-256 digest of the verified release
   tarball (`sha256sum NextGenScriptingLanguage-<tag>.tar.gz`).
5. Generate and review `.SRCINFO`:
   ```sh
   makepkg --printsrcinfo > .SRCINFO
   ```
6. Build and lint in a clean Arch chroot (never relying on host caches):
   ```sh
   extra-x86_64-build
   namcap PKGBUILD execute-omarchy-*.pkg.tar.zst
   ```
7. Confirm no file conflicts against `omarchy`, `bash`, `execute`, and `execute-bin`:
   ```sh
   pacman -Qlp execute-omarchy-*.pkg.tar.zst
   ```
8. Sign the built package and update the `[omarchy]` repository database according to
   Omarchy's repository release policy.

## Trying a port without replacing Bash

After installing `execute-omarchy`:

```sh
execute check /usr/share/execute-omarchy/examples/omarchy-ports/interface-ports/omarchy-notification-dismiss.program
execute explain /usr/share/execute-omarchy/examples/omarchy-ports/interface-ports/omarchy-notification-dismiss.program
execute run /usr/share/execute-omarchy/examples/omarchy-ports/interface-ports/omarchy-notification-dismiss.program --what-if
```

None of those commands modify system state or invoke Omarchy backends. To test an
opt-in hook stub in your own config directory, see
[Omarchy quickstart](../../docs/omarchy-quickstart.md#5-run-a-hook-when-the-theme-changes).

## Uninstall and cleanup

```sh
sudo pacman -R execute-omarchy
```

If you manually created shims with `execute shim`, remove them first with
`execute shim uninstall --out <your-shim-dir>`.

Per-user Execute state is intentionally preserved on package removal. See
[Uninstall and per-user state](../../docs/releases.md#uninstall-and-per-user-state)
for `$XDG_STATE_HOME/execute/` (including `what-if.key`) and checkpoint directory
notes.

## Current limitations

- Not yet published to `[omarchy]` or AUR.
- Live Wayland/Quickshell desktop acceptance is still pending (see
  [`docs/production-readiness.md`](../../docs/production-readiness.md)).
- Only 30 of 444 pinned `v4.0.4` commands have ports in this repository (28 matching
  the pinned inventory, 2 not in `v4.0.4`), and the 150-port gate is not met.
- Does not ship or enable automatic shims; opt-in adoption uses the
  [demonstration branch checklist](demo-branch-checklist.md).
