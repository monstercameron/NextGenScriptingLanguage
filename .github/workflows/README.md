# GitHub Actions Workflows

Catalog of all 23 workflows in `.github/workflows/`, organized by execution tier, trigger policy, and runner-cost guidance (tracking issue #441).

Every remote action across all workflows is strictly pinned to a 40-character commit SHA (enforced by `tests/releases.py::WorkflowPins`).

---

## Tiering Overview

| Tier | Purpose | When It Runs | Cost Profile |
| --- | --- | --- | --- |
| **Tier 1: Fast PR Gate & Path-Filtered Checks** | Fast feedback on every PR (docs-only PRs skip heavy Rust builds via job-level `changes` output, never `paths-ignore` on required checks) | `pull_request` (superseded pushes cancelled) | Low for docs PRs (~1 min); full native signal for code PRs |
| **Tier 2: Main Merge, Release & Full Matrix** | Full multi-OS validation, binary/latency budgets, packaging, Pages deployment, and SemVer releases | `push` to `main` (never cancelled), `push` tag `v*`, `workflow_call` | High (~1–2 runner-hours per `main` push) |
| **Tier 3: Nightly / Weekly Reliability & Security** | Heavy soak, fuzzing, sanitizers, flaky-test detection, crash consistency, platform/MSRV matrix, and security scans | `schedule` (cron) + `workflow_dispatch` | Very high (isolated off PRs) |
| **Tier 4: Manual / Historical Evidence Workflows** | On-demand diagnostics, experiments, and hosted replications of past benchmark/probe claims | `workflow_dispatch` (and `workflow_call` where noted) | Paid only when invoked manually |

---

## Tier 1: Fast PR Gate & Path-Filtered Checks

These workflows or jobs provide fast, reliable signal on pull requests without blocking docs-only changes or dropping native test coverage on code changes.

| Workflow | Name | Triggers | Concurrency | Runner / Timeout Summary |
| --- | --- | --- | --- | --- |
| [ci.yml](ci.yml) (`changes`, `workflows`) | Native checks (fast lane) | `push` (`main`), `pull_request`, `workflow_dispatch`, `workflow_call` | PRs cancel superseded runs; `main` / tags / dispatches run to completion per SHA | `changes`: `ubuntu-24.04` (5m) pure `git diff` filter; `workflows`: `ubuntu-24.04` (10m) release contracts, `SAFETY` audit, `actionlint` (always runs, even on docs-only PRs) |
| [pages.yml](pages.yml) | WASM playground and Pages | `push` (`main`), `pull_request` (path-filtered to `src/**`, `browser/**`, `web/**`, `manifests/**`, `Cargo.*`, `docs/**`, `tools/build_playground.py`, workflow), `workflow_dispatch` | Yes | `build`: `ubuntu-24.04` (20m); `deploy`: `ubuntu-24.04` (`main` non-PR only) |
| [fuzz.yml](fuzz.yml) (`replay` job) | Fuzz (corpus replay) | `push` (`main`), `pull_request`, `schedule`, `workflow_dispatch` | Yes | `replay`: `ubuntu-24.04` (30m) replays committed fuzz corpora on PRs; full `fuzz` matrix runs only on schedule/dispatch |
| [security.yml](security.yml) (`dependency-review`, `dependencies`, `secrets`, `codeql`) | Security | `push` (`main`), `pull_request`, `schedule` (`17 6 * * 1`), `workflow_dispatch` | Yes | `dependency-review`: `ubuntu-24.04` (10m, PR only); `secrets`: `ubuntu-24.04` (15m); `dependencies`: `ubuntu-24.04` (30m); `codeql`: `ubuntu-24.04` (60m) |

### How Docs-Only Skipping Works in `ci.yml`

Instead of `paths-ignore` (which can leave required status checks stuck waiting forever), `ci.yml` uses a job-level `changes` classifier:

- On `push`, `workflow_dispatch`, and `workflow_call`, `code=true` always runs every job.
- On `pull_request`, `changes` inspects `git diff --name-only --no-renames "$PR_BASE_SHA" HEAD` and fails closed to `code=true` on any error or empty diff.
- A PR is treated as `docs_only=true` (`code=false`) **only** when every changed file is an inert doc (`README.md`, `CONTRIBUTING.md`, `CHANGELOG.md`, `DESIGN.md`, `SECURITY.md`, `LICENSE`, `llms.txt`, `.github/*.md`, `.github/*/*.md`, `docs/*.md`, `docs/internals/*.md`, `docs/agents/*.md`), explicitly excluding test-checked or packaged paths (`docs/migrating-from-bash.md`, `docs/applet-contracts.md`, `docs/applets/*`, `docs/schemas/*`, `docs/man/*`).
- When `code=false`, `feature-matrix`, `linux-budgets`, `unix`, `unix-clippy`, and `windows` are skipped cleanly while `workflows` still runs.
- When `code=true` (any code/manifest/tool/test/workflow change), **all** native jobs still run on PRs so native Unix and Windows failures are caught before merge (per #441 review).

---

## Tier 2: Main Merge, Release & Full Matrix

Full cross-platform verification, release builds, and benchmark comparisons.

| Workflow | Name | Triggers | Concurrency | Jobs / Runners / Timeouts |
| --- | --- | --- | --- | --- |
| [ci.yml](ci.yml) (`feature-matrix`, `linux-budgets`, `unix`, `unix-clippy`, `windows`) | Native checks (full native matrix) | `push` (`main`), `pull_request` (when `code=true`), `workflow_dispatch`, `workflow_call` | PRs cancel superseded; `main` / tags / dispatches run per SHA | `feature-matrix`: `ubuntu-24.04`, `windows-2022` (120m each); `linux-budgets`: `ubuntu-24.04` (30m); `unix`: `ubuntu-24.04`, `macos-15` (120m each); `unix-clippy`: `ubuntu-24.04` (60m); `windows`: `windows-2022` (`x86_64`), `windows-11-arm` (`aarch64`) (120m each) |
| [sandbox-denial.yml](sandbox-denial.yml) | Sandbox denial | `push` (`main`), `pull_request`, `workflow_dispatch` | Yes | `linux-denial`: `ubuntu-24.04` (60m); `macos-denial`: `macos-15` (60m); `windows-refusal`: `windows-2022` (45m) |
| [bash-compare.yml](bash-compare.yml) | Execute vs bash | `push` (`main`), `pull_request`, `workflow_dispatch` | Yes | `compare`: 2 OS (`ubuntu-24.04`, `ubuntu-24.04-arm`) × 6 variants (`release`, `opt-s`, `musl`, `musl-min`, `core`, `core-musl-min`) |
| [packages.yml](packages.yml) | Package validation | `workflow_dispatch`, `workflow_call` | No | `packages`: 6 targets (40m each); `flatpak`: 2 targets (30m each); `arch`: `ubuntu-24.04` (150m); `sbom`: `ubuntu-24.04` (15m); `reproducible`: `ubuntu-24.04` (90m) |
| [release.yml](release.yml) | SemVer release | `push` (tags `v*`), `workflow_dispatch` | Yes (no cancel) | `version` (`ubuntu-24.04`) → `checks` (`ci.yml`) → `build` (`packages.yml`) → `publish` (`ubuntu-24.04`, 15m) |

---

## Tier 3: Nightly / Weekly Reliability & Security

Long-running reliability, memory-safety, portability, and security workflows kept off the PR critical path.

| Workflow | Name | Schedule (UTC) | Other Triggers | Jobs / Runners / Timeouts | Failure Reporting |
| --- | --- | --- | --- | --- | --- |
| [soak.yml](soak.yml) | Soak (nightly) | `41 1 * * *` (daily) | `workflow_dispatch` | `soak`: 3 scenarios (`service`, `live`, `graph`) on `ubuntu-24.04` (110m each) | `report-failure` job on scheduled failure |
| [fuzz.yml](fuzz.yml) (`fuzz` job) | Fuzz (full campaign) | `23 2 * * *` (daily) | `workflow_dispatch` | `fuzz`: 16 libFuzzer targets on `ubuntu-24.04` (45m each; default 1200s per target) | Workflow status |
| [crash-consistency.yml](crash-consistency.yml) | Crash consistency (nightly) | `17 3 * * *` (daily) | `workflow_dispatch` | `crash`: `ubuntu-24.04`, `windows-2022` (120m each) | Workflow status |
| [sanitizers.yml](sanitizers.yml) | Sanitizers | `41 4 * * *` (daily) | `workflow_dispatch` | `miri`, `asan`, `tsan`: `ubuntu-24.04` (90m each) | `report-failure` job on scheduled failure |
| [flaky.yml](flaky.yml) | Flaky test detection | `53 5 * * *` (daily) | `workflow_dispatch` | `build`: 3 OS (90m); `run`: 3 OS × 20 runs = 60 legs (120m each); `collect`: `ubuntu-24.04` (15m) | `collect` summary (`always()`) |
| [platforms.yml](platforms.yml) | Platform matrix | `29 4 * * 1` (weekly Mon) | `workflow_dispatch` | `msrv`, `alpine-static`: `ubuntu-24.04` (60m); `linux-arm64`: `ubuntu-24.04-arm` (60m) | Workflow status |
| [security.yml](security.yml) (scheduled) | Security | `17 6 * * 1` (weekly Mon) | `push`, `pull_request`, `workflow_dispatch` | `dependencies` (30m), `secrets` (15m), `codeql` (60m) on `ubuntu-24.04` | Workflow status / Security tab |

---

## Tier 4: Manual / Historical Evidence Workflows

On-demand workflows that incur zero runner cost unless explicitly dispatched (or called). Several are one-off historical evidence/replication workflows referenced by checked-in tests and benchmark suites — candidate follow-up in #441 is archiving the eight one-off experiment/replication workflows once their references are updated.

| Workflow | Name | Triggers | Jobs / Runners / Timeouts | Notes |
| --- | --- | --- | --- | --- |
| [codegen-experiments.yml](codegen-experiments.yml) | Linux codegen experiments | `workflow_dispatch`, `workflow_call` | `static-pie` (45m), `cpu-tiers` (35m), `pgo` (60m), `bolt` (60m) | One-off experiment workflow listed in #441 |
| [desktop-live-acceptance.yml](desktop-live-acceptance.yml) | Disposable Arch desktop acceptance | `workflow_dispatch` | `arch-hyprland-quickshell`: `ubuntu-24.04` (35m) | Requires pinned `arch_image_sha256` input (checked by `tools/test_ci_feature_matrix.py`) |
| [emit-perf-hosted-replication.yml](emit-perf-hosted-replication.yml) | Emit hosted Linux paired replication | `workflow_dispatch` | `emit-hosted-replication`: `ubuntu-24.04` (150m) | One-off replication workflow referenced by `benchmarks/emit_perf/test_hosted_emit_support.py` |
| [graph-collector-e2e-hosted-replication.yml](graph-collector-e2e-hosted-replication.yml) | Graph collector E2E hosted Linux replication | `workflow_dispatch` | `graph-collector-paired-e2e`: `ubuntu-24.04` (180m) | One-off replication workflow referenced by `benchmarks/graph-collector-hosted-linux-proof-20261016/` |
| [graph-recv-any-hosted-paired.yml](graph-recv-any-hosted-paired.yml) | Graph recv_any hosted paired benchmark | `workflow_dispatch` | `graph-recv-any-paired`: `ubuntu-24.04` (35m) | One-off paired benchmark workflow listed in #441 |
| [latency-anchor-diagnostic.yml](latency-anchor-diagnostic.yml) | Historical latency anchor (diagnostic) | `workflow_dispatch` | `compare`: `ubuntu-24.04` (60m) | Diagnostic only (`main` ref guard); verified by `tools/test_paired_latency.py` |
| [literal-json-arguments-hosted-replication.yml](literal-json-arguments-hosted-replication.yml) | Literal JSON arguments hosted Linux replication | `workflow_dispatch` | `fixed-runtime-replication`: `ubuntu-24.04` (300m) | One-off replication workflow referenced by `benchmarks/runtime_json_arguments/test_hosted_support.py` |
| [mixed-runtime-probe.yml](mixed-runtime-probe.yml) | Mixed runtime lifecycle probe | `workflow_dispatch` | `mixed-runtime`: `ubuntu-24.04` (50m) | One-off probe workflow referenced by `tests/mixed_stress_evidence.py` |
| [profile.yml](profile.yml) | Profile hot paths | `workflow_dispatch` | `profile`: `ubuntu-24.04` (default timeout) | On-demand profiling workflow listed in #441 |
| [real-bash-100-runner-contract.yml](real-bash-100-runner-contract.yml) | Real Bash 100 runner contract (fixtures only) | `workflow_dispatch` | `runner-contract`: `ubuntu-24.04` (5m) | One-off fixture-only contract probe listed in #441 |

---

## Runner-Cost & Caching Guidance

1. **Concurrency cancellation**: Keep `cancel-in-progress: ${{ github.event_name == 'pull_request' }}` on PR-triggered workflows so rapid pushes stop spending minutes on superseded commits, while `main` pushes and release tags keep unique per-SHA/tag groups and run to completion.
2. **Cargo caching**: All five Rust jobs in `ci.yml` use SHA-pinned `Swatinem/rust-cache` (`v2.9.3`). Windows jobs set `cache-targets: false` because the trusted NTFS VHD target directory is detached before post-job cache saving, preserving the Cargo registry cache only.
3. **Node caching**: The `unix` job enables `cache: 'npm'` on SHA-pinned `actions/setup-node` keyed by `editors/vscode/package-lock.json`.
4. **Biggest ongoing runner-cost drivers**:
   - `flaky.yml`: 60 nightly `run` legs (Linux, macOS, Windows × 20) — macOS and Windows multipliers dominate wall/billing cost.
   - `ci.yml`: `unix` (`macos-15` multiplier) and `windows` (`windows-2022` + `windows-11-arm`) plus `feature-matrix` (14+ standalone feature builds per platform).
   - `bash-compare.yml`: 2 OS × 6 variants (12 jobs) running on every PR and `main` push.
   - Manual `literal-json-arguments-hosted-replication.yml` (300m timeout) and `graph-collector-e2e-hosted-replication.yml` (180m timeout) — dispatch intentionally.
5. **Action pinning**: Never introduce a mutable tag (`@v4`, `@main`, etc.). Reuse existing 40-char commit SHAs and run `python3 tests/releases.py` (or the `WorkflowPins` check) after editing any workflow.
