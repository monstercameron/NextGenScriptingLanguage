# Measurement of the agent onboarding pack (issue #432)

This page defines the reproducible evaluation protocol for issue #432 and
records the model-free static check that is currently committed in the
repository.

> **Status:** The model-free static table below is checked in CI by
> `tests/issue_432_measurement.rs` against an empty registry
> (`Registry::default()`). **No external LLM with-vs-without-pack evaluation
> runs have been executed yet**, and no model transcripts are committed. All
> external LLM cells below are honestly marked `pending`.

## Model-free static baseline

The ten `.program` files under `examples/omarchy-ports/` are checked by
`tests/issue_432_measurement.rs` using `flow::parser::parse` and
`flow::diagnostics::analyze_source_at` with the file path passed so called
files resolve:

- **Parses**: whether `flow::parser::parse` accepts the source.
- **Diagnostics**: total diagnostics reported by the static checker.
- **Errors**: diagnostics with severity `error` (matches `check --json`'s `ok` rule).
- **Codes**: distinct diagnostic codes reported, or `none`.

### Limits of the model-free baseline

- Runs against an empty applet registry (`Registry::default()`), because the
  default manifest directory is refused by the trust gate where the test was
  written. Diagnostics that depend on applet manifests are **not** included.
- Does not measure whether a model writes these programs on the first try,
  passes `execute test`, or passes differential comparison against Bash.

| Program | Parses | Diagnostics | Errors | Codes |
|---|---|---|---|---|
| examples/omarchy-ports/omarchy-hyprland-window-gaps-toggle.program | yes | 0 | 0 | none |
| examples/omarchy-ports/omarchy-launch-nautilus.program | yes | 0 | 0 | none |
| examples/omarchy-ports/omarchy-launch-terminal-herdr.program | yes | 0 | 0 | none |
| examples/omarchy-ports/omarchy-menu-clipboard.program | yes | 0 | 0 | none |
| examples/omarchy-ports/omarchy-menu-emoji.program | yes | 0 | 0 | none |
| examples/omarchy-ports/omarchy-notification-dismiss.program | yes | 0 | 0 | none |
| examples/omarchy-ports/omarchy-notification-weather.program | yes | 0 | 0 | none |
| examples/omarchy-ports/omarchy-powerprofiles-init.program | yes | 0 | 0 | none |
| examples/omarchy-ports/omarchy-remove-gaming-xbox-cloud.program | yes | 0 | 0 | none |
| examples/omarchy-ports/omarchy-restart-hyprsunset.program | yes | 0 | 0 | none |

Every program parses and produces no diagnostics under the empty registry. This
does not substitute for running `execute check` with `--manifest-dir manifests`.

## Reproducible agent-authoring evaluation protocol

### Cohort and controls

- **Task set:** 10 unseen Omarchy `bin/` scripts (frozen by repo commit and
  SHA-256) not included in `docs/agents/execute.md` or
  `docs/agents/execute-port-skill.md`.
- **Arm A (without pack):** agent receives only the task prompt, the target
  Bash script, and access to `docs/language.md` + `execute --help`.
- **Arm B (with pack):** agent receives the task prompt, the target Bash
  script, `llms.txt`, `docs/agents/execute.md` (including the drop-in
  `AGENTS.md` snippet), and `docs/agents/execute-port-skill.md`.
- **Controls:** pin the exact model ID, temperature, max turns, repo commit
  SHA, and `execute` binary build SHA. Run both arms in isolated clean
  directories so neither sees prior ports or transcripts.

### Evaluation commands (full registry)

For every generated `PORT.program`:

1. Record context token count (bytes / 4 estimate plus tokenizer count if
   available) before generation.
2. Check first-pass validity with the full manifest registry:
   `execute check PORT.program --manifest-dir manifests --json --deny-warnings`
3. If first-pass check fails, record all diagnostic codes and allow bounded
   repair rounds using `execute check --fix` and `execute check --explain CODE`.
4. Format check: `execute fmt --check PORT.program`.
5. Plan review: `execute explain PORT.program --manifest-dir manifests --json`
   and `execute run PORT.program --manifest-dir manifests --what-if`.
6. Unit tests (if emitted): `execute test PORT.test.program --json`.
7. Differential comparison against original Bash:
   `python3 tools/port_compare.py --only NAME --binary PATH` (or
   `flow::compare::cli` in `src/compare.rs` once CLI dispatch is wired in
   `src/main.rs`).

### Recording format

Commit raw transcripts and structured per-task records (prompt, model ID,
commit SHA, context size, raw response, first-pass check JSON, repair-round
check JSON, compare JSON, wall time, token usage) in a dated directory such as
`benchmarks/agent_pack/<YYYY-MM-DD>/` alongside a summary table. Compare
multi-run outputs with `tools/model_eval_report.py` where applicable.

### Results table (external LLM runs — pending)

| Arm | Model / Commit | Tasks | Context tokens | First-pass `check` ok | Post-`--fix` ok | Compare pass rate | Mean repair turns | Transcripts |
|---|---|---:|---:|---:|---:|---:|---:|---|
| Without pack (baseline) | pending | 10 | pending | pending | pending | pending | pending | pending |
| With agent pack | pending | 10 | pending | pending | pending | pending | pending | pending |

### Open gaps to close for issue #432

- Execute the full-registry (`--manifest-dir manifests`) static check across
  the 10 `examples/omarchy-ports/` programs and record results separately from
  the `Registry::default()` table above.
- Run Arm A vs Arm B with a pinned model on 10 unseen Omarchy scripts and
  commit transcripts + populated metrics above.
- Wire `execute compare` dispatch in `src/main.rs` to `flow::compare::cli` so
  agents can invoke `execute compare` directly without `tools/port_compare.py`.
