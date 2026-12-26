# Desktop and server recipe book

Twenty-seven short, runnable Execute recipes for common desktop and server jobs. Every
recipe exists both as a standalone `.program` file in this directory and as a runnable
`program` block below, validated against the bundled applet manifests in
[`manifests/`](../../manifests/).

## Quick index

| Category | Recipe | Purpose |
| --- | --- | --- |
| Desktop | [desktop-active-window.program](desktop-active-window.program) | Print the focused Hyprland window's class and title |
| Desktop | [desktop-brightness-osd.program](desktop-brightness-osd.program) | Raise or lower screen brightness with an OSD indicator |
| Desktop | [desktop-check-updates.program](desktop-check-updates.program) | Check for pending Arch package updates |
| Desktop | [desktop-confirm-action.program](desktop-confirm-action.program) | Prompt for confirmation with `gum` |
| Desktop | [desktop-default-app.program](desktop-default-app.program) | Look up the default application for a MIME type |
| Desktop | [desktop-focus-window.program](desktop-focus-window.program) | Focus a Hyprland window by selector |
| Desktop | [desktop-list-monitors.program](desktop-list-monitors.program) | List connected Hyprland monitors as JSON |
| Desktop | [desktop-list-workspaces.program](desktop-list-workspaces.program) | List active Hyprland workspaces as JSON |
| Desktop | [desktop-notify-message.program](desktop-notify-message.program) | Send a low-urgency desktop notification |
| Desktop | [desktop-pacman-query.program](desktop-pacman-query.program) | Report whether an Arch package is installed |
| Desktop | [desktop-user-service-status.program](desktop-user-service-status.program) | Report whether a systemd user unit is active |
| Desktop | [desktop-volume-osd.program](desktop-volume-osd.program) | Show the volume on-screen display |
| Server | [server-backup-archive.program](server-backup-archive.program) | Create a gzip tar archive of a directory |
| Server | [server-check-package.program](server-check-package.program) | Check whether a Debian/Ubuntu package is installed |
| Server | [server-check-tools.program](server-check-tools.program) | Verify required CLI tools exist on `PATH` |
| Server | [server-disk-usage.program](server-disk-usage.program) | Print disk usage in POSIX `df -P` format |
| Server | [server-failed-units.program](server-failed-units.program) | List failed systemd units as structured JSON |
| Server | [server-find-processes.program](server-find-processes.program) | Find running processes matching a name |
| Server | [server-free-space.program](server-free-space.program) | Print human-readable free and total disk space |
| Server | [server-http-batch-health.program](server-http-batch-health.program) | Check multiple HTTP endpoints concurrently |
| Server | [server-http-health.program](server-http-health.program) | Check a single HTTP health endpoint |
| Server | [server-journal-errors.program](server-journal-errors.program) | Show recent error-level journal entries |
| Server | [server-large-files.program](server-large-files.program) | List regular files at least a given size |
| Server | [server-list-timers.program](server-list-timers.program) | List systemd timers as structured JSON |
| Server | [server-rotate-logs.program](server-rotate-logs.program) | Rotate logs with `logrotate` and explicit state |
| Server | [server-unit-state.program](server-unit-state.program) | Inspect a systemd unit's state outcome |
| Server | [server-verify-checksum.program](server-verify-checksum.program) | Verify a file's SHA-256 checksum |

## Desktop recipes

### 1. Active Hyprland window

File: [desktop-active-window.program](desktop-active-window.program)  
Run: `execute docs/recipes/desktop-active-window.program`  
Replaces (Bash): `hyprctl -j activewindow | jq -r '"\(.class): \(.title)"'`  
Limit: requires a running Hyprland session with a focused window; an empty workspace returns `{}` without `class` or `title` fields.

```program
run hypr.activewindow as active
take text at "/class" from active as window_class
take text at "/title" from active as window_title
run "printf" with arguments ["%s: %s\n", window_class, window_title]
```

### 2. Brightness OSD

File: [desktop-brightness-osd.program](desktop-brightness-osd.program)  
Run: `execute docs/recipes/desktop-brightness-osd.program --input action=lower`  
Replaces (Bash): `swayosd-client --brightness "${1:-raise}"`  
Limit: requires `swayosd-client` in a running desktop session.

```program
accept action as text one of ["raise", "lower"] with default "raise"
run osd.brightness with action action
```

### 3. Check Arch package updates

File: [desktop-check-updates.program](desktop-check-updates.program)  
Run: `execute docs/recipes/desktop-check-updates.program`  
Replaces (Bash): `checkupdates || { test $? -eq 2 && echo "up to date"; }`  
Limit: requires `checkupdates` from `pacman-contrib` on Arch-based systems.

```program
run package.check_updates as reply and keep status as code
take text at "/outcome" from reply as state
if state is "updates"
  take text at "/value" from reply as pending
  run "printf" with arguments ["%s\n", pending]
otherwise
  run "printf" with arguments ["status: %s (exit %s)\n", state, code]
```

### 4. Confirm an action interactively

File: [desktop-confirm-action.program](desktop-confirm-action.program)  
Run: `execute docs/recipes/desktop-confirm-action.program --input prompt="Restart audio?"`  
Replaces (Bash): `gum confirm "${1:-Continue?}"`  
Limit: requires `gum` and an interactive terminal.

```program
accept prompt as text with default "Continue?"
run menu.gum_confirm with prompt prompt as reply and keep status as code
take text at "/outcome" from reply as outcome
if outcome is "confirmed"
  run "printf" with arguments ["confirmed\n"]
otherwise
  run "printf" with arguments ["not confirmed (%s, status %s)\n", outcome, code]
  run "false"
```

### 5. Default app for a MIME type

File: [desktop-default-app.program](desktop-default-app.program)  
Run: `execute docs/recipes/desktop-default-app.program --input mime_type=x-scheme-handler/http`  
Replaces (Bash): `xdg-mime query default "$1"`  
Limit: prints a JSON string or `null` when no default association is configured.

```program
accept mime_type as text
run desktop.default_for with mime_type mime_type as result
take json at "/default" from result as handler
then encode handler as json
```

### 6. Focus a Hyprland window

File: [desktop-focus-window.program](desktop-focus-window.program)  
Run: `execute docs/recipes/desktop-focus-window.program --input selector=class:firefox`  
Replaces (Bash): `hyprctl dispatch focuswindow "$1"`  
Limit: does not launch the app when no window matches.

```program
accept selector as text
run "hyprctl" with arguments ["dispatch", "focuswindow", selector] and keep status as code
if code is not 0
  run "printf" with arguments ["focus failed for %s (status %s)\n", selector, code]
  run "false"
```

### 7. List Hyprland monitors

File: [desktop-list-monitors.program](desktop-list-monitors.program)  
Run: `execute docs/recipes/desktop-list-monitors.program`  
Replaces (Bash): `hyprctl -j monitors`  
Limit: requires a running Hyprland session.

```program
run hypr.monitors
```

### 8. List Hyprland workspaces

File: [desktop-list-workspaces.program](desktop-list-workspaces.program)  
Run: `execute docs/recipes/desktop-list-workspaces.program`  
Replaces (Bash): `hyprctl -j workspaces`  
Limit: requires a running Hyprland session.

```program
run hypr.workspaces
```

### 9. Send a desktop notification

File: [desktop-notify-message.program](desktop-notify-message.program)  
Run: `execute docs/recipes/desktop-notify-message.program --input summary="Build finished"`  
Replaces (Bash): `notify-send -u low -t 4000 "$1"`

```program
accept summary as text
run notify.send with summary summary and urgency "low" and expire_ms 4000
```

### 10. Query an Arch package

File: [desktop-pacman-query.program](desktop-pacman-query.program)  
Run: `execute docs/recipes/desktop-pacman-query.program --input package=vim`  
Replaces (Bash): `pacman -Q "$1" >/dev/null 2>&1 && echo installed || echo not installed`

```program
accept package as text
run "pacman" with arguments ["-Q", package] and keep status as code
if code is 0
  run "printf" with arguments ["%s is installed\n", package]
otherwise
  run "printf" with arguments ["%s is not installed\n", package]
```

### 11. Check a systemd user unit

File: [desktop-user-service-status.program](desktop-user-service-status.program)  
Run: `execute docs/recipes/desktop-user-service-status.program --input unit=pipewire.service`  
Replaces (Bash): `systemctl --user is-active "$1"`  
Limit: read-only check; starting or restarting a unit belongs in a separate program.

```program
accept unit as text
run systemd.user.is_active with unit unit as reply and keep status as code
take text at "/outcome" from reply as state
if state is "active"
  run "printf" with arguments ["%s is active\n", unit]
otherwise
  run "printf" with arguments ["%s is %s (exit %s)\n", unit, state, code]
```

### 12. Volume OSD

File: [desktop-volume-osd.program](desktop-volume-osd.program)  
Run: `execute docs/recipes/desktop-volume-osd.program --input action=lower`  
Replaces (Bash): `swayosd-client --output-volume "${1:-raise}"`

```program
accept action as text with default "raise"
run osd.volume with action action
```

## Server recipes

### 13. Create a gzip backup archive

File: [server-backup-archive.program](server-backup-archive.program)  
Run: `execute docs/recipes/server-backup-archive.program --input source=/srv/site --input archive=/backups/site.tar.gz`  
Replaces (Bash): `tar -czf "$2" "$1" || { echo "archive failed (status $?)"; exit 1; }`  
Limit: resume support and incremental backups are not in this recipe.

```program
accept source as text
accept archive as text
run "tar" with arguments ["-czf", archive, source] and keep status as code
if code is 0
  run "printf" with arguments ["archived %s to %s\n", source, archive]
otherwise
  run "printf" with arguments ["archive failed (status %s)\n", code]
  run "false"
```

### 14. Check a Debian or Ubuntu package

File: [server-check-package.program](server-check-package.program)  
Run: `execute docs/recipes/server-check-package.program --input package=nginx`  
Replaces (Bash): `dpkg -s "$1" >/dev/null 2>&1 && echo installed || echo "not installed"`

```program
accept package as text
run "dpkg" with arguments ["-s", package] and keep status as code
if code is 0
  run "printf" with arguments ["%s is installed\n", package]
otherwise
  run "printf" with arguments ["%s is not installed\n", package]
```

### 15. Verify required CLI tools on PATH

File: [server-check-tools.program](server-check-tools.program)  
Run: `execute docs/recipes/server-check-tools.program --input 'tools=["tar","curl","jq"]'`  
Replaces (Bash): `for cmd in "$@"; do command -v "$cmd" >/dev/null || missing="$missing $cmd"; done`

```program
accept tools as list of text
run exec.require with names tools and fail_if_missing false as report
take boolean at "/ok" from report as all_present
if all_present is true
  run "printf" with arguments ["all required tools found\n"]
otherwise
  then encode report as json
  fail with message "one or more required tools are missing" and status 1
```

### 16. Print POSIX disk usage

File: [server-disk-usage.program](server-disk-usage.program)  
Run: `execute docs/recipes/server-disk-usage.program --input path=/var`  
Replaces (Bash): `df -P "${1:-/}"`

```program
accept path as text with default "/"
run "df" with arguments ["-P", path]
```

### 17. List failed systemd units

File: [server-failed-units.program](server-failed-units.program)  
Run: `execute docs/recipes/server-failed-units.program --input scope=user`  
Replaces (Bash): `systemctl list-units --failed --plain --no-legend --no-pager`  
Limit: reading system units may require appropriate permissions on locked-down hosts.

```program
accept scope as text one of ["system", "user"] with default "system"
run systemd.list_failed with scope scope as report
take integer at "/count" from report as failed_count
if failed_count is 0
  run "printf" with arguments ["no failed %s units\n", scope]
otherwise
  then encode report as json
```

### 18. Find running processes by name

File: [server-find-processes.program](server-find-processes.program)  
Run: `execute docs/recipes/server-find-processes.program --input name=sshd`  
Replaces (Bash): `pgrep -a "$1"`  
Limit: process inspection depends on host permissions and `/proc` availability.

```program
accept name as text
run proc.find with name name as matches
then encode matches as json
```

### 19. Human-readable free disk space

File: [server-free-space.program](server-free-space.program)  
Run: `execute docs/recipes/server-free-space.program --input path=/var`  
Replaces (Bash): `df -h "${1:-/}" | awk 'NR==2 {print $4 " free of " $2}'`  
Limit: the path must already exist and be readable to query filesystem stats.

```program
accept path as text with default "/"
run fs.free_space with path path as space
take integer at "/available_bytes" from space as avail
take integer at "/total_bytes" from space as total
run number.format_size with value avail and system "iec" as avail_human
run number.format_size with value total and system "iec" as total_human
run "printf" with arguments ["%s: %s free of %s\n", path, avail_human, total_human]
```

### 20. Check multiple HTTP endpoints concurrently

File: [server-http-batch-health.program](server-http-batch-health.program)  
Run: `execute docs/recipes/server-http-batch-health.program --input 'urls=["https://example.com/healthz","https://example.org/healthz"]'`  
Replaces (Bash): `printf '%s\n' "$@" | xargs -P4 -I{} curl -fsS -o /dev/null --max-time 10 {}`  
Limit: requires `curl` on `PATH` and outbound network access.

```program
accept urls as list of text
parallel for each url in urls at most 4 as results
  run "curl" with arguments ["-fsS", "-o", "/dev/null", "--max-time", "10", url]
take integer at "/failed" from results as failed_count
if failed_count is 0
  then encode results as json
otherwise
  then encode results as json
  fail with message "one or more HTTP checks failed" and status 1
```

### 21. Check a single HTTP health endpoint

File: [server-http-health.program](server-http-health.program)  
Run: `execute docs/recipes/server-http-health.program --input url=https://example.com/healthz`  
Replaces (Bash): `curl -fsS -o /dev/null --max-time 10 "$1"`

```program
accept url as text
run "curl" with arguments ["-fsS", "-o", "/dev/null", "--max-time", "10", url] and keep status as code
if code is 0
  run "printf" with arguments ["%s is up\n", url]
otherwise
  run "printf" with arguments ["%s is down (curl status %s)\n", url, code]
  run "false"
```

### 22. Recent error-level journal entries

File: [server-journal-errors.program](server-journal-errors.program)  
Run: `execute docs/recipes/server-journal-errors.program --input lines=200`  
Replaces (Bash): `journalctl -p err -n 50 --no-pager`  
Limit: reading the system journal may need membership in `adm` or `systemd-journal`.

```program
accept lines as integer with default 50
run "journalctl" with arguments ["-p", "err", "-n", lines, "--no-pager"]
```

### 23. Find large files

File: [server-large-files.program](server-large-files.program)  
Run: `execute docs/recipes/server-large-files.program --input directory=/var/log --input min_size=+1G`  
Replaces (Bash): `find "$1" -type f -size "+100M" -print`

```program
accept directory as text
accept min_size as text with default "+100M"
run "find" with arguments [directory, "-type", "f", "-size", min_size, "-print"]
```

### 24. List systemd timers

File: [server-list-timers.program](server-list-timers.program)  
Run: `execute docs/recipes/server-list-timers.program --input scope=user --input show_all=true`  
Replaces (Bash): `systemctl list-timers --no-legend --no-pager`  
Limit: listing system timers may require appropriate permissions on locked-down hosts.

```program
accept scope as text one of ["system", "user"] with default "system"
accept show_all as boolean with default false
run systemd.list_timers with scope scope and all show_all as timers
then encode timers as json
```

### 25. Rotate logs with logrotate

File: [server-rotate-logs.program](server-rotate-logs.program)  
Run: `execute docs/recipes/server-rotate-logs.program --input config=/etc/logrotate.d/myapp.conf`  
Replaces (Bash): `logrotate --state "$STATE" "$CONFIG"`  
Limit: needs rights to read the config and write the state file, usually root.

```program
accept config as text with default "/etc/logrotate.conf"
accept state_file as text with default "/var/lib/logrotate/logrotate.status"
run "logrotate" with arguments ["--state", state_file, config] and keep status as code
if code is not 0
  run "printf" with arguments ["logrotate failed for %s (status %s)\n", config, code]
  run "false"
```

### 26. Inspect a systemd unit's state

File: [server-unit-state.program](server-unit-state.program)  
Run: `execute docs/recipes/server-unit-state.program --input unit=nginx.service`  
Replaces (Bash): `systemctl show -p ActiveState --value "$1"`  
Limit: read-only check; restarting or reloading a unit belongs in a separate program.

```program
accept unit as text
accept scope as text one of ["system", "user"] with default "system"
run systemd.unit_state with unit unit and scope scope as state
take text at "/outcome" from state as outcome
run "printf" with arguments ["%s (%s): %s\n", unit, scope, outcome]
```

### 27. Verify a file's SHA-256 checksum

File: [server-verify-checksum.program](server-verify-checksum.program)  
Run: `execute docs/recipes/server-verify-checksum.program --input path=release.tar.gz --input expected=<64-hex-chars>`  
Replaces (Bash): `echo "$2  $1" | sha256sum -c -`  
Limit: expects a lowercase 64-character hexadecimal SHA-256 string.

```program
accept path as text
accept expected as text
run hash.sha256 with path path as actual
if actual is expected
  run "printf" with arguments ["ok: %s\n", path]
otherwise
  run "printf" with arguments ["mismatch for %s: expected %s got %s\n", path, expected, actual]
  run "false"
```
