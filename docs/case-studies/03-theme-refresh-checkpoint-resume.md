# Case Study 3: Theme refresh with plan confirmation, checkpoints, repair, and resume

[`examples/demo/theme-refresh.program`](../../examples/demo/theme-refresh.program)
is the repository's flagship end-to-end lifecycle demo. It renders terminal and
notification templates into a theme directory, swaps the current-theme symlink,
reloads the compositor (`hyprctl reload`), and intentionally hits a reload
failure **after** the symlink has already changed — then diagnoses, repairs,
and resumes without duplicating already-committed work.

> **Honesty & evidence boundary:** There is **no pinned upstream Bash
> `original.sh`** checked in for this demo. The "Before" snippet is an
> illustrative Bash theme-hook pattern. In CI, `tests/demo_walkthrough.rs` runs
> on Unix only against the fake compositor shell script in
> `examples/demo/fixtures/bin/hyprctl`; no live Hyprland/Wayland compositor is
> touched.

## Repository files

| Role | Path | Measured size |
| --- | --- | --- |
| Execute program | [`examples/demo/theme-refresh.program`](../../examples/demo/theme-refresh.program) | **24 lines** |
| End-to-end walkthrough script | [`examples/demo/walkthrough.sh`](../../examples/demo/walkthrough.sh) | **217 lines** |
| Fake compositor (`hyprctl`) | [`examples/demo/fixtures/bin/hyprctl`](../../examples/demo/fixtures/bin/hyprctl) | **11 lines** |
| Templates | [`alacritty.toml.tpl`](../../examples/demo/templates/alacritty.toml.tpl) (3 lines), [`mako.conf.tpl`](../../examples/demo/templates/mako.conf.tpl) (2 lines) | 5 lines total |
| Demo guide | [`examples/demo/README.md`](../../examples/demo/README.md) | 157 lines |
| CI verification test | [`tests/demo_walkthrough.rs`](../../tests/demo_walkthrough.rs) | **484 lines** |

## Before and after comparison

The "Before" column reflects the typical imperative Bash theme-switch hook
pattern — not a measured line count from a pinned upstream script.

| Dimension | Before (illustrative Bash theme hook) | After (`theme-refresh.program`, 24 lines) |
| --- | --- | --- |
| Pre-flight inspection | None; script runs immediately on invocation | `inspect`, `check --json`, `fmt --check`, `explain --json` (`execute.explain/2`) with zero side effects |
| Plan approval | No fingerprint binding | `run --what-if` (`execute.what_if/2`) yields a plan fingerprint; mismatched `--confirm` is refused before any filesystem write |
| Declared effect categories | Implicit | Leading `# execute-policy: allow reads writes process undeclared` documents author intent (never grants approval) |
| Failure after symlink swap | Exits nonzero; no structured record of completed vs uncertain steps | `run.json` and `checkpoint/journal.json` record 6 completed nodes and in-flight line `23` (`hyprctl`, `retry_safe=false`, `certainty="uncertain"`) |
| Diagnosis | Re-read logs or re-run with `bash -x` | `show-run --json`, `checkpoint status --json` (`execute.checkpoint_status/1`), and read-only `repair --suggest` (`execute.repair.suggest/1`) |
| Fix and retry | Hand-edit script and re-run from the top (re-rendering & re-linking) | `repair` records structured edit in `repairs.jsonl` (failed suffix only); `resume --checkpoint ... --retry-uncertain` finishes remaining steps |
| Observed compositor calls | Depends on how many times operator retries | Exactly 2 calls logged: `hyprctl reload` then `hyprctl reload --recover` |

## Before and after code

### Illustrative baseline Bash pattern (not a pinned repo file)

```bash
set -euo pipefail
theme_dir="$themes_root/$theme_name"
mkdir -p "$theme_dir"
# render templates into $theme_dir...
ln -sfn "$theme_dir" "$current_link"
hyprctl reload   # fails here: symlink already moved, no record, no resume
printf 'theme %s active\n' "$theme_name"
```

### Actual Execute program (verbatim `examples/demo/theme-refresh.program`, 24 lines)

```program
# execute-policy: allow reads writes process undeclared
# Omarchy-style theme refresh: render the templates into a theme directory, point the
# current-theme link at it, then reload the compositor. The reload is the step that
# can fail; `execute repair` fixes its arguments and `execute resume` continues from it.
# See examples/demo/README.md for the inputs and the full walk-through.
accept theme_name as text described as "Directory name for the theme, for example dark"
accept themes_root as text described as "Directory that holds the theme directories"
accept current_link as text described as "Path of the current-theme symbolic link"
accept templates as text described as "Glob of templates to render"
accept values_json as text described as "JSON object of template values"

run path.join with parts [themes_root, theme_name] as theme_dir
run fs.ensure_dir with path theme_dir as made_dir # execute-allow: lint.unused_binding intentional filesystem-result capture keeps the operation output off stdout
run json.parse with text values_json as values
run fs.glob with pattern templates as template_files
for each template in template_files
  run path.basename with path template as file_name
  run text.strip_suffix with text file_name and suffix ".tpl" as output_name
  run path.join with parts [theme_dir, output_name] as output_path
  run text.render with template_path template and values values as rendered
  run fs.ensure_file with path output_path and content rendered as written # execute-allow: lint.unused_binding intentional filesystem-result capture keeps the operation output off stdout
run fs.ensure_symlink with path current_link and target theme_dir as swap # execute-allow: lint.unused_binding intentional symlink-result capture keeps the operation output off stdout
run "hyprctl" with arguments ["reload"]
run "printf" with arguments ["theme %s active\n", theme_name]
```

## Failure modes prevented

All guarantees below are asserted directly by
[`tests/demo_walkthrough.rs`](../../tests/demo_walkthrough.rs):

1. **Unreviewed execution:** `check --json`, `fmt --check`, `explain --json`,
   and `run --what-if` leave `current/theme` absent. Passing a wrong
   `--confirm` fingerprint (`0000...`) fails immediately without mutating the
   filesystem.
2. **Silent partial failure:** When `hyprctl reload` exits `1` after the
   symlink has already swapped to `themes/dark`, both `record/run.json` and
   `checkpoint/journal.json` capture the exact failed step (line `23`,
   `hyprctl`, exit status `1`, `certainty: "uncertain"`).
3. **Blind retry of uncertain effects:** Because `hyprctl` is an undeclared
   external command, `checkpoint status` reports `retry_safe: false`,
   `unresolved_uncertain` length `1`, and
   `resume_action: "requires_retry_uncertain"`. `repair --suggest` recommends
   `strategy: "manual_inspection"` and writes nothing.
4. **Unconstrained repair edits:** `execute repair` applies a targeted text
   operation (`replace-command 23 run "hyprctl" with arguments ["reload", "--recover"]`),
   restricts edits to the failed step and its suffix, and records the change in
   `repairs.jsonl`.
5. **Duplicate work during recovery:** `resume --checkpoint CKPT --retry-uncertain`
   preserves the 6 completed nodes (directory creation, JSON parse, glob,
   template rendering, and symlink swap), executes only the repaired reload and
   final `printf`, moves `journal.status` from `failed` to `completed`
   (`completed_nodes: 8`, `unresolved_uncertain: []`), and records exactly two
   calls in `calls.log`: `hyprctl reload` and `hyprctl reload --recover`.

## `explain`, checkpoint, and recovery lifecycle

Every step below is executed in both `examples/demo/walkthrough.sh` and
`tests/demo_walkthrough.rs`:

| Stage | Command | Verified output / state |
| --- | --- | --- |
| 1. Write & inspect | `execute inspect theme-refresh.program` | Reports 5 declared inputs with `described as` text; policy header verified |
| 2. Validate | `check --json`, `fmt --check`, `explain --json` | `ok: true`, 0 diagnostics, `protocol: "execute.explain/2"`, no filesystem writes |
| 3. Approve | `run --what-if` / `run --confirm 0000...` | `protocol: "execute.what_if/2"`, plan fingerprint emitted; wrong fingerprint refused |
| 4. Run & fail | `run --confirm FINGERPRINT --checkpoint CKPT --record DIR` | Fails at line `23` (`hyprctl reload`); `current/theme` already points to `themes/dark` |
| 5. Diagnose | `show-run --json`, `checkpoint status --json`, `repair CKPT --suggest --format json` | `failed_step.line: 23`, `certainty: "uncertain"`, `completed_nodes: 6`, `retry_safe: false`, `resume_action: "requires_retry_uncertain"`, `strategy: "manual_inspection"`, `nothing was written` |
| 6. Repair | `repair CKPT --op 'replace-command 23 run "hyprctl" with arguments ["reload", "--recover"]'` | Prints `repair 1 applied`; writes `checkpoint/repairs.jsonl` |
| 7. Resume & verify | `resume --checkpoint CKPT --retry-uncertain` | Prints `theme dark active`; `journal.status: "completed"`, `completed_nodes: 8`, `unresolved_uncertain: []`; `alacritty.toml` (`#1e1e2e`), `mako.conf` (`#cdd6f4`), and 2 compositor calls verified |

## Honest tradeoffs and what remains awkward

- **Hardlink trust gate in Cargo build trees.** Cargo hard-links
  `target/{debug,release}/execute-applet` into `deps/`, which `--checkpoint`
  refuses (`has extra hardlinks; only a single link is trusted`). In CI,
  `tests/demo_walkthrough.rs` stages single-link copies in a `TempDir` and
  passes them via `EXECUTE_CHECKPOINT`.
- **Debug helper size limit for `--from-record` repair.** Unstripped debug
  builds of `execute-applet` exceed the 64 MiB record binary-identity limit,
  causing `repair --from-record` to reject `oversize:<bytes>` markers. That is
  why `tests/demo_walkthrough.rs` keeps `EXECUTE` on the Cargo binary and
  separates `EXECUTE_CHECKPOINT`.
- **Two parallel repair/resume interfaces.** The walkthrough demonstrates both
  `--from-record` (`repair --from-record` / `resume --from-record`) and
  `--checkpoint` (`repair CKPT` / `resume --checkpoint --retry-uncertain`), and
  they behave slightly differently around input sourcing and binary-identity
  checks.
- **Bash still orchestrates the walkthrough.** The `.program` itself is only
  24 lines, while the end-to-end harness (`walkthrough.sh`) is 217 lines of
  Bash and the fake `hyprctl` is an 11-line POSIX shell script.
- **Unix-only CI & fake compositor.** `tests/demo_walkthrough.rs` runs only on
  Unix with `agent-advisory` and `records` features enabled, and never starts a
  real Hyprland session.
- **Policy header is documentation, not authorization.**
  `# execute-policy: allow reads writes process undeclared` never approves a run
  by itself; approvals still require explicit flags such as `--allow`.
