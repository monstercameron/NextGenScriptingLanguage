# Execute: agent onboarding pack

Execute runs controlled-English `.program` files that compose native command-line
tools and typed applets. There is no shell, no wildcard expansion, and no
implicit interpolation. Computation belongs in applets, not in the grammar.

See the [language reference](../language.md) for runtime semantics, the
[grammar](../grammar.md) for full EBNF, [applet contracts](../applet-contracts.md)
for typed I/O rules, [migrating from Bash](../migrating-from-bash.md) for Bash
equivalents, the [porting skill](execute-port-skill.md) for step-by-step ports,
and [measurement](measurement.md) for the evaluation protocol. Every
```` ```program ```` block in this file is parsed by `flow::parser::parse` in
`tests/issue_432_agent_pack.rs`.

## Drop-in AGENTS.md snippet

Copy the block below into a repository's `AGENTS.md` (keep it concise, under
120 lines):

```markdown
## Execute (`.program`) authoring rules

- **No shell.** Keywords are lowercase, `#` starts a comment, and indented
  bodies replace end markers. Quote literal executables (`run "cmd" with arguments [...]`).
  Never pass shell strings (`"a | b"`), globs, or `$VAR` expansion.
- **Canonical calling convention.** Use `run NAME with PARAM VALUE as RESULT` for
  manifest applets (multiple params joined with `and`). Always verify exact
  parameter names with `execute applets inspect NAME` or `list --signatures`.
- **File shape.** Optional first line `execute 1`. Leading comment headers may
  set `# execute-policy: allow ...`, `# execute-description: ...`,
  `# execute-example: ...`, and `# execute-modules: ./catalog` (relative, no
  `..`, inside the program directory, must not shadow shipped applets).
  `accept` and `produce` declarations must precede all statements.
- **Unique binding names.** Every `as NAME`, `and keep status as NAME`, and
  `and keep result as NAME` binding must be unique (`check.duplicate_name`).
  `for each NAME in LIST` cannot shadow an existing binding.
- **Ports and JSON.** Pipe stdin uses explicit encodings (`raw` or `json`).
  Extract fields with RFC 6901 JSON Pointers:
  `take TYPE at "/pointer" from NAME as NAME`. Declare output intent with
  `produce json` (or `text`, `integer`, `boolean`, `list of text`, `none`).
- **Model gates (`act_on`).** Prefer `act_on` on `jev.classify`, `jev.judge`
  (quoted `["true"]`/`["false"]`), and `jev.score` (`["level"]` or
  `["at_least", "level"]`) to fold confidence + decision into boolean `/act`.
  `jev.ask` does not accept `act_on`.
- **No implicit coercion or arithmetic.** Text never converts to integer/boolean
  implicitly. Use `number.*`, `text.*`, `list.*`, `json.*`, or Wave 5–9 applets.
- **Mandatory review loop.** Before declaring a `.program` done:
  1. `execute check FILE --json` (and `--fix` for machine fixes, `--deny-warnings`)
  2. `execute fmt --check FILE`
  3. `execute explain FILE --json` and `execute run FILE --what-if`
  4. `execute test FILE_OR_DIR --json` (use `*.test.program` + `*.test.json`)
  5. For Bash ports, compare behavior with `tools/port_compare.py` (or
     `flow::compare::cli` in `src/compare.rs`).
- **Sourced shell & env.** Programs never mutate a parent shell's cwd or env.
  Export flat text JSON via `execute env PROGRAM --format bash`.
- **Diagnostics & setup.** Run `execute check --explain CODE` for help on any
  code (`parse.foreign.*`, `parse.suffix_order`, `check.duplicate_name`).
  Run `execute doctor --json` to check helpers, manifests, and desktop sockets.
```

## File shape and headers

Optional first line: `execute 1` (only version 1 is accepted). Declarations
come before statements. Leading comment headers appear before code:

- `# execute-policy: allow CATEGORY...` — declares allowed effect categories.
- `# execute-description: TEXT` / `# execute-example: TEXT` — powers `execute help`.
- `# execute-modules: ./catalog` — loads a relative module catalog directory
  inside the program's directory tree (no `..`, no absolute paths, must not
  shadow shipped applets). Resolved per document in LSP and graph examples.

Input types: `text`, `path`, `file`, `directory`, `integer`, `boolean`,
`list of text`, `json`. Sources: `arguments`, `argument N`,
`environment "NAME"`, `program directory`, `program path`,
`flag "--x" alias "-x"` (boolean), `option "--x"` (text or integer),
`prompt "..."`, `secret prompt "..."`. Optional `one of [...]`,
`with default VALUE`, `described as TEXT`. Optional single output declaration:
`produce OUTTYPE [described as TEXT]`.

```program
execute 1
produce json described as "Greeting payload"
accept name as text described as "Recipient"
accept count as integer with default 3
accept verbose as boolean from flag "--verbose" alias "-v"
accept arguments as list of text from arguments
run "printf" with arguments ["{\"name\":\"%s\",\"count\":%d}\n", name, count]
```

```program
# execute-modules: ./catalog
accept payload as json
run examples.records.report with payload payload as report
```

## Native commands and suffix order

- `run "cmd" with arguments ["a", "b"]` — direct argv exec, no shell.
- `run NAME with PARAM VALUE and PARAM2 VALUE2 as RESULT` — manifest applet.
- `then "cmd"` — runs after success, passes previous output as stdin.
- `pipe to "cmd"` — OS pipe between stages.
- `use value "text"` / `use bytes NAME` — set pipeline input without spawning.
- `read "path" as NAME` / `then save to "path"` — file read / atomic replace.
- `then capture bytes as NAME` — keep raw bytes without UTF-8 decoding.

```program
run "test" with arguments ["-f", "input.txt"] and keep status as present
run "printf" with arguments ["a\nb\n"]
then "wc" with arguments ["-l"]
```

```program
run "sleep" with arguments [5] and timeout 2 seconds and kill after 500 milliseconds with signal TERM and keep status as timed_status
```

Canonical suffix order:
`as NAME`, `and discard stderr` (quoted executables only),
`and timeout N UNIT [and [then] kill after N UNIT] [with signal NAME]`,
`and keep status as NAME`, `and keep result as NAME`,
`and keep secret` (requires `as NAME`), `and cache` (declared applets only),
`and retry up to N times`. Misordered suffixes trigger `parse.suffix_order`
with an auto-fix (`execute check --fix`). `and retry` cannot combine with
`and cache`, `and keep status`, or `and keep result`. `and timeout` cannot
combine with `and cache`.

## Control, errors, reuse, and labels

- Branch: `if X is Y`, `is not`, `contains`, `does not contain`, or
  `if run "cmd" with arguments [...] succeeds` (`fails`), with `otherwise if`
  and `otherwise`.
- Loops: `for each NAME in LIST`, `repeat N times`, `while X is Y` (`is not`).
- Exceptions & flow: `try` / `catch [NAME]` / `finally`,
  `fail with message "text"`, `exit with status N`, `break`, `continue`,
  `return [value]`, `on exit`, `on interrupt`.
- Reusable programs: `define a program named NAME` / `run program NAME with ...`.
- Step labels: `LABEL: statement` (no space before `:`). Derived step IDs avoid
  line numbers; labels keep IDs stable across edits.

```program
accept target as text
run "test" with arguments ["-f", target] and keep status as exists_status
if exists_status is 0
  run "printf" with arguments ["exists\n"]
otherwise
  run "printf" with arguments ["missing\n"]
```

```program
accept arguments as list of text from arguments
for each item in arguments
  run "printf" with arguments ["%s\n", item]
```

```program
try
  run "false"
catch failure
  fail with message "step failed"
```

```program
define a program named greet
  accept who as text
  run "printf" with arguments ["hello %s\n", who]
fetch: run program greet with who "world"
```

## Results, JSON, and model gates (`act_on`)

Use `then parse json as NAME`, `then encode VALUE as json`, and
`take TYPE at "/pointer" from NAME as NAME` (RFC 6901 JSON Pointer).

```program
run "printf" with arguments ["{\"ok\": true}"] as reply
take boolean at "/ok" from reply as ok
```

For Jev routing applets, pass `act_on` to collapse `accepted` and the decision
into boolean `/act` plus text `/reason` (`"low_confidence"`, `"other_label"`,
or `"accepted"`):

- `jev.classify`: `act_on ["label1", ...]` (subset of `labels` / `criteria`).
- `jev.judge`: `act_on ["true"]` or `act_on ["false"]` (quoted strings, not booleans).
- `jev.score`: `act_on ["<level>"]` or `act_on ["at_least", "<level>"]`.
- `jev.ask` does **not** accept `act_on`.

```program
accept message as text
run "printf" with arguments ["%s", message]
then jev.classify with question "Which team?" and labels ["billing", "other"] and act_on ["billing"] and minimum 75 as raw
then parse json as verdict
take boolean at "/act" from verdict as should_act
if should_act is true
  run "printf" with arguments ["route: billing\n"]
```

## Triggers and services

At most one trigger per file: `every N seconds` (or minutes/hours/days),
`on schedule "CRON"`, or `listen to TARGET whenever a line arrives as NAME`.
Nothing finite may follow a trigger block.

```program
every 5 seconds
  run "printf" with arguments ["heartbeat\n"]
```

## Parameter, port, and binding conventions

- **Canonical applet calls.** Pass named manifest parameters explicitly
  (`run text.trim_final_lf with text input as trimmed`). Do not mix positional
  CLI assumptions into applet calls.
- **Port encodings.** Stdin ports declare explicit encoding: `raw` (bytes, text,
  path) or `json` (integer, number, boolean, JSON, record, list). Multiple
  fields extracted from a single JSON record use separate `take ... at "/..."`
  pointers.
- **No duplicate binding names.** Within a program (or reusable definition),
  every `as NAME`, `and keep status as NAME`, and `and keep result as NAME`
  must bind a distinct name (`check.duplicate_name`). Do not reuse `status` or
  `reply` across steps; name each binding specifically (`stat_code`,
  `json_reply`). Loop variables in `for each` cannot shadow existing names.

## Key applet families (334 bundled manifests)

Always inspect exact parameter names before writing an applet call:
`execute applets list --signatures`, `execute applets search QUERY --json`, or
`execute applets inspect NAME`.

| Family | Representative applets (core + Waves 5–9) |
| --- | --- |
| Core data & text | `fs.*` (25), `json.*` (23), `number.*` (22), `list.*` (21), `text.*` (29 incl. `text.regex_match`, `text.regex_find_all`, `text.regex_replace`, `text.regex_split`, `text.glob_match`), `path.*`, `time.*`, `record.*`, `redact.*`, `hash.*`, `encode.*`/`decode.*`, `color.*`, `i18n.*` |
| Formats & config | `csv.*`, `tsv.*`, `jsonl.*`, `env.load`/`env.stringify`, `ini.*`, `toml.*`, `yaml.*`, `jsonc.*`, `conf.*`, `lua.*` |
| Network & IPC | `http.request`, `http.get`, `http.download`, `unix.request`, `dbus.call`, `dbus.wait_name`, `dbus.monitor_user`/`dbus.monitor_system` |
| System & services | `systemd.unit_state`, `systemd.ensure`, `systemd.reload`, `systemd.try_restart`, `systemd.daemon_reload`, `systemd.reset_failed`, `systemd.list_failed`, `systemd.list_timers`, `systemd.user.*`, `system.restart_required`, `system.install_dropin`, `log.emit`, `log.query`, `inhibit.acquire`/`release`/`list`, `lock.try`/`acquire`/`held`/`release`, `proc.find`/`identity`/`signal`/`wait_exit`, `terminal.info`, `exec.which`/`require`, `wait.until`, `state.*`, `sudo.*` |
| Packages & hardware | `pkg.*` (Arch/pacman), `apt.ensure`/`policy`/`autoremove`, `dpkg.list`, `snap.ensure`/`list`/`refresh_plan`, `sys.facts`/`pci`/`gpus`/`input_devices`/`match` |
| Desktop (Omarchy/GNOME) | `hypr.request`/`events`/`clients`/`monitors`/`workspaces`/`activewindow`/`dispatch`/`dispatch_exec`/`socket2`, `omarchy.shell.summon`/`call`/`pick_image`, `desktop.entry_read`/`write`/`get`/`set`/`default_for`, `gsettings.*`, `dconf.*`, `gnome.extensions`, `notify.*`, `osd.*`, `menu.*` |
| Models | `jev.ask`, `jev.classify`, `jev.judge`, `jev.score`, `llm.ask`, `llm.extract` |

## CLI review and test commands

1. `execute check FILE --json` — static diagnostics (`--json=compact` for one
   line, `--stdin --path NAME` for stdin, `--resolve` to check quoted
   executables on `PATH`, `--deny-warnings` to fail on warnings).
2. `execute check --fix FILE` — applies machine-applicable fixes (such as
   `parse.suffix_order` and `parse.foreign.*`), then reports what remains.
3. `execute check --explain CODE` — explains any registered diagnostic code.
4. `execute fmt [--check] FILE` — formats a `.program` canonically.
5. `execute explain FILE --json` — plan, step IDs, effect categories
   (`--explain-version 1|2`, `--allow CATEGORY` for review only).
6. `execute inspect FILE` — declared inputs, outputs, and metadata.
7. `execute run FILE --what-if` / `execute run FILE --confirm FINGERPRINT` —
   review the plan fingerprint before running; `--confirm` aborts on mismatch.
8. `execute test [--json] [--list] [--update] [-j N] [--filter NAME] [--now EPOCH] FILE...` —
   runs `*.test.program` files with sibling `*.test.json` fixtures and fakes.
9. `execute env PROGRAM --format bash` — exports `produce json` flat text
   records as shell-quoted `export NAME='value'` lines (`flow::env_export`
   supports `sh`, `bash`, `zsh`, `fish`, `systemd`, `systemd-env-file`,
   `dotenv`, `json`; the CLI currently wires `--format bash`).
10. `execute doctor [--json]` — checks helpers, manifests, state paths, and
    desktop sockets.
11. `execute shim PROGRAM [--name NAME] [--out DIR] [--force]` — writes a
    single-quoted Bash forwarding stub for legacy callers.
12. `execute migrate scan [--home DIR] [--json]` — inventories shell scripts.
13. `execute grammar --format gbnf` — emits machine-readable grammar.
14. `execute applets <list|search|inspect|discover|match>` — catalog lookup.
15. Differential comparison: `flow::compare::cli` (`execute.compare/1`) in
    `src/compare.rs` defines `compare` and `compare record`, and
    `tools/port_compare.py` runs repository port suites. `src/main.rs` does not
    yet dispatch the `execute compare` subcommand directly.

## Pitfalls

- No arithmetic, string functions, interpolation, globs, or `$VAR` expansion.
- Text never coerces to integer, boolean, or list automatically.
- Duplicate binding names fail with `check.duplicate_name`; never reuse `as NAME`.
- Foreign syntax (`|`, `>`, `2>/dev/null`, `else`, `elif`, `for x in`, `x=y`)
  produces `parse.foreign.*` diagnostics — run `execute check --fix` to see
  safe machine fixes.
- Secrets (`and keep secret`) cannot be passed as argv; pass via `use value NAME`
  or `and environment`.
- A bare identifier is a binding; `"text"` in quotes is literal text.
- `jev.judge` `act_on` takes quoted `["true"]` / `["false"]`, not bare booleans.
- `# execute-modules:` must be relative, inside the program directory tree, and
  must not shadow shipped applets.
- Do not assume a program's final stdout includes output emitted only inside a
  loop body; verify stdout contracts explicitly with `execute test`.
