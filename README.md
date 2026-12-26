# Execute

**Readable programs. Native tools. Explicit control flow.**

[![Native checks](https://github.com/monstercameron/NextGenScriptingLanguage/actions/workflows/ci.yml/badge.svg)](https://github.com/monstercameron/NextGenScriptingLanguage/actions/workflows/ci.yml)
[![Playground and Pages](https://github.com/monstercameron/NextGenScriptingLanguage/actions/workflows/pages.yml/badge.svg)](https://github.com/monstercameron/NextGenScriptingLanguage/actions/workflows/pages.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

Execute is a small Rust interpreter for `.program` files that connect existing
command-line tools into pipelines, typed inputs, listeners, schedules, caches,
and terminal screens. It aims to be an AI-first, complete Unix/POSIX scripting
language that humans can read and observe: models can inspect and repair
programs through machine-readable interfaces (`check --json`, `explain --json`,
`--what-if`, run records), and computation stays in native tools and applets
([`manifests/`](manifests)). It is not yet a Bash replacement; see
[Scope and current limits](#scope-and-current-limits).

```text
accept path as text with default "contacts.txt"

read path
pipe to "tr" with arguments ["[:upper:]", "[:lower:]"]
pipe to "sort"
pipe to "uniq"
then save to "contacts-clean.txt"
```

These are real native processes connected by OS pipes. Arguments are literal;
running a program requires no shell evaluation, LLM, or API key.

**[Try the playground](https://monstercameron.github.io/NextGenScriptingLanguage/playground/)** ·
[Download](https://github.com/monstercameron/NextGenScriptingLanguage/releases) ·
[Documentation](docs/README.md) ·
[Contribute](CONTRIBUTING.md)

## Quickstart

Download an archive from [Releases](https://github.com/monstercameron/NextGenScriptingLanguage/releases)
and follow the [installation guide](docs/releases.md), or build from source
(stable Rust 1.89.0+):

```sh
git clone https://github.com/monstercameron/NextGenScriptingLanguage.git
cd NextGenScriptingLanguage
cargo build --locked --release
export PATH="$PWD/target/release:$PATH"
execute --version
```

The default build is lean (no terminal UI, model helper, live control, remote
backend, Quickshell renderer, debug adapter, or language server). Add
`--features full` for all of them; release packages are built with `full`.

Save the snippet above as `clean-contacts.program`, create `contacts.txt`, and run:

```sh
printf '%s\n' 'SAM@example.com' 'lee@example.com' 'sam@example.com' > contacts.txt
execute check clean-contacts.program --json
execute explain clean-contacts.program
execute clean-contacts.program
```

`check` validates without running commands; `explain` prints the static plan and
argv. Use `execute run FILE --what-if` and `--confirm FINGERPRINT` to review
effects before execution, and `--record DIR` or `--checkpoint DIR` for replay
and resume after a failure. Relative paths resolve from the calling directory;
quoted calls need no manifest.

<a id="bring-another-cli"></a>
<a id="150-useful-programs-with-inputs-and-outputs"></a>
<a id="explicit-ai-decisions-ordinary-program-control-flow"></a>

## Documentation

Start at the **[documentation index](docs/README.md)**. It follows the four
Diátaxis quadrants, with benchmark receipts and historical reports kept outside
the main onboarding path:

| Section | Start here |
| --- | --- |
| **Tutorials** | [Quickstart](#quickstart) · [Practical guide](docs/guide.md) · [Omarchy quickstart](docs/omarchy-quickstart.md) · [Flagship demo](examples/demo/README.md) |
| **How-to guides** | [Migrating from Bash](docs/migrating-from-bash.md) · [Install a release](docs/releases.md) · [Native Windows](docs/windows.md) · [Browser playground](docs/playground.md) · [Recipes](docs/README.md#how-to-guides) · [150 utilities](examples/ladder/README.md) · [100 model workflows](examples/models/README.md) · [AI gauntlet](examples/ai-gauntlet/README.md) · [Omarchy ports](examples/omarchy-ports/README.md) · [VS Code extension](editors/vscode/README.md) |
| **Reference** | [Language reference](docs/language.md) · [Formal grammar](docs/grammar.md) · [Runtime reference](docs/runtime-reference.md) · [Applet contracts](docs/applet-contracts.md) · [Platform tiers](docs/platforms.md) · [Stability](docs/stability.md) · [Data-flow policy](docs/security-dataflow.md) · [Typed graphs](docs/graph.md) · [Program modules](docs/program-modules.md) · [Language server](docs/language-server.md) · [Live control](docs/live-control.md) · [Models](docs/models.md) · [TUI catalog](docs/tui-catalog.md) · [Schemas](docs/README.md#reference) |
| **Explanation** | [Architecture](DESIGN.md) · [Threat model](docs/threat-model.md) · [Security policy](SECURITY.md) · [Production gates](docs/production-readiness.md) · [Replacement challenge](docs/replacement-challenge.md) · [Thesis ledger](docs/thesis-progress.md) |

**Evidence and history (outside the main path):** benchmark comparisons, raw
validation records, audits, and supplied review sources live in the
[evidence archive](docs/README.md#historical-evidence) and
[benchmarks/README.md](benchmarks/README.md) — including the
[Bash/dash comparison](benchmarks/README.md#execute-against-bash-and-dash)
(Execute trails Bash on startup, size, and memory while leading on builtin
loops, spawn loops, and JSON pointer lookups), the
[optimization report](docs/optimization-session-2026-10-14-report.md), the
[audit resolution ledger](docs/audit-resolution.md), and the
[Unix compatibility review](docs/unix-compatibility-review.md).
JSON benchmark comparisons in the evidence area use an about 240 KB fixture.

<a id="release-and-source-status"></a>

## Scope and current limits

- **Release status.** Current `main` is `0.9.0-rc.5` (untagged and
  unpublished). The latest published release candidate is
  [`0.9.0-rc.4`](https://github.com/monstercameron/NextGenScriptingLanguage/releases/tag/v0.9.0-rc.4).
  The retained `bin/execute` is historical `0.8.0`. Features added after rc.4
  need a source build. See [CHANGELOG.md](CHANGELOG.md) and
  [release cadence](docs/releases.md#cadence-and-channels).
- **Not a Bash replacement yet.** Execute does not parse Bash or act as
  `/bin/sh`. Open work tracked in [production gates](docs/production-readiness.md)
  includes detached job handles that outlive their script, full terminal
  ownership beyond one `interactively` command, sourced shell configuration,
  live Omarchy desktop acceptance, and general structured streaming.
  `execute compile --to sh` covers only a subset.
- **Security model.** Without a policy, Execute shares Bash's trust model
  (caller permissions, no sandbox). Opt-in capability and
  [data-flow](docs/security-dataflow.md) policies restrict grants, filter
  environment variables, and require OS confinement on macOS/Linux. See
  [SECURITY.md](SECURITY.md) and the [threat model](docs/threat-model.md)
  (known holes H1–H19).
- **Builds and platforms.** Lean defaults omit `tui`, `model`, `live`,
  `remote`, `desktop`, `dap`, and `lsp`; `--features full` enables them.
  Native Windows support, platform tiers, and stability promises are in
  [windows.md](docs/windows.md), [platforms.md](docs/platforms.md), and
  [stability.md](docs/stability.md).

## Build and verify

```sh
make help                    # Available contributor commands
make setup                   # Locked editor and playground npm dependencies
make check                   # Native Rust, Python harness, and editor checks
make docs-check              # Maintained Markdown link checks
make playground-check        # WASM build, formatter, and runtime contracts
```

See [Contributing](CONTRIBUTING.md) for prerequisites, feature sets, and CI
workflows. `make check` builds with `--features full` and uses local fixtures
with no provider credentials required.

Licensed under the [MIT License](LICENSE). Security boundaries and disclosure:
[SECURITY.md](SECURITY.md).
