# Reusable Typed Helper Modules for Omarchy

Each subdirectory under `examples/omarchy-rewrites/helpers/` contains a typed
Execute 1 helper module (`helper.program`) backed exclusively by in-process
Execute applets (zero `bash` or external command spawns) alongside a
deterministic `cases.json` fixture specification.

| Helper | Omarchy command | Native applets |
| --- | --- | --- |
| `cmd-present` | `omarchy-cmd-present` (alias: `omarchy-cmd-missing`) | `exec.require` |
| `desktop-default-browser` | `omarchy-default-browser` | `desktop.default_for`, `desktop.set_default`, `json.get` |
| `hw-intel` | `omarchy-hw-intel` | `sys.gpus` |
| `hw-laptop` | `omarchy-hw-laptop` | `sys.match` |
| `hw-match` | `omarchy-hw-match` | `sys.match` |
| `hw-nvidia` | `omarchy-hw-nvidia` | `sys.gpus` |
| `hw-platform` | `omarchy-hw-platform` | `sys.match`, `json.get` |
| `hw-x86` | `omarchy-hw-x86` | `sys.match` |
| `power-present` | `omarchy-power-present` | `text.default_if_empty`, `fs.test`, `fs.list`, `json.map`, `path.join`, `fs.read`, `text.trim` |
| `restart-required` | `omarchy-restart-required` | `system.restart_required` |
| `state-flag` | `omarchy-state` | `text.default_if_empty`, `state.flag_set`, `state.flag_clear`, `state.flag_is_set`, `state.flag_list` |
| `state-toggle` | `omarchy-toggle` (alias: `omarchy-toggle-enabled`) | `text.default_if_empty`, `state.toggle`, `state.flag_set`, `state.flag_clear`, `state.flag_is_set` |

`tools/omarchy_port_report.py` discovers these modules automatically (via
`--helpers`, defaulting to this directory) and reports helper-module port
coverage alongside the internal helper ranking.
