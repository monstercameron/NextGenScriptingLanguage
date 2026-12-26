# Execute Example Corpus

This directory holds the shipped `.program` examples (400 files across top-level
utilities and thematic suites). Because models and contributors use these files as
reference code, the corpus is guarded by the quality gate in
[`tools/example_lint.py`](../tools/example_lint.py) (issue #509).

## Suites

- [`ai-gauntlet/`](ai-gauntlet/README.md) — model-in-the-loop classification and extraction tasks
- [`applet-template/`](applet-template/README.md) — starter template for native applets
- [`demo/`](demo/README.md) — compact walkthrough programs
- [`desktop/`](desktop/README.md) — desktop integration examples
- [`ladder/`](ladder/README.md) — 150 practical Unix utilities with fixture checks
- [`live/`](live/README.md) — live-control and streaming examples
- [`models/`](models/README.md) — 100 model-assisted examples
- [`omarchy-ports/`](omarchy-ports/README.md) — Omarchy command ports
- [`remote/`](remote/README.md) — remote execution examples
- [`tasks/`](tasks/README.md) — concurrent task examples

## Example Quality Gate

Run the ratchet check against the committed baseline
[`tools/example_lint_baseline.json`](../tools/example_lint_baseline.json):

```sh
python3 tools/example_lint.py --baseline tools/example_lint_baseline.json
```

Common flags:

| Flag | Purpose |
| --- | --- |
| `--baseline PATH` | Compare rule counts against the given baseline JSON (default: `tools/example_lint_baseline.json`). |
| `--write-baseline` | Write the current per-rule counts to the baseline file (alias: `--update-baseline`). |
| `--strict` | Fail with exit status `1` if any finding exists, ignoring baseline debt. |
| `--json` | Emit a structured JSON report containing counts, baseline, `grew`, `shrank`, `ok`, and `findings`. |
| `--list` | Print every individual finding line in text mode. |

Exit codes: `0` when passing (including when debt shrinks), `1` when any rule
count grows above the baseline (or any finding exists under `--strict`), and `2`
when the baseline cannot be read.

When a change lowers a rule's count, the gate reports that baseline debt shrank.
Run `python3 tools/example_lint.py --write-baseline` to lock in the lower count.

## Rules and Current Baseline

| Rule | Current baseline | What it flags |
| --- | ---: | --- |
| `example.hardcoded_tmp` | 4 | Hardcoded `/tmp` path inside a string literal. |
| `example.jq_object_build` | 246 | `jq -n` with `--arg`/`--argjson` building an object literal from bindings. |
| `example.missing_header` | 367 | Missing `execute 1` header, or a malformed/misplaced `execute <version>` line. |
| `example.printf_bind` | 60 | `printf` used solely to bind a formatted string (`... as NAME`). |
| `example.printf_json` | 1 | Raw `printf` format string constructing JSON text. |
| `example.shell_out` | 0 | Shelling out via `sh`/`bash`/etc. with `-c` instead of native commands or applets. |
| `example.text_concat_chain` | 0 | Single-part `text.concat`, or chained `text.concat` calls sharing the same separator. |
| `example.text_concat_json` | 0 | `text.concat` building JSON text from literal parts. |
| `example.unannotated_allow` | 0 | `# execute-allow: <rule-id>` comment without a rationale. |
| `example.unread_binding` | 241 | `as NAME` binding whose identifier is never read elsewhere in the file. |

## Suppressions

To suppress an intentional exception on a single line, add an annotated comment
explaining why:

```program
run tool with path p as bounded # execute-allow: example.unread_binding intentional capture
```

For `example.unread_binding`, the existing compiler code `lint.unused_binding`
is also accepted. Comma-separated rule IDs are supported when a single rationale
covers more than one rule. Bare `# execute-allow: <rule-id>` comments without a
rationale are flagged by `example.unannotated_allow` and cannot suppress
themselves.

See [`docs/language.md`](../docs/language.md) for the full language and runtime
reference.
