# Omarchy quickstart

This page walks an Omarchy user through a complete Execute workflow for the
desktop: installing Execute, writing a Hyprland toggle `.program`, reviewing it
with `execute check` and `execute explain`, binding it in `hyprland.conf`,
testing it offline with a fake `hyprctl`, installing a theme hook with
`execute shim`, and running a Hyprland event listener as a user service.

Nothing here has been certified on a live Omarchy session. The Omarchy command
ports are checked against fake backends only (see
[the Omarchy ports](../examples/omarchy-ports/README.md)). Where a step still
lacks upstream submission or live-session certification, **Not yet available**
says so explicitly.

## 1. Install

Arch Linux packaging lives in the repository as two PKGBUILDs:

- [`packaging/aur/execute/PKGBUILD`](../packaging/aur/execute/PKGBUILD) — builds from source with Cargo.
- [`packaging/aur/execute-bin/PKGBUILD`](../packaging/aur/execute-bin/PKGBUILD) — installs the prebuilt release archive.

Neither package is submitted to the AUR yet, so there is no `yay` or `paru`
package to install today. See [releases](releases.md) for current packaging
status.

### Option A: Build from source (recommended for `main`)

The latest published release is `v0.9.0-rc.4`; current `main` is `0.9.0-rc.5`
(untagged and unpublished). Features added since `v0.9.0-rc.4` require a
source build. Rust stable 1.89.0 or newer is required:

```sh
git clone https://github.com/monstercameron/NextGenScriptingLanguage.git
cd NextGenScriptingLanguage
cargo build --locked --release --features full
export PATH="$PWD/target/release:$PATH"
execute --version
execute doctor --json
```

Omit `--features full` for the smaller lean build (without the terminal UI,
model helper, live control, remote backend, desktop renderer, debug adapter, or
language server). `execute doctor --json` checks helper binaries, manifests,
state paths, and desktop sockets.

### Option B: Build a local Arch package from the in-repo PKGBUILD

To track the install with `pacman`, render the PKGBUILD for a release tag with
[`tools/aur.py`](../tools/aur.py) and run `makepkg -si` inside the rendered
directory:

```sh
python3 tools/aur.py render --out build/aur --source NextGenScriptingLanguage-VERSION.tar.gz
cd build/aur/execute
makepkg -si
```

For `execute-bin`, pass `--linux-x64` or `--linux-arm64` with the matching
release archive from
[GitHub Releases](https://github.com/monstercameron/NextGenScriptingLanguage/releases)
instead of `--source`. Rendering without archive inputs leaves `sha256sums` as
`SKIP` for local inspection only, and `tools/aur.py` requires the release git
tag to exist unless `--allow-untagged` is passed.

## 2. Write a toggle

Start with a minimal toggle that puts the focused window into or out of
floating mode using Hyprland's `dispatch` applet. Save this as
`toggle-floating.program`:

```program
# Toggle floating mode on the focused window.
run hypr.dispatch with arguments ["togglefloating"]
```

`hypr.dispatch` accepts only a fixed allowlist of non-spawning dispatchers, and
`togglefloating` is on that list. The full allowlist is documented in
[applet contracts](applet-contracts.md) and defined in
[`manifests/core.hypr_dispatch.json`](../manifests/core.hypr_dispatch.json).
A dispatcher outside the allowlist (such as `keyword` or `eval`) is refused
before `hyprctl` starts.

### Read compositor state before toggling

To branch on the current window state, read JSON from `hypr.activewindow`
([`manifests/core.hypr_activewindow.json`](../manifests/core.hypr_activewindow.json))
and extract the field with an RFC 6901 JSON Pointer:

```program
# Read the focused window first, then toggle floating and center when entering float mode.
run hypr.activewindow as active
take boolean at "/floating" from active as is_floating
if is_floating is false
  run hypr.dispatch with arguments ["togglefloating"]
  run hypr.dispatch with arguments ["centerwindow"]
otherwise
  run hypr.dispatch with arguments ["togglefloating"]
```

Both `togglefloating` and `centerwindow` are on the `hypr.dispatch` allowlist.
For a read-only active-window lookup, see
[`examples/desktop/hyprland-clients.program`](../examples/desktop/hyprland-clients.program).

Dispatchers outside the allowlist, such as `keyword` or `eval`, can only be
called directly through `run "hyprctl" with arguments [...]`. The
[workspace layout toggle](../examples/omarchy-rewrites/07-workspace-layout-toggle.program)
uses that form. Direct calls are not restricted by the allowlist, so review
them as ordinary native commands. For an Omarchy bar toggle port that accepts
optional positional arguments, see
[`examples/omarchy-ports/omarchy-toggle-bar/port.program`](../examples/omarchy-ports/omarchy-toggle-bar/port.program).

### Review before running

```sh
execute check toggle-floating.program
execute check toggle-floating.program --json
execute explain toggle-floating.program
execute explain toggle-floating.program --json
execute run toggle-floating.program --what-if
```

- `check` validates syntax, declarations, bindings, and manifest contracts
  without launching any process. `--json` emits machine-readable diagnostics.
- `explain` prints the resolved execution plan, argv, and declared effects of
  each step. `--json` emits the plan as JSON.
- `--what-if` prints the plan and a fingerprint without running anything. Pass
  that fingerprint to `--confirm FINGERPRINT` on a later run (or in a shim or
  keybinding) so only the reviewed plan can execute.

## 3. Bind it in Hyprland

This repository does not yet include a live-session-certified Hyprland key
binding or an Omarchy `uwsm-app` launch wrapper. Running the file directly with
`execute toggle-floating.program` is the tested path.

To bind the toggle in your own `~/.config/hypr/hyprland.conf` (or
`~/.config/hypr/bindings.conf`), use absolute paths for both `execute` and the
`.program` file because Hyprland launches `exec` commands with a minimal
environment where `target/release` or `~/.cargo/bin` may not be on `PATH`:

```conf
bind = SUPER, F, exec, /usr/bin/execute run /home/YOU/.config/omarchy/programs/toggle-floating.program
```

Replace `/usr/bin/execute` with the output of `command -v execute` if you built
from source, and replace `/home/YOU/...` with the real path. To pin the
reviewed plan fingerprint, add `--confirm FINGERPRINT` after the program path:

```conf
bind = SUPER, F, exec, /usr/bin/execute run /home/YOU/.config/omarchy/programs/toggle-floating.program --confirm FINGERPRINT
```

On Linux you can also give the script an executable shebang and run `chmod +x`:

```program
#!/usr/bin/env -S execute --
# Toggle floating mode on the focused window.
run hypr.dispatch with arguments ["togglefloating"]
```

Reload Hyprland after editing your configuration:

```sh
hyprctl reload
```

## 4. Test it with a fake hyprctl

`execute test` runs every `*.test.program` in its own fresh working directory.
Fake tools placed in a `fixtures/bin` directory beside the test are prepended
to `PATH` for that test, so no real compositor is touched. See
[testing programs](guide.md#testing-programs) for the full contract and sidecar
schema.

Create this layout:

```text
tests/
  toggle-floating.test.program
  toggle-floating.test.json
  fixtures/
    bin/
      hyprctl
```

Put a fake `hyprctl` in `tests/fixtures/bin/hyprctl` and mark it executable
(`chmod +x tests/fixtures/bin/hyprctl`). Compare it with the demo fixture
[`examples/demo/fixtures/bin/hyprctl`](../examples/demo/fixtures/bin/hyprctl):

```sh
#!/bin/sh
if [ "$1" = "-j" ] && [ "$2" = "activewindow" ]; then
  printf '%s\n' '{"class":"kitty","floating":false}'
  exit 0
fi
if [ "$1" = "dispatch" ] && [ "$2" = "togglefloating" ]; then
  printf '%s\n' "$*" >> "${EXECUTE_TEST_FIXTURES:-.}/hyprctl.log"
  exit 0
fi
echo "unexpected hyprctl args: $*" >&2
exit 1
```

Save `tests/toggle-floating.test.program`:

```program
# Test toggle-floating.program against tests/fixtures/bin/hyprctl.
run hypr.activewindow as active
take text at "/class" from active as window_class
run hypr.dispatch with arguments ["togglefloating"]
run "printf" with arguments ["toggled %s\n", window_class]
```

Add the optional sidecar `tests/toggle-floating.test.json` (unknown fields are
rejected):

```json
{
  "expect": {
    "status": 0,
    "stdout": "toggled kitty\n"
  }
}
```

Run the test suite:

```sh
execute test tests/
execute test tests/ --json
```

The default output is TAP 13; `--json` emits protocol `execute.test/1`. Every
test must pass for exit status 0. On Unix a fake tool can be a shell script. On
Windows, process creation resolves only `.exe` files on `PATH`, so fake tools
there must be compiled programs.

To compare a ported `.program` byte-for-byte against an upstream Bash script
using fake binaries, use `tools/port_compare.py` (see
[the Omarchy ports](../examples/omarchy-ports/README.md#ports-compared-with-their-bash-originals)).

## 5. Run a hook when the theme changes

Omarchy runs hook scripts from directories such as
`~/.config/omarchy/hooks/theme-set.d/` with `bash FILE`. `execute shim`
generates and manages SHA-256-signed Bash stubs that forward execution to
`execute run`.

Write a hook program and save it as `theme-set.program`. It accepts the theme
name as positional argument 1 (and tolerates any extra arguments the hook
runner passes), then sends a typed IPC call to the Omarchy shell via
[`omarchy.shell.call`](../manifests/core.omarchy_shell_call.json):

```program
# Invoked by ~/.config/omarchy/hooks/theme-set.d/theme-set.sh with the theme name as arg 1.
accept arguments as list of text from arguments # execute-allow: lint.unused_input hook callers may pass extra positional arguments
accept theme_name as text from argument 1
run omarchy.shell.call with target "shell" and function "refresh" and args [theme_name] as reply
take boolean at "/ok" from reply as ok
if ok is false
  run "printf" with arguments ["theme hook failed for %s\n", theme_name]
  run "false"
```

Pass `dry_run true` to `omarchy.shell.call` when you want to validate and frame
the IPC payload without connecting to a socket.

Check, explain, and preview the hook first, then install the managed shim with
`execute shim install` (which creates `--out` if needed and signs the stub with
`Execute-Shim-SHA256`):

```sh
execute check theme-set.program
execute explain theme-set.program
execute run theme-set.program --what-if --input theme_name=tokyo-night
execute shim install "$PWD/theme-set.program" \
  --name theme-set.sh \
  --out ~/.config/omarchy/hooks/theme-set.d \
  --confirm FINGERPRINT \
  --dry-run --json
```

Drop `--dry-run` when the preview looks right. Manage installed shims with:

```sh
execute shim list ~/.config/omarchy/hooks/theme-set.d --json
execute shim verify ~/.config/omarchy/hooks/theme-set.d --json
execute shim uninstall theme-set.sh --out ~/.config/omarchy/hooks/theme-set.d
```

`execute shim install` refuses to overwrite foreign scripts, symlinks,
non-regular files, or tampered shims even with `--force`, and refuses paths or
scripts that callers `source` unless `--allow-sourced` is passed.

Read the [entry-point compatibility](#entry-point-compatibility) table before
relying on a stub. For a full template-rendering and `hyprctl reload` theme
refresh example with repair and resume, see
[`examples/demo/theme-refresh.program`](../examples/demo/theme-refresh.program)
and the
[practical guide](guide.md#cache-work-repair-failures-resume-progress).

## 6. Run a monitor listener as a user service

The desktop example
[`examples/desktop/hyprland-events.program`](../examples/desktop/hyprland-events.program)
listens on Hyprland's event socket:

```program
accept socket_path as text

listen to hypr.socket2 with socket_path socket_path
whenever a line arrives as event
  then "cat"
```

Pass the session socket path as an input:

```sh
execute examples/desktop/hyprland-events.program \
  --input socket_path="$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/.socket2.sock"
```

To decode, filter, or coalesce socket2 events directly without spawning `socat`
— including recorded traces for offline testing — use
[`hypr.events`](../manifests/core.hypr_events.json):

```program
# Decode a recorded Hyprland socket2 event trace offline without a live compositor.
run hypr.events with raw "monitoradded>>DP-1" as result
take text at "/events/0/name" from result as event_name
run "printf" with arguments ["event: %s\n", event_name]
```

To run the listener as a user service, generate the systemd unit and review it.
The command writes the unit definition to standard output and installs nothing:

```sh
execute service generate systemd examples/desktop/hyprland-events.program \
  --name hyprland-events \
  --working-dir "$PWD" \
  --manifest-dir "$PWD/manifests" \
  --input socket_path="$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/.socket2.sock"
```

Save the reviewed output into your user service directory (for example
`~/.config/systemd/user/hyprland-events.service`), then enable it with
`systemctl --user enable --now hyprland-events.service`. The generated unit
restarts on failure and does not allocate a terminal. See
[generate a reviewable service definition](guide.md#generate-a-reviewable-service-definition)
for the exact unit settings.

## Entry-point compatibility

Omarchy runs its scripts in several ways. This table says what a `.program` gets
when `execute shim` replaces the file at each entry point, and what the
repository shows.

The upstream Omarchy scripts are not in this repository. The file
[`docs/omarchy-inventory.json`](omarchy-inventory.json) covers only the direct
files in `bin/`. It says nothing about hooks, migrations or install leaves. So
the caller behaviour in the table comes from the issue that asked for the shim
(#400), unless a row names a file in this repository. No test here runs a stub
under the pinned upstream scripts, so every row is unverified against the real
callers. Hook names other than `battery-low` appear only in the issue text.

| Entry point | How the caller runs the file | Shim outcome | Status |
| --- | --- | --- | --- |
| Hook `battery-low` (`hooks/battery-low.d/`) | `bin/omarchy-battery-low` runs battery-low hooks. The hook runner runs each file with `bash FILE` (per #400). | The stub runs under `bash` and `exec`s `execute run`. | works |
| Hook `font-set` (`hooks/font-set.d/`) | `bash FILE` (per #400). No caller in this repository. | The stub runs under `bash` and `exec`s `execute run`. | works |
| Hook `post-boot` (`hooks/post-boot.d/`) | `bash FILE` (per #400). No caller in this repository. | The stub runs under `bash` and `exec`s `execute run`. | works |
| Hook `post-update` (`hooks/post-update.d/`) | `bash FILE` (per #400). No caller in this repository. | The stub runs under `bash` and `exec`s `execute run`. | works |
| Hook `pre-refresh-pacman` (`hooks/pre-refresh-pacman.d/`) | `bash FILE` (per #400). No caller in this repository. | The stub runs under `bash` and `exec`s `execute run`. | works |
| Hook `theme-set` (`hooks/theme-set.d/`) | `bash FILE` (per #400). No caller in this repository. | The stub runs under `bash` and `exec`s `execute run`. | works |
| Migration `migrations/NNN.sh` | `bash -euo pipefail FILE` (per #400). | `execute shim --name NNN.sh` gives a file with that name. The `-euo pipefail` options apply to the stub's Bash, not to the program. | works |
| `bin/` scripts that run a file with `bash "$..."` (19 per #400, not recounted here) | `bash FILE` on a path inside the Omarchy tree. | A stub at that path is run by `bash`. | works |
| Upstream test files that run `bash "$ROOT/bin/omarchy-..."` (32 per #400, not recounted here) | `bash FILE`. | Same as above. Output must still match the upstream test's expectations, which is not checked here. | works |
| `bin/` scripts that `source` another file | Sourced in the caller's shell. | The stub runs in a child process. Variables, functions and directory changes made by the file do not reach the caller. | cannot work |
| Install leaves under `install/` | Sourced by `run_logged`. No shebang, by design (per #400). | Same as above. | cannot work |
| Any caller that runs the file through its shebang | Kernel runs `#!/usr/bin/env -S execute --` directly. Linux only, and not tested here. | No stub needed. | works |
| `omarchy-hook` and `omarchy-migrate` | Upstream runners use `bash FILE`. | Upstream would have to run files by shebang, or through `execute`, for the stub to be unnecessary. | needs upstream change |
| Install leaves and `source` callers | The caller would have to run each file as a process instead of sourcing it. | Not possible with a stub. | needs upstream change |

Behaviour that applies to every row:

- `execute shim` writes a managed Bash stub (see `src/cli/shim.rs`) with an
  `# Execute-Shim-SHA256: <digest>` header and
  `exec execute run '<absolute path>' [...] -- "$@"`. `exec` replaces the stub's
  process, so the exit status is the program's.
- Optional flags (`--manifest-dir`, `--exec-mode trusted|untrusted`, and
  `--confirm FINGERPRINT`) are embedded directly in the stub command line.
  Without `--confirm`, the stub does not check a reviewed fingerprint.
- Arguments reach the program only through a declared input, such as
  `accept arguments as list of text from arguments`. A program with no such
  declaration refuses any argument (see `parse_cli_arguments` in
  `src/inputs.rs`).
- The stub calls `execute` by name from `PATH`, so the caller's environment
  must include `execute`. A hook or migration run from a minimal service
  environment may need an explicit `PATH` or wrapper.
- The stub hard-codes the program's absolute path. If the program moves,
  regenerate it with `execute shim install --force`.

## Not yet available

- **Installing from the AUR.** The PKGBUILDs exist in `packaging/aur/`, but the
  packages are not submitted to the AUR.
- **A live-certified Hyprland key binding** and an Omarchy `uwsm-app` launch
  line.
- **A repository-shipped theme hook directory** (`theme-set.d`). The directory
  belongs to the Omarchy installation under `~/.config/omarchy/hooks/`.
- **A desktop-VM docs test.** The steps in this page are not run in CI. The
  [desktop acceptance workflow](../.github/workflows/desktop-live-acceptance.yml)
  is a manually started run on a disposable Arch machine and does not execute
  this page.
- **A timed new-user trial.** No trial has been recorded, so the twenty-minute
  target is not measured.

The remaining production gates, including the certified Omarchy desktop run,
are in [production readiness](production-readiness.md).
