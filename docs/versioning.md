# Language versioning (`execute 1`, `execute 2`, and `execute migrate`)

This document specifies Execute's language versioning policy, the planned
semantic changes bundled into `execute 2`, and the contract for mechanical
migration with `execute migrate` (tracking issue #511).

It complements:

- [language.md](language.md#language-version) — current `execute 1` syntax and behavior
- [grammar.md](grammar.md) — EBNF-style syntax index
- [stability.md](stability.md) — compatibility promise levels across Execute surfaces

> [!NOTE]
> The current build (`0.9.0-rc.5`) implements **only `execute 1`**. Both
> `execute 2` and the `execute migrate` CLI subcommand are **specified here and
> not yet implemented**.

## Current implementation audit

The following facts describe the parser and front ends as currently shipped:

- **Implemented constant.** `flow::parser::LANGUAGE_VERSION` is `1` (`u32`) in
  `src/parser.rs`.
- **Header syntax and checks.** `take_language_version` inspects the first
  logical statement after stripping an optional leading UTF-8 BOM, blank lines,
  and `#` comments:
  - Must have zero indentation (`indent == 0`).
  - Must have exactly two ASCII-whitespace-separated words: `execute` and
    ASCII digits with no leading zeroes (`execute 01` and `execute 00` are
    rejected).
  - Negative numbers, `+1`, floats, quoted strings, extra tokens, and
    non-digit versions fail with
    `malformed language version marker; expected \`execute <ASCII digits>\` as the first statement`.
  - Values outside `u32` range fail with
    `language version "..." is outside the supported numeric range`.
  - Any valid `u32` other than `LANGUAGE_VERSION` (`1`) fails with
    `program declares language version N, but this execute implements version 1; upgrade execute or remove the marker to use version 1`.
  - Trailing `#` comments on the `execute 1` line are stripped before parsing
    and accepted.
- **Keyword reservation.** `execute` is included in `STATEMENT_KEYWORDS`, so
  `execute:` cannot be used as a step label.
- **Misplaced markers.** Any `execute` statement after declarations (`accept`,
  `produce`), after executable statements, duplicated after an initial
  `execute 1`, labelled (e.g., `v: execute 1`), or nested inside `if`, `try`,
  loops, trigger bodies, or `define a program named` bodies fails with
  `the \`execute N\` version marker must be the first statement`.
- **AST persistence.** `Program` in `src/ast.rs` does not yet store a
  `language_version` field. The parser strips the `execute 1` line during
  parsing, and `execute inspect` / `execute explain --json` emit the compiled
  `LANGUAGE_VERSION` constant as `language_version`.
- **Diagnostic recovery.** `parse_collecting_errors` runs
  `take_language_version` before statement parsing, so a bad version marker
  halts the pass and returns `program: None` with the version error on its
  source line.

### Support across `.program` file forms

| File form | Module | Recognizer handles `execute 1` | Parser handles `execute N` |
| --- | --- | --- | --- |
| Finite and trigger programs | `src/parser.rs` | N/A (default parser) | Yes (`execute 1` only; rejects others and misplaced markers) |
| Graph programs | `src/graph/syntax.rs` | Yes (`is_graph` calls `take_language_version`) | Yes (`parse_detailed` calls `take_language_version` and rejects later `execute`) |
| Stream programs | `src/stream.rs` | No (`is_stream` does not skip `execute N`) | No (`normalize` rejects `execute 1` as `expected \`stream from <applet>\``) |
| Screen programs | `src/ui/syntax.rs` | No (`is_screen` does not skip `execute N`) | No (`parse_detailed` rejects `execute 1` as `unknown screen declaration`) |

Multi-version support requires bringing `src/stream.rs` and `src/ui/syntax.rs`
onto the same `take_language_version` front end as finite and graph programs.

## Versioning policy

The `execute N` marker is an explicit declaration of language semantics.

### Changes that require a new language version

Increment `N` whenever a change alters the meaning of an already accepted
program, including:

1. Changing what a valid program prints to stdout or stderr (for example,
   implicit output suppression for bound values).
2. Changing exit status, failure classification, or control-flow behavior for
   an already accepted construct.
3. Removing previously accepted syntax, keywords, or spellings without keeping
   them accepted under the prior version.
4. Changing static checking rules so that a previously accepted valid program
   is now rejected as an error (not merely warned).

### Changes that do not require a new language version

Keep the current version for strictly additive or compatible changes:

1. Adding new statements, optional clauses, or input/output/extraction types
   that were previously parse errors (for example, `produce`, or new `take`
   types).
2. Adding new applets or optional manifest fields without changing existing
   applet behavior.
3. Bug fixes that bring runtime behavior into agreement with the documented
   contract.
4. Adding opt-in CLI flags or machine-protocol fields under a separate
   protocol schema version.
5. Adding non-fatal lint warnings (such as `check.bound_output_withheld` or
   `lint.version_unmarked`) that do not change program execution.

## `execute 1` vs `execute 2`

`execute 2` bundles the semantic changes whose decisions alter existing valid
programs. Programs marked `execute 1` retain version-1 semantics when run by a
runtime that supports both versions.

| Area | `execute 1` | `execute 2` | Related issue |
| --- | --- | --- | --- |
| Bound values as implicit output | Final or last-evaluated bound values retain legacy version-1 behavior. Static analysis emits the `check.bound_output_withheld` warning where a final bound value is withheld. | Bound values never become implicit stdout. Producing stdout requires an unbound step such as `use value NAME`, `then encode NAME as json`, or a native command without a binding. | #366 |
| Unconsumed native output inside bodies | Control-flow bodies (such as loops and branches) keep version-1 replacement/accumulation behavior where scripts rely on it. | Unconsumed native stdout inside bodies streams instead of replacing a retained intermediate pipeline value. | #461 |
| Invocation suffix ordering | Suffixes on `run`/`then`/`pipe to` must follow canonical order: `as`, `and discard stderr`, `and timeout`, `and keep status as`, `and keep result as`, `and keep secret`, `and cache`, `and retry`. Out-of-order suffixes fail with `parse.suffix_order` (with automated reorder suggestion via `suffix_order_fix`). | Suffix families may appear in any relative order (option 1 of #475); duplicate families and invalid combinations (e.g., `and cache` with `and retry`, `and keep secret` without `as`) remain errors. | #475 |
| Deprecated spellings and applet forms | Accepted with deprecation warnings once marked `deprecated` / `replaced_by` in manifests. | Removed or rejected unless an explicit compatibility alias is declared. | #498 |
| Unmarked files (no `execute N` header) | Treated as version 1 with no warning today. | Treated as version 1 during the deprecation window with a `lint.version_unmarked` warning; after the deprecation window closes, unmarked files default to the newest language version. | #511 |

### Preserved invariants across versions

The following rules remain unchanged between `execute 1` and `execute 2`:

- The `execute N` marker, when present, must be the first non-comment,
  unindented statement with ASCII digits and no leading zeroes.
- `execute` remains reserved in `STATEMENT_KEYWORDS` and cannot label a step.
- Strings remain JSON-escaped, with no shell expansion or interpolation.
- Indentation uses spaces only; tabs are rejected.
- `execute inspect` and `execute explain --json` report the effective version
  as `language_version`.
- Unknown future versions (`N` greater than the runtime's newest supported
  version) are rejected before execution with the upgrade message.

### Unmarked-file transition

1. **Phase A (current, `0.9.x`).** Only `execute 1` is implemented. Unmarked
   files are version 1 with no warning.
2. **Phase B (`execute 2` opt-in).** Both `execute 1` and `execute 2` are
   accepted. Unmarked files keep version-1 semantics and emit a warning
   (`lint.version_unmarked`, proposed) suggesting `execute 1` to pin or
   `execute migrate --to 2` to upgrade.
3. **Phase C (default flip, post-deprecation).** After the deprecation period
   (announced in [CHANGELOG.md](../CHANGELOG.md)), unmarked files default to
   `execute 2`. Programs requiring legacy semantics must explicitly begin with
   `execute 1`.

## Required runtime and AST changes for `execute 2`

When implementing `execute 2`, the runtime and parser should:

1. Store `language_version: u32` on `Program` (and corresponding structs for
   graphs, streams, and screens), defaulting to `1` for unmarked sources during
   Phases A and B.
2. Return the parsed version from `take_language_version` instead of discarding
   it, and accept `1..=LATEST_LANGUAGE_VERSION` (rejecting `0` and values above
   `LATEST_LANGUAGE_VERSION`).
3. Report the program's effective `language_version` (not a hardcoded constant)
   in `execute inspect` and `execute explain --json`, and include it in
   checkpoint compatibility metadata where resume behavior depends on version
   semantics.
4. Reuse `take_language_version` in `src/stream.rs` and `src/ui/syntax.rs` so
   all four `.program` forms accept and enforce the header uniformly.
5. Add the `lint.version_unmarked` warning code to `src/diagnostics.rs` when
   Phase B begins.

## Mechanical migration: `execute migrate`

`execute migrate` upgrades a program from an older language version to a newer
one using deterministic, semantics-preserving source edits.

### Proposed CLI interface

```text
execute migrate FILE [--to VERSION] [--check] [--json]
```

| Option | Behavior |
| --- | --- |
| `FILE` | Path to a `.program` file. |
| `--to VERSION` | Target language version (defaults to the newest implemented version, `2`). Must be supported by the build and `>=` the source version. |
| `--check` | Read-only mode: do not modify `FILE`. Print proposed edits/diagnostics and exit non-zero if changes or blocking errors are found; exit `0` if already at `--to` with no changes required. |
| `--json` | Emit a machine-readable report (versioned under a new `docs/schemas/` schema when implemented) containing `source_version`, `target_version`, `applied_rewrites`, `refusals`, `changed`, and `explain_diff`. |

When `--check` is omitted and no refusal occurs, `execute migrate` writes the
updated file atomically (using the same temp-file-and-rename mechanism as
other writers in this repository). If any refusal occurs, the file is left
untouched and the command exits non-zero.

### Deterministic rewrites (`1` -> `2`)

1. **Version marker.**
   - Replace an existing `execute 1` header with `execute 2`.
   - For unmarked files, prepend `execute 2` as the first statement (after any
     leading UTF-8 BOM and comment headers such as `# execute-policy:` or
     `# execute-description:`).
2. **Remove output-suppression workarounds (#366).**
   - Remove trailing no-op statements whose sole purpose was suppressing leaked
     bound values in `execute 1`, specifically `text.concat with parts [""]`
     and equivalent empty-output `printf` tails, when static analysis confirms
     they have no binding, no status/result capture, no side effects, and no
     subsequent consumer.
3. **Canonicalize invocation suffixes (#475).**
   - Where existing source text uses out-of-order invocation suffixes that the
     parser's `suffix_order_fix` can reorder cleanly without changing binding
     distinctness or semantics, rewrite them into canonical order.
4. **Replace deprecated forms (#498).**
   - For applets or spellings whose manifest declares a mechanical
     `replaced_by` mapping with identical behavior and parameter types, rewrite
     the call site to the canonical form.

### Refusal rules (fail closed)

`execute migrate` must **never guess** when a rewrite might alter observable
behavior. It refuses to rewrite, leaves the file untouched, and reports the
line number and reason when:

1. **Ambiguous implicit stdout (#366).** A program depends on a final bound
   value becoming implicit stdout, and the migrator cannot prove whether the
   author intended to emit it (`use value NAME` / `then encode NAME as json`)
   or keep it internal.
2. **Body output replacement (#461).** A loop or branch relies on version-1
   replacement of unconsumed native output rather than streaming it.
3. **Non-equivalent deprecation.** A deprecated applet or form has no
   behavior-preserving `replaced_by` rewrite.
4. **Unsupported file form.** The file uses a stream or screen form whose
   parser does not yet accept `execute 2`.
5. **Unparseable source or invalid target.** The input fails to parse or check
   under its current version, or `--to` names an unsupported or older version.

### Verification contract

Before committing any migrated output, `execute migrate` must:

1. Parse and statically check the original source under its source version.
2. Apply the rewrites to an in-memory copy preserving comments, blank lines, and
   unrelated formatting.
3. Parse and statically check the migrated source under `--to`.
4. Compare `explain --json` before and after migration. The two plans must
   agree on all steps, effects, capabilities, inputs, outputs, and bindings,
   except for explicitly documented migration differences:
   - `language_version` changes from `1` to `2`.
   - Removed no-op workaround steps disappear from `steps`.
   - Canonicalized suffix ordering or `replaced_by` applet names reflect the
     rewrite rule applied.
   If any unexpected difference appears, refuse the migration and report it.

## Acceptance criteria (from #511)

- A version-1 program whose output depends on #366 executes identically under
  `execute 1` and, after `execute migrate`, under `execute 2`.
- Workarounds such as `text.concat with parts [""]` in Omarchy ports are
  removed cleanly by `execute migrate`.
- `explain --json` before and after migration agrees except for the documented
  differences.
- Parser compatibility tests in `tests/issue_511_language_versioning.rs` lock
  in current `execute 1` acceptance, unsupported-version rejection, placement
  rules, and the stream/screen front-end gaps until unified.
