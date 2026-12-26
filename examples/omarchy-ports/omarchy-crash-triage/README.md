# Omarchy Crash Triage (`#386`)

Bounded, read-only crash triage between Omarchy's crash notification toast and
its unattended coding-agent launcher.

## Files

| File | Purpose |
| --- | --- |
| `omarchy-crash-triage.program` | Execute program that redacts and bounds crash evidence, runs deterministic crash-signature detection first, falls back to bounded `jev.classify`, and emits a read-only JSON triage packet |
| `detectors.json` | Priority-ordered deterministic crash signatures plus the closed `jev.classify` category allowlist |
| `cases.json` | 17 synthetic crash cases covering all deterministic signatures, model-fallback categories, secret-bearing logs, prompt-injection logs, and a fail-closed redaction case |
| `fixtures.json` | Offline `jev.classify` responses for the fallback and adversarial cases (including hallucinated non-catalog labels and below-threshold confidence) |

## Inputs

| Input | Type | Default | Description |
| --- | --- | --- | --- |
| `crash_log` | `text` | required | Raw `coredumpctl` / journal crash evidence |
| `redact_literals` | `list of text` | `[]` | Exact caller-supplied values (hostnames, SSIDs, secret strings) to mask via `redact.text` |
| `minimum` | `integer` | `85` | Confidence percentage threshold passed to `jev.classify` |
| `fixture` | `text` | `""` | Optional offline fixture file passed to `jev.classify` |

## Safety Flow

1. **Redaction & bounding first**: Runs `redact.text` with `include_map: false`
   and `require_clean: true` inside a fail-closed `try`/`catch` block. If
   redaction cannot prove cleanliness, the program replaces evidence with
   `[redaction-failed-evidence-withheld]` and emits `source: "redaction_failed"`,
   `category: "unknown"`, `handoff: "needs-human-handoff"`. Next,
   `text.regex_replace` scrubs `/home/...`, `/Users/...`, `/root/...`,
   `/tmp/...` paths, `host=`/`hostname=` fields, and secret key-value arguments;
   `text.truncate` bounds the evidence to 4096 characters; `hash.sha256` digests
   the redacted evidence.
   Pass bare hostnames (e.g. from syslog headers) in `redact_literals` so
   `redact.text` masks every occurrence before classification or emission.
2. **Deterministic signatures first** (no model call):
   - `oom-killed`
   - `sigsegv-null-deref`
   - `sigabrt-assert`
   - `missing-shared-library`
   - `gpu-wayland-compositor`
   - `permission-sandbox-denial`
3. **Bounded model fallback (`jev.classify`)**: Invoked only when all
   deterministic detectors miss. Uses closed `criteria` (the 6 deterministic
   categories plus `post-update-regression`, `third-party-extension`,
   `config-triggered`, `upstream-bug`, `unknown`, and `needs-human-handoff`),
   `act_on` excluding `unknown`, and confidence gating via `minimum`.
   Hallucinated labels, below-threshold confidence, or backend errors fall back
   safely to `category: "unknown"` and `handoff: "needs-human-handoff"`.
4. **Read-only hand-off packet**: Emits compact JSON with `read_only: true`,
   `auto_approve: false`, `destructive_actions_allowed: false`, and
   `agent_launch: "explicit-click-only"`. Model output is data only and is
   never executed or interpolated into a command.

## Usage

```sh
execute examples/omarchy-ports/omarchy-crash-triage/omarchy-crash-triage.program \
  --input crash_log="PID: 18421 Signal: 11 (SEGV) Segmentation fault" \
  --input redact_literals='["cam-thinkpad-lab"]' \
  --input minimum=85
```
