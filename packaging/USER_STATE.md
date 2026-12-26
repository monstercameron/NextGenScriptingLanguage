# Per-user state inventory

This document lists every per-user and opt-in state path that Execute reads or writes outside installed package files, the compatibility rules across upgrades and downgrades, and how to perform a clean uninstall or full state purge.

For package installation and verification instructions, see [Releases and installation](../docs/releases.md#uninstall-and-per-user-state).

## Summary inventory

Package managers (`pacman`, `apt`, `dnf`) and release archives manage only program binaries, helper sidecars, manifests, completions, man pages, editor grammar files, and docs. None of the paths below belong to a package, so upgrading or removing the package leaves them untouched.

| Category | Default Unix path | Windows path | Mode | Defined in | Survives upgrade | Removed by uninstall | Removed by `--purge` |
| --- | --- | --- | --- | --- | --- | --- | --- |
| Configuration | None by default (optional flags only) | None by default | User-managed | Caller CLI flags | Yes | No | No (user-owned) |
| Data | None by default (catalog ships under `/usr/share/execute/manifests` or `<archive>/manifests`) | None by default | Package-managed | [package.py](../tools/package.py) | Replaced by package | Yes (package files) | N/A |
| State root | `$XDG_STATE_HOME/execute/` (if absolute), else `~/.local/state/execute/` | `%LOCALAPPDATA%\execute\` | `0700` dir | [what_if_key.rs](../src/agent/what_if_key.rs), [state.rs](../src/applets/state.rs) | Yes | No | Yes |
| What-if / checkpoint key | `<state root>/what-if.key` | `%LOCALAPPDATA%\execute\what-if.key` | `0600` regular file, 32 bytes | [what_if_key.rs](../src/agent/what_if_key.rs) | Yes | No | Yes (back up first) |
| Named state flags | `<state root>/flags/<name>` (sibling `.<name>~lock`) | `%LOCALAPPDATA%\execute\flags\<name>` | `0700` dir / `0600` file | [named_state.rs](../src/named_state.rs) | Yes | No | Yes |
| Named state values | `<state root>/values/<name>` (max 1 MiB UTF-8) | `%LOCALAPPDATA%\execute\values\<name>` | `0700` dir / `0600` file | [named_state.rs](../src/named_state.rs) | Yes | No | Yes |
| Named state debounce | `<state root>/debounce/<name>` (max 32-byte ms decimal) | `%LOCALAPPDATA%\execute\debounce\<name>` | `0700` dir / `0600` file | [named_state.rs](../src/named_state.rs) | Yes | No | Yes |
| System named state (`scope: "system"`) | `/var/lib/<namespace>` (default namespace `execute`) | `%ProgramData%\<namespace>` | Admin-managed | [named_state.rs](../src/named_state.rs), [state.rs](../src/applets/state.rs) | Yes | No | No (system scope) |
| Cache | None by default (explicit `--cache-dir DIR` per run) | None by default | Caller-managed | [doctor.rs](../src/doctor.rs) | Yes | No | Only if passed explicitly |
| Daemon runtime socket | `$XDG_RUNTIME_DIR/execute-<uid>/daemon.sock` (temp dir if unset/empty) | Unsupported | `0700` dir, owned socket | [daemon.rs](../src/agent/daemon.rs) | Stale daemon must restart | No | Yes |
| Daemon PID file | None (`execute daemon serve` writes no PID file) | Unsupported | N/A | [daemon.rs](../src/agent/daemon.rs) | N/A | N/A | N/A |
| Named lock directory | `$XDG_RUNTIME_DIR/execute-locks-<uid>/<name>.lock` (temp dir if unset/relative) | `<temp>\execute-locks\<name>.lock` | `0700` dir | [instance.rs](../src/agent/instance.rs) | Yes | No | Yes |
| Ephemeral renderer assets | `$XDG_RUNTIME_DIR/execute-renderer-<pid>-<suffix>/shell.qml` | Unsupported | `0700` dir, private file | [desktop.rs](../src/desktop.rs) | Ephemeral (removed on exit) | N/A | Removed on exit |
| Checkpoints | None by default (explicit directory per run) | Explicit directory per run | `0700` dir / `0600` files | [checkpoint.rs](../src/runtime/checkpoint.rs), [checkpoint-format.md](../docs/internals/checkpoint-format.md) | Yes (versioned) | No | Only if passed explicitly |
| Schedule / `run-parts` state | None by default (explicit `--once STATE_DIR`) | Explicit directory | Caller-managed | [run_parts.rs](../src/run_parts.rs) | Yes | No | Only if passed explicitly |
| Flatpak sandbox data | `~/.var/app/io.github.monstercameron.Execute/` | N/A | Flatpak-managed | Flatpak runtime | Yes | No (`flatpak uninstall` keeps it) | Managed by Flatpak (`--delete-data`) |

## Detailed notes by category

### Configuration and data

Execute does not create or read a default `~/.config/execute/` or `~/.local/share/execute/` directory. Capability policies, manifest overrides (`--manifest-dir`), and program inputs are supplied explicitly on the command line or via environment variables. Desktop integrations (such as Omarchy hooks under `~/.config/omarchy/hooks/` or plugins under `~/.config/omarchy/plugins/`) belong to those desktop environments and are never removed by Execute package uninstalls or purges.

The shipped applet catalog is read-only package data placed at `/usr/share/execute/manifests/` (system packages) or `<archive>/manifests/` (release archives).

### State directory and `what-if.key`

`execute` resolves its per-user state root via `XDG_STATE_HOME` when it is an absolute path, otherwise `~/.local/state` (or `%LOCALAPPDATA%` on Windows), followed by the namespace subdirectory (`execute` by default). See [what_if_key.rs](../src/agent/what_if_key.rs) and [named_state.rs](../src/named_state.rs).

- `what-if.key` is a 32-byte random HMAC-SHA256 key created on first use. On Unix it must be a regular file (not a symlink) owned by the current user with no group or other permission bits (`0600`). It is used to compute keyed digests of environment-sourced inputs in reviews and checkpoints.
- `flags/`, `values/`, and `debounce/` store named state for the `state.*` applets. Mutating calls create missing directories with mode `0700` and files with mode `0600`, refusing symbolic links (or Windows reparse points). Flag and debounce operations serialize concurrent callers via sibling `.<name>~lock` files.
- `state.*` calls using `scope: "system"` resolve to `/var/lib/<namespace>` (Unix) or `%ProgramData%\<namespace>` (Windows) and are outside per-user cleanup.

### Cache directory

Execute creates no default cache directory under `$XDG_CACHE_HOME`. Any cache directory is explicitly passed via `--cache-dir` for a run, as checked by [doctor.rs](../src/doctor.rs). Delete only a cache directory you created for that purpose.

### Runtime sockets, daemon PID tracking, and locks

- **Daemon socket (`daemon.sock`)**: `execute daemon serve` binds `$XDG_RUNTIME_DIR/execute-<uid>/daemon.sock` (falling back to the system temporary directory when `XDG_RUNTIME_DIR` is unset or empty). The parent directory must be owned by the effective user and private (`0700`). Both clients and the daemon check peer UID ownership before exchanging messages.
- **No daemon PID file**: `execute daemon serve` does **not** write a PID file. Liveness, active run counts, executable SHA-256, executable metadata, and `started_unix_ms` are reported over `daemon.sock` by `execute daemon status [--socket PATH]` (protocol `execute.daemon/1`), and shutdown is performed by `execute daemon stop [--socket PATH]`. If an external supervisor (such as systemd) writes a PID file, that file is owned by the supervisor.
- **Named locks**: `execute` stores named lock files at `$XDG_RUNTIME_DIR/execute-locks-<uid>/<name>.lock` (or `<temp>/execute-locks-<uid>/<name>.lock` when `XDG_RUNTIME_DIR` is unset or relative; `<temp>\execute-locks\<name>.lock` on Windows). Lock handles are close-on-exec and released by the OS on exit.
- **Ephemeral renderer assets**: The Quickshell renderer writes `shell.qml` inside `$XDG_RUNTIME_DIR/execute-renderer-<pid>-<suffix>/` (requiring a private, canonical, non-symlink absolute `XDG_RUNTIME_DIR`) and removes the directory when dropped on exit.

### Checkpoints

Checkpoint directories are chosen explicitly by the caller and have no default location. They hold private execution state (`0700` directories, `0600` files) and reject symlink leaves with `O_NOFOLLOW`:

- `journal.json`: checksummed journal envelope (versioned; see compatibility rules below).
- `completed.jsonl`: append-only log of completed nodes (journal versions 3–6).
- `elements.jsonl`: append-only per-element log for `for each` and `parallel for each` nodes (journal versions 4–6).
- `graph.jsonl`: append-only log of completed graph nodes (graph journal versions 5–6).
- `resolutions.jsonl`: append-only operator resolution log written by `execute checkpoint resolve` (record version 1; see [Resolutions log](../docs/internals/checkpoint-format.md#resolutions-log)).
- `blobs/`: content-addressed serialized execution state blobs.
- `lock`: exclusive advisory writer lock file.

See [Checkpoint format internals](../docs/internals/checkpoint-format.md#journal-versions) for full durability and layout details.

### Schedule / `run-parts` state

`execute run-parts DIR --once STATE_DIR` records completed entries in an explicitly supplied `STATE_DIR` ([run_parts.rs](../src/run_parts.rs)):

- `state.json`: maps scoped entry keys (`once`, `boot`, `instance`, or `always`) to SHA-256 hashes of completed files.
- `state.lock`: exclusive advisory lock file serializing concurrent `run-parts` invocations against the same `STATE_DIR`.

## Compatibility across upgrades and downgrades

| State artifact | Current write format | Read compatibility | Upgrade / downgrade rule |
| --- | --- | --- | --- |
| Program checkpoint journal | Version `6` | Versions `1`–`6` | Upgrading migrates older journals on load. A newer journal is **refused** by older binaries; finish or resolve active checkpoints before downgrading. |
| Graph checkpoint journal | Version `6` | Versions `5`–`6` | Program and graph journals refuse each other. Older binaries without v5/v6 support refuse the checkpoint. |
| Checkpoint `resolutions.jsonl` | Version `1` | Version `1` | Unknown resolution record versions are refused. |
| `what-if.key` | 32 raw random bytes (unversioned) | Unversioned | **Keep the same file across upgrades.** Resume refuses to generate a replacement key for checkpoints with keyed inputs. Back up `what-if.key` together with checkpoints. |
| Named state (`flags/`, `values/`, `debounce/`) | Plain files | Unversioned | Preserved across upgrades; inspect or delete individual entries with `state.*` applets. |
| Daemon IPC (`execute.daemon/1`) | Version + binary SHA-256 + metadata | Exact build match required | Upgraded clients refuse to forward to a running daemon from an older build or replaced binary. Run `execute daemon stop` and restart `execute daemon serve` after upgrading. |
| `run-parts` `state.json` | JSON map (key + SHA-256) | Same schema | Preserved across upgrades; modified entries are reported as `changed` and not rerun automatically. |

## Uninstall and optional `--purge` cleanup

### Standard uninstall (preserves per-user state)

```sh
sudo pacman -Rns execute-bin   # or: execute (Arch Linux)
sudo apt remove execute        # Debian / Ubuntu
sudo dnf remove execute        # Fedora / RHEL family
flatpak uninstall --user io.github.monstercameron.Execute
```

For release archives or Windows zip installs, delete the extracted `execute-VERSION` directory. Standard uninstall removes package binaries, sidecars, manifests, completions, man pages, editor grammar, and docs, while keeping all per-user state intact.

### Full state purge (`--purge`)

Before removing per-user state:

1. Stop any running daemon: `execute daemon stop`.
2. Finish or archive any active checkpoint directories you still need.
3. Back up `what-if.key` if you may resume archived checkpoints that record keyed inputs.

Then remove the documented Execute-owned per-user directories (adjusting paths if `XDG_STATE_HOME` or `XDG_RUNTIME_DIR` is customized):

```sh
# Stop daemon first
execute daemon stop || true

# Per-user state (contains what-if.key, flags/, values/, debounce/)
rm -rf "${XDG_STATE_HOME:-$HOME/.local/state}/execute"

# Runtime socket and named lock directories
rm -rf "${XDG_RUNTIME_DIR:-/tmp}/execute-$(id -u)" \
       "${XDG_RUNTIME_DIR:-/tmp}/execute-locks-$(id -u)"
```

Remove any caller-chosen `--checkpoint-dir`, `--cache-dir`, or `run-parts --once STATE_DIR` directories separately once no process is using them. For Flatpak data, pass `--delete-data` to `flatpak uninstall --user`.

## Automated lifecycle verification

The lifecycle harness [install_lifecycle_test.py](install_lifecycle_test.py) tests binary installation, version checks, per-user state and configuration preservation across upgrades, checkpoint journal version compatibility, clean package removal, and optional `--purge` state cleanup across the `arch`, `ubuntu`, `debian`, `fedora`, and `tarball` profiles (including container plans for `ubuntu-22.04`, `ubuntu-24.04`, `ubuntu-26.04`, `debian-12`, `debian-13`, `fedora`, and pinned `arch`):

```sh
python3 packaging/install_lifecycle_test.py \
  --profile ubuntu \
  --archive-old dist/execute-VERSION-linux-x64.tar.gz \
  --archive-new dist/execute-VERSION-linux-x64.tar.gz \
  --old-version VERSION \
  --new-version VERSION \
  --purge \
  --json
```

Use `execute doctor` to inspect an installation's binaries, bundled manifest index, home directory, state directory permissions, and desktop runtime directory settings.
