# RFC: Opt-in Execute adoption plan for Omarchy

| Field | Value |
| --- | --- |
| Status | Draft — ready for upstream discussion (not yet submitted) |
| Target upstream | [`omacom/omarchy`](https://github.com/omacom/omarchy) |
| Pinned upstream baseline | `v4.0.4` (commit `c668141e9c42b13c80c9ca4ea108e11708c5e8a5`) |
| Execute source version | `0.9.0-rc.5` (untagged, unpublished; latest published release is `v0.9.0-rc.4`) |
| Tracking issue | `NextGenScriptingLanguage#433` |
| Proposed delivery | Opt-in `[omarchy]` repository package (`execute-omarchy`) + isolated demonstration branch |
| License | MIT (matches upstream Omarchy `license_sha256: 717ba1949502290f8e47688ae2e323acd06c8ca47aec9f7596b15f678c1af4a2`) |
| Compatibility posture | Strictly additive and opt-in; zero changes required for existing Bash users |

## 1. Summary

This RFC proposes a low-risk, reversible path for Omarchy maintainers and users to
evaluate [Execute](../README.md) (`.program` workflows) alongside Omarchy's existing
Bash scripts:

1. **Phase 1 — Opt-in `[omarchy]` repository package.** Ship an additive Arch package
   ([`packaging/omarchy-opt-in/PKGBUILD`](../packaging/omarchy-opt-in/PKGBUILD))
   with zero conflicts against `omarchy`, `bash`, `execute`, or `execute-bin`, installing
   only opt-in reference assets and documentation without touching `/usr/bin/omarchy*` or
   user dotfiles.
2. **Phase 2 — Isolated demonstration branch.** Maintain a small, reviewable branch
   following the [demonstration branch checklist](../packaging/omarchy-opt-in/demo-branch-checklist.md)
   that converts a narrow slice of non-sourced, non-privileged leaf commands behind
   managed `execute shim` stubs and verifies them against both fake backends and a
   disposable Arch/Omarchy VM.
3. **Phase 3 — Gate-driven expansion (optional).** Only consider broader or default
   adoption if explicit, falsifiable acceptance gates pass—starting with the 150-port
   stratified sample (`sample-150.json`), live Wayland/Quickshell desktop acceptance,
   and 1.0 stability guarantees.

**Honesty baseline:** Execute is **not** ready to replace Bash in Omarchy today.
Thirty of 444 pinned `v4.0.4` `bin/` commands have ports in this repository (28 matching
the pinned inventory and 2 not in `v4.0.4`), the 150-port gate is **not met**
(30 / 150), and live Wayland/Quickshell desktop acceptance is **not yet passing**.
This RFC asks Omarchy for a safe evaluation lane, not a default switch.

## 2. Non-goals

This RFC explicitly does **not** propose:

- Replacing `/bin/bash`, login shells, or user-interactive shells.
- Rewriting or shimming sourced Bash scripts (the 15 `bin/` commands with lexical
  sourcing signals or `install/` leaves sourced by `run_logged`).
- Replacing `omarchy-hook`, `omarchy-migrate`, or the `bin/omarchy` dispatcher in
  Phase 1 or Phase 2.
- Claiming full behavioral equivalence, performance superiority across all workloads,
  or live desktop certification before those gates are measured.
- Enabling Execute by default for existing Omarchy installations or altering
  `~/.config/omarchy/` during package installation.
- Introducing a new trust sandbox by default (without an opt-in capability policy,
  Execute shares Bash's caller-privilege trust model).

## 3. Motivation

The pinned `omacom/omarchy` `v4.0.4` `bin/` directory contains **444 command files**
(439 `#!/bin/bash` and 5 `#!/usr/bin/python3`). Many are concise desktop wrappers,
toggles, and helpers where Bash's implicit word splitting, ad-hoc argument parsing,
and unindexed side effects create recurring maintenance friction:

- **Literal argument boundaries by default.** Declared inputs (`accept summary as text
  from argument 1`) preserve spaces, newlines, globs, and option-looking strings as
  single argv elements without fragile quoting discipline.
- **Inspectable plans before execution.** `execute check`, `execute explain`, and
  `execute run --what-if` print the static plan, executables, and fingerprint without
  touching the desktop, and `--confirm` binds a later run to that reviewed fingerprint.
- **Structured command metadata.** `# omarchy:` comment headers (`summary`,
  `description`, `usage`, `args`, `group`, `category`, `alias`, `flags`, `example`,
  `examples`, `requires`, `hidden`, `requires-sudo`) are parsed, linted, and rendered
  by `execute help --format omarchy-metadata` and verified in
  [`tests/issue_401_omarchy_headers.rs`](../tests/issue_401_omarchy_headers.rs).
- **Zero-bash in-process helpers.** Twelve small Omarchy helper modules under
  [`examples/omarchy-rewrites/helpers/`](../examples/omarchy-rewrites/helpers/README.md)
  run solely on in-process applets with zero shell spawns.
- **Reversible coexistence.** [`execute shim`](../src/cli/shim.rs) emits managed,
  SHA-256-signed Bash stubs (`execute.shim/1`) that can be installed, verified, listed,
  and removed cleanly without modifying callers that invoke `bash FILE`.

## 4. Measured Evidence and Current Status

All figures below come directly from committed repository artifacts. Where a number
is a fixture-only snapshot or a historical CI run, it is labeled as such.

### 4.1 Pinned upstream inventory (`docs/omarchy-inventory.json`)

| Metric | Measured value | Notes |
| --- | --- | --- |
| Upstream repository | `omacom/omarchy` | Release tag `v4.0.4`, commit `c668141e9c42b13c80c9ca4ea108e11708c5e8a5` |
| Scope | Direct files in `bin/` only | Excludes installers, migrations, sourced config, and QML |
| Method | Read-only lexical discovery | Not a Bash parser or behavioral certification; no upstream code executed |
| Total commands | 444 | All entries currently marked `unverified` |
| `#!/bin/bash` commands | 439 | 98.9% of `bin/` |
| `#!/usr/bin/python3` commands | 5 | Out of scope for shell porting |

Lexical signal counts across the 444 commands (hits may include comments or strings
and are planning leads, not port-readiness scores):

| Lexical signal | Commands | Lexical signal | Commands |
| --- | ---: | --- | ---: |
| `conditions` | 344 | `parameter_expansion` | 228 |
| `redirection` | 334 | `loops` | 156 |
| `explicit_exit` | 252 | `functions` | 147 |
| `command_substitution` | 248 | `privileged_or_package_effect` | 99 |
| `environment_or_uppercase_variable` | 247 | `exec` | 59 |
| `positional_arguments` | 234 | `background_or_jobs` | 48 |
| `traps` | 35 | `sourcing` | 15 |

### 4.2 Port coverage (`examples/omarchy-ports/`)

| Measure | Measured value | Gate / context |
| --- | --- | --- |
| Total `.program` ports in `examples/omarchy-ports/` | 30 | 10 top-level interface ports + 20 behaviour-compared subdirectories |
| Ports matching pinned `v4.0.4` inventory names | 28 | 416 inventory commands have no port yet |
| Ports not in pinned `v4.0.4` inventory | 2 | `omarchy-toggle-animations`, `omarchy-toggle-theme-sync` |
| Behaviour-compared case files (`case.json`) | 76 cases across 20 ports | Compared byte-for-byte against `original.sh` via `tools/port_compare.py` on fake `PATH` backends |
| Interface test calls (`tests/omarchy_interfaces.py`) | 30 passing, 10 failing | Checks argv, stdout, stderr, and status against fake backends only |
| Reusable zero-bash helper modules | 12 (52 fixture cases) | 11 inventory helpers ported; 0/6 ranking helpers ported |
| Replacement challenge Gate 5 | **30 / 150 (not met)** | Target: 150 ports from [`sample-150.json`](../examples/omarchy-ports/sample-150.json), >=95% behavioral equivalence, 100% safety assertions |
| Top-level manifests (`manifests/*.json`) | 241 (+ 2 in `manifests/descriptors/`) | All 241 bundled in `src/bundled_manifests/index.rs` (from `docs/replacement-challenge.md` snapshot) |

Fixture-only snapshot from `python3 tools/omarchy_port_report.py --markdown -` over
`tests/fixtures/omarchy-v4.0.4/bin/` (10 of 444 pinned commands; **not** a full
upstream compatibility percentage):

| Metric | Fixture value (10 scripts) |
| --- | --- |
| In-scope shell scripts | 10 (434 without local source) |
| Portable scripts | 6 (60.0%) |
| Partial scripts | 4 (40.0%) |
| Blocked scripts | 0 (0.0%) |
| Portable line ratio | 0.5667 (34 / 60 lines) |
| Non-blocked line ratio | 1.0000 (60 / 60 lines) |
| Native applets recognized for planning | 128 |

A full 444-command report must be regenerated with
`python3 tools/omarchy_port_report.py --checkout <omarchy-v4.0.4-checkout> --markdown <path>`
before quoting upstream-wide portability numbers.

### 4.3 Performance snapshot (including losses)

From the historical Linux x86_64 CI snapshot recorded in
[production-readiness.md](production-readiness.md#performance-against-bash-and-dash)
(Ubuntu 24.04, commit `7320bb6`, default lean build, medians in milliseconds):

| Scenario | bash (ms) | dash (ms) | Execute (ms) | Execute / bash |
| --- | ---: | ---: | ---: | ---: |
| Startup, no work | 1.19 | 0.65 | 1.22 | 1.02x |
| One external command | 1.92 | 1.48 | 2.16 | 1.12x |
| 5-stage pipeline | 2.96 | 2.17 | 3.19 | 1.08x |
| 1000-iteration builtin loop | 4.20 | n/a | 2.25 | 0.54x |
| 100-spawn loop | 65.59 | n/a | 54.86 | 0.84x |
| Uppercase 1 MB (`tr` vs `text.upper`) | 2.72 | 2.18 | 3.26 | 1.20x |
| JSON pointer lookup (~240 KB, `jq` vs `json.get`) | 10.36 | 9.90 | 7.24 | 0.70x |
| 100 MB through a pipe | 25.84 | 25.61 | 26.06 | 1.01x |

- **Startup RSS:** 6.1 MB for Execute (2.8 MB for static `core-musl-min`) vs 3.4 MB for bash.
- **Binary size:** 7.48 MB default x86_64 (3.50 MB `core-musl-min`) vs 1.45 MB for bash and 130 KB for dash.
- **Takeaway:** Execute is ahead on builtin loops, spawn loops, and in-process JSON
  lookup, and slightly behind or tied on startup, single command launches, pipelines,
  binary size, and memory. Performance is **not** claimed as a universal win over Bash.

### 4.4 Desktop and live-session acceptance status

No command port has been certified on a live Omarchy desktop yet. As recorded in
[production-readiness.md](production-readiness.md#ordered-acceptance-gates) and
[replacement-challenge.md](replacement-challenge.md#current-gate-ledger):

- The disposable Arch VM reached an active `seat0/VT1` Wayland session, then
  Quickshell exited `255` before IPC readiness.
- `quickshell_wayland_smoke` remains `PENDING`.
- All 30 ports are validated against fake `PATH` backends only.

## 5. Compatibility Matrix and Hard Boundaries

Detailed entry-point notes live in
[omarchy-quickstart.md](omarchy-quickstart.md#entry-point-compatibility). Summary:

| Surface / behavior | Current Execute status | Upstream implication |
| --- | --- | --- |
| Leaf `bin/omarchy-*` scripts invoked via shebang | Supported via `#!/usr/bin/env -S execute --` (Linux, not yet live-tested on Omarchy) | Works when `execute` is on `PATH` |
| Scripts, hooks (`*.d/`), and migrations invoked via `bash FILE` | Works via managed `execute shim` stub (`exec execute run '<abs>' -- "$@"`) | Caller environment must include `execute` on `PATH`; `-euo pipefail` applies only to the stub shell |
| Scripts that are `source`d (`install/` leaves, 15 `bin/` commands with lexical sourcing signal) | **Cannot work** (child process cannot mutate caller shell state) | Must stay Bash; `execute shim` refuses sourced scripts by default |
| `exec` PID identity | Supervised child by default; `hand over` provides `execve` on Unix | Any command relying on exact PID replacement must use `hand over` and be verified |
| Output streaming & failures | Uncaptured native commands stream stdout and keep streamed output on failure; captured (`as`/`then`) stages discard failed stdout | Behaviour-compared ports follow Bash streaming rules |
| `# omarchy:` command metadata | Parser, validator, and `execute help --format omarchy-metadata` implemented | Existing 30 port files have not yet had `# omarchy:` header lines embedded |
| CLI/applet/exit-code stability | Pre-1.0 (`0.9.0-rc.5`); schemas are versioned, CLI flags/applets/exit codes are documented only | See [stability.md](stability.md); 1.0 promises remain undecided |

## 6. Proposed Adoption Plan

### Phase 1: Opt-in `[omarchy]` repository package

Deliver a zero-impact Arch package ([`packaging/omarchy-opt-in/PKGBUILD`](../packaging/omarchy-opt-in/PKGBUILD))
named `execute-omarchy` that coexists cleanly alongside Bash scripts:

- Depends on `execute` (provided by [`packaging/aur/execute`](../packaging/aur/execute/PKGBUILD)
  or [`packaging/aur/execute-bin`](../packaging/aur/execute-bin/PKGBUILD) mirrored or
  built for `[omarchy]`) and `bash`.
- Declares empty `conflicts=()` and `replaces=()`. Never overwrites `/usr/bin/omarchy*`,
  `/usr/share/omarchy/`, `/etc/`, or user dotfiles under `~/.config/`.
- Installs opt-in documentation, this RFC, the demonstration branch checklist, and
  reference `.program` files under `/usr/share/execute-omarchy/`.
- Uses [`execute-omarchy.install`](../packaging/omarchy-opt-in/execute-omarchy.install)
  to print clear opt-in and uninstall instructions without running side effects.
- **Exit criteria for Phase 1:** `makepkg` clean-chroot build succeeds on `x86_64` and
  `aarch64`, `namcap` reports no critical errors, real SHA-256 digests replace `SKIP`,
  and install/uninstall leaves an existing Omarchy system byte-identical outside
  `/usr/share/execute-omarchy/` and `/usr/share/licenses/execute-omarchy/`.

### Phase 2: Demonstration branch and leaf-command pilot

Create an isolated demonstration branch (for example `feat/execute-opt-in` on a fork
or draft PR) following
[`packaging/omarchy-opt-in/demo-branch-checklist.md`](../packaging/omarchy-opt-in/demo-branch-checklist.md):

- Select a small, low-risk batch (5–10 commands) of non-sourced, non-privileged leaf
  scripts that already have behaviour-compared ports in `examples/omarchy-ports/`
  (such as notification dismissal, bar toggle, or screensaver/suspend toggles).
- Keep the original Bash behavior oracle and upstream tests untouched. Run converted
  commands through managed, SHA-256-verified `execute shim` stubs generated from the
  reviewed `.program` files.
- Verify `# omarchy:` metadata parity via `execute help --format omarchy-metadata`.
- Run `python3 tools/port_compare.py`, `python3 tests/omarchy_interfaces.py`, and
  upstream's non-graphical test suite.
- Run a disposable Arch/Omarchy VM desktop acceptance session verifying real Wayland,
  Hyprland, D-Bus, and Quickshell behavior plus clean rollback.
- **Exit criteria for Phase 2:** All pilot commands pass fake-backend comparison,
  upstream tests, `execute shim verify --json`, and live disposable-VM checks with
  zero regressions and a one-command rollback.

### Phase 3: Gate-driven expansion (future RFC)

Phase 3 is explicitly out of scope for approval today. Expanding beyond an opt-in
pilot requires a follow-up decision after all of the following gates pass:

1. **150-port stratified sample (Gate 5):** Complete `examples/omarchy-ports/sample-150.json`
   with >=95% behavioral equivalence and 100% safety assertions (currently 30 / 150).
2. **Live desktop acceptance:** Resolve the Quickshell Wayland exit-255 issue and pass
   end-to-end desktop acceptance on a disposable Arch/Omarchy VM.
3. **Full upstream port report:** Publish `tools/omarchy_port_report.py --checkout`
   results against the pinned commit covering all 444 `bin/` commands.
4. **Stability policy:** Decide and document 1.0 compatibility guarantees for applet
   names/parameters, CLI flags, and exit codes (currently open in
   [stability.md](stability.md)).
5. **Contributor & maintainer ergonomics:** Confirm Omarchy maintainers are comfortable
   reviewing `.program` diffs, packaging updates, and CI runtime.

## 7. Packaging and Coexistence

Full packaging details, build steps, and rollback instructions live in
[`packaging/omarchy-opt-in/README.md`](../packaging/omarchy-opt-in/README.md).
Key coexistence guarantees:

- `execute-omarchy` installs **only** under `/usr/share/execute-omarchy/` and
  `/usr/share/licenses/execute-omarchy/`.
- Existing `execute` / `execute-bin` PKGBUILDs install `/usr/bin/execute`,
  `/usr/bin/execute-model`, `/usr/bin/execute-applet` (with `.sha256` sidecars on
  release binaries), `/usr/share/execute/manifests`, shell completions, and the man
  page.
- Removing `execute-omarchy` leaves Bash scripts and Omarchy untouched. Per-user
  state under `$XDG_STATE_HOME/execute/` (including `what-if.key`) is documented and
  preserved so existing checkpoints are not silently invalidated.
- Dependency discovery for future `.program` bundles is automated via
  `python3 tools/package.py deps` and `tools/aur.py bundle` (`pacman -F` resolution).

## 8. Security, Trust Model, and Operational Impact

- **Default trust model.** Without an opt-in capability policy, Execute runs with the
  caller's normal privileges—the same trust model as Bash
  ([threat-model.md](threat-model.md#the-default-trust-model-no-policy-means-bashs-trust-model)).
  Opt-in `# execute-policy:` headers, strict capability policies, and Linux
  bubblewrap confinement exist when explicitly requested.
- **Known limits.** Execute documents nineteen audit holes and follow-ups (H1–H20,
  with H11 fixed) in [threat-model.md](threat-model.md#known-holes), including lack of
  ancestor-directory pinning on cache/checkpoint paths (H1), lack of executable inode
  pinning across hash-check and `exec` (H3), and bubblewrap not restricting which
  executables a sandboxed child can invoke (H4). No claim is made that Phase 1
  eliminates those limits.
- **Release integrity.** Future tagged releases ship `SHA256SUMS`,
  `SHA256SUMS.sigstore.json`, a CycloneDX SBOM, and GitHub build provenance
  ([releases.md](releases.md#verifying-a-release)). Note that published `v0.9.0-rc.4`
  predates the Sigstore bundle and SBOM and relies on `SHA256SUMS` plus
  `gh attestation verify`.
- **Shim integrity.** Managed shims produced by `execute shim` record an
  `Execute-Shim-SHA256` digest of the body and refuse to overwrite foreign files,
  symlinks, or tampered shims unless explicitly inspected and resolved.
- **Note on `execute shim` review gates.** Standalone `execute shim` does not pass
  `--confirm` by default. For the Phase 2 pilot, maintainers should review each
  program with `execute explain` and `execute run --what-if` and pass `--confirm`
  where appropriate.

## 9. Risks and Mitigations

| Risk | Severity | Mitigation |
| --- | --- | --- |
| Pre-1.0 churn breaks `.program` ports | High | Pin Execute to an explicit tagged release in `[omarchy]`; do not track `main` |
| Upstream `omacom/omarchy` drifts past `v4.0.4` | Medium | Re-pin inventory SHA-256 and regenerate `omarchy_port_report.py --checkout` before each pilot refresh |
| Binary size / startup RSS overhead (~7.5 MB, ~6.1 MB RSS) | Medium | Keep package opt-in; evaluate `core-musl-min` (3.5 MB, 2.8 MB RSS) for lean installs if full features are unneeded |
| Two-language maintenance burden (Bash + `.program`) | Medium | Limit Phase 2 to a small leaf batch; require clear rollback and upstream maintainer sign-off before expanding |
| Live Wayland / Quickshell acceptance fails | High | Explicitly gated as a blocker for Phase 2 completion and Phase 3 consideration |
| Minimal `PATH` in systemd/hook environments breaks shims | Medium | Test shims under minimal `env -i PATH=/usr/bin:/bin` and document `/usr/bin/execute` availability |
| Untagged `0.9.0-rc.5` source state | Medium | Cut and verify a tagged release before publishing to `[omarchy]`; never ship `sha256sums=('SKIP')` |

## 10. Alternatives Considered

1. **Status quo (Bash + ShellCheck).** Zero migration cost, native startup speed, and
   full sourcing compatibility. Remains the default for Omarchy regardless of this RFC.
   Does not provide literal-argv-by-default declarations, static `explain`/`--what-if`
   plans, or structured `# omarchy:` introspection.
2. **Python rewrite.** Already used for 5 `bin/` scripts (e.g., usage reporters). Better
   structured data handling than Bash, but heavier runtime startup and no declarative
   pipeline/plan/shim contract or single static binary option.
3. **Nushell / Fish.** Ergonomic interactive shells, but still introduce a new runtime
   and do not target minimal Bash-coexisting `exec` shims or `execute explain` /
   checkpoint semantics.
4. **Rewriting all 444 scripts in Rust or Go.** Eliminates runtime overhead, but
   imposes a large compilation/maintenance burden for simple 10–30 line desktop toggles
   and loses readable script inspection on installed systems.
5. **Big-bang Bash replacement.** Rejected: 416 of 444 commands are unported, sourced
   scripts cannot be child processes, and live desktop acceptance is incomplete.

## 11. Open Questions for Omarchy Maintainers

1. **Repository placement:** Would maintainers prefer `execute-omarchy` in `[omarchy]`
   as a standalone opt-in companion package (requiring `execute` from `[omarchy]` or
   AUR), or a single combined package built from the tagged Execute release?
2. **Build profile:** Should the `[omarchy]` build of `execute` ship `--features full`
   (matching `packaging/aur/execute/PKGBUILD`, including TUI, LSP, DAP, live control,
   and Quickshell adapter) or a leaner profile to minimize binary size?
3. **Phase 2 pilot selection:** Which 5–10 non-sourced, non-privileged leaf commands
   from `examples/omarchy-ports/` are lowest risk and highest value for an initial
   demonstration branch?
4. **`# omarchy:` metadata contract:** Do the keys implemented in
   `src/agent/help.rs` (`summary`, `description`, `usage`, `args`, `group`, `category`,
   `alias`, `flags`, `example`, `examples`, `requires`, `hidden`, `requires-sudo`)
   match upstream's current dispatcher expectations?
5. **VM acceptance environment:** Which disposable Arch/Omarchy VM image and test
   command sequence should Phase 2 target to close the Quickshell exit-255 blocker?
6. **Exit criteria:** Are the Phase 3 gates (150-port sample, live desktop acceptance,
   1.0 stability promises) the right bar before considering any non-opt-in adoption?

## 12. Rollback Plan

At every phase, rollback requires no data migration:

- **Phase 1:** `sudo pacman -R execute-omarchy` (and optionally `sudo pacman -R execute`).
  Existing `/usr/bin/omarchy*` scripts, hooks, and `~/.config/omarchy/` remain intact.
- **Phase 2:** Remove managed stubs with `execute shim uninstall --out <dir>` (which
  only removes Execute-owned stubs matching their SHA-256 header) or `git revert` the
  demonstration branch commits.

## 13. References

- [Omarchy quickstart and entry-point compatibility](omarchy-quickstart.md)
- [Omarchy ports and campaign status](../examples/omarchy-ports/README.md)
- [Pinned `v4.0.4` command inventory](omarchy-inventory.json)
- [Stratified 150-command sample](../examples/omarchy-ports/sample-150.json)
- [Reusable zero-bash helper modules](../examples/omarchy-rewrites/helpers/README.md)
- [Production readiness and acceptance gates](production-readiness.md)
- [Replacement challenge gate ledger](replacement-challenge.md)
- [Stability and deprecation policy](stability.md)
- [Threat model](threat-model.md)
- [Releases and verification](releases.md)
- [Opt-in `[omarchy]` packaging directory](../packaging/omarchy-opt-in/README.md)
- [Demonstration branch checklist](../packaging/omarchy-opt-in/demo-branch-checklist.md)
- [Existing AUR source PKGBUILD](../packaging/aur/execute/PKGBUILD)
- [Existing AUR binary PKGBUILD](../packaging/aur/execute-bin/PKGBUILD)
