# omarchy-refresh-config (issue #385)

Bounded three-way config merge workflow for Omarchy configuration files.

## Design

1. **Deterministic three-way merge (`flow::merge3::merge`)**:
   - Single-side changes are resolved deterministically without a model call.
   - Identical changes on both sides keep the user's lines.
   - Divergent changes on both sides are emitted as `Human` hunks between conflict markers.
   - Hard invariant: every composed line comes from the user file, the new default, or one of
     the three conflict markers (`is_composed_from`).
2. **Bounded classification (`HunkClassification`, `jev.classify`)**:
   - Conflicting hunks use a closed label enum (`keep-user`, `take-default`, `human`).
   - Minimum confidence threshold is **85** (`DEFAULT_CONFIDENCE_THRESHOLD`). Any confidence
     below `85`, unrecognized label, `accepted: false`, or failure falls back to `HumanReview`.
   - Extra fields returned by a model (such as suggested replacement text) are ignored by
     construction (`HunkClassification::from_model_response`).
3. **Allowlist & path safety (`AllowlistedConfigPath`)**:
   - Refuses empty paths, parent traversal (`..`), paths outside the configured root,
     paths not in the explicit allowlist, and symbolic links at the root or any segment below it.
4. **Staged validation, backup, and atomic replace (`SafeMergePlan`)**:
   - Refuses to apply any merge with unresolved human conflicts.
   - Writes merged output to a sibling temp file, runs an optional validator hook
     (for example `luac -p`, JSON via `validate_json_file`, or a TOML check), writes a
     `<file>.bak` backup atomically, preserves file permissions, and atomically renames the
     staged file into place only when validation succeeds.
   - On validator failure, the staged file is removed, no backup is created, and the original
     configuration file is left untouched.

## Fixture pairs (`fixtures/`)

| # | Directory | Config path | Scenario | Expected decisions |
| --- | --- | --- | --- | --- |
| 01 | `01-hyprland-bindings-user-add` | `hypr/bindings.lua` | User adds a custom binding | `KeepUser` |
| 02 | `02-hyprland-monitor-default-update` | `hypr/hyprland.lua` | Default updates monitor scale | `TakeDefault` |
| 03 | `03-hyprland-sunset-same-change` | `hypr/hyprsunset.conf` | Both sides make the same change | `KeepUser` |
| 04 | `04-hyprland-bindings-conflict` | `hypr/bindings.lua` | Both sides change `SUPER, T` differently | `Human` |
| 05 | `05-alacritty-font-and-scrollback` | `alacritty/alacritty.toml` | Disjoint user and default edits | `KeepUser`, `TakeDefault` |
| 06 | `06-ghostty-theme-default-update` | `ghostty/config` | Default updates theme and cursor | `TakeDefault` |
| 07 | `07-foot-user-deletes-line` | `foot/foot.ini` | User deletes a section setting | `KeepUser` |
| 08 | `08-waybar-default-appends-module` | `waybar/config.json` | Default appends a JSON module | `TakeDefault` |
| 09 | `09-starship-unchanged` | `starship.toml` | All three inputs identical | *(none)* |
| 10 | `10-waybar-style-insert-conflict` | `waybar/style.css` | Both sides insert different rules at same spot | `Human` |
| 11 | `11-mako-no-base-conflict` | `mako/config` | Unknown (empty) base with divergent files | `Human` |
| 12 | `12-hyprland-mixed-conflict-and-user-add` | `hypr/hyprland.lua` | One conflicting hunk plus one user-only addition | `Human`, `KeepUser` |

Each fixture directory holds `base.<ext>`, `user.<ext>`, `default.<ext>`, and `expected.json`.
Conflict cases also include a `classification.json` fixture with closed-enum fields plus an
extra injected field proving the composer ignores non-schema output.

## Files

- `refresh-config.program` — Execute program classifying a conflicting hunk offline via
  `jev.classify` with `minimum 85` and explicit config path allowlisting.
- `fixtures/` — 12 realistic Omarchy config-pair fixtures.

## Tests

Covered by `tests/issue_385_merge3.rs`:

- Three-way merges and provenance checks for all 12 fixture pairs.
- Confidence threshold gating (`< 85 -> HumanReview`, `>= 85` accepted, extra fields ignored).
- `AllowlistedConfigPath` refusals (`..`, outside root, unlisted path, symlinks).
- `SafeMergePlan::apply_with_backup_and_validate` success, backup, conflict refusal,
  and validator-failure rollback leaving the original file untouched.
- Parse validation of `refresh-config.program` via `flow::parser::parse`.
