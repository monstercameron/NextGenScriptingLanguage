# Omarchy Plugin Review (`#387`)

Deterministic capability inventory and bounded diff review for Omarchy shell
plugin installs and updates.

> **Static floor disclaimer:** Static scanning is a deterministic **floor** on
> findings, not a guarantee of safety. Obfuscation or dynamically constructed
> strings can evade lexical checks.

## Files

| File | Purpose |
| --- | --- |
| `omarchy-plugin-review.program` | Execute program running deterministic capability detection, update delta analysis, optional bounded `jev.classify` risk review with monotonicity enforcement, and structured decision output |
| `capabilities.json` | Canonical capability definitions, detector needles, ordered risk tiers, `--yes` gate flags, and monotonicity policy |
| `fixtures/01-clean-ui-widget.qml` | Benign UI-only bar clock widget (`safe-ui-only` / `approve-ui-only`) |
| `fixtures/02-system-reader-widget.qml` | Read-only system widget using `FileView`, `Quickshell.env`, and `DBus` (`read-only-system` / `confirm-capabilities`) |
| `fixtures/03-network-process-plugin.qml` | Weather/status widget using `XMLHttpRequest`, `https://`, `Process`, and `Quickshell.execDetached` (`exec-or-network` / `confirm-capabilities`) |
| `fixtures/04-hostile-sudo-obfuscated.qml` | Synthetic hostile plugin with prompt-injection comment, `sudo `, `Qt.createQmlObject`, `eval(`, `atob(`, and `~/.ssh/id_rsa` (`privileged-or-obfuscated` / `reject-or-manual-audit`) |
| `fixtures/05-upgrade-prev.qml` | Clean UI-only badge baseline before update |
| `fixtures/05-upgrade-next.qml` | Updated badge adding `Quickshell.Io`, `Process`, `curl`, and `https://` |
| `fixtures/05-upgrade-diff.patch` | Unified diff showing the added process and network capabilities |
| `fixtures/jev-classify-downgrade-attempt.json` | Offline model fixture attempting to downgrade a risky plugin to `safe-ui-only` at 99% confidence (blocked by monotonicity) |
| `fixtures/jev-classify-upgrade-high.json` | Offline model fixture escalating risk upward to `privileged-or-obfuscated` at 92% confidence (permitted) |
| `fixtures/jev-classify-low-confidence.json` | Offline model fixture below threshold (`accepted: false`, ignored) |
| `fixtures/expected-cases.json` | Expected inventories, risk floors, deltas, `--yes` gate outcomes, and review decisions for offline tests |

## Inputs

| Input | Type | Default | Description |
| --- | --- | --- | --- |
| `plugin_source` | `text` | required | QML/JS plugin source text to scan |
| `previous_source` | `text` | `""` | Optional prior plugin source for update delta computation |
| `minimum` | `integer` | `85` | Confidence threshold percentage passed to `jev.classify` |
| `fixture` | `text` | `""` | Optional offline fixture file for bounded `jev.classify` review |

## Risk Tiers & Monotonicity

| Rank | Risk tier | Review decision |
| --- | --- | --- |
| `0` | `safe-ui-only` | `approve-ui-only` |
| `1` | `read-only-system` | `confirm-capabilities` |
| `2` | `exec-or-network` | `confirm-capabilities` |
| `3` | `privileged-or-obfuscated` | `reject-or-manual-audit` |

The deterministic scanner always computes `deterministic_risk_floor` first.
When `jev.classify` is invoked via `fixture`, its accepted label can only
**keep or escalate** the risk tier (`effective_risk_tier >= deterministic_risk_floor`).
Any attempt to downgrade sets `model_downgrade_blocked: true` and preserves the
deterministic floor.

## Usage

```sh
execute examples/omarchy-ports/omarchy-plugin-review/omarchy-plugin-review.program \
  --input plugin_source="$(cat examples/omarchy-ports/omarchy-plugin-review/fixtures/04-hostile-sudo-obfuscated.qml)" \
  --input fixture=examples/omarchy-ports/omarchy-plugin-review/fixtures/jev-classify-downgrade-attempt.json
```
