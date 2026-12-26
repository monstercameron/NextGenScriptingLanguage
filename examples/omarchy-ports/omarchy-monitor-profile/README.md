# omarchy-monitor-profile (issue #335)

In-repo thesis-proof program for a reactive dock/monitor profile transition on
Omarchy with debouncing, deterministic fallback, and `try`/`catch` rollback on
failure.

## Files

- `monitor-profile.program`: Execute program accepting `event_json` (`text`),
  `profiles_path` (`text`), optional `dry_run` (`boolean`, default `true`), and
  optional `state_dir` (`text`, default `""`).
- `profiles.json`: Declared monitor profiles (`docked-dual`,
  `external-ultrawide`, `presentation-mirror`, `laptop-mobile`).
- `fault-cases.json`: Synthetic hot-plug and failure-injection corpus covering
  dock attach, ultrawide attach, presentation mirror, undock, partial undock,
  unknown monitor fallback, mid-apply failure rollback, rapid-flap debounce, and
  invalid event rejection.

## Applets used

Every applet call matches a bundled manifest in `manifests/`:

- `json.parse`, `json.has`, `json.stringify`
- `list.make`, `list.append`
- `record.make`, `record.set`
- `text.trim`, `text.lower`, `text.concat`, `text.default_if_empty`
- `number.compare`
- `state.debounce`, `state.value_store` (live mode only; skipped in `dry_run`)
- `hypr.request` (`verb "keyword"`, `option "monitor"`, `dry_run` propagated)
- `omarchy.shell.call` (`target "omarchy.indicators"`, `function "refresh"`, `dry_run` propagated)
- `log.emit` (structured audit record, `dry_run` propagated)

## Output report

The program emits one compact JSON object with deterministic fields:

- `profile`: final active profile (`laptop-mobile` on fallback or rollback)
- `attempted_profile`: profile matched before any failure occurred
- `matched_monitors`: ordered matched connectors (`required_monitors` plus present `optional_monitors`)
- `actions`: ordered transition and rollback actions taken
- `rollback_triggered`: `true` when `catch` executed the `laptop-mobile` rollback path
- `fallback_used`: `true` when no profile matched or rollback occurred
- `debounce_skipped`: `true` when the event fell inside `debounce_window_ms`
- `dry_run`: boolean matching the input
- `status`: one of `applied`, `fallback_applied`, `rolled_back`, `debounced`
- `event`, `audio_sink`, `scale`, `workspaces`, `status_label`, `state_dir`, `state_recorded`, `error`

## Hardware status & limitations

**Live physical Omarchy dock hardware validation is pending external hardware.**
All automated verification in `tests/issue_335_monitor_profile.rs` validates:

1. Parsing and static analysis (`flow::diagnostics::analyze_source`) with zero
   `Error` diagnostics against the bundled manifest registry.
2. `explain` plan generation (`flow::agent::explain::explain_json`).
3. Deterministic evaluation of every case in `fault-cases.json` against
   `profiles.json`, including rollback and debounce behavior.

End-to-end validation against a physical Omarchy session, live Hyprland socket,
real USB-C/Thunderbolt dock hot-plug cycling (100 iterations), latency
measurement, and Omarchy shell indicator rendering remains pending external
hardware and the upstream desktop-live-acceptance / shell prerequisites noted
on issue #335 (#405, #406, #408).
