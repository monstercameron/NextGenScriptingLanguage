# Migration case studies

Three real migrations and proofs from this repository, written with measured line
counts, exact before/after code, the concrete failure modes prevented, and an
honest accounting of effort, tradeoffs, and remaining gaps.

Every ```` ```program ```` code block in this directory is parsed with the real
parser by `tests/issue_439_case_studies.rs`, and every relative link is checked
to resolve inside the repository.

## Summary

| Case study | Kind | Baseline | Execute program | Verification harness | Live desktop status |
| --- | --- | --- | --- | --- | --- |
| [01 · `omarchy-theme-set-vscode`](01-theme-set-vscode.md) | Large Omarchy command port | Pinned Bash script, **153 lines** ([upstream](../../tests/fixtures/omarchy-rewrites/10-theme-set-vscode/upstream/bin/omarchy-theme-set-vscode)) | **382 lines** total / 358 non-comment ([`10-theme-set-vscode.program`](../../examples/omarchy-rewrites/10-theme-set-vscode.program)) | Paired Bash-vs-Execute oracle with fake editors & race injection ([`test_10_vscode_theme.py`](../../tests/omarchy_rewrites/test_10_vscode_theme.py), **448 lines**) | Tested against fakes only; no live VS Code/Cursor session |
| [02 · `omarchy-monitor-profile`](02-monitor-profile.md) | Reactive desktop service proof (greenfield, issue #335) | No pinned upstream Bash script; illustrative baseline pattern documented | **105 lines** ([`monitor-profile.program`](../../examples/omarchy-ports/omarchy-monitor-profile/monitor-profile.program)) + **87-line** [`profiles.json`](../../examples/omarchy-ports/omarchy-monitor-profile/profiles.json) | 12-case fault corpus ([`fault-cases.json`](../../examples/omarchy-ports/omarchy-monitor-profile/fault-cases.json), **296 lines**) + [`tests/issue_335_monitor_profile.rs`](../../tests/issue_335_monitor_profile.rs) (**390 lines**) | Pending physical dock hardware & live Hyprland socket |
| [03 · `theme-refresh` walkthrough](03-theme-refresh-checkpoint-resume.md) | Theme workflow with `--what-if`, checkpoints, repair, and resume | No pinned upstream Bash script; illustrative Bash hook documented | **24 lines** ([`theme-refresh.program`](../../examples/demo/theme-refresh.program)) | End-to-end [`walkthrough.sh`](../../examples/demo/walkthrough.sh) (**217 lines**) + [`tests/demo_walkthrough.rs`](../../tests/demo_walkthrough.rs) (**484 lines**) | Tested against fake `hyprctl` only (Unix CI) |

## What these three studies show

- **Line counts do not always shrink.** The large port (`omarchy-theme-set-vscode`)
  is **2.50x longer** than its Bash original (382 vs 153 total lines) because
  snapshot/compare-and-swap writes, explicit error routing, JSON type checks, and
  symlink policies replace silent `sed -i`, unchecked `mv`, and swallowed stderr.
- **Concrete reliability bugs disappear when effects become explicit.** Registry
  lost-update races, JSONC comment/nested-key corruption, `.obsolete` symlink
  dereferencing, blind retries of uncertain reloads, and silent swallowed install
  errors are all reproduced in repository tests and prevented or surfaced.
- **Several awkward spots remain real.** External `jq` is still used in parts of
  `10-theme-set-vscode.program`, `monitor-profile.program` still has hardcoded
  catalog indices relative to its test oracle, Cargo debug hardlinks require
  staging single-link copies for `--checkpoint`, and no case study is certified
  on a live physical Omarchy desktop yet.

## Related documentation

- [Migrating from Bash](../migrating-from-bash.md) — idiom-by-idiom mapping and smaller walkthroughs
- [Omarchy quickstart](../omarchy-quickstart.md) — building, testing with fake `hyprctl`, and shim compatibility
- [Production gates](../production-readiness.md) — open Bash and Omarchy acceptance requirements
- [Replacement challenge](../replacement-challenge.md) — fifteen proof gates and evidence ledger
