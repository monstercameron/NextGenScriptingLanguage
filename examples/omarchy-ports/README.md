# Initial Omarchy command ports

Ten `.program` files reproduce the native command interfaces of ten small
scripts from [Omarchy v4.0.4](https://github.com/omacom/omarchy/tree/c668141e9c42b13c80c9ca4ea108e11708c5e8a5/bin).
They require the **0.9.0-rc.4 or current source runtime**, an Omarchy installation and its
normal desktop session to perform real actions. The installed 0.8.0 runtime
does not support their positional input declarations.

For example:

```sh
execute examples/omarchy-ports/omarchy-notification-dismiss.program -- "Update complete"
```

```text
#!/usr/bin/env -S execute --
accept arguments as list of text from arguments
accept summary as text from argument 1
run "omarchy-shell" with arguments ["-q", "notifications", "dismiss", summary]
```

The variadic declaration accepts the extra arguments that these upstream
wrappers ignore. The summary remains one literal argument, including spaces,
newlines, wildcard characters and option-looking text. To run a file directly,
mark your copy executable and put a source-built `execute` on `PATH`. To write new
Omarchy programs rather than read these ports, see the
[Omarchy quickstart](../../docs/omarchy-quickstart.md).

Run the safe interface tests from the project root:

```sh
cargo build --locked --release
python3 tests/omarchy_interfaces.py
```

The tests **never invoke real Omarchy, Hyprland, service, package or desktop
commands**. They run pinned Bash source and the ports with an isolated `PATH`
containing fake backends. Thirty successful calls check exact argv, stdout,
stderr and status; ten failed calls check native status 7 and explicitly
different output handling. A missing notification summary has the same failure
status but different usage/validation output. Source hashes are checked against
[the pinned inventory](../../docs/omarchy-inventory.json); original source and
its license are retained under `tests/fixtures/omarchy-v4.0.4`.

These are interface ports, not certified replacements. Execute supervises a
child instead of preserving Bash `exec` PID identity. It enriches failure
diagnostics. A command whose output is not captured streams it like Bash, and a failed
one keeps what it streamed, while a captured (`as` or `then`) stage discards a failed
stage's stdout. This suite does not
verify foreground sessions, terminal ownership, signals, launch detachment,
actual desktop effects, or package operations. The `setsid` example proves
argument forwarding only; the fake backend never starts Nautilus. No system
commands are replaced or installed by this directory.

## Campaign status

The replacement gate for real Omarchy ports is gate 5 in
[replacement-challenge.md](../../docs/replacement-challenge.md): 150 ports, drawn from a
pinned upstream sample chosen by stratified quotas before translating, with 95% behavioural
equivalence and 100% safety assertions. The count below is taken from the pinned inventory
([omarchy-inventory.json](../../docs/omarchy-inventory.json), 444 commands) and this directory.

| Measure | Count |
| --- | --- |
| Commands in the pinned inventory | 444 |
| Ports in this directory (10 interface ports, 20 behaviour-compared ports) | 30 |
| Ports whose name is in the pinned inventory | 28 |
| Ports whose names are not in the pinned inventory (`omarchy-toggle-animations`, `omarchy-toggle-theme-sync`) | 2 |
| Inventory commands with no port | 416 |
| Behaviour-compared case files (`case.json`, 20 files) | 76 cases |
| Ports toward the 150 gate | 30 of 150 (gate not met) |

Upstream Bash sources are present in the repository for the 30 ported commands only, plus
ten commands under `tests/fixtures/omarchy-rewrites/`, which are already rewritten under
`examples/omarchy-rewrites/` and tested there, not here. A seeded sample is committed at
[`sample-150.json`](sample-150.json).

## Port report and feature inventory

Generate the deterministic Markdown report (portable percentage, line ratios, recognized
native applets, helper modules, top external commands and top internal helpers) from the
project root:

```sh
python3 tools/omarchy_port_report.py --markdown -
python3 tools/omarchy_port_report.py --markdown report.md
python3 tools/omarchy_port_report.py --checkout <omarchy checkout> --markdown report.md
```

Fixture-only snapshot over `tests/fixtures/omarchy-v4.0.4/bin/` (10 of 444 pinned v4.0.4
commands; pass `--checkout` for full upstream coverage):

| Metric | Value | Notes |
| --- | --- | --- |
| Inventory commands | 444 | Pinned `v4.0.4` (`c668141e9c42`) |
| In-scope shell scripts | 10 | 0 non-shell out of scope, 434 without local source |
| Portable scripts | 6 (60.0%) | 6 / 10 in-scope shell scripts |
| Partial scripts | 4 (40.0%) | Needs applet or rewrite |
| Blocked scripts | 0 (0.0%) | Contains unsupported Bash constructs |
| Portable line ratio | 0.5667 (56.7%) | 34 / 60 in-scope shell lines |
| Non-blocked line ratio | 1.0000 (100.0%) | 60 / 60 in-scope shell lines |
| Native applets recognized | 128 (128 in manifests) | 256 total `@execute-applet` manifests; 7 `conf.*` dialects, 6 `wait.until` probes |
| Helper modules | 12 (12 zero-bash) | 12 with cases (52 cases); 0/6 ranking helpers ported; 11 inventory helpers ported |

The 128 recognized port-planning applets cover IPC/D-Bus (`unix.request`, `dbus.*`),
Hyprland (`hypr.*`), system/hardware (`sys.*`, `system.install_dropin`,
`system.restart_required`), locking (`lock.*`), desktop entries (`desktop.*`), packages
(`pkg.*`, `apt.*`, `dpkg.list`, `snap.*`), systemd (`systemd.*`), processes (`proc.*`),
state (`state.*`), filesystem (`fs.*`), exec (`exec.*`), hashing (`hash.*`), waiting
(`wait.until`), config editing (`conf.*`), text regex/glob (`text.regex_*`,
`text.glob_match`), data formats (`jsonl.*`, `tsv.*`, `env.*`), journald logging
(`log.*`), localization (`i18n.*`), Omarchy shell IPC (`omarchy.shell.*`), GNOME
(`gsettings.*`, `dconf.*`, `gnome.extensions`), Lua (`lua.*`), and `sudo.*`. See
[examples/omarchy-rewrites/helpers/README.md](../omarchy-rewrites/helpers/README.md) for
the 12 zero-bash helper modules and
[production-readiness.md](../../docs/production-readiness.md#port-report-feature-inventory-and-fixture-snapshot)
for the external-command table and full acceptance gates.

## Command metadata

`execute help FILE --format omarchy-metadata` prints the `# omarchy:summary=` and
`# omarchy:args=` comment lines that a port's declarations supply: the `described as`
texts and the positional inputs. Copy them into the first 80 lines of a port to give
Omarchy its summary and usage text. The output has no `group`, `alias`, `hidden` or
`requires-sudo` lines yet, because the language does not declare those.

No port file carries `# omarchy:` lines yet, and no port declares `described as`, so no
port's generated output has a `summary` line. Adding the lines means editing the port
`.program` files, which this section does not do. `tests/issue_401_omarchy_headers.rs`
checks that the generated lines pass the header lint once embedded below each port's
first line, and that the lint reports a stale or late header on a real port. It does
not compare headers with the pinned upstream `bin/omarchy` dispatcher, which needs Bash
and the pinned source.

## Ports compared with their Bash originals

Twenty more scripts live in subdirectories, `omarchy-ports/<script>/`, each with three
files: `original.sh` (the upstream Bash script, with its MIT header and the license
beside it), `port.program` (the Execute port) and `case.json` (the cases). Together they
hold 76 cases covering both branches of each script, usage paths, empty arguments and
failing backends. The scripts are the toggles (screensaver, theme sync, suspend,
notification silencing, animations, touchpad, touchscreen, bar, Hyprland), theme lookups,
launchers, notifications, package checks and restarts.

```sh
cargo build --locked --release
python3 tools/port_compare.py --binary target/release/execute
python3 tools/port_compare.py --only omarchy-toggle-bar
```

For every case, `tools/port_compare.py` runs the Bash original and the port in two fresh
sandbox directories with the same argv, environment, initial files and stdin. The first
`PATH` entry holds fake versions of the external commands the case names. Each fake appends
its name and argv to a shared log and prints its configured output or runs a short body.
The harness compares exit status, stdout, stderr, the fake-call log and the final file tree
byte for byte, with the sandbox root normalised out. Real Omarchy, Hyprland and desktop
commands are never invoked. The harness is Unix only (the fakes are POSIX shell scripts)
and CI runs it on Linux in the native checks. `tools/omarchy_port_report.py` is the
separate, parser-based report of which Execute features each pinned Omarchy command needs.

These ports follow Bash's streaming rule: a command's output reaches stdout as it is
produced, and a failed native command keeps its streamed output, as under Bash. They remain
interface and behavior ports against fakes, and no live Omarchy session has certified them.

## Package dependencies

`tools/package.py deps` prints the distro packages that own the executables a
program invokes, taken from `execute explain --json` (`summary.executables`). It
asks the local `pacman -F` (Arch) or `dpkg -S` (Debian) databases and never syncs
them. An executable that no package owns, that several packages own, or that is not
a system name (a relative path) is listed on stderr and the command exits 1.

```sh
python3 tools/package.py deps examples/omarchy-ports/omarchy-notification-dismiss.program --distro arch
```

Building a package set from these dependencies is not done yet.

The remaining production gates are in
[production-readiness.md](../../docs/production-readiness.md).
