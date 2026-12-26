//! Deliberately bounded Rust ports for the browser host, not host binaries.
use super::*;

impl BrowserSession {
    pub(super) fn applet(
        &mut self,
        name: &str,
        args: &[String],
        input: &[u8],
        cwd: &str,
    ) -> Result<(Vec<u8>, i32)> {
        if !APPLETS.contains(&name) {
            bail!("{name:?} is unavailable in the browser; use native execute");
        }
        let text = || std::str::from_utf8(input).context("browser text applet requires UTF-8");
        let mut status = 0;
        let output = match name {
            "true" | "false" => {
                no_args(args)?;
                status = if name == "false" { 1 } else { 0 };
                Vec::new()
            }
            "pwd" => {
                no_args(args)?;
                format!("{cwd}\n").into_bytes()
            }
            "cd" => {
                if args.len() != 1 {
                    bail!("cd requires one virtual directory");
                }
                let next = absolute(&args[0], cwd)?;
                if !self.directories.contains(&next) {
                    bail!("directory does not exist: {next}");
                }
                self.cwd = next;
                Vec::new()
            }
            "mkdir" => {
                let mut parents = false;
                let mut paths = Vec::new();
                let mut options = true;
                for arg in args {
                    if options && arg == "--" {
                        options = false;
                    } else if options && arg == "-p" {
                        parents = true;
                    } else if options && arg.starts_with('-') {
                        bail!("mkdir supports only -p and -- in the browser");
                    } else {
                        paths.push(absolute(arg, cwd)?);
                    }
                }
                if paths.is_empty() {
                    bail!("mkdir needs a path");
                }
                for path in paths {
                    if self.files.contains_key(&path) {
                        bail!("file exists: {path}");
                    }
                    if self.directories.contains(&path) && !parents {
                        bail!("directory exists: {path}");
                    }
                    let mut partial = String::new();
                    let parts: Vec<_> = path.split('/').filter(|part| !part.is_empty()).collect();
                    for (at, part) in parts.iter().enumerate() {
                        partial.push('/');
                        partial.push_str(part);
                        if self.files.contains_key(&partial) {
                            bail!("not a directory: {partial}");
                        }
                        if at + 1 < parts.len() && !parents && !self.directories.contains(&partial)
                        {
                            bail!("parent does not exist: {partial}");
                        }
                        if self.directories.len() >= 128 && !self.directories.contains(&partial) {
                            bail!("virtual directory limit is 128");
                        }
                        self.directories.insert(partial.clone());
                    }
                }
                Vec::new()
            }
            "echo" => {
                let (newline, args) = if args.first().is_some_and(|arg| arg == "-n") {
                    (false, &args[1..])
                } else {
                    (true, args)
                };
                let mut out = args.join(" ").into_bytes();
                if newline {
                    out.push(b'\n');
                }
                out
            }
            "printf" => printf(args)?,
            "cat" => {
                let args = args.strip_prefix(&["--".into()]).unwrap_or(args);
                if args.is_empty() {
                    input.to_vec()
                } else {
                    let mut out = Vec::new();
                    for path in args {
                        let bytes = if path == "-" {
                            input.to_vec()
                        } else {
                            self.read(path, cwd)?
                        };
                        append(&mut out, &bytes)?;
                    }
                    out
                }
            }
            "ls" => {
                let mut path = ".";
                let mut show_hidden = false;
                let mut options = true;
                let mut paths = 0;
                for arg in args {
                    match arg.as_str() {
                        "--" if options => options = false,
                        "-a" | "-A" if options => show_hidden = true,
                        "-1" if options => {}
                        flag if options && flag.starts_with('-') => {
                            bail!("unsupported browser ls flag {flag:?}; use -1 or -a")
                        }
                        value => {
                            path = value;
                            paths += 1;
                        }
                    }
                }
                if paths > 1 {
                    bail!("browser ls accepts one directory");
                }
                let full = absolute(path, cwd)?;
                if self.files.contains_key(&full) {
                    format!("{path}\n").into_bytes()
                } else {
                    if !self.directories.contains(&full) {
                        bail!("directory does not exist: {full}");
                    }
                    let prefix = if full == "/" {
                        "/".into()
                    } else {
                        format!("{full}/")
                    };
                    let names: BTreeSet<_> = self
                        .files
                        .keys()
                        .chain(self.directories.iter())
                        .filter_map(|path| {
                            let relative = path.strip_prefix(&prefix)?;
                            (!relative.is_empty()
                                && !relative.contains('/')
                                && (show_hidden || !relative.starts_with('.')))
                            .then_some(relative)
                        })
                        .collect();
                    lines(names)
                }
            }
            "sort" => {
                let mut reverse = false;
                let mut unique = false;
                for arg in args {
                    match arg.as_str() {
                        "-r" => reverse = true,
                        "-u" => unique = true,
                        "--" => {}
                        _ => bail!(
                            "browser sort supports -r and -u; bytewise UTF-8 order, no locale"
                        ),
                    }
                }
                let mut values: Vec<_> = text()?.split_terminator('\n').collect();
                values.sort_unstable();
                if unique {
                    values.dedup();
                }
                if reverse {
                    values.reverse();
                }
                lines(values)
            }
            "uniq" => {
                let count = args == ["-c"];
                if !args.is_empty() && !count {
                    bail!("browser uniq supports only -c");
                }
                let mut out = String::new();
                let mut values = text()?.split_terminator('\n').peekable();
                while let Some(line) = values.next() {
                    let mut n = 1;
                    while values.peek() == Some(&line) {
                        values.next();
                        n += 1;
                    }
                    if count {
                        out.push_str(&format!("{n:7} {line}\n"));
                    } else {
                        out.push_str(line);
                        out.push('\n');
                    }
                }
                out.into_bytes()
            }
            "wc" => {
                let counts = [
                    input.iter().filter(|byte| **byte == b'\n').count(),
                    text()?.split_whitespace().count(),
                    input.len(),
                ];
                match args {
                    [] => format!("{} {} {}\n", counts[0], counts[1], counts[2]).into_bytes(),
                    [flag] => {
                        let count = match flag.as_str() {
                            "-l" => counts[0],
                            "-w" => counts[1],
                            "-c" => counts[2],
                            _ => bail!("browser wc supports one of -l, -w, -c"),
                        };
                        format!("{count}\n").into_bytes()
                    }
                    _ => bail!("browser wc supports one of -l, -w, -c"),
                }
            }
            "head" => {
                let n = match args {
                    [] => 10,
                    [flag, n] if flag == "-n" => n
                        .parse::<usize>()
                        .context("browser head needs a nonnegative line count")?,
                    _ => bail!("browser head supports -n COUNT on pipeline input"),
                };
                let end = input
                    .iter()
                    .enumerate()
                    .filter(|(_, byte)| **byte == b'\n')
                    .nth(n.saturating_sub(1))
                    .map(|(at, _)| at + 1)
                    .unwrap_or(input.len());
                input[..if n == 0 { 0 } else { end }].to_vec()
            }
            "grep" => {
                let mut insensitive = false;
                let mut invert = false;
                let mut number = false;
                let mut options = true;
                let mut pattern = None;
                for arg in args {
                    match arg.as_str() {
                        "--" if options => options = false,
                        "-F" if options => {}
                        "-i" if options => insensitive = true,
                        "-v" if options => invert = true,
                        "-n" if options => number = true,
                        flag if options && flag.starts_with('-') => {
                            bail!("browser grep is literal-only (-F); supported flags: -F -i -v -n")
                        }
                        value => {
                            if pattern.replace(value).is_some() {
                                bail!("browser grep accepts one pattern and pipeline input");
                            }
                        }
                    }
                }
                let pattern = pattern.context("grep requires a literal pattern")?;
                // Never silently interpret a regex as a literal: require -F explicitly.
                if !args
                    .iter()
                    .take_while(|arg| arg.as_str() != "--")
                    .any(|arg| arg == "-F")
                {
                    bail!("browser grep requires -F (literal patterns); use native execute for regular expressions");
                }
                let pattern = if insensitive {
                    pattern.to_lowercase()
                } else {
                    pattern.into()
                };
                let mut out = String::new();
                let mut matched = false;
                for (at, line) in text()?.split_terminator('\n').enumerate() {
                    let contains = if insensitive {
                        line.to_lowercase().contains(&pattern)
                    } else {
                        line.contains(&pattern)
                    };
                    if contains != invert {
                        matched = true;
                        if number {
                            out.push_str(&format!("{}:", at + 1));
                        }
                        out.push_str(line);
                        out.push('\n');
                    }
                }
                status = if matched { 0 } else { 1 };
                out.into_bytes()
            }
            _ => unreachable!(),
        };
        if output.len() > LIMIT {
            bail!("output exceeds 1 MiB browser limit");
        }
        Ok((output, status))
    }
}

fn no_args(args: &[String]) -> Result<()> {
    if !args.is_empty() {
        bail!("this browser applet does not accept arguments");
    }
    Ok(())
}
fn append(out: &mut Vec<u8>, bytes: &[u8]) -> Result<()> {
    if bytes.len() > LIMIT.saturating_sub(out.len()) {
        bail!("output exceeds 1 MiB browser limit");
    }
    out.extend_from_slice(bytes);
    Ok(())
}
fn lines<'a>(values: impl IntoIterator<Item = &'a str>) -> Vec<u8> {
    let mut out = Vec::new();
    for value in values {
        out.extend_from_slice(value.as_bytes());
        out.push(b'\n');
    }
    out
}

fn printf(args: &[String]) -> Result<Vec<u8>> {
    let format = args.first().context("printf needs a format")?;
    let mut values = args[1..].iter();
    let mut out = Vec::new();
    let mut chars = format.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '%' => match chars.next() {
                Some('%') => out.push(b'%'),
                Some('s') => append(
                    &mut out,
                    values.next().map_or("", String::as_str).as_bytes(),
                )?,
                Some('d') => {
                    let value = values
                        .next()
                        .map_or("0", String::as_str)
                        .parse::<i64>()
                        .context("printf %d requires an integer")?;
                    append(&mut out, value.to_string().as_bytes())?;
                }
                _ => bail!("browser printf supports %s, %d and %%"),
            },
            '\\' => match chars.next() {
                Some('n') => out.push(b'\n'),
                Some('t') => out.push(b'\t'),
                Some('r') => out.push(b'\r'),
                Some('\\') => out.push(b'\\'),
                _ => bail!("unsupported browser printf escape"),
            },
            ch => {
                let mut buffer = [0; 4];
                append(&mut out, ch.encode_utf8(&mut buffer).as_bytes())?;
            }
        }
    }
    if values.next().is_some() {
        bail!("browser printf requires one format pass; unused arguments");
    }
    Ok(out)
}

/// Bounded, deterministic in-memory desktop applets for the browser playground.
/// No host IPC, sockets, processes, or filesystem access; wasm32-safe.
pub const DESKTOP_APPLETS: &[&str] = &[
    "hypr.clients",
    "hypr.dispatch",
    "hypr.get_option",
    "hypr.monitors",
    "hypr.set_option",
    "notify.send",
    "omarchy.shell.summon",
    "systemd.ensure",
    "systemd.unit_state",
];

const MAX_DESKTOP_OPTIONS: usize = 64;
const MAX_DESKTOP_CLIENTS: usize = 64;
const MAX_DESKTOP_MONITORS: usize = 16;
const MAX_DESKTOP_UNITS: usize = 64;
const MAX_DESKTOP_LOG: usize = 128;
const MAX_DESKTOP_FIELD_BYTES: usize = 4096;

/// Mirrors the allowlisted non-spawning Hyprland dispatchers in
/// `manifests/core.hypr_dispatch.json`.
const HYPR_DISPATCH_ALLOWLIST: &[&str] = &[
    "workspace",
    "movetoworkspace",
    "movetoworkspacesilent",
    "movefocus",
    "movewindow",
    "swapwindow",
    "resizeactive",
    "moveactive",
    "killactive",
    "togglefloating",
    "fullscreen",
    "pseudo",
    "togglesplit",
    "pin",
    "focusmonitor",
    "movecurrentworkspacetomonitor",
    "togglespecialworkspace",
    "focuswindow",
    "cyclenext",
    "bringactivetotop",
    "centerwindow",
    "layoutmsg",
    "dpms",
    "forcerendererreload",
    "exit",
];

pub fn is_desktop_applet(name: &str) -> bool {
    DESKTOP_APPLETS.contains(&name)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DesktopUnit {
    pub unit: String,
    pub scope: String,
    pub load: String,
    pub active: String,
    pub sub: String,
    pub enabled: Option<String>,
    pub result: Option<String>,
    pub main_pid: Option<i64>,
    pub exec_main_status: Option<i64>,
    pub since: Option<String>,
    pub need_daemon_reload: bool,
}

impl DesktopUnit {
    fn to_state_record(&self, dry_run: bool, argv: Vec<String>) -> serde_json::Value {
        let outcome = if dry_run {
            "planned"
        } else if self.enabled.as_deref() == Some("masked") || self.load == "masked" {
            "masked"
        } else if self.active == "failed" {
            "failed"
        } else if self.active == "active" {
            "active"
        } else {
            "inactive"
        };
        serde_json::json!({
            "outcome": outcome,
            "unit": self.unit,
            "scope": self.scope,
            "privileged": self.scope == "system",
            "dry_run": dry_run,
            "load": self.load,
            "active": self.active,
            "sub": self.sub,
            "enabled": self.enabled,
            "result": self.result,
            "main_pid": self.main_pid,
            "exec_main_status": self.exec_main_status,
            "since": self.since,
            "need_daemon_reload": self.need_daemon_reload,
            "argv": argv,
        })
    }

    fn to_snapshot(&self) -> serde_json::Value {
        let outcome = if self.enabled.as_deref() == Some("masked") || self.load == "masked" {
            "masked"
        } else if self.active == "failed" {
            "failed"
        } else if self.active == "active" {
            "active"
        } else {
            "inactive"
        };
        serde_json::json!({
            "outcome": outcome,
            "unit": self.unit,
            "load": self.load,
            "active": self.active,
            "sub": self.sub,
            "enabled": self.enabled,
            "result": self.result,
            "main_pid": self.main_pid,
            "exec_main_status": self.exec_main_status,
            "since": self.since,
            "need_daemon_reload": self.need_daemon_reload,
        })
    }
}

/// Per-session virtual desktop state for fake Hyprland, systemd, notification,
/// and Omarchy shell playground applets.
#[derive(Clone, Debug)]
pub struct DesktopState {
    hypr_options: BTreeMap<String, serde_json::Value>,
    clients: Vec<serde_json::Value>,
    monitors: Vec<serde_json::Value>,
    active_workspace: i64,
    active_monitor: String,
    active_class: String,
    dispatches: Vec<serde_json::Value>,
    units: BTreeMap<(String, String), DesktopUnit>,
    notifications: Vec<serde_json::Value>,
    next_notification_id: u64,
    shell_summons: Vec<serde_json::Value>,
}

impl Default for DesktopState {
    fn default() -> Self {
        let mut hypr_options = BTreeMap::new();
        hypr_options.insert("general:gaps_in".into(), serde_json::json!(5));
        hypr_options.insert("general:gaps_out".into(), serde_json::json!(10));
        hypr_options.insert("general:border_size".into(), serde_json::json!(2));
        hypr_options.insert("decoration:rounding".into(), serde_json::json!(6));
        hypr_options.insert("animations:enabled".into(), serde_json::json!(true));
        hypr_options.insert("misc:focus_on_activate".into(), serde_json::json!(true));
        hypr_options.insert("omarchy:theme".into(), serde_json::json!("tokyo-night"));

        let clients = vec![
            serde_json::json!({
                "address": "0x1001",
                "class": "Alacritty",
                "title": "omarchy ~",
                "workspace": { "id": 1, "name": "1" },
                "monitor": 0,
                "floating": false
            }),
            serde_json::json!({
                "address": "0x1002",
                "class": "chromium",
                "title": "Execute Docs",
                "workspace": { "id": 2, "name": "2" },
                "monitor": 1,
                "floating": false
            }),
            serde_json::json!({
                "address": "0x1003",
                "class": "code",
                "title": "nextgenscripting",
                "workspace": { "id": 3, "name": "3" },
                "monitor": 1,
                "floating": false
            }),
        ];

        let monitors = vec![
            serde_json::json!({
                "id": 0,
                "name": "eDP-1",
                "width": 1920,
                "height": 1080,
                "refreshRate": 60.0,
                "scale": 1.0,
                "focused": true,
                "activeWorkspace": { "id": 1, "name": "1" }
            }),
            serde_json::json!({
                "id": 1,
                "name": "DP-1",
                "width": 3840,
                "height": 2160,
                "refreshRate": 120.0,
                "scale": 1.5,
                "focused": false,
                "activeWorkspace": { "id": 2, "name": "2" }
            }),
        ];

        let mut units = BTreeMap::new();
        for unit in [
            DesktopUnit {
                unit: "waybar.service".into(),
                scope: "user".into(),
                load: "loaded".into(),
                active: "active".into(),
                sub: "running".into(),
                enabled: Some("enabled".into()),
                result: Some("success".into()),
                main_pid: Some(1204),
                exec_main_status: Some(0),
                since: Some("2026-10-18T09:00:00Z".into()),
                need_daemon_reload: false,
            },
            DesktopUnit {
                unit: "hypridle.service".into(),
                scope: "user".into(),
                load: "loaded".into(),
                active: "inactive".into(),
                sub: "dead".into(),
                enabled: Some("disabled".into()),
                result: Some("success".into()),
                main_pid: None,
                exec_main_status: Some(0),
                since: None,
                need_daemon_reload: false,
            },
            DesktopUnit {
                unit: "mako.service".into(),
                scope: "user".into(),
                load: "loaded".into(),
                active: "active".into(),
                sub: "running".into(),
                enabled: Some("enabled".into()),
                result: Some("success".into()),
                main_pid: Some(1248),
                exec_main_status: Some(0),
                since: Some("2026-10-18T09:00:02Z".into()),
                need_daemon_reload: true,
            },
            DesktopUnit {
                unit: "docker.service".into(),
                scope: "system".into(),
                load: "loaded".into(),
                active: "inactive".into(),
                sub: "dead".into(),
                enabled: Some("disabled".into()),
                result: Some("success".into()),
                main_pid: None,
                exec_main_status: Some(0),
                since: None,
                need_daemon_reload: false,
            },
            DesktopUnit {
                unit: "bluetooth.service".into(),
                scope: "system".into(),
                load: "loaded".into(),
                active: "active".into(),
                sub: "running".into(),
                enabled: Some("enabled".into()),
                result: Some("success".into()),
                main_pid: Some(612),
                exec_main_status: Some(0),
                since: Some("2026-10-18T08:59:10Z".into()),
                need_daemon_reload: false,
            },
        ] {
            units.insert((unit.scope.clone(), unit.unit.clone()), unit);
        }

        Self {
            hypr_options,
            clients,
            monitors,
            active_workspace: 1,
            active_monitor: "eDP-1".into(),
            active_class: "Alacritty".into(),
            dispatches: Vec::new(),
            units,
            notifications: Vec::new(),
            next_notification_id: 1,
            shell_summons: Vec::new(),
        }
    }
}

impl DesktopState {
    pub fn dispatches(&self) -> &[serde_json::Value] {
        &self.dispatches
    }

    pub fn notifications(&self) -> &[serde_json::Value] {
        &self.notifications
    }

    pub fn shell_summons(&self) -> &[serde_json::Value] {
        &self.shell_summons
    }

    pub fn active_workspace(&self) -> i64 {
        self.active_workspace
    }

    pub fn active_monitor(&self) -> &str {
        &self.active_monitor
    }

    pub fn active_class(&self) -> &str {
        &self.active_class
    }

    pub fn set_clients(&mut self, clients: Vec<serde_json::Value>) -> Result<()> {
        if clients.len() > MAX_DESKTOP_CLIENTS {
            bail!("virtual Hyprland client limit is {MAX_DESKTOP_CLIENTS}");
        }
        self.clients = clients;
        Ok(())
    }

    pub fn set_monitors(&mut self, monitors: Vec<serde_json::Value>) -> Result<()> {
        if monitors.len() > MAX_DESKTOP_MONITORS {
            bail!("virtual Hyprland monitor limit is {MAX_DESKTOP_MONITORS}");
        }
        self.monitors = monitors;
        Ok(())
    }

    pub fn upsert_unit(&mut self, unit: DesktopUnit) -> Result<()> {
        let key = (unit.scope.clone(), unit.unit.clone());
        if self.units.len() >= MAX_DESKTOP_UNITS && !self.units.contains_key(&key) {
            bail!("virtual systemd unit limit is {MAX_DESKTOP_UNITS}");
        }
        self.units.insert(key, unit);
        Ok(())
    }

    /// Invokes a fake desktop applet using the argv form used by
    /// `BrowserSession::applet`. Supports `--args <json>` for structured calls.
    pub fn invoke_argv(
        &mut self,
        name: &str,
        args: &[String],
        _input: &[u8],
    ) -> Result<(Vec<u8>, i32)> {
        if args.len() == 2 && args[0] == "--args" {
            let value: serde_json::Value = serde_json::from_str(&args[1])
                .with_context(|| format!("{name}: invalid JSON in --args"))?;
            return self.invoke(name, &value);
        }
        let value = match name {
            "hypr.clients" | "hypr.monitors" => {
                no_args(args)?;
                serde_json::json!({})
            }
            "hypr.get_option" => {
                if args.len() != 1 {
                    bail!("hypr.get_option requires one option path");
                }
                serde_json::json!({ "option": args[0] })
            }
            "hypr.set_option" => {
                if args.len() != 2 {
                    bail!("hypr.set_option requires option and value");
                }
                let parsed = serde_json::from_str::<serde_json::Value>(&args[1])
                    .unwrap_or_else(|_| serde_json::Value::String(args[1].clone()));
                serde_json::json!({ "option": args[0], "value": parsed })
            }
            "hypr.dispatch" => serde_json::json!({ "arguments": args }),
            "systemd.unit_state" => {
                let unit = args
                    .first()
                    .context("systemd.unit_state requires a unit name")?;
                let scope = args.get(1).map(String::as_str).unwrap_or("user");
                if args.len() > 2 {
                    bail!("systemd.unit_state accepts unit and optional scope");
                }
                serde_json::json!({ "unit": unit, "scope": scope })
            }
            "notify.send" => {
                let summary = args.first().context("notify.send requires a summary")?;
                let body = args.get(1).cloned();
                let mut map = serde_json::Map::new();
                map.insert("summary".into(), serde_json::Value::String(summary.clone()));
                if let Some(body) = body {
                    map.insert("body".into(), serde_json::Value::String(body));
                }
                if args.len() > 2 {
                    bail!("notify.send argv form accepts summary and optional body; use --args for more fields");
                }
                serde_json::Value::Object(map)
            }
            _ => bail!("{name} requires --args <json> in argv mode"),
        };
        self.invoke(name, &value)
    }

    /// Invokes a fake desktop applet with structured JSON arguments.
    pub fn invoke(&mut self, name: &str, args: &serde_json::Value) -> Result<(Vec<u8>, i32)> {
        if !is_desktop_applet(name) {
            bail!("{name:?} is not a browser desktop applet");
        }
        let map = args
            .as_object()
            .with_context(|| format!("{name} requires a JSON object of arguments"))?;
        let (output, status) = match name {
            "hypr.get_option" => self.hypr_get_option(map)?,
            "hypr.set_option" => self.hypr_set_option(map)?,
            "hypr.clients" => (
                json_bytes(&serde_json::Value::Array(self.clients.clone()))?,
                0,
            ),
            "hypr.monitors" => (
                json_bytes(&serde_json::Value::Array(self.monitors.clone()))?,
                0,
            ),
            "hypr.dispatch" => self.hypr_dispatch(map)?,
            "systemd.unit_state" => self.systemd_unit_state(map)?,
            "systemd.ensure" => self.systemd_ensure(map)?,
            "notify.send" => self.notify_send(map)?,
            "omarchy.shell.summon" => self.omarchy_shell_summon(map)?,
            _ => unreachable!(),
        };
        if output.len() > LIMIT {
            bail!("output exceeds 1 MiB browser limit");
        }
        Ok((output, status))
    }

    fn hypr_get_option(
        &self,
        map: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<(Vec<u8>, i32)> {
        let option = required_hypr_option(map)?;
        match self.hypr_options.get(option) {
            Some(value) => Ok((
                json_bytes(&serde_json::json!({
                    "option": option,
                    "set": true,
                    "value": value,
                }))?,
                0,
            )),
            None => Ok((
                json_bytes(&serde_json::json!({
                    "option": option,
                    "set": false,
                    "value": null,
                }))?,
                1,
            )),
        }
    }

    fn hypr_set_option(
        &mut self,
        map: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<(Vec<u8>, i32)> {
        let option = required_hypr_option(map)?;
        let value = map
            .get("value")
            .context("hypr.set_option requires value")?
            .clone();
        let encoded = serde_json::to_vec(&value)?;
        if encoded.len() > MAX_DESKTOP_FIELD_BYTES {
            bail!("hypr.set_option value exceeds {MAX_DESKTOP_FIELD_BYTES} bytes");
        }
        if self.hypr_options.len() >= MAX_DESKTOP_OPTIONS && !self.hypr_options.contains_key(option)
        {
            bail!("virtual Hyprland option limit is {MAX_DESKTOP_OPTIONS}");
        }
        let previous = self
            .hypr_options
            .insert(option.to_owned(), value.clone())
            .unwrap_or(serde_json::Value::Null);
        let changed = previous != value;
        Ok((
            json_bytes(&serde_json::json!({
                "ok": true,
                "option": option,
                "previous": previous,
                "value": value,
                "changed": changed,
            }))?,
            0,
        ))
    }

    fn hypr_dispatch(
        &mut self,
        map: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<(Vec<u8>, i32)> {
        let raw_args = map
            .get("arguments")
            .and_then(serde_json::Value::as_array)
            .context("hypr.dispatch requires arguments as a list of strings")?;
        if raw_args.is_empty() {
            bail!("hypr.dispatch requires at least one dispatcher token");
        }
        let mut argv = Vec::with_capacity(raw_args.len());
        for item in raw_args {
            let token = item
                .as_str()
                .context("hypr.dispatch arguments must be strings")?;
            validate_field(token, "hypr.dispatch argument", MAX_DESKTOP_FIELD_BYTES)?;
            if token.starts_with('-') {
                bail!("hypr.dispatch forbids option-like argument {token:?}");
            }
            argv.push(token.to_owned());
        }
        let verb = argv[0].as_str();
        if !HYPR_DISPATCH_ALLOWLIST.contains(&verb) {
            bail!("hypr.dispatch dispatcher {verb:?} is not allowlisted");
        }
        if self.dispatches.len() >= MAX_DESKTOP_LOG {
            bail!("virtual Hyprland dispatch log limit is {MAX_DESKTOP_LOG}");
        }
        match verb {
            "workspace" => {
                if let Some(id) = argv.get(1).and_then(|s| s.parse::<i64>().ok()) {
                    self.active_workspace = id;
                }
            }
            "focusmonitor" => {
                if let Some(name) = argv.get(1) {
                    self.active_monitor = name.clone();
                    for monitor in &mut self.monitors {
                        if let Some(obj) = monitor.as_object_mut() {
                            let focused = obj.get("name").and_then(serde_json::Value::as_str)
                                == Some(name.as_str());
                            obj.insert("focused".into(), serde_json::Value::Bool(focused));
                        }
                    }
                }
            }
            "focuswindow" => {
                if let Some(selector) = argv.get(1) {
                    let target = selector.strip_prefix("class:").unwrap_or(selector);
                    self.active_class = target.to_owned();
                    if let Some(ws_id) = self.clients.iter().find_map(|client| {
                        let matches =
                            client.get("class").and_then(serde_json::Value::as_str) == Some(target);
                        matches
                            .then(|| client.pointer("/workspace/id")?.as_i64())
                            .flatten()
                    }) {
                        self.active_workspace = ws_id;
                    }
                }
            }
            _ => {}
        }
        self.dispatches
            .push(serde_json::json!({ "dispatcher": verb, "arguments": argv }));
        Ok((b"ok\n".to_vec(), 0))
    }

    fn systemd_unit_state(
        &self,
        map: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<(Vec<u8>, i32)> {
        let unit = required_systemd_unit(map)?;
        let scope = optional_systemd_scope(map)?;
        let dry_run = optional_bool(map, "dry_run", false)?;
        let argv = systemd_show_argv(scope, unit);
        let record = match self.units.get(&(scope.to_owned(), unit.to_owned())) {
            Some(found) => found.to_state_record(dry_run, argv),
            None => serde_json::json!({
                "outcome": if dry_run { "planned" } else { "not_found" },
                "unit": unit,
                "scope": scope,
                "privileged": scope == "system",
                "dry_run": dry_run,
                "load": if dry_run { serde_json::Value::Null } else { serde_json::json!("not-found") },
                "active": serde_json::Value::Null,
                "sub": serde_json::Value::Null,
                "enabled": serde_json::Value::Null,
                "result": serde_json::Value::Null,
                "main_pid": serde_json::Value::Null,
                "exec_main_status": serde_json::Value::Null,
                "since": serde_json::Value::Null,
                "need_daemon_reload": false,
                "argv": argv,
            }),
        };
        Ok((json_bytes(&record)?, 0))
    }

    fn systemd_ensure(
        &mut self,
        map: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<(Vec<u8>, i32)> {
        let unit = required_systemd_unit(map)?;
        let scope = optional_systemd_scope(map)?;
        let desired_enabled = optional_enum(
            map,
            "enabled",
            &["enabled", "disabled", "masked", "unchanged"],
            "unchanged",
        )?;
        let desired_active = optional_enum(
            map,
            "active",
            &["active", "inactive", "unchanged"],
            "unchanged",
        )?;
        let dry_run = optional_bool(map, "dry_run", false)?;

        let key = (scope.to_owned(), unit.to_owned());
        let current = self
            .units
            .get(&key)
            .cloned()
            .with_context(|| format!("virtual systemd unit not found: {unit} ({scope})"))?;
        let before = current.to_snapshot();
        let mut next = current.clone();
        let mut actions = Vec::new();
        let mut commands = Vec::new();

        let base_cmd = |verb: &str, with_unit: bool| -> Vec<String> {
            let mut cmd = vec!["systemctl".to_owned()];
            if scope == "user" {
                cmd.push("--user".to_owned());
            }
            cmd.push(verb.to_owned());
            if with_unit {
                cmd.push("--".to_owned());
                cmd.push(unit.to_owned());
            }
            cmd
        };

        let mut daemon_reloaded = false;
        if next.need_daemon_reload {
            actions.push("daemon-reload".to_owned());
            commands.push(base_cmd("daemon-reload", false));
            next.need_daemon_reload = false;
            daemon_reloaded = !dry_run;
        }
        if desired_enabled != "unchanged" && next.enabled.as_deref() != Some(desired_enabled) {
            let verb = match desired_enabled {
                "enabled" => "enable",
                "disabled" => "disable",
                "masked" => "mask",
                _ => unreachable!(),
            };
            actions.push(verb.to_owned());
            commands.push(base_cmd(verb, true));
            next.enabled = Some(desired_enabled.to_owned());
            if desired_enabled == "masked" {
                next.load = "masked".to_owned();
            } else if next.load == "masked" {
                next.load = "loaded".to_owned();
            }
        }
        if desired_active != "unchanged" && next.active != desired_active {
            let (verb, sub) = if desired_active == "active" {
                ("start", "running")
            } else {
                ("stop", "dead")
            };
            actions.push(verb.to_owned());
            commands.push(base_cmd(verb, true));
            next.active = desired_active.to_owned();
            next.sub = sub.to_owned();
            next.main_pid = if desired_active == "active" {
                next.main_pid.or(Some(2000))
            } else {
                None
            };
        }

        let changed = !actions.is_empty();
        if changed && !dry_run {
            self.units.insert(key, next.clone());
        }
        let outcome = if !changed {
            "unchanged"
        } else if dry_run {
            "planned"
        } else {
            "ok"
        };
        let record = serde_json::json!({
            "outcome": outcome,
            "unit": unit,
            "scope": scope,
            "privileged": scope == "system",
            "dry_run": dry_run,
            "changed": changed,
            "daemon_reloaded": daemon_reloaded,
            "actions": actions,
            "commands": commands,
            "before": before,
            "after": next.to_snapshot(),
        });
        Ok((json_bytes(&record)?, 0))
    }

    fn notify_send(
        &mut self,
        map: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<(Vec<u8>, i32)> {
        let summary = map
            .get("summary")
            .and_then(serde_json::Value::as_str)
            .context("notify.send requires summary text")?;
        if summary.is_empty() {
            bail!("notify.send summary cannot be empty");
        }
        validate_field(summary, "notify.send summary", MAX_DESKTOP_FIELD_BYTES)?;
        let body = optional_bounded_str(map, "body", MAX_DESKTOP_FIELD_BYTES)?;
        let urgency = optional_enum(map, "urgency", &["low", "normal", "critical"], "normal")?;
        let icon = optional_bounded_str(map, "icon", 256)?;
        let app_name = optional_bounded_str(map, "app_name", 256)?;
        let replaces_id = map
            .get("replaces_id")
            .or_else(|| map.get("replace_id"))
            .map(|value| {
                value
                    .as_u64()
                    .context("notify.send replaces_id must be a nonnegative integer")
            })
            .transpose()?
            .unwrap_or(0);
        let timeout_ms = map
            .get("timeout_ms")
            .or_else(|| map.get("expire_ms"))
            .map(|value| {
                let n = value
                    .as_i64()
                    .context("notify.send timeout_ms must be an integer")?;
                if n < -1 {
                    bail!("notify.send timeout_ms must be >= -1");
                }
                Ok(n)
            })
            .transpose()?
            .unwrap_or(-1);

        if self.notifications.len() >= MAX_DESKTOP_LOG {
            bail!("virtual notification log limit is {MAX_DESKTOP_LOG}");
        }
        let id = if replaces_id > 0 {
            replaces_id
        } else {
            let assigned = self.next_notification_id;
            self.next_notification_id = self.next_notification_id.saturating_add(1);
            assigned
        };
        let record = serde_json::json!({
            "ok": true,
            "id": id,
            "summary": summary,
            "body": body,
            "urgency": urgency,
            "icon": icon,
            "app_name": app_name,
            "timeout_ms": timeout_ms,
        });
        self.notifications.push(record.clone());
        Ok((json_bytes(&record)?, 0))
    }

    fn omarchy_shell_summon(
        &mut self,
        map: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<(Vec<u8>, i32)> {
        let plugin = map
            .get("plugin")
            .and_then(serde_json::Value::as_str)
            .context("omarchy.shell.summon requires plugin identifier")?;
        if plugin.is_empty() {
            bail!("omarchy.shell.summon plugin cannot be empty");
        }
        validate_field(plugin, "omarchy.shell.summon plugin", 256)?;
        if plugin.bytes().any(|b| b.is_ascii_control()) {
            bail!("omarchy.shell.summon plugin cannot contain control characters");
        }
        let payload = map
            .get("payload")
            .cloned()
            .unwrap_or_else(|| serde_json::json!({}));
        let payload_text = serde_json::to_string(&payload)?;
        if payload_text.len() > MAX_DESKTOP_FIELD_BYTES {
            bail!("omarchy.shell.summon payload exceeds {MAX_DESKTOP_FIELD_BYTES} bytes");
        }
        let dry_run = optional_bool(map, "dry_run", false)?;
        let encoded = format!("summon\x1f{plugin}\x1f{payload_text}\x1e");
        if !dry_run {
            if self.shell_summons.len() >= MAX_DESKTOP_LOG {
                bail!("virtual Omarchy shell summon log limit is {MAX_DESKTOP_LOG}");
            }
            self.shell_summons.push(serde_json::json!({
                "plugin": plugin,
                "payload": payload,
                "encoded": encoded,
            }));
        }
        let record = serde_json::json!({
            "ok": true,
            "outcome": if dry_run { "dry_run" } else { "ok" },
            "reply": if dry_run { serde_json::Value::Null } else { serde_json::json!("OK") },
            "may_retry_safely": dry_run,
            "truncated": false,
            "dry_run": dry_run,
            "encoded": encoded,
        });
        Ok((json_bytes(&record)?, 0))
    }
}

fn json_bytes(value: &serde_json::Value) -> Result<Vec<u8>> {
    let mut out = serde_json::to_vec(value)?;
    out.push(b'\n');
    Ok(out)
}

fn validate_field(value: &str, label: &str, max_bytes: usize) -> Result<()> {
    if value.len() > max_bytes {
        bail!("{label} exceeds {max_bytes} bytes");
    }
    if value.contains('\0') {
        bail!("{label} cannot contain NUL bytes");
    }
    Ok(())
}

fn required_hypr_option(map: &serde_json::Map<String, serde_json::Value>) -> Result<&str> {
    let option = map
        .get("option")
        .and_then(serde_json::Value::as_str)
        .context("hypr option applet requires option path")?;
    if option.is_empty() || option.len() > 128 {
        bail!("hypr option path must be 1..=128 bytes");
    }
    if !option
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'.' | b'-'))
    {
        bail!("invalid hypr option path {option:?}");
    }
    Ok(option)
}

fn required_systemd_unit(map: &serde_json::Map<String, serde_json::Value>) -> Result<&str> {
    let unit = map
        .get("unit")
        .and_then(serde_json::Value::as_str)
        .context("systemd applet requires unit name")?;
    if unit.is_empty() || unit.len() > 256 {
        bail!("systemd unit name must be 1..=256 bytes");
    }
    if unit.starts_with('-')
        || !unit
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'@' | b'.' | b'_' | b':' | b'-'))
    {
        bail!("invalid systemd unit name {unit:?}");
    }
    Ok(unit)
}

fn optional_systemd_scope(map: &serde_json::Map<String, serde_json::Value>) -> Result<&str> {
    optional_enum(map, "scope", &["user", "system"], "user")
}

fn optional_enum<'a>(
    map: &'a serde_json::Map<String, serde_json::Value>,
    key: &str,
    allowed: &[&'a str],
    default: &'a str,
) -> Result<&'a str> {
    let Some(value) = map.get(key) else {
        return Ok(default);
    };
    let text = value
        .as_str()
        .with_context(|| format!("{key} must be a string"))?;
    allowed
        .iter()
        .copied()
        .find(|candidate| *candidate == text)
        .with_context(|| format!("invalid {key} {text:?}"))
}

fn optional_bool(
    map: &serde_json::Map<String, serde_json::Value>,
    key: &str,
    default: bool,
) -> Result<bool> {
    match map.get(key) {
        Some(value) => value
            .as_bool()
            .with_context(|| format!("{key} must be a boolean")),
        None => Ok(default),
    }
}

fn optional_bounded_str<'a>(
    map: &'a serde_json::Map<String, serde_json::Value>,
    key: &str,
    max_bytes: usize,
) -> Result<Option<&'a str>> {
    let Some(value) = map.get(key) else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let text = value
        .as_str()
        .with_context(|| format!("{key} must be a string"))?;
    validate_field(text, key, max_bytes)?;
    Ok(Some(text))
}

fn systemd_show_argv(scope: &str, unit: &str) -> Vec<String> {
    let mut argv = vec!["systemctl".to_owned()];
    if scope == "user" {
        argv.push("--user".to_owned());
    }
    argv.push("show".to_owned());
    argv.push("--".to_owned());
    argv.push(unit.to_owned());
    argv
}

#[cfg(test)]
mod desktop_tests {
    use super::*;

    fn call(
        state: &mut DesktopState,
        name: &str,
        args: serde_json::Value,
    ) -> (serde_json::Value, i32) {
        let (bytes, status) = state.invoke(name, &args).expect("desktop applet call");
        let parsed = serde_json::from_slice(&bytes).expect("JSON output");
        (parsed, status)
    }

    #[test]
    fn hypr_options_clients_monitors_and_dispatch_are_deterministic() {
        let mut state = DesktopState::default();
        let (before, status) = call(
            &mut state,
            "hypr.get_option",
            serde_json::json!({ "option": "general:gaps_in" }),
        );
        assert_eq!(status, 0);
        assert_eq!(before["value"], serde_json::json!(5));

        let (updated, status) = call(
            &mut state,
            "hypr.set_option",
            serde_json::json!({ "option": "general:gaps_in", "value": 0 }),
        );
        assert_eq!(status, 0);
        assert_eq!(updated["previous"], serde_json::json!(5));
        assert_eq!(updated["changed"], serde_json::json!(true));

        let (missing, status) = call(
            &mut state,
            "hypr.get_option",
            serde_json::json!({ "option": "unknown:key" }),
        );
        assert_eq!(status, 1);
        assert_eq!(missing["set"], serde_json::json!(false));

        let (clients, _) = call(&mut state, "hypr.clients", serde_json::json!({}));
        assert_eq!(clients.as_array().unwrap().len(), 3);
        let (monitors, _) = call(&mut state, "hypr.monitors", serde_json::json!({}));
        assert_eq!(monitors.as_array().unwrap().len(), 2);

        let (out, status) = state
            .invoke(
                "hypr.dispatch",
                &serde_json::json!({ "arguments": ["focuswindow", "class:chromium"] }),
            )
            .unwrap();
        assert_eq!(status, 0);
        assert_eq!(out, b"ok\n");
        assert_eq!(state.active_class(), "chromium");
        assert_eq!(state.active_workspace(), 2);
        assert_eq!(state.dispatches().len(), 1);
        assert!(state
            .invoke(
                "hypr.dispatch",
                &serde_json::json!({ "arguments": ["exec", "sh"] })
            )
            .is_err());
    }

    #[test]
    fn systemd_unit_state_and_ensure_support_dry_run_and_apply() {
        let mut state = DesktopState::default();
        let (initial, _) = call(
            &mut state,
            "systemd.unit_state",
            serde_json::json!({ "unit": "hypridle.service", "scope": "user" }),
        );
        assert_eq!(initial["outcome"], serde_json::json!("inactive"));
        assert_eq!(initial["enabled"], serde_json::json!("disabled"));

        let (planned, _) = call(
            &mut state,
            "systemd.ensure",
            serde_json::json!({
                "unit": "hypridle.service",
                "scope": "user",
                "enabled": "enabled",
                "active": "active",
                "dry_run": true
            }),
        );
        assert_eq!(planned["outcome"], serde_json::json!("planned"));
        assert_eq!(planned["changed"], serde_json::json!(true));
        assert_eq!(planned["actions"], serde_json::json!(["enable", "start"]));

        let (still_inactive, _) = call(
            &mut state,
            "systemd.unit_state",
            serde_json::json!({ "unit": "hypridle.service", "scope": "user" }),
        );
        assert_eq!(still_inactive["outcome"], serde_json::json!("inactive"));

        let (applied, _) = call(
            &mut state,
            "systemd.ensure",
            serde_json::json!({
                "unit": "hypridle.service",
                "scope": "user",
                "enabled": "enabled",
                "active": "active",
                "dry_run": false
            }),
        );
        assert_eq!(applied["outcome"], serde_json::json!("ok"));
        let (noop, _) = call(
            &mut state,
            "systemd.ensure",
            serde_json::json!({
                "unit": "hypridle.service",
                "scope": "user",
                "enabled": "enabled",
                "active": "active",
                "dry_run": false
            }),
        );
        assert_eq!(noop["outcome"], serde_json::json!("unchanged"));
        assert_eq!(noop["changed"], serde_json::json!(false));

        let (reloaded, _) = call(
            &mut state,
            "systemd.ensure",
            serde_json::json!({ "unit": "mako.service", "scope": "user" }),
        );
        assert_eq!(reloaded["daemon_reloaded"], serde_json::json!(true));
        assert_eq!(reloaded["actions"], serde_json::json!(["daemon-reload"]));
    }

    #[test]
    fn notify_and_omarchy_shell_summon_record_bounded_events() {
        let mut state = DesktopState::default();
        let (first, _) = call(
            &mut state,
            "notify.send",
            serde_json::json!({ "summary": "Gaps off", "urgency": "low" }),
        );
        assert_eq!(first["id"], serde_json::json!(1));
        let (replaced, _) = call(
            &mut state,
            "notify.send",
            serde_json::json!({
                "summary": "Gaps on",
                "replaces_id": 1,
                "urgency": "normal"
            }),
        );
        assert_eq!(replaced["id"], serde_json::json!(1));
        assert_eq!(state.notifications().len(), 2);

        let (dry, _) = call(
            &mut state,
            "omarchy.shell.summon",
            serde_json::json!({ "plugin": "omarchy.menu", "dry_run": true }),
        );
        assert_eq!(dry["outcome"], serde_json::json!("dry_run"));
        assert_eq!(dry["may_retry_safely"], serde_json::json!(true));
        assert!(state.shell_summons().is_empty());

        let (live, _) = call(
            &mut state,
            "omarchy.shell.summon",
            serde_json::json!({ "plugin": "omarchy.menu", "payload": { "tab": "themes" } }),
        );
        assert_eq!(live["outcome"], serde_json::json!("ok"));
        assert_eq!(live["reply"], serde_json::json!("OK"));
        assert_eq!(state.shell_summons().len(), 1);
    }
}
