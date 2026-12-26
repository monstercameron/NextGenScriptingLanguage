# Platform support tiers

This page states which platforms Execute supports at which level, what CI runs
on each, which applets and features depend on Linux or a desktop stack, and how
bugs and platform deprecations are handled. It is a policy for contributors and
users. Where the policy and the current workflows differ, the difference is
listed under [CI cadence](#ci-cadence) and [Current state](#current-state)
rather than hidden.

## Tier definitions

**Tier 1: Linux, x86_64 and aarch64.** Primary target distributions are Arch
and Omarchy, plus Ubuntu and Debian, alongside static musl builds
(`x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl`). Every feature is
in scope, including the Linux-only applet families and desktop integrations
below. Tier 1 is the first priority for fixes and for release gating: a Tier 1
failure blocks a release. The target is CI that runs on every push to `main`
and every pull request, with release-blocking status.

**Tier 2: macOS.** Core language and tooling are in scope on Apple Silicon
(`aarch64-apple-darwin`) and Intel (`x86_64-apple-darwin`): parsing, the
runtime, portable built-in applets, the CLI, and platform-specific features
that already exist on macOS such as the `sandbox-exec` (Seatbelt) launch path
and `launchd` plist generation. Linux desktop integration is not in scope. The
target is CI on merge to `main`. A Tier 2 failure should be fixed before the
next release, but does not by itself block a change to Tier 1 code.

**Tier 3: Windows, x64 and ARM64.** Core language and tooling are in scope on
`x86_64-pc-windows-msvc` and `aarch64-pc-windows-msvc`, as described in
[Native Windows](windows.md). Fixes are best effort. The target is a nightly CI
run rather than a per-change gate. Windows contributors are expected to keep
Tier 1 and Tier 2 code compiling and to test their own Windows changes.

Support at a tier means the project runs tests for that tier and handles
defects reported against it according to the priority below. It does not mean
every optional feature or host service integration is available on that
platform.

## Support matrix

| Dimension | Tier 1: Linux | Tier 2: macOS | Tier 3: Windows |
| --- | --- | --- | --- |
| Architectures / targets | `x86_64` and `aarch64` (`glibc` hosts and static `musl`: `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`) | `aarch64-apple-darwin` (Apple Silicon), `x86_64-apple-darwin` (Intel) | `x86_64-pc-windows-msvc` (x64), `aarch64-pc-windows-msvc` (ARM64) |
| Target distributions / baselines | Arch and Omarchy, Ubuntu (`ubuntu-24.04` in CI), Debian, static musl | macOS 15 (`macos-15` and `macos-15-intel` in CI) | Windows Server 2022 (`windows-2022`), Windows 11 ARM (`windows-11-arm`) |
| Feature scope | Full: language, runtime, CLI, daemon, sandboxing (`bubblewrap`), all Linux-only applet families and desktop integrations | Core language, runtime, CLI, warm daemon, `sandbox-exec` (Seatbelt), `launchd` plist generation; no Linux desktop integrations | Core language, runtime, CLI, Job Objects, named-pipe live control; no warm daemon, no OS launch sandbox, no Linux desktop integrations |
| Release artifacts & signing | Static musl `.tar.gz`, `.deb`, `.rpm`, Arch PKGBUILDs (rendered for `x86_64`), Flatpak (`continue-on-error: true`); Sigstore bundle & SBOM in current release workflow; see [releases.md](releases.md) | `.tar.gz` archives; unsigned and not notarized | `.zip` archives with static MSVC CRT (no VC++ redistributable); not Authenticode signed |
| Target CI cadence | Every PR and push to `main` (release-blocking) | On merge to `main` (non-blocking for Tier 1 PRs) | Nightly (best effort, non-blocking) |
| Current CI cadence | Every PR and push to `main` (`x86_64` glibc); weekly (`arm64`, static musl, Arch snapshot) | Every PR and push to `main` (`macos-15`); release/manual (`x86_64-apple-darwin`) | Every PR and push to `main` (`windows-2022`, `windows-11-arm`) |
| Fix priority | Release-blocking; first priority | Fix before next release where practical; non-blocking for Tier 1 work | Best effort |

## CI cadence

The table below compares **current workflow triggers** in `.github/workflows/`
with the **target cadence** for the three tiers. Aligning `ci.yml` and
`platforms.yml` with the target cadence depends on the CI cost work in issue
#441 and is not yet applied.

| Workflow | Jobs / platforms | Current trigger | Target tier cadence |
| --- | --- | --- | --- |
| [`ci.yml`](../.github/workflows/ci.yml) (`workflows`, `linux-budgets`, `unix-clippy`) | `ubuntu-24.04` contract/lint, `check_unsafe.py`, budgets, full-feature Clippy | Every PR and push to `main` (inert docs-only PRs run `workflows` only via the `changes` path filter) | PR-blocking for Tier 1 (keep docs-only fast path) |
| [`ci.yml`](../.github/workflows/ci.yml) (`unix` — `ubuntu-24.04`) | `ubuntu-24.04` (`make check-no-clippy`, `unix-smoke`, `proof-smoke`, VS Code package) | Every PR and push to `main` (code changes) | PR-blocking for Tier 1 |
| [`ci.yml`](../.github/workflows/ci.yml) (`unix` — `macos-15`) | `macos-15` (full `make check`, `unix-smoke`, `proof-smoke`, VS Code package) | Every PR and push to `main` (code changes) | Merge to `main` for Tier 2 (non-blocking on PRs) |
| [`ci.yml`](../.github/workflows/ci.yml) (`windows`) | `windows-2022` (x64) and `windows-11-arm` (ARM64) | Every PR and push to `main` (code changes) | Nightly for Tier 3 |
| [`ci.yml`](../.github/workflows/ci.yml) (`feature-matrix`) | `ubuntu-24.04` and `windows-2022` | Every PR and push to `main` (code changes) | PR-blocking on Tier 1 Linux; nightly on Tier 3 Windows |
| [`platforms.yml`](../.github/workflows/platforms.yml) | `msrv` (Rust 1.89.0), `linux-arm64` (`ubuntu-24.04-arm`), `alpine-static` (static `x86_64-unknown-linux-musl` built on `ubuntu-24.04` with `musl-tools`), `arch-linux` (pinned Arch snapshot `2026-11-01`) | Weekly (`schedule`) + manual dispatch | Nightly or merge to `main` for Tier 1 `arm64`, static musl, and Arch; weekly for MSRV |
| [`flaky.yml`](../.github/workflows/flaky.yml) | 20 runs each on `ubuntu-24.04`, `macos-15`, `windows-2022` | Nightly (`schedule`) + manual dispatch | Nightly across Tiers 1–3 |
| `sanitizers.yml`, `crash-consistency.yml`, `soak.yml` | Linux Miri/ASan/TSan, crash-resume, 1-hour soak | Nightly (`schedule`) + manual dispatch | Nightly (Tier 1 Linux) |
| `fuzz.yml` | Seed/crash replay on PR & push; 11 libFuzzer targets nightly | Push & PR (replay); nightly (fuzzing) | Keep replay on PR/push; nightly fuzzing |
| `security.yml`, `bash-compare.yml`, `sandbox-denial.yml` | Dependency/secret/CodeQL scans, Bash/dash comparison, sandbox-denial checks | Push & PR (plus weekly for `security.yml`) | Tier 1 PR/push (with weekly security scan) |
| [`packages.yml`](../.github/workflows/packages.yml), `release.yml` | Linux musl x64/arm64 (`.tar.gz`, `.deb`, `.rpm`, Arch x86_64, Flatpak non-blocking, reproducible x86_64 musl), macOS x64/arm64, Windows x64/ARM64, CycloneDX SBOM | Manual dispatch, `workflow_call`, and `v*` tags | Release gating for Tier 1; best-effort/pre-release artifacts for Tiers 2 and 3 |
| `pages.yml` | WASM build, playground checks, GitHub Pages deploy | Push & PR touching playground inputs | Independent of native tiers |

No CI job is explicitly marked release-blocking in workflow YAML; branch
protection is configured outside the repository. See
[Contributing](../CONTRIBUTING.md#continuous-integration-and-nightly-checks)
for the contributor workflow summary.

## Applet availability by tier

These feature families depend on Linux services, a Linux package manager, or a
Linux desktop stack. Unless noted as compile-time gated, they compile on every
non-wasm target and either operate on supplied offline fixtures / `dry_run`
inputs or fail at run time when the host service or binary is absent.

| Family / feature | Dependency | Gate (compile-time vs run-time) | Tier 1 (Linux) | Tier 2 (macOS) | Tier 3 (Windows) | Evidence |
| --- | --- | --- | --- | --- | --- | --- |
| Linux launch sandbox | `bubblewrap` | Compile-time (`cfg(target_os = "linux")`) | Supported (requires trusted `bubblewrap`) | Uses `sandbox-exec` (Seatbelt) instead | Unavailable (fails closed before launch) | [src/platform/sandbox.rs](../src/platform/sandbox.rs) |
| `hypr.*` (9 applets) | `hyprctl` and Hyprland IPC sockets (`socket2`) | Run-time (`#[cfg(not(unix))]` returns `HyprIpcError::Unsupported` in `hypr_ipc.rs`) | Supported (real desktop acceptance open) | Unavailable (no Hyprland compositor) | Unavailable (returns unsupported on non-Unix) | [src/applets/hypr.rs](../src/applets/hypr.rs), [src/hypr_ipc.rs](../src/hypr_ipc.rs), [omarchy-quickstart.md](omarchy-quickstart.md) |
| `systemd.*` (14 applets) | 8 in-process applets + 6 `systemd.user.*` wrapping `systemctl` | Run-time (compiles on all targets) | Supported (host `systemctl` required for live calls) | Unavailable (`systemctl` absent; fixtures/dry-run only) | Unavailable (`systemctl` absent; fixtures/dry-run only) | [src/applets/systemd.rs](../src/applets/systemd.rs), [applet-contracts.md](applet-contracts.md) |
| `service generate systemd` / `systemd-timer` | Review-only unit text generation | Run-time text output on any host; installation not implemented | Supported (review-only) | Output works; Linux target only | Output works; Linux target only | [guide.md](guide.md), [audit-resolution.md](audit-resolution.md) (R15) |
| `dbus.*` (4 applets) | `busctl --json=short` (`dbus.call`, `dbus.wait_name`, `dbus.monitor_system`, `dbus.monitor_user`) | Run-time (compiles on all targets) | Supported (host `busctl` required for live calls) | Unavailable (no D-Bus / `busctl`) | Unavailable (no D-Bus / `busctl`) | [src/applets/dbus.rs](../src/applets/dbus.rs), [applet-contracts.md](applet-contracts.md) |
| `gsettings.*` (4), `dconf.*` (2), `gnome.*` (`gnome.extensions`) | `gsettings`, `dconf`, GNOME Shell tools | Run-time (compiles on all targets; `dry_run` and `raw` fixtures work offline) | Supported (GNOME session/tools required for live calls) | Unavailable for live calls (offline fixtures only) | Unavailable for live calls (offline fixtures only) | [src/applets/gsettings.rs](../src/applets/gsettings.rs), [src/gsettings_value.rs](../src/gsettings_value.rs) |
| `inhibit.*` (3 applets) | logind / `systemd-inhibit` lock registry | Mixed: `DryRun` and `Child` compile everywhere; `Fd(OwnedFd)` is `#[cfg(unix)]` | Supported (`systemd-inhibit` required for live locks) | `dry_run` / tests only (no logind) | `dry_run` / tests only (no logind) | [src/applets/inhibit.rs](../src/applets/inhibit.rs), [src/runtime/inhibit.rs](../src/runtime/inhibit.rs) |
| `apt.*` (3) and `dpkg.*` (1) | Debian/Ubuntu `dpkg` status / `dpkg-query` / `apt` lock files | Run-time (compiles on all targets; fixture `root` / raw output work offline) | Supported on Debian/Ubuntu (fixtures elsewhere) | Offline fixtures only | Offline fixtures only | [src/applets/packages.rs](../src/applets/packages.rs) |
| `snap.*` (3 applets) | `snap` / `snap list --color=never` | Run-time (compiles on all targets; raw input works offline) | Supported where `snap` is installed | Offline fixtures only | Offline fixtures only | [src/applets/packages.rs](../src/applets/packages.rs) |
| `pkg.*` (7) and `package.*` (4) | Arch `pacman` local DB / `pacman`, `checkupdates`, `yay` | Run-time (`pkg.*` reads fixtures/stdout in-process; `package.*` invokes host tools) | Supported on Arch/Omarchy (fixtures elsewhere) | Offline fixtures only (`pkg.*`) | Offline fixtures only (`pkg.*`) | [src/applets/packages.rs](../src/applets/packages.rs) |
| `omarchy.*` (6), `osd.*` (3), `menu.*` (5) | `omarchy-shell` Unix socket IPC, `/usr/bin/env` wrappers, `swayosd-client`, `fuzzel`, `walker`, `gum` | Mixed: `omarchy.shell.*` default runtime dir is `#[cfg(unix)]`; wrappers are run-time | Supported on Omarchy/Wayland (`gum` portable where installed) | Unavailable except standalone `gum` if installed | Unavailable except standalone `gum` if installed | [src/applets/omarchy_shell.rs](../src/applets/omarchy_shell.rs), [omarchy-quickstart.md](omarchy-quickstart.md) |
| `desktop.quickshell` | `qs` (Quickshell / QML on Wayland); `build_feature = "desktop"` | Build feature + run-time (native QML execution untested) | Supported in `full` build (acceptance open) | Unavailable (Wayland/Omarchy target) | Unavailable (Wayland/Omarchy target) | [audit-resolution.md](audit-resolution.md) (O01–O06) |
| `desktop.*` entry applets (7) | XDG `.desktop` / `mimeapps.list` files | Mixed: mode bits use `#[cfg(unix)]` | Supported | Pure/file ops work; XDG-specific | Pure/file ops work without Unix mode bits | [src/applets/desktop_entry.rs](../src/applets/desktop_entry.rs) |
| `system.install_dropin`, `system.restart_required` | Linux drop-ins, reload tools, `/proc`, marker files | Mixed: owner/group/mode/dir-sync are `#[cfg(unix)]`; `default_state_dir` has `#[cfg(windows)]` | Supported | Partial (no Linux `/proc` or systemd drop-ins) | Fixtures only for restart check; owner/group unsupported | [src/applets/dropin.rs](../src/applets/dropin.rs), [src/applets/system_restart.rs](../src/applets/system_restart.rs) |
| `unix.request` | Unix-domain socket request/reply | Run-time stub on non-Unix (`#[cfg(not(unix))]` returns unsupported) | Supported | Supported | Unavailable (no Unix-domain sockets) | [src/applets/unix_socket.rs](../src/applets/unix_socket.rs), [src/socket_request.rs](../src/socket_request.rs) |
| Warm daemon (`execute daemon`, `--daemon`) | Unix-domain socket server | Unix-only | Supported (forwarding opt-in) | Supported (forwarding opt-in) | Unavailable (runs locally) | [windows.md](windows.md) |

Two items commonly grouped with Linux are not Linux-only in this repository:
- **Launch sandboxing** has a macOS backend (`sandbox-exec` / Seatbelt) in
  addition to Linux `bubblewrap` (`src/platform/sandbox.rs`).
- **Service generation** includes `launchd` plist generation for macOS
  alongside `systemd` / `systemd-timer` generation for Linux.

Generated service units are review-only. The repository does not test their
installation on a live service manager, so no tier currently claims a service
manager is certified.

## Bug-triage and deprecation expectations

### Bug triage by tier

- **Tier 1 (Linux):** Triaged first. Regressions in core execution, security,
  packaging, or Tier 1 applet families block releases until fixed or explicitly
  deferred with a documented workaround. When reporting a bug, include the
  distribution, architecture, kernel/Wayland/compositor versions (for desktop
  issues), and `execute --version`.
- **Tier 2 (macOS):** Triaged after Tier 1. Core language, runtime, CLI, and
  `sandbox-exec` regressions are targeted for the next release, but do not
  block unrelated Tier 1 fixes or PRs. Missing Linux-only applet backends are
  closed as out of scope (or documented as Linux-only) rather than tracked as
  macOS defects.
- **Tier 3 (Windows):** Best effort. Reports are welcome with OS version,
  architecture (x64 or ARM64), filesystem type (local NTFS is required for
  checkpoints), and reproduction steps. Fixes rely on maintainer capacity or
  Windows contributor PRs. Windows-only regressions do not block Tier 1 or
  Tier 2 changes, though Tier 3 PRs must keep Tier 1 and Tier 2 compiling.
- **Security vulnerabilities:** Security boundaries and disclosure apply across
  all three tiers regardless of fix-priority label. See
  [SECURITY.md](../SECURITY.md).

### Deprecation and tier changes

Execute is pre-1.0 (`0.9.0-rc.5`) and does not yet have a formal deprecation
notice window; see [stability and deprecation](stability.md) for which surfaces
are versioned, stated stable, or unversioned.

- **Demoting or removing a platform target or tier** is a policy change: it
  must update this document, the support and CI tables above, and
  [CHANGELOG.md](../CHANGELOG.md), and explain the reason (for example,
  runner deprecation or unmaintained toolchain support).
- **Platform-specific applet changes:** Applet names and parameters are
  currently unversioned ([stability.md](stability.md)). When a Linux-only
  applet or backend is replaced or removed, record the change in the changelog
  and keep an alias where practical.

## What a contributor must test

- A change to a Linux-only family is tested on Tier 1 Linux (and with offline
  fixtures where supported). A macOS or Windows contributor should still confirm
  the crate compiles on their platform when editing shared modules.
- A change to shared language, runtime, or portable applet code is tested on
  Tier 1, and on at least one of Tier 2 or Tier 3 when it touches
  platform-specific code (process spawning, paths, pipes, ACLs, sandboxing,
  terminal I/O).
- A change that only edits documentation needs no platform test beyond the
  documentation checks in [Contributing](../CONTRIBUTING.md).

## Current state

- The triggers in `.github/workflows/ci.yml` are not yet aligned with the tier
  targets: macOS (`macos-15`) and Windows (`windows-2022`, `windows-11-arm`)
  still run on every code PR and push to `main`, at the same per-change cost as
  Tier 1 Ubuntu. Aligning them depends on the CI cost work in issue #441.
- `.github/workflows/platforms.yml` runs weekly rather than nightly/merge, and
  its `alpine-static` job currently builds static `x86_64-unknown-linux-musl`
  on `ubuntu-24.04` with `musl-tools` rather than inside an Alpine container.
- No CI job is marked release-blocking in workflow metadata.
- Real-hardware acceptance evidence for the Linux desktop is not yet available.
  The Omarchy desktop, Hyprland, and Quickshell sessions have not been run on a
  native target session; see [audit resolution](audit-resolution.md) items A11,
  O04, and O05.
