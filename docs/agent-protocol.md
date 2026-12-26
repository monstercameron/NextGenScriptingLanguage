# Agent protocol identifiers and schema coverage

This page lists the machine protocol identifiers that the Rust sources emit, which
ones have a published JSON Schema, and how the repository checks that coverage. It
is a reference for people and agents that parse Execute output. It does not add a
protocol or change one.

## Identifiers

An identifier has the form `execute.NAME/N`. The string appears in the JSON
output of the command that owns it, normally in a `protocol` field, so a reader can
tell which shape it has received. The version `N` is part of the identifier. A
change that would break a reader is published under a new `N`; the rules are in
[stability.md](stability.md).

The source scan over `src/**/*.rs` matches 40 distinct `execute.NAME/N`
literals:

- 33 emitted machine protocol identifiers have a published Draft 2020-12 JSON
  Schema (100% coverage of emitted protocols).
- 7 matched literals are not emitted protocol documents (5 SHA-256/HMAC domain
  separation labels in `src/record.rs` and 2 negative unit-test literals
  asserting unsupported v2 strings are rejected). They are explicitly listed in
  `WITHOUT_SCHEMA` in `tests/issue_364_schema_coverage.rs`.

Schema files live in `docs/schemas/` and are named `NAME.vN.schema.json`, with
underscores in the name written as hyphens (`what_if/2` is `what-if.v2`). The
exception is `check/1`, whose schema is `docs/check-result.schema.json`.
`docs/schemas/repl.v1.schema.json` additionally documents the REPL line protocol
whose responses reuse `execute.check/1` and `execute.explain/2` without emitting
an `execute.repl/1` literal in `src/`.

| Identifier | Schema file | Status |
| --- | --- | --- |
| `execute.applet/1` | `applet.v1.schema.json` | published |
| `execute.applet-matches/1` | `applet-matches.v1.schema.json` | published |
| `execute.applet-search/1` | `applet-search.v1.schema.json` | published |
| `execute.applets/1` | `applets.v1.schema.json` | published |
| `execute.applets-discovery/1` | `applets-discovery.v1.schema.json` | published |
| `execute.attach/1` | `attach.v1.schema.json` | published |
| `execute.check/1` | `docs/check-result.schema.json` | published |
| `execute.checkpoint_status/1` | `checkpoint-status.v1.schema.json` | published |
| `execute.daemon/1` | `daemon.v1.schema.json` | published |
| `execute.doctor/1` | `doctor.v1.schema.json` | published |
| `execute.elevated_applet/1` | `elevated-applet.v1.schema.json` | published |
| `execute.elevated_applet/2` | none | negative test literal only (`src/privilege.rs`) |
| `execute.error/1` | `error.v1.schema.json` | published |
| `execute.event-source/1` | `event-source.v1.schema.json` | published |
| `execute.explain/1` | `explain.v1.schema.json` | published |
| `execute.explain/2` | `explain.v2.schema.json` | published |
| `execute.gate/1` | `gate.v1.schema.json` | published |
| `execute.graph/1` | `graph.v1.schema.json` | published |
| `execute.graph-event/1` | `graph-event.v1.schema.json` | published |
| `execute.graph-run/1` | `graph-run.v1.schema.json` | published |
| `execute.help/1` | `help.v1.schema.json` | published |
| `execute.inspect/1` | `inspect.v1.schema.json` | published |
| `execute.live/1` | `live.v1.schema.json` | published |
| `execute.migrate-scan/1` | `migrate-scan.v1.schema.json` | published |
| `execute.model/1` | `model.v1.schema.json` | published |
| `execute.model/2` | none | negative test literal only (`src/record.rs`) |
| `execute.model-request/1` | none | hash domain label (`src/record.rs`) |
| `execute.modules/1` | `modules.v1.schema.json` | published |
| `execute.panic/1` | `panic.v1.schema.json` | published |
| `execute.policy-audit/1` | none | hash chain genesis domain label (`src/record.rs`) |
| `execute.policy-audit-seal/1` | none | retired HMAC seal domain label (`src/record.rs`) |
| `execute.policy-audit-seal/2` | none | HMAC seal domain label (`src/record.rs`) |
| `execute.record/1` | `record.v1.schema.json` | published |
| `execute.record-seal/1` | none | HMAC seal domain label (`src/record.rs`) |
| `execute.repair/1` | `repair.v1.schema.json` | published |
| `execute.repl/1` (line protocol) | `repl.v1.schema.json` | published |
| `execute.run-parts/1` | `run-parts.v1.schema.json` | published |
| `execute.show-run/1` | `show-run.v1.schema.json` | published |
| `execute.test/1` | `test.v1.schema.json` | published |
| `execute.what_if/1` | `what-if.v1.schema.json` | published |
| `execute.what_if/2` | `what-if.v2.schema.json` | published |

## Compatibility

The compatibility promise, the version rules and the list of surfaces that carry
them are in [stability.md](stability.md). This page does not restate them. In short,
a published version is not edited, and a breaking change gets a new version.

To find out which version a reader has received, read the `protocol` field of the
JSON document and match it against the table above. The schema file for that
identifier describes the fields that version guarantees.

## Coverage check

`tests/issue_364_schema_coverage.rs` scans `src/**/*.rs` for `execute.NAME/N`
literals and checks each one against the table:

- An identifier with neither a schema file nor an exemption fails the test.
- An exemption whose schema now exists fails the test, so the list stays minimal.
- An exemption that no source file emits fails the test, so stale entries are
  removed.
- Every published schema file under `docs/check-result.schema.json` and
  `docs/schemas/*.json` must parse as JSON and declare Draft 2020-12 `$schema`
  and a `title`; every file under `docs/schemas/*.json` must also declare an
  `https://` `$id`.

Output conformance and rejection of damaged payloads are verified across
`tests/agent_schemas.rs`, `tests/issue_364_protocol_schemas.rs`, and
`tests/issue_364_more_schemas.rs`.

## Not in this change

- No `execute schema` subcommand. The issue proposes one so that an agent can fetch
  the schema for the binary it runs; it is not implemented here.
- The checker in `tests/agent_schemas.rs` is not replaced by an external JSON Schema
  validator crate (the schemas themselves are standard Draft 2020-12 JSON Schema).
