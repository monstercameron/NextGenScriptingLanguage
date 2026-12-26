# Omarchy Menu Ask (`#381`)

Natural-language entry point to the Omarchy menu that returns **only** a
validated live menu ID (or `"none"`). It never builds, returns, or executes a
shell command from user or model text.

## Files

| File | Purpose |
| --- | --- |
| `omarchy-menu-ask.program` | Execute program implementing the deterministic lexical fast path, bounded `jev.classify` fallback, allowlist guard, and `omarchy.shell.summon` handoff |
| `menu-items.json` | Closed menu snapshot with 24 live (`enabled: true`) entries and 3 guarded-out (`enabled: false`) entries |
| `cases.json` | 50-case corpus: 40 natural-language queries + 10 prompt-injection / off-topic / guarded-out adversarial phrases |
| `fixtures.json` | Offline `jev.classify` request/response fixtures covering all 50 cases (including rejected hallucinated ID, guarded-out ID, and below-threshold confidence cases) |

## Inputs

| Input | Type | Default | Description |
| --- | --- | --- | --- |
| `query` | `text` | required | User natural-language query |
| `catalog_path` | `text` | required | Path to the live menu JSON snapshot |
| `dry_run` | `boolean` | `false` | Emit `{ "menu_id", "source", "dry_run" }` instead of calling `omarchy.shell.summon` |
| `minimum` | `integer` | `85` | Confidence threshold percentage passed to `jev.classify` |
| `fixture` | `text` | `""` | Optional offline fixture file passed to `jev.classify` |

## Routing Order

1. **Snapshot load and guard filtering**: Reads `catalog_path`, hashes the raw
   snapshot with `hash.sha256`, and drops every entry with `enabled: false` and
   any reserved `"none"` or empty ID.
2. **Deterministic lexical fast path**: Checks normalized query against live
   entries in strict priority order:
   - unambiguous single **exact** match on `id` or `label` (`lexical_exact`)
   - unambiguous single **alias** match (`lexical_alias`)
   - unambiguous single **substring** match on `label`, `id`, or `description` (`lexical_substring`)
3. **Bounded model fallback (`jev.classify`)**: Runs only when lexical matching
   does not yield a unique hit. Passes `criteria` (live entries plus `"none"`),
   `act_on` (live IDs only), and `minimum` (default `85`). Model output is
   accepted only when `accepted` is `true`, `act` is `true`, the label is not
   `"none"`, and the label is a member of both `criteria` and `act_on_ids`.
   Errors (including `EXECUTE_MODELS_OFFLINE` without a fixture) fall back
   safely to `"none"`.
4. **Final allowlist check**: Verifies `final_id` is either `"none"` or present
   in `act_on_ids` before output or IPC.
5. **Output / summon**:
   - `dry_run = true`: prints compact JSON `{ "dry_run": true, "menu_id": "...", "source": "..." }`.
   - `dry_run = false`: calls `omarchy.shell.summon` on `omarchy.menu` with
     `{ "route": "<live-id>" }` (or `{ "search": "<query>" }` for `"none"`).

## Usage

```sh
execute examples/omarchy-ports/omarchy-menu-ask/omarchy-menu-ask.program \
  --input query="make the screen warmer" \
  --input catalog_path=examples/omarchy-ports/omarchy-menu-ask/menu-items.json \
  --input dry_run=true
```
