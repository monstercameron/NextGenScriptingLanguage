# Flatpak packaging (sandboxed playground only)

**Status:** Scoped to **isolated, native-applet-only playground use** and
**deprecated as a primary installation channel** (see
[issue #421](https://github.com/monstercameron/NextGenScriptingLanguage/issues/421)).
Do **not** install the Flatpak bundle for Omarchy, Ubuntu, Fedora, or general
host automation.

## Why Flatpak cannot run Omarchy or Ubuntu scripts

Flatpak executes inside a Freedesktop runtime sandbox rather than the host
OS filesystem and process environment. The bundle built by
[`tools/flatpak.py`](../../tools/flatpak.py) grants only:

- `--command=execute`
- `--share=network`
- `--filesystem=home`

Because host root binaries, system sockets, and desktop session buses are not
mounted into the sandbox:

- Host tools such as `hyprctl`, `systemctl`, `pacman`, `apt`, `apt-get`,
  `dpkg`, `dnf`, and `rpm` are unreachable.
- Host D-Bus services and desktop compositor IPC sockets are not automatically
  accessible.
- There is **no** hidden `flatpak-spawn --host` escape (and no
  `--filesystem=host` or `--talk-name=org.freedesktop.Flatpak` permission).
  Execute's own privilege policy in
  [`src/privilege.rs`](../../src/privilege.rs) classifies `flatpak-spawn`,
  `host-spawn`, `distrobox`, `distrobox-host-exec`, `toolbox`, `dbus-send`,
  `gdbus`, and `busctl` as container-host escape / D-Bus launchers that are
  denied by policy rather than treated as ordinary commands.

## What works inside the Flatpak sandbox

The Flatpak bundle is useful only for self-contained, sandboxed workloads:

- The `execute` CLI itself (`--version`, `check`, `explain`, `--what-if`, and
  `run` for programs that do not depend on host system tools).
- Bundled `execute-applet` helper and in-process/bundled typed applets (for
  example `path.*` such as `path.basename`, `text.*`, `json.*`, and `csv.*`).
- Reading and writing `.program` files and data inside the user's home
  directory (`--filesystem=home`).
- Bundled `execute-model` helper for offline fixture workflows or HTTP/HTTPS
  model calls (`--share=network`).
- Utilities that ship inside the `org.freedesktop.Platform//25.08` runtime
  itself.

Platform applets that shell out to external binaries (such as `gh`, `jq`, or
`ps`) still require those binaries to exist inside the runtime environment
where Execute invokes them.

## Recommended installation channels for host scripting

Use a native, unsandboxed package whenever a workflow needs host commands,
package managers, systemd units, or compositor/desktop integration:

| Environment | Recommended package | Details |
| --- | --- | --- |
| Arch Linux / Omarchy | AUR templates ([`execute-bin`](../aur/execute-bin/PKGBUILD) / [`execute`](../aur/execute/PKGBUILD)) or static tarball | Native host access; `tools/aur.py` renders PKGBUILDs (not automatically submitted to the AUR). |
| Debian / Ubuntu | `execute_VERSION_{amd64,arm64}.deb` ([APT repo tooling](../apt/README.md)) or static tarball | Installs to `/usr/bin` and `/usr/share/execute` with direct host access. |
| Fedora / RHEL family | `execute-VERSION-1.{x86_64,aarch64}.rpm` or static tarball | Same `/usr/bin` and `/usr/share/execute` layout with direct host access. |
| Generic Linux / portable | `execute-VERSION-linux-{x64,arm64}.tar.gz` | Static musl executables with direct host access; extract all three binaries with `manifests/` beside `bin/`. |

See [Releases and installation](../../docs/releases.md) and
[Install channels](../../docs/install-channels.md) for full instructions,
checksum verification, and upgrade/uninstall steps.

## Current packaging and release status

There is currently no Flatpak manifest in `packaging/flatpak/`; bundles are
assembled directly from the prebuilt static Linux musl tarballs by
[`tools/flatpak.py`](../../tools/flatpak.py):

- App ID: `io.github.monstercameron.Execute`
- Runtime / SDK: `org.freedesktop.Platform` / `org.freedesktop.Sdk` branch `25.08`
- OSTree branch: `beta` for prereleases (versions containing `-`), `stable` otherwise
- CI workflow: `.github/workflows/packages.yml` pins both the `x86_64` and
  `aarch64` `25.08` Platform and SDK to immutable OSTree commits and runs the
  Flatpak jobs with `continue-on-error: true` (non-blocking)
- Release asset set: `.github/workflows/release.yml` and
  [`tools/release.py`](../../tools/release.py) still include
  `execute-VERSION-linux-{x64,arm64}.flatpak` in the twelve-package release
  asset set today (removing `.flatpak` from the release workflow is a separate
  workflow change)
- Distribution limits: bundles are **not** published to Flathub, configure no
  update repository, have no Flatpak repository GPG key, and are not covered
  by the x86_64 musl binary reproducibility comparison

## Manual install and uninstall (sandboxed playground)

```sh
flatpak install --user ./execute-VERSION-linux-x64.flatpak
flatpak run io.github.monstercameron.Execute check_weather.program
flatpak uninstall --user io.github.monstercameron.Execute
```

Flatpak stores the application's per-user home data under
`~/.var/app/io.github.monstercameron.Execute`; that directory is managed by
Flatpak, not Execute.
