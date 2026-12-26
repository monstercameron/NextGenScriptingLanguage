# Sourced shell integration contract

Status: contract published; `flow::env_export` supports `sh`, `bash`, `zsh`,
`fish`, `systemd`, `systemd-env-file`, `dotenv`, and `json`. The CLI
(`execute env PROGRAM --format <fmt>`) currently wires `--format bash` only;
passing other formats exits non-zero with `env supports --format bash only`
until `src/main.rs` is updated to dispatch on `ExportFormat`.

This document closes the contract part of issue #404 and the "Sourced shell
integration" gate in [production-readiness.md](production-readiness.md).

## Contract

1. **No parent-process mutation.** Execute programs always run as child
   processes. They never mutate a parent shell's environment variables, shell
   options, aliases, functions, completion table, or working directory (`cwd`).
   There is no sourced Bash emulation.
2. **Explicit opt-in via evaluation or env files.** A caller that wants an
   environment computed by a finite program asks it to emit quoted assignment
   statements and applies them itself:
   ```sh
   eval "$(execute env locale.program --format bash)"
   ```
   ```fish
   execute env locale.program --format fish | source
   ```
   Service managers and applications consume the generated `systemd`,
   `systemd-env-file`, or `dotenv` output directly instead of sourcing Bash.
3. **Direction relative to `env.load`.** `env.load` reads `KEY=VALUE` files
   *into* a program (issue #72). `execute env` / `flow::env_export` goes the
   *other* way: a finite program declaring `produce json` produces a flat JSON
   object of text values, and the exporter renders those values safely for the
   target consumer.
4. **Same execution policy as `execute run`.** Running `execute env` enforces
   the program's `execute-policy` header and refuses agent-authored/untrusted
   programs (which require a capability policy). Triggered programs and
   non-text JSON members are rejected before any export line is printed.
5. **Working directory changes stay shell-side.** An external program cannot
   `cd` its parent shell. Helpers whose purpose is changing the caller's `cwd`
   (such as `zd`, `..`, `ga`, `gd`) remain shell functions or thin shell
   wrappers around a command that prints the target path.

## Export formats and quoting guarantees

Every format validates names and values before emitting output:

- **Names:** must satisfy `is_shell_name`: non-empty ASCII identifier
  `[A-Za-z_][A-Za-z0-9_]*`. Empty strings, leading digits, hyphens (`-f`),
  spaces, `=`, `;`, quotes, newlines, and non-ASCII characters return
  `ExportError::InvalidName`.
- **Values:** NUL bytes (`\0`) are rejected across every format with
  `ExportError::InvalidValue`. Any failing entry aborts formatting before
  output is written.
- **Unset:** formats that cannot represent removing an inherited variable
  (`systemd-env-file` and `dotenv`) return `ExportError::UnsupportedUnset`.

| Format (`ExportFormat`) | `Set` syntax | `Unset` syntax | Quoting / escaping rules |
| --- | --- | --- | --- |
| `sh` (`Sh`) | `export NAME='value'` | `unset NAME` | POSIX single quotes; `'` becomes `'\''`. `$`, `` ` ``, `\`, `"`, newlines, and `;` are literal. |
| `bash` (`Bash`) | `export NAME='value'` | `unset NAME` | Same as `sh`. |
| `zsh` (`Zsh`) | `export NAME='value'` | `unset NAME` | Same as `sh` (single quotes stay literal even under `EXTENDED_GLOB` / `BANG_HIST`). |
| `fish` (`Fish`) | `set -gx NAME 'value'` | `set -e NAME` | Fish single quotes; **both** `\` (`\\`) and `'` (`\'`) are escaped because fish interprets those two escapes inside `'...'`. Every other character is literal. |
| `systemd` (`Systemd`) | `Environment="NAME=value"` | `UnsetEnvironment=NAME` | Double-quoted unit directive; escapes `\`, `"`, `\n`, `\r`, `\t`, doubles `%` to `%%` to disable unit specifier expansion (`%h`, `%u`, `%i`, ...), and encodes other ASCII control chars as `\xHH`. |
| `systemd-env-file` (`SystemdEnvFile`) | `NAME="value"` | *Unsupported* | Double-quoted `EnvironmentFile=` line; escapes `\`, `"`, `\n`, `\r`, `\t`, and other ASCII control chars as `\xHH`. Leaves `%` literal because `EnvironmentFile=` does not expand specifiers. |
| `dotenv` (`Dotenv`) | `NAME=value` or `NAME="value"` | *Unsupported* | Unquoted only for non-empty values in `[A-Za-z0-9_./:@+,-]`. Empty values and all others are double-quoted with `\`, `"`, `\n`, `\r`, `\t`, `$`, and `` ` `` escaped (and other ASCII control chars as `\xHH`). |
| `json` (`Json`) | `{"NAME":"value"}` | `{"NAME":null}` | Valid JSON via `serde_json` (sorted keys, last change for a duplicate key wins, terminated by `\n`). |

### Injection-resistance notes

- **Fish backslash breakout:** reusing POSIX `sh_single_quote` for fish is
  unsafe — a trailing `\` would escape the closing quote and `'\''` fails to
  close cleanly. `fish_single_quote` escapes `\` first and `'` second.
- **Systemd specifier and directive injection:** literal `%u` or `%h` in a unit
  file expands to user metadata, and a raw newline can inject a new directive
  such as `ExecStart=`. `systemd_escape` doubles `%` and escapes all ASCII
  control characters onto a single line.
- **Systemd `environment.d` caveat:** `environment.d(5)` uses `EnvironmentFile=`
  syntax but `systemd-environment-d-generator` also performs `$VAR`/`${VAR}`
  expansion on unquoted and double-quoted values. When generating
  `environment.d` files containing literal `$`, review whether single-quoting
  is required for your target systemd version; `Environment=` unit directives
  do not expand `$VAR`.
- **Dotenv line and expansion injection:** newlines, `#`, whitespace, quotes,
  `$`, and backticks all force double-quoting. Escaping `$` and `` ` `` blocks
  expansion in loaders such as `dotenv-expand`, `python-dotenv`, or `bash`
  sourcing `.env`, and escaping `\n`/`\r` prevents injecting a second
  `KEY=VALUE` line.

### Examples

For `NOTE` = `it's "q" $(id) %h\` + newline + `next`:

```sh
# sh / bash / zsh
export NOTE='it'\''s "q" $(id) %h\
next'
```

```fish
# fish
set -gx NOTE 'it\'s "q" $(id) %h\\
next'
```

```ini
# systemd (unit directive)
Environment="NOTE=it's \"q\" $(id) %%h\\\nnext"

# systemd-env-file
NOTE="it's \"q\" $(id) %h\\\nnext"
```

```dotenv
# dotenv
NOTE="it's \"q\" \$(id) %h\\\nnext"
```

## Omarchy `default/bash/*` classification

Inspected tree: `/usr/share/omarchy/default/bash/` (installed Omarchy
`4.0.0.alpha`, **17 files, 1,280 lines**). Issue #404 originally referenced
896 lines from an earlier upstream revision before `completions`, `shell`, and
expanded `init`/`fns/herdr`/`fns/tmux`.

Categories:

- **Stays shell:** aliases, shell options, readline bindings, completion
  registration, prompt hooks (`PS0`, `PROMPT_COMMAND`), `source`/`eval` cache
  loaders, and helpers that must `cd` the caller shell.
- **Env-producing program:** computes environment variables or `PATH` ordering
  and emits quoted statements via `execute env` (or writes `environment.d` /
  `uwsm` files).
- **Command:** standalone executable/script that does not mutate the caller's
  shell state.

| File | Lines | Classification | Rationale |
| --- | --- | --- | --- |
| `rc` | 1-7 (7) | Stays shell | Loader sourcing `envs`, `shell`, `aliases`, `functions`, `init`, and binding `inputrc` in the interactive shell. |
| `envs` | 1-13 (13) | Env-producing program | Sets `EDITOR`, `SUDO_EDITOR`, `BROWSER`, `BAT_THEME`, `MANROFFOPT`, `MANPAGER` with defaults. |
| `envs` | 15-19 (5) | Stays shell | Idempotency guard (`_OMARCHY_ENV_BOOTSTRAPPED`) sourcing `env-bootstrap`; becomes the `eval` call site for the bootstrap program. |
| `envs` | 21-31 (11) | Env-producing program | SSH/non-login locale fallback: reads `/etc/locale.conf`, defaults `LANG=C.UTF-8`, exports `LANG`, `LANGUAGE`, and 12 `LC_*` variables. |
| `envs` | 33-41 (9) | Env-producing program | Inherits `WAYLAND_DISPLAY` from `systemctl --user show-environment` inside herdr SSH panes when the socket exists. |
| `envs` | 43-46 (4) | Env-producing program | Appends `$HOME/.local/bin` to `PATH` when missing. |
| `env-bootstrap` | 1-5 (5) | Stays shell | Header comment documenting all callers (`/etc/profile.d`, `.bashrc`, `uwsm`, `envs`). |
| `env-bootstrap` | 7-16 (10) | Env-producing program | Reads `/etc/omarchy.conf` and sets `OMARCHY_PATH` (default `/usr/share/omarchy`). |
| `env-bootstrap` | 18-26 (9) | Env-producing program | Prepends `${OMARCHY_PATH%/}/bin` to `PATH` in dev-link mode only. |
| `env-bootstrap` | 28-69 (42) | Env-producing program | Deterministically orders `PATH` (agent-account wrappers, mise shims, `~/.local/bin`, dropping legacy mise wrapper dir). |
| `env-bootstrap` | 71-79 (9) | Env-producing program | Sets `ROCM_PATH` and appends `/opt/rocm/bin` when `/opt/rocm/bin` exists. |
| `env-bootstrap` | 81-82 (2) | Env-producing program | Exports `PATH` and records `_OMARCHY_ENV_BOOTSTRAPPED=1`. |
| `shell` | 1-5 (5) | Stays shell | `shopt -s histappend`, `HISTCONTROL`, `HISTSIZE`, `HISTFILESIZE` (shell history state). |
| `shell` | 7-22 (16) | Stays shell | Lazy `bash-completion` loader registered via `complete -D -F`. |
| `shell` | 24-25 (2) | Stays shell | `set +h` to disable shell command hashing for `mise`. |
| `aliases` | 1-7 (7) | Stays shell | `eza` aliases (`ls`, `lsa`, `lt`, `lta`). |
| `aliases` | 9-13 (5) | Stays shell | `ff` alias (`fzf` preview, kitty-aware). |
| `aliases` | 14-15 (2) | Stays shell | `unalias eff` and `eff()` calling `ff` and `$EDITOR`. |
| `aliases` | 16 (1) | Command | `sff()` file picker + `scp` (inline `fzf` preview if moved out of shell). |
| `aliases` | 18-35 (18) | Stays shell | `alias cd="zd"` and `zd()` zoxide wrapper invoking `builtin cd` (mutates caller `cwd`). |
| `aliases` | 37-39 (3) | Command | `open()` detached `xdg-open` wrapper (no caller-shell mutation). |
| `aliases` | 41-44 (4) | Stays shell | Directory aliases (`..`, `...`, `....`) mutating caller `cwd`. |
| `aliases` | 46-59 (14) | Stays shell | Short interactive tool aliases (`a`, `c`, `cx`, `cy`, `ca`, `d`, `r`, `t`, `h`, `ic`, `ix`, `icx`, `mup`). |
| `aliases` | 60 (1) | Command | `n()` wrapper launching `nvim .` or `nvim "$@"`. |
| `aliases` | 62-66 (5) | Stays shell | Git aliases (`g`, `gcm`, `gcam`, `gcad`). |
| `functions` | 1 (1) | Stays shell | Loops `$OMARCHY_PATH/default/bash/fns/*` and sources each file; shrinks as entries become commands. |
| `init` | 1-12 (12) | Stays shell | `_omarchy_prioritize_agent_accounts_path()` mutating live shell `PATH` after `mise hook-env`. |
| `init` | 14-17 (4) | Stays shell | `_omarchy_starship_now()` using shell builtin `EPOCHREALTIME` and `printf -v`. |
| `init` | 19-41 (23) | Stays shell | `_omarchy_starship_ps2_is_static()` checking `starship.toml` inline for startup speed. |
| `init` | 43-58 (16) | Stays shell | `_omarchy_transform_mise_init()` rewriting `mise activate bash` output. |
| `init` | 60-86 (27) | Stays shell | `_omarchy_transform_starship_init()` rewriting `starship init bash` output. |
| `init` | 88-122 (35) | Stays shell | `_omarchy_source_cached_init()` managing cache file and `source`/`eval` into caller shell. |
| `init` | 124-130 (7) | Stays shell | Evaluates transformed `mise activate bash` and reprioritizes `PATH`. |
| `init` | 132-171 (40) | Stays shell | Stats/caches/evals `starship` and `zoxide` init scripts, then unsets temporary helpers. |
| `init` | 173-179 (7) | Stays shell | Lazy `try()` wrapper that `eval`s `try init` into caller shell. |
| `init` | 181-187 (7) | Stays shell | Sources `/usr/share/fzf/key-bindings.bash`. |
| `init` | 189-198 (10) | Stays shell | `_omarchy_set_title()` and `PS0` terminal-title hook. |
| `init` | 200 (1) | Stays shell | Sources `$OMARCHY_PATH/default/bash/completions`. |
| `completions` | 1-174 (174) | Stays shell | `_omarchy_complete()` reads/writes Bash completion arrays (`COMP_WORDS`, `COMP_CWORD`, `COMPREPLY`). Candidate discovery could optionally move to a helper command. |
| `completions` | 176-180 (5) | Stays shell | Registers `complete -o default -F _omarchy_complete omarchy` and hides `omarchy-*` from initial-word completion. |
| `inputrc` | 1-47 (47) | Stays shell | Readline configuration and keybindings (not Bash script logic). |
| `fns/compression` | 1-2 (2) | Command | `compress()` (`tar -czf`). |
| `fns/compression` | 3 (1) | Stays shell | `alias decompress="tar -xzf"` (could also be a command). |
| `fns/drives` | 1-40 (40) | Command | `iso2sd()` validates ISO/block device, runs `sudo dd` and `sudo eject`. |
| `fns/drives` | 42-77 (36) | Command | `format-drive()` prompts and runs `wipefs`, `dd`, `parted`, `mkfs.exfat`. |
| `fns/herdr` | 1-21 (21) | Command | `_herdr_ratio()`, `_herdr_split()`, `_herdr_tab_rename()` helpers for layout commands. |
| `fns/herdr` | 23-43 (21) | Stays shell | `_herdr_tab_name()` attached to `PROMPT_COMMAND`, tracking live `$PWD`. |
| `fns/herdr` | 45-82 (38) | Command | `hdl()` herdr dev layout launcher. |
| `fns/herdr` | 84-112 (29) | Command | `hds()` herdr dev square layout launcher. |
| `fns/herdr` | 114-151 (38) | Command | `hdlm()` multi-tab herdr dev layout launcher. |
| `fns/herdr` | 153-203 (51) | Command | `hsl()` multi-pane herdr swarm layout launcher. |
| `fns/rsyncing` | 1-21 (21) | Command | `rsw()` starts detached `rsync`/`inotifywait` watcher (`setsid --fork`). |
| `fns/rsyncing` | 23-38 (16) | Command | `lsw()` lists active `rsw-watch` processes from `/proc/*/cmdline`. |
| `fns/rsyncing` | 40-46 (7) | Command | `dsw()` stops active `rsw-watch` process groups. |
| `fns/ssh-port-forwarding` | 1-9 (9) | Command | `fip()` starts `ssh -f -N -L` forwards. |
| `fns/ssh-port-forwarding` | 11-16 (6) | Command | `dip()` stops matching SSH forwards via `pkill`. |
| `fns/ssh-port-forwarding` | 18-20 (3) | Command | `lip()` lists active SSH forwards via `pgrep`. |
| `fns/ssh-reconnect` | 1-40 (40) | Command | `ssh()` interactive wrapper with terminal-mode disarm and reconnect loop (works as a wrapper on `PATH` or shell function). |
| `fns/ssh-reconnect` | 42-46 (5) | Command | `_ssh_disarm()` prints terminal mode reset escape sequences. |
| `fns/ssh-reconnect` | 48-88 (41) | Command | `_ssh_interactive()` parses `ssh` argv and `ssh -G` for `RemoteCommand`. |
| `fns/tmux` | 1-41 (41) | Command | `tdl()` tmux dev layout launcher. |
| `fns/tmux` | 43-76 (34) | Command | `tds()` tmux dev square layout launcher. |
| `fns/tmux` | 78-113 (36) | Command | `tdlm()` multi-window tmux dev layout launcher. |
| `fns/tmux` | 115-150 (36) | Command | `tsl()` multi-pane tmux swarm layout launcher. |
| `fns/worktrees` | 1-16 (16) | Stays shell | `ga()` creates git worktree, runs `mise trust`, and `cd`s the caller shell into it (creation can be a command; `cd` stays shell). |
| `fns/worktrees` | 18-39 (22) | Stays shell | `gd()` confirms removal, `cd`s the caller shell to `../$root`, removes worktree, deletes branch (`cd` stays shell). |

Summary by file count (some files split across categories):

- **Pure env-producing program:** `env-bootstrap` (all executable lines).
- **Mixed (env + shell hook):** `envs`.
- **Pure stays shell:** `rc`, `shell`, `functions`, `init`, `completions`, `inputrc`, `fns/worktrees` (caller `cd`).
- **Mostly stays shell with command-eligible utilities:** `aliases`, `fns/compression`, `fns/herdr` (`PROMPT_COMMAND` stays shell; layout builders become commands).
- **Pure command-eligible:** `fns/drives`, `fns/rsyncing`, `fns/ssh-port-forwarding`, `fns/ssh-reconnect`, `fns/tmux`.

## Implementation and tests

- Library exporter: `src/env_export.rs`
- Unit & format tests: `tests/issue_404_env_export.rs`
- CLI & locale-fallback integration tests: `tests/issue_404_env_command.rs`
