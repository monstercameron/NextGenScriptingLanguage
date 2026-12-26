# Stability and deprecation

This page defines which Execute surfaces carry a compatibility promise before
and after 1.0, how each surface is versioned, how breaking changes are
announced, and how deprecations and migrations work.

## Status before 1.0

Execute is pre-1.0 (`Cargo.toml` is at `0.9.0-rc.5`). Before 1.0, a surface
keeps its current behavior only where its row below marks it **Versioned**,
**Stated stable**, or pinned by a baseline test. Other changes may land before
1.0 and are recorded in [CHANGELOG.md](../CHANGELOG.md).

Where this page describes a 1.0 target (for example, minimum deprecation notice
windows, `Breaking` changelog headings, or `execute migrate`), it explicitly
distinguishes what is already implemented in `0.9.0-rc.5` from what is the
policy target for 1.0.

## Promise levels

- **Stable.** Changes stay backward-compatible within a major version (or within
  an `execute N` language version). Breaking changes require a new major or
  language version.
- **Versioned.** The identifier carries an explicit version (a language marker,
  protocol string, journal/seal version, or schema `$id`). A breaking change is
  published under a new version; published definitions of older versions are
  not edited.
- **Stated stable.** Documentation (such as [README.md](../README.md)) states
  that identifiers are stable, without embedding a version marker in each
  value. New values are additive; existing meanings do not change.
- **Documented.** Described in `docs/` without a version marker or stability
  claim. May change before 1.0 when recorded in the changelog.
- **Experimental.** Opt-in or evolving interfaces that may change or be removed
  without a major version bump. Marking rules are defined under
  [Experimental surfaces](#experimental-surfaces).

## Pre-1.0 vs. 1.0 compatibility

| Surface | Pre-1.0 (`0.9.x`) | 1.0 target | Source / notes |
| --- | --- | --- | --- |
| `.program` grammar and `execute N` marker | **Versioned.** Only `execute 1` is accepted; unmarked files are version 1. Breaking semantic changes require a new `execute N` version. | **Stable per `execute N`.** Accepted programs retain their version semantics; `execute 2` and unmarked-file transition follow [versioning.md](versioning.md). | [language.md](language.md#language-version), [grammar.md](grammar.md), `flow::parser::LANGUAGE_VERSION` |
| Applet names and parameters | **Documented + snapshot-pinned.** Removals and parameter type changes fail [`issue_420_applet_surface.rs`](../tests/issue_420_applet_surface.rs) against [`applet-surface.json`](../tests/fixtures/applet-surface.json). | **Stable** for shipped core applets; breaking changes require a deprecation cycle and a `Breaking` changelog entry. | [applet-contracts.md](applet-contracts.md), `manifests/` |
| Manifest and contract schemas | **Versioned** via `contract.version`, `program.modules.json` `format_version`, and `interface_version`. Strict unknown-field rejection applies. | **Versioned.** Breaking manifest/contract field changes bump the version integer while older versions stay readable during migration. | [applet-contracts.md](applet-contracts.md), [program-modules.md](program-modules.md) |
| JSON protocols and published schemas | **Versioned** by `protocol` string and schema `$id` under [schemas/](schemas/) (plus [check-result.schema.json](check-result.schema.json)). Additive fields require compatibility; breaking changes bump the version. | **Versioned.** Published schema versions are immutable; deprecated versions remain supported for at least one minor release after notice. | Full list under [Published JSON protocols and schemas](#published-json-protocols-and-schemas) |
| Diagnostic codes | **Stated stable.** Codes in `src/diagnostics.rs` (`CODES`) and runtime/gate codes in `src/agent/errors.rs` are never renamed; a new meaning gets a new code. | **Stable.** Same rule, enforced with additive-only additions within a major version. | [README.md](../README.md), [language-server.md](language-server.md#diagnostic-codes), `docs/schemas/error.v1.schema.json` |
| Exit codes | **Documented.** Explicit `exit with status` values propagate; failing native commands report their own status; interrupts exit `128 + signal` (`130` for SIGINT or a drain without a recorded signal); closed stdout pipes exit `141`; `live` client commands return `0` on success or `1` on failure. | **Stable** for documented conventions (`0`, `1`, explicit status, `128 + signal`, `130`, `141`). | [man/execute.1](man/execute.1), [live-control.md](live-control.md) |
| CLI flags and subcommands | **Documented.** Options taking values require a separate argument (`--option=value` is not accepted); `--json-errors` is recognized only before `--`. Changes are recorded in the changelog. | **Stable** for documented subcommands and flags; removals go through the deprecation process. | [man/execute.1](man/execute.1), [runtime-reference.md](runtime-reference.md) |
| Checkpoint journal and recovery logs | **Versioned.** Writes journal version `6`; reads program journals `1` through `6` and graph journals `5` and `6`. `resolutions.jsonl` uses version `1`; `repairs.jsonl` uses `execute.repair/1`. | **Versioned** with an explicit migration window; downgrades to builds that do not know a journal version are refused. | [Checkpoint journal and migration window](#checkpoint-journal-and-migration-window) |
| Run records and seals | **Versioned.** `run.json` uses `execute.record/1`, `record_seal_version` (currently `1`), and `audit_seal_version` (currently `2`; legacy `1` stays readable as weak). `show-run --json` uses `execute.show-run/1`. | **Versioned.** Older record and seal versions remain readable for inspection with explicit verification status. | [Run records](#run-records) |
| Desktop renderer protocol | **Versioned.** `desktop-v2.schema.json` defines `execute.renderer` v2 while keeping v1 components compatible. | **Versioned.** | `docs/schemas/desktop-v2.schema.json` |
| `execute.plan_diff/1` | **Versioned in code** (`DIFF_PROTOCOL` in `src/agent/what_if.rs`); no published schema file yet. | **Versioned** with a published schema under `docs/schemas/`. | `src/agent/what_if.rs` |
| Unmanifested external commands | **Unstable / unknown.** `execute applets discover` reports `unknown_without_manifest` and never infers contracts. | Remains outside Execute's compatibility promise. | `docs/schemas/applets-discovery.v1.schema.json` |

Note on `execute.discover/1`: issue #420 named `execute.discover/1` in its
initial proposal. In `0.9.0-rc.5`, discovery outputs use
`execute.applets-discovery/1` (`applets-discovery.v1.schema.json`) for PATH
command inventory and `execute.applet-matches/1` (`applet-matches.v1.schema.json`)
for typed port matching.

## Manifest and contract schemas

Applet manifests (`manifests/`) and module packages (`program.modules.json`)
carry explicit versioned contracts:

- **Applet contract (`contract.version`).** Currently version `1` for
  declarative input/output schemas, outcomes, lifecycle, stdio, environment,
  and `program_module` descriptors (`src/contracts.rs`,
  [program-modules.md](program-modules.md)).
- **Parameter alternatives (`parameter_alternatives`).** Bounded to the
  documented predicate set in [applet-contracts.md](applet-contracts.md);
  unknown tests and unknown fields are rejected fail-closed.
- **Module package manifest (`format_version`).** Currently version `1` with
  strict unknown-field rejection, SemVer package versions, and exact/`^`
  dependency ranges.
- **Module interface version (`interface_version`).** Interface `1` selects a
  finite definition in a definitions-only file; interface `2` selects a
  persistent source root `main` with required `ports`.
- **Applet surface snapshot.** [`tests/fixtures/applet-surface.json`](../tests/fixtures/applet-surface.json)
  pins applet names, parameter names, and parameter signatures read from
  `manifests/`. Removing an applet/parameter or changing a parameter type fails
  [`tests/issue_420_applet_surface.rs`](../tests/issue_420_applet_surface.rs).
  Additions require refreshing the snapshot with
  `EXECUTE_UPDATE_APPLET_SURFACE=1`.

## Published JSON protocols and schemas

Every published schema under [docs/schemas/](schemas/) carries an `$id` of the
form `https://execute.invalid/schemas/<file>`. All new schema files use the
`.vN.schema.json` naming convention. The existing `desktop-v2.schema.json`
predates that dot separator and is retained verbatim for `$id` stability.

Top-level schema outside `docs/schemas/`:

| File | Protocol | Notes |
| --- | --- | --- |
| [check-result.schema.json](check-result.schema.json) | `execute.check/1` | Static check result from `execute check --json`; has no `$id` field yet |

Schemas under `docs/schemas/` (35 files):

| File | Protocol | Purpose |
| --- | --- | --- |
| `applet-matches.v1.schema.json` | `execute.applet-matches/1` | `execute applets match --json` port-matching results |
| `applets-discovery.v1.schema.json` | `execute.applets-discovery/1` | `execute applets discover` PATH inventory |
| `applet-search.v1.schema.json` | `execute.applet-search/1` | `execute applets search QUERY --json` ranked matches |
| `applets.v1.schema.json` | `execute.applets/1` | `execute applets list` catalog listing |
| `applet.v1.schema.json` | `execute.applet/1` | `execute applets inspect` contract (also remote HTTPS applet wire protocol) |
| `attach.v1.schema.json` | `execute.attach/1` | `execute attach` live view and guarded control result |
| `checkpoint-status.v1.schema.json` | `execute.checkpoint_status/1` | `execute checkpoint status --json` summary |
| `daemon.v1.schema.json` | `execute.daemon/1` | Per-user daemon IPC requests and replies |
| `desktop-v2.schema.json` | `execute.renderer` v2 | Desktop renderer components and signals (v1-compatible; `-v2` filename) |
| `doctor.v1.schema.json` | `execute.doctor/1` | `execute doctor --json` installation/session report |
| `elevated-applet.v1.schema.json` | `execute.elevated_applet/1` | Elevated helper stdin request (also `version: 1`) |
| `error.v1.schema.json` | `execute.error/1` | `--json-errors` final stderr error object |
| `event-source.v1.schema.json` | `execute.event-source/1` | Typed event-source contracts and envelopes |
| `explain.v1.schema.json` | `execute.explain/1` | Legacy static effect plan (`--explain-version 1`) |
| `explain.v2.schema.json` | `execute.explain/2` | Default static effect plan from `execute explain --json` |
| `gate.v1.schema.json` | `execute.gate/1` | Advisory effects approval verdict (`--allow`) |
| `graph-event.v1.schema.json` | `execute.graph-event/1` | Streaming JSONL event from `execute run GRAPH --events jsonl` |
| `graph-run.v1.schema.json` | `execute.graph-run/1` | Closing document from finite graph runs |
| `graph.v1.schema.json` | `execute.graph/1` | `execute inspect GRAPH` static inspection |
| `help.v1.schema.json` | `execute.help/1` | `execute help FILE --json` usage metadata |
| `inspect.v1.schema.json` | `execute.inspect/1` | `execute inspect FILE` input description |
| `live.v1.schema.json` | `execute.live/1` | `execute live schema` and `ready` event ([live-control.md](live-control.md)) |
| `migrate-scan.v1.schema.json` | `execute.migrate-scan/1` | Read-only shell customisation migration scan |
| `model-eval-report.v1.schema.json` | `execute.model-eval-report/1` | `tools/model_eval_report.py --json` evaluation and comparison reports |
| `model.v1.schema.json` | `execute.model/1` | Normalized `execute-model` call result ([models.md](models.md)) |
| `modules.v1.schema.json` | `execute.modules/1` | `execute modules inspect|verify|lock` JSON output |
| `panic.v1.schema.json` | `execute.panic/1` | Host-boundary panic diagnostic (payload withheld) |
| `record.v1.schema.json` | `execute.record/1` | `run.json` document written by `execute run --record DIR` |
| `repair.v1.schema.json` | `execute.repair/1` | Audit line appended to `repairs.jsonl` |
| `repl.v1.schema.json` | `execute.repl/1` | `execute repl --json` line protocol |
| `run-parts.v1.schema.json` | `execute.run-parts/1` | `execute run-parts --json` report |
| `show-run.v1.schema.json` | `execute.show-run/1` | `execute show-run DIR --json` summary |
| `test.v1.schema.json` | `execute.test/1` | `execute test --json` runner report |
| `what-if.v1.schema.json` | `execute.what_if/1` | Legacy what-if review report wrapping `execute.explain/1` |
| `what-if.v2.schema.json` | `execute.what_if/2` | Default what-if review report wrapping `execute.explain/2` |

`tests/issue_420_stability_policy.rs` asserts that every `.json` file under
`docs/schemas/` carries a versioned filename, a matching `$id`, and an entry on
this page.

## Checkpoint journal and migration window

Checkpoint format details are documented in
[internals/checkpoint-format.md](internals/checkpoint-format.md#journal-versions)
and [releases.md](releases.md#uninstall-and-per-user-state):

- **Current write version:** `6` (`JOURNAL_VERSION` in
  `src/runtime/checkpoint.rs`). Adds the in-flight element kind marker
  (`for_each` or `parallel_for_each`).
- **Read / migration window:**
  - Program journals: reads versions `1` through `6` (`LEGACY_JOURNAL_VERSION`
    is `1`). Older journals migrate on load.
  - Graph journals: reads versions `5` and `6` (`STEP_ID_JOURNAL_VERSION` is
    `5`); program and graph journals refuse each other.
  - Input digests: keyed HMAC under the per-user `what-if.key`. A legacy
    unkeyed journal matches its unkeyed digest once and is rewritten with the
    keyed digest; a keyed journal never accepts an unkeyed digest.
- **Sibling logs:**
  - `resolutions.jsonl`: version `1` (`RESOLUTION_VERSION` in
    `src/runtime/checkpoint/resolutions.rs`); unknown versions are refused.
    See [resolutions log](internals/checkpoint-format.md#resolutions-log).
  - `repairs.jsonl`: `execute.repair/1` (`docs/schemas/repair.v1.schema.json`).
- **Downgrades:** A build refuses any journal version it does not recognize.
  Finish or resolve checkpoints created by a newer build before downgrading.
- **Per-user key:** `what-if.key` carries no version number; keep it across
  upgrades and back it up alongside checkpoints that record keyed inputs.

## Run records

Run records written by `execute run --record DIR` contain `run.json`
(`execute.record/1`), `program.program`, `trace.jsonl`, and content-addressed
`blobs/<sha256>`.

- `record_seal_version`: currently `1` (whole-record HMAC over `run.json`,
  `program.program`, `trace.jsonl`, and kept blobs).
- `audit_seal_version`: currently `2` (binds `record_id`, program/plan hashes,
  and policy context to the hash-chained policy audit of up to 256 recent
  decisions). The retired v1 audit seal stays verified as an explicitly weak
  legacy seal so older records remain readable.
- `execute show-run DIR --json` emits `execute.show-run/1` and is warn-open:
  unsealed, legacy, or tampered records remain inspectable with explicit
  verification flags and error fields (`audit_verified`, `audit_error`,
  `record_verified`, `record_error`).

## Deprecation

### Policy (timeline and removal process)

1. **Mark and warn.** Before removing or incompatibly changing a stable or
   versioned surface (applet, parameter, manifest field, CLI flag, or language
   spelling), keep the old form working for **at least one minor release** and
   emit a `check` warning with a stable diagnostic code and, where a mechanical
   replacement exists, a machine-applicable fix (`fixes` array in
   `execute.check/1`).
2. **Keep an alias when practical.** When a JSON field or parameter is renamed,
   keep the replaced name working as an alias during the deprecation window.
3. **Announce in the changelog.** Record the deprecation when the warning ships,
   naming the replacement and the earliest version eligible for removal.
4. **Remove only with a version bump and `Breaking` entry.** After the
   deprecation window closes, remove the old form only in a new minor release
   (before 1.0) or a new major / `execute N` / schema version (at or after 1.0),
   with a dedicated `Breaking` entry in [CHANGELOG.md](../CHANGELOG.md).

### Current practice in `0.9.0-rc.5`

- Replaced fields are kept working as aliases where already shipped: for
  example, `live schema` keeps the deprecated `concurrent_clients` field as an
  alias for `general_clients` ([live-control.md](live-control.md)).
- `check.bound_output_withheld` warns on final bound values affected by the
  implicit-stdout transition described in [versioning.md](versioning.md).
- A formal manifest `deprecated` / `replaced_by` field and the proposed
  `lint.version_unmarked` warning are **specified in [versioning.md](versioning.md)
  and not yet emitted** by `0.9.0-rc.5`.

## Experimental surfaces

- **Current state (`0.9.0-rc.5`).** No surface is labelled `experimental` yet
  in `--help`, `execute applets list --json`, or `docs/`.
- **Marking rule.** Once adopted, experimental surfaces must be labelled
  explicitly in `--help`, in `docs/`, and (for applets) in `execute.applets/1`
  JSON metadata so callers can opt out of unstable interfaces. Experimental
  surfaces may change or be removed without a major version bump, and changes
  are still noted in [CHANGELOG.md](../CHANGELOG.md).

## Announcing breaking changes

- All user-facing changes are recorded in [CHANGELOG.md](../CHANGELOG.md) under
  `Unreleased` and moved to a dated version section at release.
- Published versions are immutable; defects are fixed in a new version
  ([releases.md](releases.md)).
- **Breaking change requirement:** Any breaking change to a versioned, stated
  stable, or snapshot-pinned surface requires:
  1. A version bump on the affected surface (`execute N`, protocol string,
     schema `$id`, journal/seal version, or contract version), **and**
  2. A `Breaking` entry in [CHANGELOG.md](../CHANGELOG.md) explaining what
     changed and how callers migrate.
  (Note: [CHANGELOG.md](../CHANGELOG.md) does not yet use a separate
  `Breaking` heading for `0.9.0-rc.5` entries; introducing that heading is part
  of enforcing this policy.)

## Migration tooling hooks

| Hook | Status in `0.9.0-rc.5` | Purpose |
| --- | --- | --- |
| `execute check --fix` | Implemented | Applies machine-applicable `fixes` edits reported by `execute.check/1` diagnostics (for example, `parse.suffix_order` reordering). |
| `execute migrate` | Specified, not yet implemented | Mechanical, fail-closed `execute 1` -> `execute 2` source migration with `--check`, `--to`, and `--json` diff verification ([versioning.md](versioning.md#mechanical-migration-execute-migrate)). |
| `execute checkpoint status` / `resolve` | Implemented | Inspects journal versions/unresolved items and records explicit per-node or per-element operator decisions. |
| `execute repair` | Implemented | Applies audited edits (`execute.repair/1`) to the unexecuted suffix of a checkpointed program. |
| `EXECUTE_UPDATE_APPLET_SURFACE=1` | Implemented (test harness) | Intentionally refreshes `tests/fixtures/applet-surface.json` after reviewing breaking changes or additions in `manifests/`. |

## Open decisions before 1.0

- Whether 1.0 extends full compatibility guarantees to all unmanifested CLI
  flags, exit codes, and non-core applets.
- Whether `execute.check/1` (`docs/check-result.schema.json`) moves under
  `docs/schemas/` with an `$id` (while retaining its existing path/compatibility).
- Whether `execute.plan_diff/1` gets a published schema under `docs/schemas/`.
- When to enforce `Breaking` changelog headings and schema-content baselines
  in CI alongside [`issue_420_applet_surface.rs`](../tests/issue_420_applet_surface.rs)
  and [`issue_420_stability_policy.rs`](../tests/issue_420_stability_policy.rs).
- How `experimental` markers are serialized in `execute.applets/1` and
  displayed in `--help`.
- Whether upgrade/downgrade checkpoint tests across published releases run in CI
  ([releases.md](releases.md#uninstall-and-per-user-state)).
