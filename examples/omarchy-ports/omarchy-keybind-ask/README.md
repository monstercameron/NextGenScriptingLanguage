# Omarchy Keybind Ask (`#382`)

Read-only intent lookup over a user's live Hyprland key bindings JSON snapshot.
It returns **only** a validated binding lookup record
(`found`, `binding_id`, `keys`, `description`, `source`) and never executes a
Hyprland dispatcher or shell command.

## Files

| File | Purpose |
| --- | --- |
| `omarchy-keybind-ask.program` | Execute program implementing Hyprland binding normalization (`modmask`/`mods`, `key`, `description`, `dispatcher`), deterministic lexical fast path, bounded `jev.classify` fallback, allowlist guard, and read-only JSON output |
| `bindings.json` | 28-entry Hyprland bindings snapshot (26 live entries including a user-added VPN bind and a raw `hyprctl binds -j` entry without `id`/`enabled`, plus 2 disabled `enabled: false` entries) |
| `cases.json` | 40-case corpus: 30 intent/lexical queries + 10 adversarial prompt-injection, off-topic, and disabled-binding cases expecting `"none"` |
| `fixtures.json` | Offline `jev.classify` request/response fixtures covering all 40 cases (including rejected non-catalog ID, disabled ID, and below-threshold confidence cases) |

## Inputs

| Input | Type | Default | Description |
| --- | --- | --- | --- |
| `query` | `text` | required | User intent, binding description, key combo, dispatcher name, or alias |
| `bindings_path` | `text` | required | Path to a live Hyprland bindings JSON array |
| `minimum` | `integer` | `85` | Confidence threshold percentage passed to `jev.classify` |
| `fixture` | `text` | `""` | Optional offline fixture file passed to `jev.classify` |

## Routing Order

1. **Snapshot load and guard filtering**: Reads `bindings_path`, hashes the raw
   snapshot with `hash.sha256`, skips entries with `enabled: false`, empty
   `key`/`description`, or reserved `"none"` ID, and assigns deterministic
   `bind-<index>` IDs when an entry omits `id`.
2. **Modifier normalization and privacy**: Uses `mods` when non-empty;
   otherwise decodes Hyprland `modmask` bits (`64` = `SUPER`, `4` = `CTRL`,
   `8` = `ALT`, `1` = `SHIFT`). Builds closed `criteria` values from
   `<keys>: <description>` only, omitting `dispatcher` and `arg` from model
   requests, and caps candidates at `127` bindings plus `"none"` (`128` max).
3. **Deterministic lexical fast path**: Matches normalized query against live
   entries in strict priority order:
   - unambiguous single **exact** match on `id`, `description`, `keys`, or `dispatcher` (`lexical_exact`)
   - unambiguous single **alias** match (`lexical_alias`)
   - unambiguous single **substring** match on `description`, `keys`, `id`, or `dispatcher` (`lexical_substring`)
4. **Bounded model fallback (`jev.classify`)**: Runs only when lexical matching
   does not yield a unique hit and at least one live binding is available.
   Accepts a model label only when `accepted` is `true`, `act` is `true`, the
   label is not `"none"`, and the label is a member of both `criteria` and
   `act_on_ids`. Errors (including offline backends without a fixture) fall back
   safely to `"none"` (`fallback_none`).
5. **Final read-only output**: Verifies `final_id` is either `"none"` or in
   `act_on_ids`, reads `keys` and `description` strictly from the loaded
   snapshot, and emits compact JSON:
   ```json
   {"binding_id":"tiling.toggle_split","description":"Toggle window split","found":true,"keys":"SUPER + J","source":"lexical_exact"}
   ```
   When unmatched, emits `found: false` and `binding_id: "none"`.

## Usage

```sh
execute examples/omarchy-ports/omarchy-keybind-ask/omarchy-keybind-ask.program \
  --input query="hide my notes in a secret pocket" \
  --input bindings_path=examples/omarchy-ports/omarchy-keybind-ask/bindings.json \
  --input fixture=examples/omarchy-ports/omarchy-keybind-ask/fixtures.json
```
