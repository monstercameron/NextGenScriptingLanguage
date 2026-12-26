# Skill: port a Bash script to Execute

Use this skill when porting a shell script or `bin/` command to a `.program`
file. Read the [agent card](execute.md) first and keep the
[migration guide](../migrating-from-bash.md) and
[sourced-shell contract](../sourced-shell.md) handy. Every ```` ```program ````
block below is parsed by `flow::parser::parse` in
`tests/issue_432_agent_pack.rs`.

## Pipeline: scan -> port -> check -> test -> compare -> shim

### 1. Scan

Inventory the script before writing code:

- Run `execute migrate scan --home DIR --json` when surveying a directory of
  scripts, or read the single source script directly.
- Record every input (positional `$1`/`$@`, env vars, flags, options, prompts),
  external command, file read/write, exit status, and stderr behavior.
- Note shell-only features that have no direct form: parent-shell mutation
  (`cd`, `export` into caller), `eval`, arbitrary pipelines inside command
  substitutions, or arithmetic. For env-setting helpers, target `produce json`
  plus `execute env PROGRAM --format bash` rather than sourced Bash.
- Check whether a Wave 5–9 applet already replaces the command pipeline:
  `execute applets search QUERY --json` or `execute applets list --signatures`.

### 2. Port

Create the `.program` file following Execute's thin-grammar rules:

- Start with optional `execute 1`, any leading headers (`# execute-policy:`,
  `# execute-description:`, `# execute-example:`, or `# execute-modules: ./catalog`),
  then all `accept` declarations and optional `produce TYPE`.
- Map external commands to `run "EXECUTABLE" with arguments [...]` (explicit
  argv, no shell string) or to a manifest applet with the canonical calling
  convention `run NAME with PARAM VALUE as RESULT`.
- Give every `as NAME`, `and keep status as NAME`, and `and keep result as NAME`
  binding a unique name (`check.duplicate_name`).
- Preserve exit-status branching with `and keep status as NAME` and `if`/`otherwise`.
- Convert pipelines with `then` / `pipe to`, JSON parsing with
  `then parse json as NAME` + `take TYPE at "/pointer" from NAME as NAME`, and
  bounded timeouts with
  `and timeout N UNIT [and kill after N UNIT] [with signal NAME]`.
- Keep unportable parts explicit as gaps or move computation into a local applet
  exposed via `# execute-modules: ./catalog` (relative, no `..`, no shadowing).

```program
# execute-description: Check whether a config file exists
# execute-example: execute check-config.program -- config.toml
execute 1
accept arguments as list of text from arguments
accept config_path as text from argument 1
run "test" with arguments ["-f", config_path] and keep status as stat_code
if stat_code is 0
  run "printf" with arguments ["present\n"]
otherwise
  exit with status 1
```

### 3. Check

Run static validation, auto-fixes, and plan review:

1. `execute check PORT.program --json` — inspect every diagnostic.
2. `execute check --fix PORT.program` — apply machine fixes (such as
   `parse.suffix_order` and `parse.foreign.*`), then re-run check.
3. `execute check --explain CODE` — read guidance for any remaining code.
4. `execute check PORT.program --deny-warnings --resolve` — confirm zero
   warnings and check quoted executable resolution on `PATH`.
5. `execute fmt --check PORT.program` — verify canonical formatting.
6. `execute explain PORT.program --json` and `execute run PORT.program --what-if`
   — record the reviewed plan fingerprint and effect categories.
7. Run `execute doctor --json` if manifests, helpers, or desktop sockets fail.

### 4. Test

Add deterministic unit/contract tests next to the port:

- Create `PORT.test.program` and sibling `PORT.test.json` with `inputs`,
  `arguments`, `stdin`, `env`, `now` (pins `time.now`), declarative `fakes`
  (asserted via `expect.calls` / `expect.no_other_calls`), and `expect`
  (`status`, `stdout`, `stderr`, `stderr_contains`, `files`).
- Run `execute test PORT.test.program --json` (supports `--list`, `--update`,
  `-j N`, `--filter NAME`, and `--now EPOCH`).
- Verify stdout contracts explicitly; do not assume loop-body output matches
  final program stdout without a test.

### 5. Compare

Verify parity against the original Bash script on identical inputs, env, stdin,
files, and fake binaries (checking stdout, stderr, exit status, fake-call log,
and resulting files):

- Repository port suites under `examples/omarchy-ports/` run with:
  `python3 tools/port_compare.py --only NAME --binary PATH`
- The Rust differential harness lives in `src/compare.rs` (`flow::compare::cli`,
  protocol `execute.compare/1`), defining:
  - `execute compare ORIGINAL.sh PORT.program --case CASE.json [--json] [--manifest-dir DIR] [--execute-bin PATH]`
  - `execute compare record ORIGINAL.sh --output CASE.json [--stdin TEXT] [--env KEY=VAL] [-- ARGS...]`
  Note: `src/main.rs` does not yet wire the `execute compare` subcommand
  dispatch directly, so use `python3 tools/port_compare.py` (or call
  `flow::compare::cli` from Rust tests) until CLI dispatch is added.

### 6. Shim

Keep callers that execute `bash script.sh` or rely on `*.sh` paths working
without editing them:

```sh
execute shim /abs/path/to/PORT.program --name original-name --out DIR
```

- `execute shim` requires an absolute path or resolves it into a single-quoted
  Bash word (`exec execute run '/abs/path/to/PORT.program' -- "$@"`).
- Existing targets are refused unless `--force` is passed.
- Generated stubs are marked do-not-edit; regenerate them when the port moves.

### 7. Report

Summarize:

- Original script path and ported `.program` path
- Applets used (verified with `execute applets inspect`)
- `execute check --json --deny-warnings` result and `what-if` fingerprint
- `execute test --json` result
- Compare result (pass/fail per case, tool used, and any deliberate diffs)
- Shim path (if generated) and any unportable shell behaviors left as gaps

## Rules

- Do not invent grammar forms: no arithmetic, no interpolation, no shell strings,
  no comparisons beyond `is`, `is not`, `contains`, and `does not contain`.
- Do not approximate unsupported behavior silently; report it as a gap.
- Do not reuse binding names across `as`, `and keep status as`, or
  `and keep result as`.
- Do not assume text converts to integer, boolean, or list without an applet.
- For `jev.*` routing ports, use `act_on` (`["true"]`/`["false"]` for
  `jev.judge`; `jev.ask` has no `act_on`).
