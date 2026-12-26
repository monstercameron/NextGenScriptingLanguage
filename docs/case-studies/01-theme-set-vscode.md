# Case Study 1: Migrating `omarchy-theme-set-vscode` from Bash/`sed` to structural JSONC and CAS

`omarchy-theme-set-vscode` synchronizes the active Omarchy theme across up to
four editors (VS Code, VS Code Insiders, VSCodium, and Cursor). It is the
largest complete Bash-to-Execute rewrite in this repository, pinned to an exact
upstream MIT-licensed commit and tested side-by-side against the untouched Bash
original with isolated fake `HOME` directories and editor doubles.

> **Evidence boundary:** All verification uses isolated temporary `HOME`
> directories, fake editor/toggle/presence binaries, and real `jq`/coreutils.
> No live VS Code, VSCodium, or Cursor desktop session was executed.

## Repository files and provenance

| Role | Path | Measured size |
| --- | --- | --- |
| Pinned upstream Bash script | [`tests/fixtures/omarchy-rewrites/10-theme-set-vscode/upstream/bin/omarchy-theme-set-vscode`](../../tests/fixtures/omarchy-rewrites/10-theme-set-vscode/upstream/bin/omarchy-theme-set-vscode) | **153 lines** |
| Upstream provenance & SHA-256 | [`tests/fixtures/omarchy-rewrites/10-theme-set-vscode/provenance.json`](../../tests/fixtures/omarchy-rewrites/10-theme-set-vscode/provenance.json) | 15 lines (`c668141e9c42b13c80c9ca4ea108e11708c5e8a5`, MIT) |
| Execute rewrite | [`examples/omarchy-rewrites/10-theme-set-vscode.program`](../../examples/omarchy-rewrites/10-theme-set-vscode.program) | **382 lines** total (358 non-comment per [migrating-from-bash.md](../migrating-from-bash.md)) |
| Acceptance test suite | [`tests/omarchy_rewrites/test_10_vscode_theme.py`](../../tests/omarchy_rewrites/test_10_vscode_theme.py) | **448 lines** |
| Fixture notes & commands | [`tests/fixtures/omarchy-rewrites/10-theme-set-vscode/README.md`](../../tests/fixtures/omarchy-rewrites/10-theme-set-vscode/README.md) | 31 lines |

## Before and after comparison

| Dimension | Before (Bash, 153 lines) | After (Execute, 382 lines) |
| --- | --- | --- |
| Line count (total) | 153 lines | 382 lines (**2.50x**) |
| `settings.json` (JSONC) edit | Regex `sed -i --follow-symlinks -E` | `fs.snapshot` + `jsonc.set` / `jsonc.remove` with compare-and-swap and stable lock |
| Concurrent `extensions.json` write | `jq ... >"$tmp"` then blind `mv "$tmp" "$extensions_file"` | `fs.snapshot` → `json.filter` / `json.set` → `fs.write_atomic` using `expected_content_hash` |
| Empty `.obsolete` cleanup | Unchecked `rm -f "$obsolete_file"` | Regular file: single-file CAS `fs.transaction` with retained checksummed journal; symlink: `fs.unlink_checked` without following target |
| Non-empty `.obsolete` symlink | `mv "$tmp" "$obsolete_file"` | `fs.write_atomic` with `symlink_policy "replace"` (referent preserved) |
| Theme name with `"`, `\`, tab, LF | Dropped by regex `^[^[:cntrl:]"\]+$` | Validated as JSON string and JSON-escaped directly into JSONC |
| Cursor executable path | Hardcoded `/usr/bin/cursor` | Declared input `cursor_command` with default `"/usr/bin/cursor"` |
| Error reporting | `2>/dev/null`, `>/dev/null 2>&1`, unchecked `mv` | Explicit `and keep status as ...` routing to `report_failure` warnings on stderr |
| Helper structure | 3 Bash functions with implicit globals | 7 `define a program named ...` helpers with explicit typed `accept` inputs |
| Residual shell/external tools | `jq`, `sed`, `grep`, `mktemp`, `ln`, `mkdir`, `rm`, `mv`, `dirname`, `basename` | Still calls `jq` (for `.obsolete` key removal/counting, pretty-printing, extension-id regex), `grep -Fxq --`, `sed` absent, `awk` (stderr warning helper), `mktemp`, `ln`, `mkdir`, `rm`, `test`, `printf` |

## Before and after code

### 1. Updating `workbench.colorTheme` in JSONC settings

**Before** (`upstream/bin/omarchy-theme-set-vscode`, lines 131–145):

```bash
    # settings.json is JSONC: comments and trailing commas are legal there and
    # common in practice, so it's edited in place rather than round-tripped
    # through a strict JSON parser that would reject it and reformat the rest.
    local escaped=${theme_name//&/\\&}
    escaped=${escaped//|/\\|}

    if ! grep -q '"workbench.colorTheme"' "$settings_path"; then
      sed -i --follow-symlinks -E '0,/\{/{s/\{/{\ "workbench.colorTheme": "",/}' "$settings_path"
    fi

    sed -i --follow-symlinks -E \
      "s|(\"workbench.colorTheme\"[[:space:]]*:[[:space:]]*\")[^\"]*(\")|\1$escaped\2|" \
      "$settings_path"
  elif [[ -f $settings_path ]]; then
    sed -i --follow-symlinks -E 's/\"workbench\.colorTheme\"[[:space:]]*:[^,}]*,?//' "$settings_path"
```

The Bash version cannot tell whether `"workbench.colorTheme"` appears inside a
`//` comment, inside a nested object, or twice at the root object. It also
depends on GNU `sed -i --follow-symlinks`, and escapes only `&` and `|` rather
than JSON string escapes or malformed input.

**After** (verbatim `report_failure` and `update_setting` from
`examples/omarchy-rewrites/10-theme-set-vscode.program`, with a standalone call
so this block parses on its own):

```program
define a program named report_failure
  accept operation as text
  accept path as text
  accept status as integer
  run "printf" with arguments ["Warning: %s failed for %s (status %s)\n", operation, path, status]
  then "awk" with arguments ["{ print > \"/dev/stderr\" }"]

define a program named update_setting
  accept path as text
  accept theme_name as json
  run fs.snapshot with path path as settings_snapshot and keep status as snapshot_status
  if snapshot_status is 0
    take text at "/value/content_hash" from settings_snapshot as expected_hash
    run json.stringify with value theme_name as encoded_theme_name
    if encoded_theme_name is "\"\""
      run jsonc.remove with path path and expected_content_hash expected_hash and symlink_policy "preserve" and permissions_policy "preserve" and key "workbench.colorTheme" and keep status as mutation_status
    otherwise
      run jsonc.set with path path and expected_content_hash expected_hash and symlink_policy "preserve" and permissions_policy "preserve" and key "workbench.colorTheme" and value theme_name and keep status as mutation_status
    if mutation_status is not 0
      run program report_failure with operation "JSONC theme setting update" and path path and status mutation_status
  otherwise
    run program report_failure with operation "settings snapshot" and path path and status snapshot_status

accept settings_path as text
accept theme_name as json
run program update_setting with path settings_path and theme_name theme_name
```

### 2. Atomic compare-and-swap writes vs blind temp-file rename

**Before** (`upstream/bin/omarchy-theme-set-vscode`, lines 33–56):

```bash
  tmp=$(mktemp)
  if jq \
    --arg id "$GENERATED_EXTENSION_ID" \
    --arg version "$GENERATED_EXTENSION_VERSION" \
    --arg fs_path "$ext_dir" \
    --arg external "file://$ext_dir" \
    --arg relative "$relative" \
    'map(select(.identifier.id != $id)) + [{
      identifier: { id: $id },
      version: $version,
      location: {
        "$mid": 1,
        fsPath: $fs_path,
        external: $external,
        path: $fs_path,
        scheme: "file"
      },
      relativeLocation: $relative
    }]' \
    "$extensions_file" >"$tmp"; then
    mv "$tmp" "$extensions_file"
  else
    rm -f "$tmp"
  fi
```

If another process (for example, VS Code installing an extension) updates
`extensions.json` between `jq` reading the file and `mv` replacing it, the Bash
script silently overwrites the concurrent writer's entry.

**After** (verbatim `report_failure`, `write_if_missing`, and `save_text_atomic`
from `examples/omarchy-rewrites/10-theme-set-vscode.program`, with a standalone
call):

```program
define a program named report_failure
  accept operation as text
  accept path as text
  accept status as integer
  run "printf" with arguments ["Warning: %s failed for %s (status %s)\n", operation, path, status]
  then "awk" with arguments ["{ print > \"/dev/stderr\" }"]

define a program named write_if_missing
  accept path as text
  accept content as text
  run fs.write_atomic with path path and expected_content_hash "missing" and symlink_policy "preserve" and permissions_policy "preserve" and content content as write_result and keep status as write_status
  if write_status is not 0
    run program report_failure with operation "atomic file creation" and path path and status write_status

define a program named save_text_atomic
  accept path as text
  accept content as text
  run fs.snapshot with path path as prior_snapshot and keep status as snapshot_status
  if snapshot_status is 0
    take text at "/value/content_hash" from prior_snapshot as expected_hash
    run fs.write_atomic with path path and expected_content_hash expected_hash and symlink_policy "preserve" and permissions_policy "preserve" and content content as write_result and keep status as write_status
    if write_status is not 0
      run program report_failure with operation "atomic file update" and path path and status write_status
  otherwise
    take text at "/outcome" from prior_snapshot as outcome
    if outcome is "absence"
      run fs.write_atomic with path path and expected_content_hash "missing" and symlink_policy "preserve" and permissions_policy "preserve" and content content as write_result and keep status as write_status
      if write_status is not 0
        run program report_failure with operation "atomic file creation" and path path and status write_status
    otherwise
      run program report_failure with operation "atomic file snapshot" and path path and status snapshot_status

accept target_path as text
accept target_content as text
run program save_text_atomic with path target_path and content target_content
```

`register_generated` applies the same snapshot-hash CAS contract to
`extensions.json` and `.obsolete`: the hash captured by `fs.snapshot` is passed
to `fs.write_atomic` (or `fs.transaction` for empty regular `.obsolete` files).

### 3. Explicit CLI inputs and compatibility exit status

The final four lines of the upstream Bash script hardcode `/usr/bin/cursor` and
implicitly exit `1` when the last toggle is skipped because `! omarchy-toggle-enabled ...`
evaluates to false. The Execute rewrite declares `cursor_command` as an input
and preserves the skip-all exit status explicitly (lines 346–350 and 375–382 of
`10-theme-set-vscode.program`, adapted with `run "printf"` in place of the full
`set_editor_theme` helper):

```program
accept home as text from public environment "HOME"
accept ignored_arguments as list of text from arguments
accept cursor_command as text with default "/usr/bin/cursor"
run "omarchy-toggle-enabled" with arguments ["skip-cursor-theme-changes"] and keep status as skip_cursor
if skip_cursor is not 0
  run "printf" with arguments ["sync cursor via %s for %s\n", cursor_command, home]
otherwise
  run "false"
```

## Failure modes prevented

Each failure mode below has a direct paired regression test in
[`tests/omarchy_rewrites/test_10_vscode_theme.py`](../../tests/omarchy_rewrites/test_10_vscode_theme.py):

| Failure mode | Test in `test_10_vscode_theme.py` | Bash behavior | Execute behavior |
| --- | --- | --- | --- |
| Lost update on concurrent `extensions.json` write | `test_registry_snapshot_conflict_preserves_concurrent_writer` | Overwrites `concurrent.extension` with stale `jq` output | CAS conflict detected; warning reported on stderr; `concurrent.extension` preserved |
| Comment-only or nested `workbench.colorTheme` fooled regex | `test_insertion_removal_and_symlink_preserve_jsonc`, `test_jsonc_root_duplicates_comment_only_and_nested_keys` | `grep` matches comments/nested keys; `sed` corrupts or misses root duplicate | Structural JSONC parser edits active root key only; comments, trailing commas, and nested objects survive |
| Malformed JSONC rewritten destructively | `test_malformed_jsonc_is_reported_and_left_unchanged` | `sed` still runs against broken text | Reported via `report_failure`; file left byte-for-byte unchanged |
| Valid theme names containing `"`, `\`, `\t`, `\n` | `test_jsonc_theme_names_preserve_valid_json_strings` | Dropped by Bash regex | Stored as properly JSON-escaped string literals |
| Non-string descriptor `/name` (e.g. `null`) | `test_non_string_theme_name_is_reported_and_routes_as_empty` | Silently treated as empty by `jq -r '.name // empty'` | Reported (`JSON property must be a string`) and routed as empty |
| `.obsolete` symlink target clobbered or unlinked ambiguously | `test_empty_obsolete_symlink_is_unlinked_without_following_target`, `test_nonempty_obsolete_symlink_is_atomically_replaced` | Unchecked `rm -f` / `mv` | `fs.unlink_checked` verifies snapshot before unlinking; non-empty symlink uses `fs.write_atomic` with `symlink_policy "replace"` |
| Silent swallowed list/install/presence errors | `test_list_failure_and_suppressed_diagnostic_gap`, `test_install_failure_is_reported_but_theme_setting_continues`, `test_editor_presence_error_is_reported_and_editor_is_skipped` | `2>/dev/null` hides list failure; `>/dev/null 2>&1` hides install failure | Warning emitted to stderr while preserving upstream continuation ordering; presence exit `8` is distinguished from absence exit `1` |
| Leading-dash extension id parsed as `grep` flag | `test_jsonc_theme_names_preserve_valid_json_strings` | `grep -Fxq "$extension"` without `--` | `grep -Fxq -- extension` treats leading dashes as data |
| Unaudited deletion of empty regular `.obsolete` | `test_generated_packages_registration_obsolete_and_types` | Direct `rm -f` with no journal | Single-file CAS `fs.transaction` writes a SHA-256-checksummed `committed` journal under `$HOME/.local/state/execute/transactions/` |

## `explain`, checkpoint, and recovery behavior

- Static checking resolves all declared inputs (`home`, `ignored_arguments`,
  `cursor_command`) and every applet boundary (`fs.snapshot`, `fs.write_atomic`,
  `fs.transaction`, `fs.unlink_checked`, `json.*`, `jsonc.set`, `jsonc.remove`,
  `omarchy.editor-list`, `omarchy.editor-install`) without invoking any editor.
- **Scope of atomicity and recovery:** Each individual file mutation uses
  snapshot-hash CAS (`fs.write_atomic`, `jsonc.set`, `jsonc.remove`), and empty
  regular `.obsolete` deletion uses a one-file `fs.transaction` journal. Those
  journals **do not** wrap the whole multi-editor loop or roll back external
  editor CLI side effects (`--install-extension`). Partial progress across
  multiple editors is handled by continuing per editor and reporting each
  failure to stderr, matching the upstream script's ordering.
- This rewrite is verified with the paired Python oracle rather than a
  `--checkpoint`/`--resume` harness.

## Honest effort, tradeoffs, and what remains awkward

- **2.50x verbosity.** The Execute port is 382 lines vs 153 lines of Bash. Most
  of the extra length is explicit status checking, snapshot-before-write CAS
  plumbing, and structured JSON construction that Bash delegates to implicit
  globals and unchecked pipes.
- **Not yet `jq`-free.** `jq` is still called for `.obsolete` key removal and
  length checks, pretty-formatting `extensions.json`, and extension-id regex
  validation (`^[a-zA-Z0-9._-]+$`).
- **Awkward nullable JSON probing.** `read_json_string_property` has to run
  `json.get` twice — once with `and keep status as property_status` to detect
  absence (exit 1) and once to bind the output — because `json.get` has no
  nullable return value.
- **No direct stderr print statement.** `report_failure` formats warnings with
  `printf` and pipes into `awk '{ print > "/dev/stderr" }'` to avoid a shell.
- **New on-disk state artifacts.** JSONC mutations leave `.execute-applet.lock`
  sidecar files on disk by design, and committed `fs.transaction` journals
  accumulate under `$HOME/.local/state/execute/transactions/` with no automatic
  retention or garbage-collection policy yet.
- **Intentional minor behavioral differences.** Formatting and object-key order
  in `extensions.json` can differ from the Bash output; malformed JSONC files
  are left untouched rather than mangled; warnings appear on stderr where Bash
  was silent.
- **Upstream regex quirk preserved.** The extension-id regex still accepts
  `--flag` to preserve upstream matching semantics; only `grep` protects itself
  with `--`.
- **No live editor certification.** Passing `test_10_vscode_theme.py` verifies
  semantics against owned mocks and real `jq`/coreutils, not actual VS Code,
  VSCodium, or Cursor installations.
