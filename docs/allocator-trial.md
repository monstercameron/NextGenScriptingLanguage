# Global allocator trial protocol (issue #302)

This document defines the reproducible trial harness and acceptance policy for
comparing the default `system` allocator against candidate global allocators
(`mimalloc`, `snmalloc`, `rpmalloc`, `jemalloc`) across `glibc` and `musl`
builds on Linux `x86_64` and `aarch64`.

The harness lives in [`tools/allocator_trial.py`](../tools/allocator_trial.py),
with unit tests in [`tools/test_allocator_trial.py`](../tools/test_allocator_trial.py),
and delegates workload execution and measurement to
[`tools/bash_compare.py`](../tools/bash_compare.py).

## Current offline `--locked` status

No candidate global allocator has been added, locked, built, or benchmarked in
this repository yet.

- [`Cargo.toml`](../Cargo.toml) (`[profile.min]`, referencing issue #241)
  documents that static `musl` builds currently use `musl`'s default allocator.
- [`Cargo.lock`](../Cargo.lock) contains **no** external global allocator crate
  (`mimalloc`, `libmimalloc-sys`, `snmalloc-rs`, `snmalloc-sys`, `rpmalloc`,
  `rpmalloc-sys`, `tikv-jemallocator`, `tikv-jemalloc-sys`, `jemallocator`,
  `jemalloc-sys`, or `talc`).
- Only `bumpalo` (`3.20.3`) appears in `Cargo.lock`, as a transitive arena
  crate. It is **not** a drop-in `#[global_allocator]` replacement.
- Consequently, offline `--locked` builds can only build the `system` baseline.
  No `Cargo.toml` features or `.github/workflows/codegen-experiments.yml` jobs
  were modified for this harness.

`tools/allocator_trial.py` checks `Cargo.lock` directly (read-only, offline) and
records that status in every JSON and Markdown report.

## Candidate matrix and static `musl` implications

| Allocator | Crate (`*-sys`) | Language / build tools | Static `musl` and cross-compile implications | License |
| --- | --- | --- | --- | --- |
| `system` | none (std default) | platform libc | Current baseline. No extra C/C++ toolchain, SBOM entries, or build-path sensitivity. | platform libc (`glibc` / `musl`) |
| `mimalloc` | `mimalloc` (`libmimalloc-sys`) | C via `cc` | Requires `musl-gcc` or a target-prefixed `CC_<target>` cross-compiler. Verify static linkage, TLS initialization, and `pthread` usage on both `x86_64` and `aarch64`. | MIT |
| `snmalloc` | `snmalloc-rs` (`snmalloc-sys`) | C++17 + CMake | Hardest candidate for static `musl`: CMake cross-toolchain configuration plus C++ runtime (`libstdc++` / `libc++`) linkage risk larger static binaries and brittle release builds. Evaluate on `glibc` first or drop if static C++ linkage is impractical. | MIT |
| `rpmalloc` | `rpmalloc` (`rpmalloc-sys`) | C via `cc` | Compact C codebase with lower typical size overhead than `jemalloc` or `snmalloc`. Still needs `musl-gcc` / `CC_<target>` and explicit verification of thread teardown and ABI behavior on `musl` (`x86_64` and `aarch64`). | Public Domain / MIT |
| `jemalloc` | `tikv-jemallocator` (`tikv-jemalloc-sys`) | C via autotools / `make` | Sensitive to cross-compilation compiler flags and static `musl` quirks. Disable unprefixed malloc overrides when isolating as Rust's `#[global_allocator]`, and watch startup/peak RSS (arena metadata) and binary size carefully. | MIT/Apache-2.0 (wrapper) + BSD-2-Clause (`jemalloc`) |

### Vendoring, reproducibility, and safety notes

- **Online lock update vs vendoring:** Adding any external allocator requires
  an online `Cargo.lock` update (or intentionally vendoring reviewed upstream
  sources alongside [`vendor/README.md`](../vendor/README.md)).
- **Reproducible builds:** Execute targets reproducible `x86_64-unknown-linux-musl`
  release artifacts (see [Platform support tiers](platforms.md) and
  [Release policy](releases.md)). Compiling C or C++ allocator code makes
  artifact hashes sensitive to host compiler/CMake/make versions, flags, and
  embedded paths unless those tools are tightly pinned.
- **License & SBOM surface:** Any C/C++ allocator expands the dependency tree,
  third-party license notices, and security patch surface.
- **Unsafe lint policy:** [`Cargo.toml`](../Cargo.toml) enforces
  `unsafe_op_in_unsafe_fn = "deny"` and
  `clippy::undocumented_unsafe_blocks = "deny"`. External crates place the
  unsafe allocator implementation outside those Rust lint checks; a future
  in-crate pure-Rust `GlobalAlloc` (or pure-Rust crate such as `talc`) would
  avoid C/C++ cross-toolchains for static `musl` at the cost of verifying
  performance and safety invariants in Rust.

## Trial protocol

Every cell pairs a `(libc, arch)` target with an allocator:

- Targets:
  - `x86_64-unknown-linux-gnu` (`glibc`, `x86_64`)
  - `aarch64-unknown-linux-gnu` (`glibc`, `aarch64`)
  - `x86_64-unknown-linux-musl` (`musl`, `x86_64`)
  - `aarch64-unknown-linux-musl` (`musl`, `aarch64`)
- Same build profile (`release` or `min`), same `RUSTFLAGS`, same
  `--manifest-dir`, and same runner hardware must be used for `system` and every
  candidate within a target cell. Only the global allocator differs.
- Default 10-scenario suite from [`tools/bash_compare.py`](../tools/bash_compare.py):
  `startup`, `builtin_loop`, `spawn_loop`, `text_upper`, `text_replace`,
  `read_10k_lines`, `json_get`, `json_filter_map`, `jsonl_parse`, `csv_parse`.
- Metrics collected per binary:
  - **Wall-clock time:** median ms per scenario, geometric-mean
    `candidate / system` ratio, and speedup `%` (`(1 - ratio) * 100`).
  - **Startup RSS:** `max_rss_kb` of the `startup` scenario (via GNU
    `time -f %M` on Linux).
  - **Peak RSS:** maximum `max_rss_kb` across all measured scenarios.
  - **Binary size:** `sizes.execute` from `bash_compare.py` (falling back to
    the binary file size on disk).
  - **Instruction counts:** preserved as diagnostics when `perf` or cachegrind
    is available.

## Acceptance gate rules

Default policy: **keep the `system` allocator unless a candidate wins on time
without growing startup RSS, peak RSS, binary size, or worst-case scenario
latency past budget.**

| Gate | Default threshold | Flag |
| --- | --- | --- |
| Geometric-mean wall-time speedup | `>= +5.0%` | `--min-speedup-pct` |
| Startup RSS growth | `<= +5.0%` | `--max-startup-rss-growth-pct` |
| Peak RSS growth | `<= +10.0%` | `--max-peak-rss-growth-pct` |
| Binary size growth | `<= +10.0%` | `--max-size-growth-pct` |
| Worst single-scenario wall-time regression | `<= +5.0%` | `--max-scenario-regression-pct` (or `--no-scenario-regression-gate`) |

If GNU `time` is unavailable, RSS gates are reported as `unavailable` and are
not silently treated as `0%`. Pass `--require-rss` on Linux CI runners to fail
closed when RSS measurements are missing.

When multiple candidates pass every gate on a target, `tools/allocator_trial.py`
picks the fastest candidate (lowest `geomean_time_ratio`), breaking ties by
smaller binary size delta, smaller startup RSS delta, then allocator name. If
no candidate passes every gate, the target decision is `keep-system`.

## Usage

### Inspect matrix, `Cargo.lock` status, and planned commands (no execution)

```sh
python3 tools/allocator_trial.py --dry-run --check \
  --json-out target/allocator-trial/plan.json \
  --markdown-out target/allocator-trial/plan.md
```

### Measure built binaries via `tools/bash_compare.py`

```sh
python3 tools/allocator_trial.py \
  --binary musl/x86_64:system=target/execute-musl-system \
  --binary musl/x86_64:mimalloc=target/execute-musl-mimalloc \
  --binary musl/x86_64:rpmalloc=target/execute-musl-rpmalloc \
  --manifest-dir manifests \
  --runs 7 --warmup 1 \
  --require-rss --check \
  --json-out target/allocator-trial/report.json \
  --markdown-out target/allocator-trial/report.md
```

### Evaluate saved `bash_compare.py` JSON reports offline

```sh
python3 tools/allocator_trial.py \
  --report-json glibc/x86_64:system=target/sys.json \
  --report-json glibc/x86_64:mimalloc=target/mimalloc.json \
  --report-json glibc/x86_64:snmalloc=target/snmalloc.json \
  --report-json glibc/x86_64:rpmalloc=target/rpmalloc.json \
  --report-json glibc/x86_64:jemalloc=target/jemalloc.json \
  --check \
  --json-out target/allocator-trial/eval.json \
  --markdown-out target/allocator-trial/eval.md
```

Exit codes: `0` when the run completes cleanly (including an honest
`keep-system` outcome or `--dry-run`), `1` on missing baselines/files, failed
measurements, missing required RSS, or `--require-adopt` with no passing
candidate, and `2` on invalid CLI arguments.

## Follow-up before adopting any candidate

1. Add opt-in feature-gated allocator dependencies in an online `Cargo.lock`
   update (or reviewed vendored source), keeping `system` as the default.
2. Verify clean `glibc` and static `musl` builds on both `x86_64` and `aarch64`
   in [`.github/workflows/codegen-experiments.yml`](../.github/workflows/codegen-experiments.yml)
   with explicit toolchain pinning for any C/C++ candidate.
3. Run `tools/allocator_trial.py` with `--require-rss --check` on real Linux
   `x86_64` and `aarch64` hosts and archive the JSON/Markdown artifacts.
4. Keep `system` on any target where no candidate clears every gate, and record
   accepted decisions alongside [Production gates](production-readiness.md).

## Related tools

- [`tools/allocator_trial.py`](../tools/allocator_trial.py) — allocator trial harness and gate evaluator
- [`tools/test_allocator_trial.py`](../tools/test_allocator_trial.py) — unit tests for the harness
- [`tools/bash_compare.py`](../tools/bash_compare.py) — underlying wall-time, RSS, instruction, and binary-size runner
- [`tools/static_pie_bench.py`](../tools/static_pie_bench.py) — companion cold-start/ELF benchmark tool
- [`tools/README.md`](../tools/README.md) — maintainer tooling overview
