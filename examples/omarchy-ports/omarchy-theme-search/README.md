# Omarchy Theme Search (`#388`)

Search Omarchy themes by natural-language description using deterministic
closed-set visual constraint extraction, an optional bounded `jev.classify`
fallback, and deterministic live-catalog filtering/ranking. It returns **only**
validated theme IDs from `themes.json` — never invented theme names or shell
commands.

## Files

| File | Purpose |
| --- | --- |
| `omarchy-theme-search.program` | Execute program implementing word-bounded constraint extraction, deterministic name matching, bounded `jev.classify` fallback, allowlist validation, and top-3 ranking |
| `themes.json` | Theme catalog with 20 Omarchy themes (18 live + 2 guarded-out `enabled: false` entries), including hex palette metadata, computed WCAG contrast ratio, HSL lightness/hue/chroma, closed-set visual traits, and tags |
| `cases.json` | 28-case corpus: 12 constraint-ranking descriptions, 3 name-matching queries, 5 vague descriptions routed through offline `jev.classify` fixtures, and 8 adversarial / fallback queries |
| `fixtures.json` | Offline `jev.classify` request/response fixtures covering all 28 cases (including guarded-out ID, non-catalog hallucinated ID, and below-threshold confidence rejection cases) |

## Inputs

| Input | Type | Default | Description |
| --- | --- | --- | --- |
| `query` | `text` | required | Natural-language description or theme name hint |
| `catalog_path` | `text` | required | Path to the live `themes.json` catalog |
| `minimum` | `integer` | `80` | Confidence percentage threshold passed to `jev.classify` |
| `fixture` | `text` | `""` | Optional offline fixture file passed to `jev.classify` |

## Closed-Set Constraints

- `polarity`: `dark` | `light` | `any` (hard filter when specified)
- `warmth`: `warm` | `cool` | `neutral` | `any`
- `contrast`: `high` | `soft` | `any`
- `accent_hue`: `blue` | `green` | `amber` | `red` | `purple` | `mono` | `any`

## Routing & Ranking Order

1. **Snapshot load & guard filtering**: Reads `catalog_path`, hashes the raw
   catalog with `hash.sha256`, and drops every entry with `enabled: false`,
   empty ID, or reserved `"none"`.
2. **Word-bounded normalization**: Trims, lowercases, replaces non-alphanumeric
   runs with spaces (`text.regex_replace`), and pads with spaces so keyword and
   name checks never false-match inside unrelated words (for example, `"red"`
   never matches `"ignored"`).
3. **Deterministic name matching & constraint extraction**: Checks for a unique
   live theme name match (`name_match`, `+50`) and extracts closed-set visual
   constraints (`polarity: +40`, `warmth: +30`, `contrast: +20`,
   `accent_hue: +25`). Eligible themes are ranked deterministically with
   ascending `id` tie-breaking and capped to the top 3 via `list.top`.
4. **Bounded model fallback (`jev.classify`)**: Runs only when the query is
   non-empty and neither name matching nor keyword constraints matched. Model
   output is accepted only when `accepted` is `true`, `act` is `true`, `label`
   is not `"none"`, `confidence_percent >= minimum`, and `label` is present in
   both `criteria` and `live_ids`. Errors (including offline backends without a
   fixture) fall back safely to the plain picker (`fallback_picker: true`,
   `matches: []`).
5. **Final allowlist check**: Every emitted match ID is re-verified against
   `live_ids` before emitting compact JSON:
   `{ "constraints": {...}, "fallback_picker": false, "matches": [...], "source": "..." }`.

## Usage

```sh
execute examples/omarchy-ports/omarchy-theme-search/omarchy-theme-search.program \
  --input query="dark, warm and low contrast" \
  --input catalog_path=examples/omarchy-ports/omarchy-theme-search/themes.json
```
