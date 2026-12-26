# Execute Quickshell Desktop Renderers

This directory ships two QML renderers that speak Execute's versioned desktop
protocol (`execute.renderer`, v1 and v2):

- `shell.qml`: standalone `ShellRoot` renderer retained for non-Omarchy
  Quickshell users and host protocol tests. Embedded directly by
  `src/desktop.rs`.
- `ExecuteBridge.qml` + `plugin.json`: Omarchy shell plugin (`execute.bridge`)
  that runs inside Omarchy's existing long-lived `omarchy-shell` process as a
  `service`, `bar-widget`, `panel`, and `overlay` (`keepLoaded: true`).

## Omarchy Plugin Architecture

`ExecuteBridge.qml` stays strictly generic — application data, formatting,
workflow decisions, and command execution remain in `.program` applets.

- **Theme binding**: binds live colors, radius, typography, spacing, and motion
  durations to `qs.Commons.Color` and `qs.Commons.Style` so theme switches apply
  without restarting or re-negotiating.
- **Surfaces**:
  - `service`: hosts `IpcHandler` and mounts protocol v2 layer-shell `surface`
    widgets as `PanelWindow`s (`WlrLayershell`).
  - `bar-widget`: renders bar-eligible widgets (`text`, `button`, `label`,
    `icon`, `progress`, `toggle`) in a compact horizontal strip.
  - `panel` / `overlay`: renders mounted non-surface widgets inside a
    theme-styled popup frame.
- **Protocol v1/v2 & NDJSON IPC**:
  - Commands: `negotiate`, `instantiate`, `patch`, `destroy`, `poll_events`,
    `ack_events`.
  - Components: `text`, `button`, `surface`, `row`, `column`, `label`, `icon`,
    `image`, `progress`, `slider`, `list`, `toggle`.
  - Signals: `clicked`, `changed`, `activated`, `selection_changed`, `toggled`.
  - IPC functions on target `execute.bridge`: `request(frame)`,
    `requestStream(ndjson)`, `reset()`, and `status()`.
  - Negotiated `body.renderer` remains `"quickshell-qml"` for compatibility with
    `docs/schemas/desktop-v2.schema.json`.
- **Safety & lifecycle**:
  - Enforces UTF-8 byte limits (`maxFrameBytes`, default 1 MiB), widget count
    (`maxWidgets`, default 256), event queue bounds (`maxQueuedEvents`, default
    256), and NDJSON batch limits.
  - Rejects generation rollbacks within the same session, resets all models and
    event cursors when a new session or higher generation connects, and requires
    monotonic revisions on mutations and exact revision matches on event
    poll/ack.
  - Drops stale widget signals whose `sourceRevision` no longer matches the
    active widget revision.
  - Sets `textFormat: Text.PlainText` on every `Text` element, restricts `image`
    sources to local paths / `file://` / `image://`, and never uses `eval`,
    `Qt.createQmlObject`, or `Quickshell.execDetached`.
  - Cleans up all models, buffers, and protocol state on `Component.onDestruction`.

## Installing Into Omarchy

Omarchy discovers user plugins under `~/.config/omarchy/plugins/<plugin-id>/`
with a `manifest.json` file (checked in here as `plugin.json`):

```bash
mkdir -p ~/.config/omarchy/plugins/execute.bridge
cp desktop/quickshell/plugin.json ~/.config/omarchy/plugins/execute.bridge/manifest.json
cp desktop/quickshell/ExecuteBridge.qml ~/.config/omarchy/plugins/execute.bridge/ExecuteBridge.qml
omarchy plugin validate ~/.config/omarchy/plugins/execute.bridge
omarchy bar put execute.bridge --section right
```

Reloading plugins in a running shell:

```bash
omarchy-shell shell reloadPlugins
```

## Uninstalling

Removing the plugin directory leaves no files behind:

```bash
rm -rf ~/.config/omarchy/plugins/execute.bridge
```

## Verification Scope

In-repo tests cover manifest schema, protocol v1/v2 parity, NDJSON framing
helpers, theme bindings, UI safety invariants, and standalone `shell.qml`
contract preservation:

- `tests/issue_406_quickshell_bridge.rs`
- `tests/issue_408_desktop_components.rs`
- `tests/desktop_protocol.rs` (mock protocol tests under `--features desktop`)

Live Wayland and Omarchy desktop VM acceptance remains tracked in issue #406
(with #405 and #408).
