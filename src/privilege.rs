//! Privileged steps: a step that can run a command with elevated rights, or that can
//! run another program chosen by its arguments.
//!
//! Classification is by executable name, after its directory and any `.exe` suffix
//! are removed, compared case-insensitively. Both the name written in the program and
//! the name of the executable that would actually run (the canonical resolved path,
//! see `capabilities::check_privileged_launch`) are checked, so an absolute path
//! or a `PATH` alias that keeps the listed file name, and a symlink whose
//! canonical target keeps the listed file name, are still classified the same
//! way. A trailing version (`python3.12`, `lua5.4`) is ignored the same
//! way. A renamed copy or hardlink (same bytes, unlisted file name) is not
//! recognised: classification is by name, not content. A name that is not on a list is not
//! recognised: this is a review aid and a policy hook, not a sandbox and not a
//! complete confinement boundary. Fail-closed enforcement is the strict capability
//! policy itself with OS confinement in untrusted mode; `deny_privileged` only
//! refuses the known names below.
//!
//! The lists are conservative. `deny_privileged` in a capability policy refuses every
//! listed elevator, and it also refuses every wrapper and shell listed here whatever
//! their arguments, because their arguments can name a program the program text
//! never mentions (including host-escape, scheduling, D-Bus, and desktop-launch
//! arguments such as `flatpak-spawn --host`, `at` job text, a `systemd1` D-Bus call,
//! or `gio open`). A wrapper can be allowed by exact normalized name with
//! `allow_wrappers`. Elevators cannot be allowed.

/// Executables that run a command with elevated rights.
pub const ELEVATORS: &[&str] = &[
    "sudo",
    "sudo-rs",
    "pkexec",
    "doas",
    "run0",
    "su",
    "runuser",
    "systemd-run",
    "machinectl",
    "gsudo",
    "please",
    "runas",
    "sg",
    "newgrp",
];

/// Launchers whose argument list can name another program to run.
pub const WRAPPERS: &[&str] = &[
    "env",
    "nice",
    "nohup",
    "timeout",
    "stdbuf",
    "setsid",
    "busybox",
    "flock",
    "chroot",
    "unshare",
    "nsenter",
    "ionice",
    "chrt",
    "taskset",
    "time",
    "watch",
    "script",
    "start-stop-daemon",
    "setpriv",
    // Command runners and sandbox or session launchers that start another program.
    "find",
    "fd",
    "xargs",
    "ssh",
    "parallel",
    "strace",
    "gdb",
    "fakeroot",
    "capsh",
    "bwrap",
    "firejail",
    "tmux",
    "screen",
    "expect",
    // Container-host escape and container CLIs: the arguments name the program
    // that runs outside Execute's view (for example `flatpak-spawn --host`,
    // `toolbox run`, `docker exec`, `kubectl exec`). Denied whatever the
    // subcommand, so a benign-looking invocation cannot pass as harmless.
    "flatpak-spawn",
    "host-spawn",
    "distrobox",
    "distrobox-host-exec",
    "toolbox",
    "docker",
    "podman",
    "kubectl",
    // Scheduling and deferred execution: the command runs later, outside the run.
    "at",
    "batch",
    "crontab",
    // D-Bus launchers: a message can start a transient unit, activate a name,
    // or reach host services such as `org.freedesktop.systemd1` and
    // `org.freedesktop.Flatpak`. Denied whatever the destination.
    "dbus-send",
    "gdbus",
    "busctl",
    // Desktop launchers: the arguments name a URI or file handed to a desktop
    // handler outside Execute's view (for example `gio open`).
    "xdg-open",
    "gio",
];

/// Interpreters, text processors and tools with command hooks (`awk 'BEGIN{system()}'`,
/// `sed e`, `git -c core.pager=`, `tar --to-command`, `less !`). They are ordinary glue
/// in most scripts, and their program text is usually visible in the step's arguments,
/// so `explain` and the effects gate do not mark them privileged. A capability policy
/// with `deny_privileged` treats them as wrappers: refused unless `allow_wrappers` names
/// them.
pub const INTERPRETERS: &[&str] = &[
    "python", "python2", "python3", "pypy", "pypy3", "perl", "ruby", "node", "nodejs", "lua",
    "php", "awk", "gawk", "mawk", "nawk", "sed", "git", "make", "gmake", "tar", "rsync", "vim",
    "vi", "less", "man",
];

/// Shells. A shell runs a command string, a script, or standard input, so its
/// arguments can name any program. They are denied whatever their arguments are.
pub const SHELLS: &[&str] = &[
    "sh",
    "bash",
    "dash",
    "zsh",
    "fish",
    "ksh",
    "mksh",
    "ash",
    "csh",
    "tcsh",
    "yash",
    "posh",
    "cmd",
    "powershell",
    "pwsh",
];

/// How an executable relates to privilege. Higher variants are more restrictive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Privilege {
    Standard,
    /// A launcher whose arguments can name another program.
    Wrapper,
    /// A known privilege elevator.
    Elevator,
}

impl Privilege {
    /// The stable label used in machine-readable output.
    pub fn label(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Wrapper => "wrapper",
            Self::Elevator => "elevator",
        }
    }
}

/// The normalized name of an executable: its file name, without a `.exe` suffix in
/// any case, in lowercase. Returns `None` when there is no file name.
pub fn normalized_name(binary: &str) -> Option<String> {
    // Both separators are honoured on every platform, so a Windows path is classified
    // the same way when this runs elsewhere.
    let file = binary.rsplit(['/', '\\']).next()?;
    if file.is_empty() {
        return None;
    }
    let stem = match file.get(file.len().saturating_sub(4)..) {
        Some(suffix) if file.len() > 4 && suffix.eq_ignore_ascii_case(".exe") => {
            &file[..file.len() - 4]
        }
        _ => file,
    };
    Some(stem.to_ascii_lowercase())
}

/// `name` without a trailing version (`python3.12` -> `python`, `lua5.4` -> `lua`,
/// `node-18` -> `node`), so versioned installs are classified like the plain name.
fn unversioned(name: &str) -> &str {
    let stem = name.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
    let stem = stem.strip_suffix('-').unwrap_or(stem);
    if stem.is_empty() {
        name
    } else {
        stem
    }
}

fn classify_one(name: &str) -> Privilege {
    let base = classify_exact(name);
    let unversioned = unversioned(name);
    if unversioned == name {
        base
    } else {
        base.max(classify_exact(unversioned))
    }
}

fn classify_exact(name: &str) -> Privilege {
    if ELEVATORS.contains(&name) {
        Privilege::Elevator
    } else if WRAPPERS.contains(&name) || INTERPRETERS.contains(&name) || SHELLS.contains(&name) {
        Privilege::Wrapper
    } else {
        Privilege::Standard
    }
}

/// The most restrictive classification of any of the given executable names.
pub fn classify_names<'a>(binaries: impl IntoIterator<Item = &'a str>) -> Privilege {
    binaries
        .into_iter()
        .filter_map(normalized_name)
        .map(|name| classify_one(&name))
        .max()
        .unwrap_or(Privilege::Standard)
}

/// Classify one executable by name, as written in the program.
pub fn classify(binary: &str) -> Privilege {
    classify_names([binary])
}

/// Whether a binary name or path is a known privilege elevator.
pub fn is_elevator(binary: &str) -> bool {
    classify(binary) == Privilege::Elevator
}

/// Whether a step is privileged or is a wrapper that can run another program. This is
/// the name-only answer; `explain` combines it with the resolved path below so an
/// alias, symlink, or absolute path to a listed program is still privileged.
pub fn is_privileged_invocation(binary: &str) -> bool {
    match classify(binary) {
        Privilege::Standard => false,
        Privilege::Wrapper => !is_interpreter(binary),
        Privilege::Elevator => true,
    }
}

/// Whether an explain row is a privileged step, given the binary as written and the
/// canonical resolved path when it is known. An invocation whose binary is unknown
/// is privileged, so an unclassified step cannot pass as harmless. A known binary
/// that resolves to a listed launcher or elevator is privileged even when the
/// written name is an unlisted alias, which keeps `explain` consistent with
/// `capabilities::check_privileged_launch`. A symlink whose canonical target
/// keeps the listed file name is likewise caught. A renamed copy or hardlink
/// whose file name is not listed is not recognised, and an alias that fails to
/// resolve falls back to the written name, so runtime enforcement remains
/// authoritative.
pub fn is_privileged_step(binary: Option<&str>, resolved_path: Option<&str>) -> bool {
    if let Some(path) = resolved_path {
        let privileged = match classify(path) {
            Privilege::Standard => false,
            Privilege::Wrapper => !is_interpreter(path),
            Privilege::Elevator => true,
        };
        if privileged {
            return true;
        }
    }
    binary.is_none_or(is_privileged_invocation)
}

/// Whether the name is on [`INTERPRETERS`]: a wrapper for `deny_privileged`, but not
/// marked privileged by `explain`.
pub fn is_interpreter(binary: &str) -> bool {
    normalized_name(binary).is_some_and(|name| {
        INTERPRETERS.contains(&name.as_str()) || INTERPRETERS.contains(&unversioned(&name))
    })
}

/// Validated drop-in install (issue #321): stage a copy beside the target, validate the
/// staged copy with the owning tool, install it atomically, run the matching reload, and
/// put the previous bytes back when the reload fails.
///
/// The sequence is written over injected steps so it can be tested without root and
/// without the real tools. The caller supplies:
/// - `validate(staged)`: runs the owning tool's checker on the staged path;
/// - `install(replacement, target)`: atomically replaces the target with the staged bytes
///   (owner, group and mode are this step's job), or removes the target;
/// - `reload()`: runs the matching reload.
///
/// Staged copy naming. The staged file is `execute-stage-<pid>-<n>.tmp` in the target's
/// own directory, so the final rename stays on one filesystem and is atomic. The name
/// contains a `.` and does not end in `~`: sudo ignores files in `sudoers.d` whose names
/// contain a `.` or end in `~`, so a staged copy that is left behind by a crash is never
/// read as a live sudoers file. The `.tmp` suffix is also not a suffix any drop-in
/// directory loads (`.conf`, `.rules`, ...). The name is created with `create_new`, so it
/// never reuses an existing file. On Unix the staged copy is created with mode 0600.
///
/// Placement. This module is self-contained and uses no helper from `applets`. The
/// `applets::transaction` helpers are `pub(super)` to `applets`, so they cannot be reached
/// from here. The applet that finally calls `install_dropin` (`system.install_dropin`)
/// should live in `applets`, and it must run the whole sequence under the elevated helper,
/// because staging writes into `/etc/...`.
pub mod dropin {
    use std::fmt::Write as _;
    use std::fs::{self, OpenOptions};
    use std::io::{ErrorKind, Write};
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};

    use sha2::{Digest, Sha256};

    static STAGE_SEQ: AtomicU64 = AtomicU64::new(0);
    const STAGE_ATTEMPTS: u32 = 100;

    /// What the install step should leave at the target.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Replacement<'a> {
        /// Atomically replace the target with the bytes of this staged file.
        Staged(&'a Path),
        /// Remove the target. Used only to undo an install of a file that did not exist.
        Remove,
    }

    /// What happened when the reload failed and the previous state was restored.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Rollback {
        /// The previous bytes are back (or the target is gone again) and the second reload
        /// succeeded.
        Restored,
        /// The previous state is back, but the reload that followed the restore also failed.
        RestoredReloadFailed { message: String },
        /// The restore itself failed. The new bytes are still at `left_in_place`.
        RestoreFailed {
            message: String,
            left_in_place: PathBuf,
        },
        /// Rollback was disabled (`rollback_on_reload_failure: false`), so the new bytes
        /// were left in place.
        Skipped,
    }

    /// Built-in validation, permission, and reload defaults for a drop-in directory.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct DropinProfile {
        /// Short stable identifier for this profile (for example `"sudoers.d"`).
        pub name: &'static str,
        /// Directory components matched against the target's parent directories.
        pub dir_parts: &'static [&'static str],
        /// When true, match `dir_parts` anywhere inside the target's ancestor directories
        /// (for example `/etc/systemd/system/foo.service.d/override.conf`). When false,
        /// `dir_parts` must match the target's immediate parent directory suffix.
        pub match_subtree: bool,
        /// Default validator argv prefix; empty when no safe offline staged validator exists.
        pub validate_argv: &'static [&'static str],
        /// Whether the staged file path is appended as the final argument to `validate_argv`.
        pub validate_appends_path: bool,
        /// Default reload commands executed in order after installing the drop-in.
        pub reload_commands: &'static [&'static [&'static str]],
        /// Optional named reload action corresponding to `reload_commands`.
        pub reload_action: Option<&'static str>,
        /// Default octal mode applied on Unix when the caller omits `mode`.
        pub default_mode: Option<&'static str>,
        /// Whether the owning tool ignores filenames containing `.` or ending in `~`.
        pub forbid_dots_in_name: bool,
    }

    /// Built-in directory-keyed drop-in profiles (issue #321).
    pub const DROPIN_PROFILES: &[DropinProfile] = &[
        DropinProfile {
            name: "sudoers.d",
            dir_parts: &["sudoers.d"],
            match_subtree: false,
            validate_argv: &["visudo", "-cf"],
            validate_appends_path: true,
            reload_commands: &[],
            reload_action: None,
            default_mode: Some("0440"),
            forbid_dots_in_name: true,
        },
        DropinProfile {
            name: "sshd_config.d",
            dir_parts: &["sshd_config.d"],
            match_subtree: false,
            validate_argv: &["sshd", "-t", "-f"],
            validate_appends_path: true,
            reload_commands: &[&["systemctl", "reload", "ssh"]],
            reload_action: Some("reload-ssh"),
            default_mode: Some("0644"),
            forbid_dots_in_name: false,
        },
        DropinProfile {
            name: "sysctl.d",
            dir_parts: &["sysctl.d"],
            match_subtree: false,
            validate_argv: &[],
            validate_appends_path: false,
            reload_commands: &[&["sysctl", "--system"]],
            reload_action: Some("sysctl-system"),
            default_mode: Some("0644"),
            forbid_dots_in_name: false,
        },
        DropinProfile {
            name: "udev/rules.d",
            dir_parts: &["udev", "rules.d"],
            match_subtree: false,
            validate_argv: &["udevadm", "verify"],
            validate_appends_path: true,
            reload_commands: &[&["udevadm", "control", "--reload"], &["udevadm", "trigger"]],
            reload_action: Some("udev-reload"),
            default_mode: Some("0644"),
            forbid_dots_in_name: false,
        },
        DropinProfile {
            name: "systemd/system",
            dir_parts: &["systemd", "system"],
            match_subtree: true,
            validate_argv: &["systemd-analyze", "verify"],
            validate_appends_path: true,
            reload_commands: &[&["systemctl", "daemon-reload"]],
            reload_action: Some("daemon-reload"),
            default_mode: Some("0644"),
            forbid_dots_in_name: false,
        },
        DropinProfile {
            name: "netplan",
            dir_parts: &["netplan"],
            match_subtree: false,
            validate_argv: &["netplan", "generate"],
            validate_appends_path: false,
            reload_commands: &[],
            reload_action: None,
            default_mode: Some("0600"),
            forbid_dots_in_name: false,
        },
    ];

    /// Look up the built-in drop-in profile matching `path`'s parent directory.
    /// Matches both `/` and `\` separators so path classification is consistent across
    /// platforms and relative fixture paths such as `sysctl.d/99-example.conf`.
    pub fn profile_for_path(path: &Path) -> Option<&'static DropinProfile> {
        let raw = path.to_string_lossy();
        let segments: Vec<&str> = raw
            .split(['/', '\\'])
            .filter(|segment| !segment.is_empty() && *segment != ".")
            .collect();
        if segments.len() < 2 {
            return None;
        }
        let parent = &segments[..segments.len() - 1];
        DROPIN_PROFILES.iter().find(|profile| {
            let needle = profile.dir_parts;
            if needle.is_empty() || parent.len() < needle.len() {
                return false;
            }
            if profile.match_subtree {
                parent.windows(needle.len()).any(|window| window == needle)
            } else {
                parent[parent.len() - needle.len()..] == *needle
            }
        })
    }

    /// Resolve a named reload action to its argument vectors.
    pub fn reload_action_argv(name: &str) -> Option<Vec<Vec<String>>> {
        let commands: &[&[&str]] = match name {
            "none" => &[],
            "daemon-reload" => &[&["systemctl", "daemon-reload"]],
            "reload-ssh" => &[&["systemctl", "reload", "ssh"]],
            "sysctl-system" => &[&["sysctl", "--system"]],
            "udev-reload" => &[&["udevadm", "control", "--reload"], &["udevadm", "trigger"]],
            "netplan-generate" => &[&["netplan", "generate"]],
            _ => return None,
        };
        Some(
            commands
                .iter()
                .map(|argv| argv.iter().map(|part| (*part).to_string()).collect())
                .collect(),
        )
    }

    /// The first failure in the sequence. Nothing after it ran.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Failure {
        /// The target could not be read, so the previous state is unknown.
        Read { message: String },
        /// The staged copy could not be created. Nothing was installed.
        Stage { message: String },
        /// The validator refused the staged copy. The target was not touched.
        Validation { message: String },
        /// The install step failed. No reload ran.
        Install { message: String },
        /// The install succeeded and the reload failed. `rollback` says what was done.
        Reload { message: String, rollback: Rollback },
    }

    /// The result of `install_dropin`.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Outcome {
        /// The target now holds the new bytes (an install ran and succeeded).
        pub changed: bool,
        /// The validator accepted the staged copy.
        pub validated: bool,
        /// The reload for the new bytes succeeded.
        pub reloaded: bool,
        /// SHA-256 of the bytes the target held before the call, if it existed.
        pub previous_sha256: Option<String>,
        /// The first failure, if any.
        pub failure: Option<Failure>,
        /// Staged copies that could not be removed. Empty when cleanup succeeded.
        pub staged_leftovers: Vec<PathBuf>,
    }

    /// Stage, validate, install and reload `new_bytes` at `target`. See the module
    /// documentation for the steps and their contract.
    ///
    /// If the target already holds exactly `new_bytes`, no step runs and `changed` is false.
    pub fn install_dropin<V, I, R>(
        target: &Path,
        new_bytes: &[u8],
        validate: V,
        install: I,
        reload: R,
    ) -> Outcome
    where
        V: FnMut(&Path) -> Result<(), String>,
        I: FnMut(Replacement<'_>, &Path) -> Result<(), String>,
        R: FnMut() -> Result<(), String>,
    {
        install_dropin_with_options(target, new_bytes, true, false, validate, install, reload)
    }

    /// Stage, validate, install and reload `new_bytes` at `target` with explicit
    /// `rollback_on_reload_failure` and `dry_run` controls.
    ///
    /// - If the target already holds exactly `new_bytes`, no step runs and `changed` is false.
    /// - If `dry_run` is true and bytes differ, no step runs and `changed` is true.
    /// - If `rollback_on_reload_failure` is false and `reload` fails, the newly installed
    ///   bytes are left in place and `Rollback::Skipped` is reported.
    pub fn install_dropin_with_options<V, I, R>(
        target: &Path,
        new_bytes: &[u8],
        rollback_on_reload_failure: bool,
        dry_run: bool,
        mut validate: V,
        mut install: I,
        mut reload: R,
    ) -> Outcome
    where
        V: FnMut(&Path) -> Result<(), String>,
        I: FnMut(Replacement<'_>, &Path) -> Result<(), String>,
        R: FnMut() -> Result<(), String>,
    {
        let previous = match fs::read(target) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == ErrorKind::NotFound => None,
            Err(error) => {
                return Outcome {
                    failure: Some(Failure::Read {
                        message: format!("cannot read {}: {error}", target.display()),
                    }),
                    ..Outcome::empty(None)
                };
            }
        };
        let previous_sha256 = previous.as_deref().map(sha256_hex);
        if previous.as_deref() == Some(new_bytes) {
            return Outcome::empty(previous_sha256);
        }
        if dry_run {
            return Outcome {
                changed: true,
                ..Outcome::empty(previous_sha256)
            };
        }

        let mut out = Outcome::empty(previous_sha256);
        let stage = match create_stage(target, new_bytes) {
            Ok(stage) => stage,
            Err(message) => {
                out.failure = Some(Failure::Stage { message });
                return out;
            }
        };
        if let Err(message) = validate(&stage.path) {
            out.failure = Some(Failure::Validation { message });
            out.staged_leftovers.extend(stage.finish());
            return out;
        }
        out.validated = true;
        let installed = install(Replacement::Staged(&stage.path), target);
        out.staged_leftovers.extend(stage.finish());
        if let Err(message) = installed {
            out.failure = Some(Failure::Install { message });
            return out;
        }
        out.changed = true;

        if let Err(reload_message) = reload() {
            let rollback = if rollback_on_reload_failure {
                let restored = match previous.as_deref() {
                    Some(bytes) => match create_stage(target, bytes) {
                        Ok(stage) => {
                            let result = install(Replacement::Staged(&stage.path), target);
                            out.staged_leftovers.extend(stage.finish());
                            result
                        }
                        Err(message) => Err(message),
                    },
                    None => install(Replacement::Remove, target),
                };
                match restored {
                    Err(message) => Rollback::RestoreFailed {
                        message,
                        left_in_place: target.to_path_buf(),
                    },
                    Ok(()) => match reload() {
                        Ok(()) => Rollback::Restored,
                        Err(message) => Rollback::RestoredReloadFailed { message },
                    },
                }
            } else {
                Rollback::Skipped
            };
            out.changed = true;
            out.failure = Some(Failure::Reload {
                message: reload_message,
                rollback,
            });
            return out;
        }
        out.reloaded = true;
        out
    }

    impl Outcome {
        fn empty(previous_sha256: Option<String>) -> Self {
            Self {
                changed: false,
                validated: false,
                reloaded: false,
                previous_sha256,
                failure: None,
                staged_leftovers: Vec::new(),
            }
        }
    }

    /// A staged copy. It is removed when `finish` is called, and on drop if it was not.
    struct Stage {
        path: PathBuf,
        done: bool,
    }

    impl Stage {
        /// Remove the staged copy. Returns its path if it could not be removed.
        fn finish(mut self) -> Option<PathBuf> {
            self.done = true;
            match fs::remove_file(&self.path) {
                Ok(()) => None,
                Err(error) if error.kind() == ErrorKind::NotFound => None,
                Err(_) => Some(self.path.clone()),
            }
        }
    }

    impl Drop for Stage {
        fn drop(&mut self) {
            if !self.done {
                fs::remove_file(&self.path).ok();
            }
        }
    }

    fn create_stage(target: &Path, bytes: &[u8]) -> Result<Stage, String> {
        let dir = match target.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        };
        let pid = std::process::id();
        for _ in 0..STAGE_ATTEMPTS {
            let sequence = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = dir.join(format!("execute-stage-{pid}-{sequence}.tmp"));
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            match options.open(&path) {
                Ok(mut file) => {
                    // The guard exists before the write, so a failed write still removes it.
                    let stage = Stage { path, done: false };
                    file.write_all(bytes)
                        .and_then(|()| file.sync_all())
                        .map_err(|error| {
                            format!("cannot write staged copy {}: {error}", stage.path.display())
                        })?;
                    return Ok(stage);
                }
                Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(format!(
                        "cannot create staged copy in {}: {error}",
                        dir.display()
                    ));
                }
            }
        }
        Err(format!(
            "no free staged-copy name in {} after {STAGE_ATTEMPTS} attempts",
            dir.display()
        ))
    }

    /// Lowercase hexadecimal SHA-256 digest of `bytes`.
    pub fn sha256_hex(bytes: &[u8]) -> String {
        let mut hex = String::with_capacity(64);
        for byte in Sha256::digest(bytes) {
            let _ = write!(hex, "{byte:02x}");
        }
        hex
    }

    /// The command for an argument vector. The target or staged path, when given, is
    /// appended as its own argument. Nothing goes through a shell. An empty vector is an
    /// error, not a panic.
    pub fn command_for(argv: &[String], path: Option<&Path>) -> Result<Command, String> {
        let (program, args) = argv
            .split_first()
            .ok_or_else(|| "empty command: the manifest gives no program".to_string())?;
        let mut command = Command::new(program);
        command.args(args);
        if let Some(path) = path {
            command.arg(path);
        }
        Ok(command)
    }

    /// Run an argument vector (see [`command_for`]). The error is the command's stderr, or
    /// its stdout, or its exit status.
    pub fn run_argv(argv: &[String], path: Option<&Path>) -> Result<(), String> {
        let mut command = command_for(argv, path)?;
        let program = command.get_program().to_string_lossy().into_owned();
        let output = command
            .output()
            .map_err(|error| format!("cannot run {program}: {error}"))?;
        if output.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        Err(if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            format!("{program} exited with {}", output.status)
        })
    }
}

/// The runtime-owned sudo session (issue #320).
///
/// Omarchy's update script asks for the password once with `sudo true` (not `sudo -v`:
/// under the default `verifypw=all`, `-v` prompts even with passwordless sudo enabled),
/// refreshes the timestamp every 60 seconds while the run lives, revokes it with `sudo -k`
/// on every exit path, and withdraws it before third-party code runs. Those later calls
/// authenticate with the non-updating form (`sudo -N`).
///
/// This module holds the argument vectors and the state machine. It runs nothing itself:
/// the injected runner executes each `SudoCall` exactly as given (no shell), and it is the
/// only place sudo runs. The caller passes `now` to `authorize` and `tick`, so there is no
/// clock, thread or timer here. No password, prompt text or other user input is in an
/// argument vector, an environment entry or an event. sudo reads the password itself from
/// the terminal the runner gives it.
///
/// Lifetime limit. `Drop` runs only when the process unwinds. A process killed with
/// SIGKILL runs no code, so its timestamp survives until `timestamp_timeout` expires. The
/// runtime must stop the keepalive with the run and must revoke through a helper that
/// outlives a killed run (issue #320). This module cannot do that alone.
pub mod sudo_session {
    use std::ffi::{OsStr, OsString};
    use std::fmt;
    use std::io;
    use std::process::{Command, Stdio};
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    /// Optional environment override for the `sudo` executable path, primarily for
    /// deterministic tests with a fake `sudo` script. Empty values are ignored.
    pub const SUDO_BIN_ENV: &str = "EXECUTE_SUDO_BIN";

    /// How long after a successful authorize or refresh `tick` waits before refreshing.
    /// Omarchy refreshes every 60 seconds.
    pub const REFRESH_INTERVAL: Duration = Duration::from_secs(60);

    /// The PATH every sudo call runs with. It is fixed and holds no user or package
    /// directory, so a `sudo` or `true` placed earlier in the user's PATH (or in a
    /// PKGBUILD's) is never the one that runs. It is the Ubuntu and Debian `secure_path`
    /// list, which sudo uses by default there.
    pub const SANITIZED_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

    /// The environment every sudo call runs with. `LC_ALL=C` keeps sudo's messages in one
    /// language, so nothing that reads them depends on the user's locale.
    pub const SUDO_ENV: &[(&str, &str)] = &[("PATH", SANITIZED_PATH), ("LC_ALL", "C")];

    /// One sudo invocation as data: `argv[0]` is `sudo`, and `env` is the complete
    /// environment it runs with. The runner executes this exactly, without a shell.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct SudoCall {
        pub argv: Vec<OsString>,
        pub env: &'static [(&'static str, &'static str)],
    }

    fn call(args: &[&str]) -> SudoCall {
        SudoCall {
            argv: std::iter::once("sudo")
                .chain(args.iter().copied())
                .map(OsString::from)
                .collect(),
            env: SUDO_ENV,
        }
    }

    /// `sudo true`: the prompting authorization. It is not `sudo -v`, which prompts under
    /// the default `verifypw=all` even when passwordless sudo is enabled.
    pub fn authorize_call() -> SudoCall {
        call(&["true"])
    }

    /// `sudo -n true`: refresh the timestamp. `-n` makes sudo fail instead of prompting.
    pub fn refresh_call() -> SudoCall {
        call(&["-n", "true"])
    }

    /// `sudo -k`: drop the cached credential.
    pub fn revoke_call() -> SudoCall {
        call(&["-k"])
    }

    /// `sudo -N <command...>`: the non-updating form, for a command run in an untrusted
    /// phase. The command is a vector of arguments, never a shell string.
    pub fn no_update_call(command: &[OsString]) -> SudoCall {
        let mut argv = vec![OsString::from("sudo"), OsString::from("-N")];
        argv.extend(command.iter().cloned());
        SudoCall {
            argv,
            env: SUDO_ENV,
        }
    }

    /// `sudo -n -- <command...>`: run a fixed command without prompting. `-n` makes sudo fail
    /// instead of asking for a password, and `--` ends sudo's own options, so the first word
    /// of the command is never read as a sudo option. The command is a vector, never a shell.
    pub fn non_interactive_call(command: &[OsString]) -> SudoCall {
        let mut argv = vec![
            OsString::from("sudo"),
            OsString::from("-n"),
            OsString::from("--"),
        ];
        argv.extend(command.iter().cloned());
        SudoCall {
            argv,
            env: SUDO_ENV,
        }
    }

    /// The part of an exit status the session needs. A process the runner could not start
    /// is reported as an `Err` from the runner instead.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Exit {
        pub success: bool,
        pub code: Option<i32>,
    }

    /// What a transition did. It carries no password and no user input.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum SudoEvent {
        Authorized,
        Refreshed,
        RefreshFailed,
        Withheld,
        Revoked,
        RevokeFailed,
    }

    impl SudoEvent {
        /// Stable lowercase label used in JSON reports and logs.
        pub fn label(self) -> &'static str {
            match self {
                Self::Authorized => "authorized",
                Self::Refreshed => "refreshed",
                Self::RefreshFailed => "refresh_failed",
                Self::Withheld => "withheld",
                Self::Revoked => "revoked",
                Self::RevokeFailed => "revoke_failed",
            }
        }
    }

    /// A refused or failed transition.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum SudoError {
        /// `sudo true` failed (wrong password, no permission, or cancelled). The session
        /// stays Unauthorized.
        AuthorizeFailed { code: Option<i32> },
        /// `authorize` was called on a session that is not Unauthorized. No sudo ran.
        NotUnauthorized,
    }

    impl fmt::Display for SudoError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::AuthorizeFailed { code: Some(code) } => {
                    write!(formatter, "sudo authorization failed with exit code {code}")
                }
                Self::AuthorizeFailed { code: None } => {
                    write!(formatter, "sudo authorization failed")
                }
                Self::NotUnauthorized => {
                    write!(
                        formatter,
                        "sudo session is already active, withheld, or ended"
                    )
                }
            }
        }
    }

    impl std::error::Error for SudoError {}

    /// Requested sudo session caching mode.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub enum SudoMode {
        /// Prompt once via `sudo true` and refresh in a keepalive child until revoked,
        /// withheld, or the process exits.
        #[default]
        Cached,
        /// Do not keep cached credentials alive; later elevated calls must authenticate
        /// individually using `sudo -N`.
        PerCommand,
    }

    impl SudoMode {
        pub fn label(self) -> &'static str {
            match self {
                Self::Cached => "cached",
                Self::PerCommand => "per_command",
            }
        }

        pub fn parse(value: &str) -> Option<Self> {
            match value {
                "cached" => Some(Self::Cached),
                "per_command" => Some(Self::PerCommand),
                _ => None,
            }
        }
    }

    /// Result of probing sudo credential state without prompting or altering credentials.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum SudoProbeStatus {
        Passwordless,
        Cached,
        NeedsPassword,
        Unavailable,
    }

    impl SudoProbeStatus {
        pub fn label(self) -> &'static str {
            match self {
                Self::Passwordless => "passwordless",
                Self::Cached => "cached",
                Self::NeedsPassword => "needs_password",
                Self::Unavailable => "unavailable",
            }
        }
    }

    /// Snapshot returned by `sudo.status`. Carries no password or user input.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct SudoStatusSnapshot {
        pub status: SudoProbeStatus,
        pub authorized: bool,
        pub active: bool,
        pub withheld: bool,
        pub mode: Option<SudoMode>,
        pub keepalive_running: bool,
        pub keepalive_pid: Option<u32>,
    }

    impl SudoStatusSnapshot {
        pub fn to_json(&self) -> serde_json::Value {
            serde_json::json!({
                "status": self.status.label(),
                "authorized": self.authorized,
                "active": self.active,
                "withheld": self.withheld,
                "mode": self.mode.map(SudoMode::label),
                "keepalive_running": self.keepalive_running,
                "keepalive_pid": self.keepalive_pid,
            })
        }
    }

    /// Outcome returned by `sudo.authorize`, `sudo.withhold`, and `sudo.revoke`.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct SudoTransitionReport {
        pub ok: bool,
        pub events: Vec<SudoEvent>,
        pub active: bool,
        pub withheld: bool,
        pub mode: Option<SudoMode>,
        pub keepalive_running: bool,
        pub keepalive_pid: Option<u32>,
    }

    impl SudoTransitionReport {
        pub fn to_json(&self) -> serde_json::Value {
            let events: Vec<&str> = self.events.iter().copied().map(SudoEvent::label).collect();
            serde_json::json!({
                "ok": self.ok,
                "events": events,
                "active": self.active,
                "withheld": self.withheld,
                "mode": self.mode.map(SudoMode::label),
                "keepalive_running": self.keepalive_running,
                "keepalive_pid": self.keepalive_pid,
            })
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum State {
        Unauthorized,
        Active {
            refreshed_at: Instant,
        },
        /// A refresh failed. `tick` does nothing more, and the failure was reported once.
        Lost,
        /// Withheld for an untrusted phase. `tick` does nothing, and sudo is never refreshed.
        Withheld,
        Ended,
    }

    /// A run-level sudo session over an injected runner.
    pub struct SudoSession<R>
    where
        R: FnMut(&SudoCall) -> io::Result<Exit>,
    {
        runner: R,
        interval: Duration,
        state: State,
        /// True from a successful authorize until a revoke succeeds. A failed revoke leaves
        /// it true, so a later revoke (including the one in `Drop`) tries again.
        credential_may_be_live: bool,
    }

    impl<R> SudoSession<R>
    where
        R: FnMut(&SudoCall) -> io::Result<Exit>,
    {
        pub fn new(runner: R, interval: Duration) -> Self {
            Self {
                runner,
                interval,
                state: State::Unauthorized,
                credential_may_be_live: false,
            }
        }

        /// True while `tick` will refresh the credential.
        pub fn is_active(&self) -> bool {
            matches!(self.state, State::Active { .. })
        }

        /// True once the session has been withheld for untrusted phases.
        pub fn is_withheld(&self) -> bool {
            self.state == State::Withheld
        }

        /// True when a credential was authorized and has not yet been revoked successfully.
        pub fn credential_may_be_live(&self) -> bool {
            self.credential_may_be_live
        }

        /// Ask for the password with `sudo true`. Moves Unauthorized to Active.
        pub fn authorize(&mut self, now: Instant) -> Result<SudoEvent, SudoError> {
            if self.state != State::Unauthorized {
                return Err(SudoError::NotUnauthorized);
            }
            self.run(&authorize_call())
                .map_err(|code| SudoError::AuthorizeFailed { code })?;
            self.credential_may_be_live = true;
            self.state = State::Active { refreshed_at: now };
            Ok(SudoEvent::Authorized)
        }

        /// Refresh with `sudo -n true` when the interval has elapsed since the last
        /// refresh, and only while Active. A failed refresh moves the session to Lost and
        /// is returned once. The refresh never prompts.
        pub fn tick(&mut self, now: Instant) -> Option<SudoEvent> {
            let State::Active { refreshed_at } = self.state else {
                return None;
            };
            if now.saturating_duration_since(refreshed_at) < self.interval {
                return None;
            }
            match self.run(&refresh_call()) {
                Ok(()) => {
                    self.state = State::Active { refreshed_at: now };
                    Some(SudoEvent::Refreshed)
                }
                Err(_) => {
                    self.state = State::Lost;
                    Some(SudoEvent::RefreshFailed)
                }
            }
        }

        /// Revoke, then withhold the session so later phases cannot ride a cached
        /// credential. Returns the revoke outcome (if a revoke was needed) and then
        /// `Withheld`. Once withheld, `tick` does nothing.
        pub fn withhold(&mut self) -> Vec<SudoEvent> {
            let mut events: Vec<SudoEvent> = self.revoke().into_iter().collect();
            if matches!(
                self.state,
                State::Unauthorized | State::Active { .. } | State::Lost
            ) {
                self.state = State::Withheld;
                events.push(SudoEvent::Withheld);
            }
            events
        }

        /// Revoke on the way out of the run, and end the session. Idempotent: once a
        /// revoke has succeeded, a second call runs no sudo. A failed revoke is returned
        /// as `RevokeFailed`, and the next revoke tries again.
        pub fn end(&mut self) -> Option<SudoEvent> {
            let event = self.revoke();
            self.state = State::Ended;
            event
        }

        /// `None` when no credential may be live. Otherwise runs `sudo -k` and reports it.
        fn revoke(&mut self) -> Option<SudoEvent> {
            if !self.credential_may_be_live {
                return None;
            }
            match self.run(&revoke_call()) {
                Ok(()) => {
                    self.credential_may_be_live = false;
                    Some(SudoEvent::Revoked)
                }
                Err(_) => Some(SudoEvent::RevokeFailed),
            }
        }

        fn run(&mut self, call: &SudoCall) -> Result<(), Option<i32>> {
            match (self.runner)(call) {
                Ok(exit) if exit.success => Ok(()),
                Ok(exit) => Err(exit.code),
                Err(_) => Err(None),
            }
        }
    }

    impl<R> Drop for SudoSession<R>
    where
        R: FnMut(&SudoCall) -> io::Result<Exit>,
    {
        /// Revokes a credential this session may still hold. The runner's answer is ignored,
        /// because nothing can be reported from `drop`. A run that is killed with SIGKILL
        /// never gets here, which is why the runtime also ends the keepalive with the run.
        fn drop(&mut self) {
            let _ = self.revoke();
        }
    }

    /// Resolve the `sudo` executable to run: explicit override first, then
    /// `EXECUTE_SUDO_BIN` (if set and non-empty), otherwise `"sudo"`.
    pub fn resolve_sudo_program(override_bin: Option<&OsStr>) -> OsString {
        if let Some(bin) = override_bin {
            if !bin.is_empty() {
                return bin.to_os_string();
            }
        }
        if let Some(env_bin) = std::env::var_os(SUDO_BIN_ENV) {
            if !env_bin.is_empty() {
                return env_bin;
            }
        }
        OsString::from("sudo")
    }

    fn execute_sudo_call(
        call: &SudoCall,
        override_bin: Option<&OsStr>,
        inherit_stdio: bool,
    ) -> io::Result<Exit> {
        let program = resolve_sudo_program(override_bin);
        let mut command = Command::new(&program);
        if let Some(args) = call.argv.get(1..) {
            command.args(args);
        }
        command.env_clear();
        command.envs(call.env.iter().copied());
        if !inherit_stdio {
            command
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
        }
        let status = command.status()?;
        Ok(Exit {
            success: status.success(),
            code: status.code(),
        })
    }

    struct ProcessSudoRunner {
        override_bin: Option<OsString>,
    }

    impl ProcessSudoRunner {
        fn run(&mut self, call: &SudoCall) -> io::Result<Exit> {
            // Only the prompting `sudo true` authorization call inherits stdio so
            // sudo can read the password directly from the terminal. All refresh,
            // revoke, and probe calls run detached from stdio and never prompt.
            let is_authorize = call.argv.len() == 2 && call.argv[1] == OsStr::new("true");
            execute_sudo_call(call, self.override_bin.as_deref(), is_authorize)
        }
    }

    #[cfg(unix)]
    const KEEPALIVE_SCRIPT: &str = "\
parent_pid=\"$1\"\n\
interval=\"$2\"\n\
sudo_bin=\"$3\"\n\
sleep_pid=\"\"\n\
cleanup() {\n\
    if [ -n \"$sleep_pid\" ]; then\n\
        kill \"$sleep_pid\" 2>/dev/null || true\n\
    fi\n\
    exit 0\n\
}\n\
trap cleanup TERM INT HUP\n\
while kill -0 \"$parent_pid\" 2>/dev/null; do\n\
    sleep \"$interval\" &\n\
    sleep_pid=$!\n\
    wait \"$sleep_pid\" 2>/dev/null || exit 0\n\
    sleep_pid=\"\"\n\
    \"$sudo_bin\" -n true >/dev/null 2>&1 || exit 0\n\
done\n";

    #[cfg(unix)]
    fn format_sleep_interval(interval: Duration) -> String {
        let effective = if interval < Duration::from_millis(10) {
            Duration::from_millis(10)
        } else {
            interval
        };
        if effective.subsec_nanos() == 0 {
            effective.as_secs().to_string()
        } else {
            format!("{}.{:03}", effective.as_secs(), effective.subsec_millis())
        }
    }

    #[cfg(target_os = "linux")]
    fn bind_keepalive_pdeathsig(command: &mut Command) {
        use std::os::unix::process::CommandExt;
        let parent = std::process::id() as libc::pid_t;
        // SAFETY: runs in the forked child before exec; calls only async-signal-safe prctl and getppid.
        unsafe {
            command.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM as libc::c_ulong) == -1 {
                    return Err(io::Error::last_os_error());
                }
                // If the parent died between fork and prctl, refuse to start orphaned.
                if libc::getppid() != parent {
                    return Err(io::Error::from_raw_os_error(libc::ESRCH));
                }
                Ok(())
            });
        }
    }

    #[cfg(all(unix, not(target_os = "linux")))]
    fn bind_keepalive_pdeathsig(_command: &mut Command) {}

    #[cfg(unix)]
    fn stop_keepalive_child(child: &mut std::process::Child) {
        if !matches!(child.try_wait(), Ok(None)) {
            return;
        }
        let pid = child.id() as libc::pid_t;
        // SAFETY: `try_wait` returned `Ok(None)` above, so `child` is unreaped and `pid` cannot be recycled.
        unsafe {
            libc::kill(pid, libc::SIGTERM);
        }
        let deadline = Instant::now() + Duration::from_millis(500);
        loop {
            match child.try_wait() {
                Ok(Some(_)) | Err(_) => return,
                Ok(None) if Instant::now() >= deadline => break,
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    }

    #[cfg(unix)]
    struct KeepaliveHandle {
        stop_tx: std::sync::mpsc::SyncSender<()>,
        thread: Option<std::thread::JoinHandle<()>>,
        pid: std::sync::Arc<std::sync::atomic::AtomicU32>,
        running: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    #[cfg(unix)]
    impl KeepaliveHandle {
        fn spawn(sudo_program: OsString, interval: Duration) -> io::Result<Self> {
            use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
            use std::sync::{mpsc, Arc};

            let (ready_tx, ready_rx) = mpsc::sync_channel::<io::Result<u32>>(1);
            let (stop_tx, stop_rx) = mpsc::sync_channel::<()>(1);
            let pid_slot = Arc::new(AtomicU32::new(0));
            let running = Arc::new(AtomicBool::new(false));
            let pid_for_thread = Arc::clone(&pid_slot);
            let running_for_thread = Arc::clone(&running);
            let parent_pid = std::process::id().to_string();
            let sleep_arg = format_sleep_interval(interval);

            // Spawn the keepalive from a dedicated owner thread that lives until `stop()`
            // is called. On Linux `PR_SET_PDEATHSIG` tracks the spawning OS thread, so this
            // prevents a short-lived applet worker thread from terminating the keepalive early.
            let thread = std::thread::Builder::new()
                .name("execute-sudo-keepalive".to_string())
                .spawn(move || {
                    let mut command = Command::new("/bin/sh");
                    command
                        .args([
                            OsStr::new("-c"),
                            OsStr::new(KEEPALIVE_SCRIPT),
                            OsStr::new("execute-sudo-keepalive"),
                            OsStr::new(&parent_pid),
                            OsStr::new(&sleep_arg),
                            sudo_program.as_os_str(),
                        ])
                        .env_clear()
                        .envs(SUDO_ENV.iter().copied())
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null());
                    bind_keepalive_pdeathsig(&mut command);

                    let mut child = match command.spawn() {
                        Ok(child) => child,
                        Err(error) => {
                            let _ = ready_tx.send(Err(error));
                            return;
                        }
                    };
                    let child_pid = child.id();
                    pid_for_thread.store(child_pid, Ordering::Release);
                    running_for_thread.store(true, Ordering::Release);
                    let _ = ready_tx.send(Ok(child_pid));

                    loop {
                        match stop_rx.recv_timeout(Duration::from_millis(20)) {
                            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                                stop_keepalive_child(&mut child);
                                break;
                            }
                            Err(mpsc::RecvTimeoutError::Timeout) => {
                                if !matches!(child.try_wait(), Ok(None)) {
                                    break;
                                }
                            }
                        }
                    }

                    running_for_thread.store(false, Ordering::Release);
                    pid_for_thread.store(0, Ordering::Release);
                })?;

            match ready_rx.recv() {
                Ok(Ok(_pid)) => Ok(Self {
                    stop_tx,
                    thread: Some(thread),
                    pid: pid_slot,
                    running,
                }),
                Ok(Err(error)) => {
                    let _ = thread.join();
                    Err(error)
                }
                Err(_) => {
                    let _ = thread.join();
                    Err(io::Error::other("keepalive owner thread exited early"))
                }
            }
        }

        fn is_running(&self) -> bool {
            self.running.load(std::sync::atomic::Ordering::Acquire)
        }

        fn pid(&self) -> Option<u32> {
            let pid = self.pid.load(std::sync::atomic::Ordering::Acquire);
            (pid != 0).then_some(pid)
        }

        fn stop(&mut self) {
            let _ = self.stop_tx.try_send(());
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
            self.running
                .store(false, std::sync::atomic::Ordering::Release);
            self.pid.store(0, std::sync::atomic::Ordering::Release);
        }
    }

    #[cfg(unix)]
    impl Drop for KeepaliveHandle {
        fn drop(&mut self) {
            self.stop();
        }
    }

    #[cfg(not(unix))]
    struct KeepaliveHandle;

    #[cfg(not(unix))]
    impl KeepaliveHandle {
        fn spawn(_sudo_program: OsString, _interval: Duration) -> io::Result<Self> {
            Ok(Self)
        }

        fn is_running(&self) -> bool {
            false
        }

        fn pid(&self) -> Option<u32> {
            None
        }

        fn stop(&mut self) {}
    }

    /// Runtime-owned sudo session manager backed by real (or injected fake) `sudo`
    /// invocations and a parent-death-contained keepalive child process.
    ///
    /// Field drop order is significant: `keepalive` is declared before `session` so the
    /// keepalive child is always stopped and reaped before `session` drops and runs
    /// `sudo -k`.
    pub struct SudoSessionManager {
        override_bin: Option<OsString>,
        interval: Duration,
        mode: Option<SudoMode>,
        keepalive: Option<KeepaliveHandle>,
        session: SudoSession<Box<dyn FnMut(&SudoCall) -> io::Result<Exit> + Send>>,
    }

    impl SudoSessionManager {
        /// Create a session manager. When `override_bin` is `None`, each call resolves
        /// `EXECUTE_SUDO_BIN` dynamically and falls back to `"sudo"`.
        pub fn new(override_bin: Option<OsString>, interval: Duration) -> Self {
            let mut runner = ProcessSudoRunner {
                override_bin: override_bin.clone(),
            };
            let boxed: Box<dyn FnMut(&SudoCall) -> io::Result<Exit> + Send> =
                Box::new(move |call| runner.run(call));
            Self {
                override_bin,
                interval,
                mode: None,
                keepalive: None,
                session: SudoSession::new(boxed, interval),
            }
        }

        /// The `sudo` binary path this manager will invoke.
        pub fn sudo_program(&self) -> OsString {
            resolve_sudo_program(self.override_bin.as_deref())
        }

        pub fn mode(&self) -> Option<SudoMode> {
            self.mode
        }

        pub fn is_active(&self) -> bool {
            self.session.is_active()
        }

        pub fn is_withheld(&self) -> bool {
            self.session.is_withheld()
        }

        pub fn credential_may_be_live(&self) -> bool {
            self.session.credential_may_be_live()
        }

        pub fn keepalive_running(&self) -> bool {
            self.keepalive
                .as_ref()
                .is_some_and(KeepaliveHandle::is_running)
        }

        pub fn keepalive_pid(&self) -> Option<u32> {
            self.keepalive.as_ref().and_then(KeepaliveHandle::pid)
        }

        fn stop_keepalive(&mut self) {
            if let Some(mut handle) = self.keepalive.take() {
                handle.stop();
            }
        }

        fn report(&self, ok: bool, events: Vec<SudoEvent>) -> SudoTransitionReport {
            SudoTransitionReport {
                ok,
                events,
                active: self.is_active(),
                withheld: self.is_withheld(),
                mode: self.mode,
                keepalive_running: self.keepalive_running(),
                keepalive_pid: self.keepalive_pid(),
            }
        }

        /// Start the session in `mode`.
        ///
        /// - `SudoMode::Cached` runs `sudo true` and starts the parent-death-contained
        ///   keepalive process. If spawning the keepalive fails after authorization, the
        ///   credential is revoked immediately and an error is returned.
        /// - `SudoMode::PerCommand` withholds cached credentials without starting a
        ///   keepalive so later calls authenticate individually with `sudo -N`.
        pub fn authorize(&mut self, mode: SudoMode) -> Result<SudoTransitionReport, SudoError> {
            match mode {
                SudoMode::Cached => {
                    let event = self.session.authorize(Instant::now())?;
                    self.mode = Some(SudoMode::Cached);
                    let program = self.sudo_program();
                    match KeepaliveHandle::spawn(program, self.interval) {
                        Ok(handle) => {
                            self.keepalive = Some(handle);
                            Ok(self.report(true, vec![event]))
                        }
                        Err(_) => {
                            let _ = self.session.end();
                            Err(SudoError::AuthorizeFailed { code: None })
                        }
                    }
                }
                SudoMode::PerCommand => {
                    if self.session.state != State::Unauthorized {
                        return Err(SudoError::NotUnauthorized);
                    }
                    let events = self.session.withhold();
                    self.mode = Some(SudoMode::PerCommand);
                    Ok(self.report(true, events))
                }
            }
        }

        /// Stop the keepalive, revoke any cached credential, and withhold the session so
        /// subsequent untrusted phases cannot ride cached credentials.
        pub fn withhold(&mut self) -> SudoTransitionReport {
            // Stop keepalive before `sudo -k` so no refresh races with revocation.
            self.stop_keepalive();
            let events = self.session.withhold();
            let ok = !events.contains(&SudoEvent::RevokeFailed);
            self.report(ok, events)
        }

        /// Stop the keepalive, revoke any cached credential with `sudo -k`, and end the
        /// session. Idempotent once revoked.
        pub fn revoke(&mut self) -> SudoTransitionReport {
            // Stop keepalive before `sudo -k` so no refresh races with revocation.
            self.stop_keepalive();
            let event = self.session.end();
            let ok = event != Some(SudoEvent::RevokeFailed);
            self.report(ok, event.into_iter().collect())
        }

        /// Probe sudo credential state without prompting or modifying cached timestamps.
        pub fn status(&mut self) -> SudoStatusSnapshot {
            let probe_call =
                if self.session.is_withheld() || self.mode == Some(SudoMode::PerCommand) {
                    no_update_call(&[OsString::from("-n"), OsString::from("true")])
                } else {
                    refresh_call()
                };
            let status = match execute_sudo_call(&probe_call, self.override_bin.as_deref(), false) {
                Ok(exit) if exit.success => {
                    if self.session.is_active() {
                        SudoProbeStatus::Cached
                    } else {
                        SudoProbeStatus::Passwordless
                    }
                }
                Ok(_) => SudoProbeStatus::NeedsPassword,
                Err(_) => SudoProbeStatus::Unavailable,
            };
            SudoStatusSnapshot {
                status,
                authorized: self.session.credential_may_be_live(),
                active: self.session.is_active(),
                withheld: self.session.is_withheld(),
                mode: self.mode,
                keepalive_running: self.keepalive_running(),
                keepalive_pid: self.keepalive_pid(),
            }
        }

        /// Build the appropriate sudo invocation for a command in the current session
        /// state: `sudo -N <command...>` when withheld or in `per_command` mode, or
        /// `sudo -n -- <command...>` otherwise.
        pub fn sudo_call_for_command(&self, command: &[OsString]) -> SudoCall {
            if self.session.is_withheld() || self.mode == Some(SudoMode::PerCommand) {
                no_update_call(command)
            } else {
                non_interactive_call(command)
            }
        }
    }

    impl Drop for SudoSessionManager {
        fn drop(&mut self) {
            // Stop the keepalive before `self.session` drops and calls `sudo -k`.
            self.stop_keepalive();
        }
    }

    static GLOBAL_SESSION: OnceLock<Mutex<SudoSessionManager>> = OnceLock::new();

    /// Return the process-local runtime-owned sudo session manager used by in-process
    /// applets (`sudo.authorize`, `sudo.revoke`, `sudo.withhold`, `sudo.status`).
    pub fn global_session() -> &'static Mutex<SudoSessionManager> {
        GLOBAL_SESSION.get_or_init(|| Mutex::new(SudoSessionManager::new(None, REFRESH_INTERVAL)))
    }

    /// Best-effort revocation of the process-local sudo session on exit. Does not
    /// initialize the session if it was never used.
    pub fn revoke_global() -> Option<SudoTransitionReport> {
        let manager = GLOBAL_SESSION.get()?;
        let mut guard = manager
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Some(guard.revoke())
    }
}

/// Elevated applet calls (issue #317).
///
/// One in-process applet call runs as root through a minimal helper, `execute-applet`
/// (subcommand `elevated-applet`), instead of through a root shell. The interpreter keeps its
/// own privileges. It runs `sudo -n -- <helper> elevated-applet` with the JSON request on
/// standard input, and the helper calls `authorize_elevated` again before it dispatches,
/// whatever the interpreter already checked.
///
/// This module is pure. It builds and parses the request, decides whether an applet and its
/// paths may run as root, builds the transport argument vector, and renders the audit record
/// for explain and what-if. It runs no process and reads no file. The allow-list and the
/// parameter table are compiled in, and a test checks the table against the shipped manifests.
///
/// Path patterns are absolute and split on `/`. `*` matches any run of characters inside one
/// component and never a `/`. `**` is a whole component that matches one or more whole
/// components, so `/etc/sudoers.d/**` matches `/etc/sudoers.d/x` but not `/etc/sudoers.d`.
/// Matching is anchored at both ends, so a prefix of a longer name never matches.
pub mod elevated {
    use std::ffi::OsString;
    use std::fmt;
    use std::fs;
    use std::io;
    use std::path::{Component, Path, PathBuf};

    use serde::de::{self, Deserializer, MapAccess, Visitor};
    use serde::{Deserialize, Serialize};
    use serde_json::{json, Map, Value};

    use super::dropin::sha256_hex;
    use super::sudo_session::{non_interactive_call, SudoCall};

    /// The protocol id of the request, in the house style (`execute.<name>/<n>`).
    pub const PROTOCOL: &str = "execute.elevated_applet/1";
    /// The request version. It must agree with the version at the end of `PROTOCOL`.
    pub const VERSION: u32 = 1;
    /// The largest request the helper reads, in bytes.
    pub const MAX_REQUEST_BYTES: usize = 16 * 1024 * 1024;
    /// The fixed subcommand the transport passes to the helper.
    pub const HELPER_SUBCOMMAND: &str = "elevated-applet";
    const MAX_APPLET_NAME_BYTES: usize = 64;
    const MAX_PATH_BYTES: usize = 4096;

    /// The value that refuses links for a `symlink_policy` parameter. The shipped manifest of
    /// fs.write_atomic allows `preserve`, `reject` and `replace`; only `reject` never follows
    /// or replaces a link.
    const REFUSING_SYMLINK_POLICY: &str = "reject";
    const SYMLINK_POLICY: &str = "symlink_policy";

    /// How one parameter of an allowed applet is treated.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Kind {
        /// A filesystem path. It must be absolute, normalized and inside the policy. The
        /// helper also verifies it on disk with `verify_on_disk`.
        Path,
        /// A path that the applet stores as text, such as the target of a link. It is checked
        /// against the policy like `Path`, but it is never opened, so `verify_on_disk` does
        /// not apply to it.
        LinkTarget,
        /// Text written to the target. The audit record holds its SHA-256, never the text.
        Content,
        /// A file mode written as octal text, such as `"0644"` (fs.ensure_file, fs.ensure_dir).
        ModeText,
        /// A file mode written as a JSON integer (fs.write_atomic).
        ModeInteger,
        /// An owner. The audit record shows it.
        Owner,
        /// A group. The audit record shows it.
        Group,
        /// An enum-like parameter. The value must be one of these strings.
        Choice(&'static [&'static str]),
        /// Any other parameter. It is not checked here; the applet validates it.
        Other,
    }

    /// What the applet expects its target to be when the target already exists.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum TargetKind {
        RegularFile,
        Directory,
    }

    /// One applet on the allow-list, with every parameter its shipped manifest declares.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct AppletSpec {
        pub name: &'static str,
        pub target: TargetKind,
        pub params: &'static [(&'static str, Kind)],
    }

    /// The applets that may run as root. Each one changes only the files its path parameters
    /// name. None reads arbitrary files, runs a process or uses the network. `fs.unlink_checked`,
    /// `fs.transaction` and the `jsonc.*` applets are not listed; they need a separate decision.
    /// The table repeats each shipped manifest's parameter names, and a test fails when a
    /// manifest gains or loses one.
    pub const ALLOWED_APPLETS: &[AppletSpec] = &[
        AppletSpec {
            name: "fs.ensure_file",
            target: TargetKind::RegularFile,
            params: &[
                ("path", Kind::Path),
                ("content", Kind::Content),
                ("mode", Kind::ModeText),
            ],
        },
        AppletSpec {
            name: "fs.ensure_line",
            target: TargetKind::RegularFile,
            params: &[
                ("path", Kind::Path),
                ("line", Kind::Content),
                ("state", Kind::Choice(&["present", "absent"])),
            ],
        },
        AppletSpec {
            name: "fs.ensure_dir",
            target: TargetKind::Directory,
            params: &[("path", Kind::Path), ("mode", Kind::ModeText)],
        },
        AppletSpec {
            name: "fs.ensure_symlink",
            target: TargetKind::RegularFile,
            params: &[("path", Kind::Path), ("target", Kind::LinkTarget)],
        },
        AppletSpec {
            name: "fs.write_atomic",
            target: TargetKind::RegularFile,
            params: &[
                ("path", Kind::Path),
                ("lock", Kind::Path),
                ("content", Kind::Content),
                ("mode", Kind::ModeInteger),
                ("expected_content_hash", Kind::Other),
                (
                    "symlink_policy",
                    Kind::Choice(&["preserve", "reject", "replace"]),
                ),
                (
                    "permissions_policy",
                    Kind::Choice(&["preserve", "private", "exact"]),
                ),
                ("lock_timeout_ms", Kind::Other),
            ],
        },
        AppletSpec {
            name: "conf.set",
            target: TargetKind::RegularFile,
            params: &[
                ("path", Kind::Path),
                ("key", Kind::Other),
                ("value", Kind::Content),
                ("separator", Kind::Choice(&["=", ":", " "])),
                ("comment", Kind::Choice(&["#", ";", "//", "--"])),
                ("spaced", Kind::Other),
                ("uncomment", Kind::Other),
            ],
        },
        AppletSpec {
            name: "conf.ensure_block",
            target: TargetKind::RegularFile,
            params: &[
                ("path", Kind::Path),
                ("id", Kind::Other),
                ("content", Kind::Content),
                ("comment", Kind::Choice(&["#", ";", "//", "--"])),
            ],
        },
        AppletSpec {
            name: "conf.remove_block",
            target: TargetKind::RegularFile,
            params: &[
                ("path", Kind::Path),
                ("id", Kind::Other),
                ("comment", Kind::Choice(&["#", ";", "//", "--"])),
            ],
        },
    ];

    fn spec_for(name: &str) -> Option<&'static AppletSpec> {
        ALLOWED_APPLETS.iter().find(|spec| spec.name == name)
    }

    fn kind_of(spec: &AppletSpec, parameter: &str) -> Option<Kind> {
        spec.params
            .iter()
            .find(|(name, _)| *name == parameter)
            .map(|(_, kind)| *kind)
    }

    /// The largest mode a file may get when the policy sets no maximum.
    pub const DEFAULT_FILE_MAX_MODE: u32 = 0o644;
    /// The largest mode a directory may get when the policy sets no maximum.
    pub const DEFAULT_DIRECTORY_MAX_MODE: u32 = 0o755;

    /// Why a path was refused.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum PathRefusal {
        Empty,
        NulByte,
        TooLong,
        NotAbsolute,
        ParentComponent,
        /// An empty component (`//`, a trailing `/`) or a `.` component.
        Unnormalized,
        NotAllowedByPolicy,
        /// On disk: a directory the path passes through does not exist.
        ParentMissing,
        /// On disk: an object could not be inspected.
        Unreadable,
        /// On disk: a directory the path passes through is a symbolic link (or, on Windows,
        /// a reparse point).
        SymbolicLinkInParent,
        /// On disk: a directory the path passes through is not a directory.
        ParentNotDirectory,
        /// On disk: the target exists and is a symbolic link (or, on Windows, a reparse point).
        SymbolicLinkTarget,
        /// On disk: the target exists and is not a regular file, where one is expected.
        NotRegularFile,
        /// On disk: the target exists and is not a directory, where one is expected.
        NotDirectory,
        /// On disk: a directory on the way is not owned by the expected user.
        AncestorOwnedByOther,
        /// On disk: a directory on the way is writable by its group.
        AncestorGroupWritable,
        /// On disk: a directory on the way is writable by everyone. The sticky bit does not
        /// excuse it here.
        AncestorWorldWritable,
        /// On disk: the canonical location is not allowed by the policy, so the path was
        /// renamed, bind-mounted or otherwise moved outside the pattern.
        ResolvedOutsidePolicy,
    }

    impl fmt::Display for PathRefusal {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str(match self {
                Self::Empty => "the path is empty",
                Self::NulByte => "the path contains a NUL byte",
                Self::TooLong => "the path is longer than the limit",
                Self::NotAbsolute => "the path is relative; paths must be absolute",
                Self::ParentComponent => "the path contains a '..' component",
                Self::Unnormalized => "the path contains an empty or '.' component",
                Self::NotAllowedByPolicy => "no path pattern in the policy allows this path",
                Self::ParentMissing => "a directory on the path does not exist",
                Self::Unreadable => "a component of the path could not be inspected",
                Self::SymbolicLinkInParent => "a directory on the path is a symbolic link",
                Self::ParentNotDirectory => "a directory on the path is not a directory",
                Self::SymbolicLinkTarget => "the target exists and is a symbolic link",
                Self::NotRegularFile => "the target exists and is not a regular file",
                Self::NotDirectory => "the target exists and is not a directory",
                Self::AncestorOwnedByOther => "a directory on the path is not owned by root",
                Self::AncestorGroupWritable => "a directory on the path is group-writable",
                Self::AncestorWorldWritable => "a directory on the path is world-writable",
                Self::ResolvedOutsidePolicy => {
                    "the resolved location is outside the policy (renamed or moved)"
                }
            })
        }
    }

    /// Split an absolute path into its components. A relative path is refused, never resolved.
    fn split_path(path: &str) -> Result<Vec<&str>, PathRefusal> {
        if path.is_empty() {
            return Err(PathRefusal::Empty);
        }
        if path.contains('\0') {
            return Err(PathRefusal::NulByte);
        }
        if path.len() > MAX_PATH_BYTES {
            return Err(PathRefusal::TooLong);
        }
        let Some(rest) = path.strip_prefix('/') else {
            return Err(PathRefusal::NotAbsolute);
        };
        let parts: Vec<&str> = rest.split('/').collect();
        for part in &parts {
            match *part {
                ".." => return Err(PathRefusal::ParentComponent),
                "" | "." => return Err(PathRefusal::Unnormalized),
                _ => {}
            }
        }
        Ok(parts)
    }

    /// A glob component: `*` matches any run of characters, every other byte matches itself.
    /// Anchored at both ends. Iterative, so a long name cannot blow the stack.
    fn wildcard_matches(pattern: &str, text: &str) -> bool {
        let pat = pattern.as_bytes();
        let txt = text.as_bytes();
        let (mut p, mut t) = (0usize, 0usize);
        let mut star: Option<usize> = None;
        let mut resume = 0usize;
        while t < txt.len() {
            if p < pat.len() && pat[p] == b'*' {
                star = Some(p);
                resume = t;
                p += 1;
            } else if p < pat.len() && pat[p] == txt[t] {
                p += 1;
                t += 1;
            } else if let Some(star_at) = star {
                p = star_at + 1;
                resume += 1;
                t = resume;
            } else {
                return false;
            }
        }
        pat[p..].iter().all(|&byte| byte == b'*')
    }

    /// Whole-path matching over components. `**` consumes one or more components. Every other
    /// segment consumes exactly one component and must match it with `wildcard_matches`.
    /// The table runs in O(segments x components) and cannot backtrack exponentially.
    fn segments_match(pattern: &[String], path: &[&str]) -> bool {
        let mut reach = vec![false; path.len() + 1];
        reach[0] = true;
        for segment in pattern {
            let mut next = vec![false; path.len() + 1];
            if segment.as_str() == "**" {
                // next[k] is true when some j < k is reachable, so ** took path[j..k].
                let mut seen = false;
                for (slot, &here) in next.iter_mut().zip(reach.iter()) {
                    *slot = seen;
                    seen |= here;
                }
            } else {
                for (index, name) in path.iter().enumerate() {
                    next[index + 1] = reach[index] && wildcard_matches(segment, name);
                }
            }
            reach = next;
        }
        reach[path.len()]
    }

    /// A malformed policy pattern.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct PatternError {
        pub pattern: String,
        pub reason: &'static str,
    }

    impl fmt::Display for PatternError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                formatter,
                "policy path pattern {:?} {}",
                self.pattern, self.reason
            )
        }
    }

    fn pattern_reason(refusal: PathRefusal) -> &'static str {
        match refusal {
            PathRefusal::Empty => "is empty",
            PathRefusal::NulByte => "contains a NUL byte",
            PathRefusal::TooLong => "is too long",
            PathRefusal::NotAbsolute => "must be absolute",
            PathRefusal::ParentComponent => "contains a '..' component",
            PathRefusal::Unnormalized => "contains an empty or '.' component",
            PathRefusal::NotAllowedByPolicy
            | PathRefusal::ParentMissing
            | PathRefusal::Unreadable
            | PathRefusal::SymbolicLinkInParent
            | PathRefusal::ParentNotDirectory
            | PathRefusal::SymbolicLinkTarget
            | PathRefusal::NotRegularFile
            | PathRefusal::NotDirectory
            | PathRefusal::AncestorOwnedByOther
            | PathRefusal::AncestorGroupWritable
            | PathRefusal::AncestorWorldWritable
            | PathRefusal::ResolvedOutsidePolicy => "is not a valid pattern",
        }
    }

    fn parse_pattern(pattern: &str) -> Result<Vec<String>, PatternError> {
        let fail = |reason: &'static str| PatternError {
            pattern: pattern.to_string(),
            reason,
        };
        let parts = split_path(pattern).map_err(|refusal| fail(pattern_reason(refusal)))?;
        if parts
            .iter()
            .any(|part| part.contains("**") && *part != "**")
        {
            return Err(fail("uses '**' outside a whole component"));
        }
        Ok(parts.into_iter().map(str::to_string).collect())
    }

    /// Why a file mode was refused.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum ModeRefusal {
        /// A JSON integer was required (fs.write_atomic) and something else was given.
        NotAnInteger,
        /// Octal text of 1 to 4 digits from 0 to 7 was required (fs.ensure_file, fs.ensure_dir).
        NotOctalText,
        /// The setuid, setgid or sticky bit is set.
        SpecialBits,
        /// A bit above the nine permission bits is set, or the value does not fit a mode.
        AboveFilePermissionBits,
        /// The world-writable bit is set.
        WorldWritable,
        /// The mode has a bit the policy maximum does not allow.
        AboveMaximum { maximum: u32 },
    }

    impl fmt::Display for ModeRefusal {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::NotAnInteger => write!(formatter, "the mode must be a JSON integer"),
                Self::NotOctalText => {
                    write!(formatter, "the mode must be 1 to 4 octal digits in text")
                }
                Self::SpecialBits => write!(
                    formatter,
                    "the setuid, setgid and sticky bits are never allowed"
                ),
                Self::AboveFilePermissionBits => {
                    write!(formatter, "the mode has bits above the permission bits")
                }
                Self::WorldWritable => write!(formatter, "the world-writable bit is never allowed"),
                Self::AboveMaximum { maximum } => {
                    write!(
                        formatter,
                        "the mode is above the policy maximum {maximum:o}"
                    )
                }
            }
        }
    }

    /// The bits that no elevated file or directory may carry, whatever the policy says.
    fn mode_shape(mode: u32) -> Result<(), ModeRefusal> {
        if mode & 0o7000 != 0 {
            Err(ModeRefusal::SpecialBits)
        } else if mode > 0o777 {
            Err(ModeRefusal::AboveFilePermissionBits)
        } else if mode & 0o002 != 0 {
            Err(ModeRefusal::WorldWritable)
        } else {
            Ok(())
        }
    }

    /// The path patterns a helper allows, and the largest mode it may set. An empty policy
    /// allows nothing.
    #[derive(Debug, Clone, PartialEq, Eq, Default)]
    pub struct ElevationPolicy {
        patterns: Vec<Vec<String>>,
        /// When `None`, files may get `DEFAULT_FILE_MAX_MODE` and directories
        /// `DEFAULT_DIRECTORY_MAX_MODE`.
        max_mode: Option<u32>,
    }

    impl ElevationPolicy {
        /// Build a policy from patterns. A malformed pattern is an error, not a silent drop.
        pub fn new<'a>(patterns: impl IntoIterator<Item = &'a str>) -> Result<Self, PatternError> {
            let mut parsed = Vec::new();
            for pattern in patterns {
                parsed.push(parse_pattern(pattern)?);
            }
            Ok(Self {
                patterns: parsed,
                max_mode: None,
            })
        }

        /// Set the largest mode an elevated call may use, for files and directories alike.
        /// The maximum itself must pass the same bit rules as a requested mode.
        pub fn with_max_mode(mut self, maximum: u32) -> Result<Self, ModeRefusal> {
            mode_shape(maximum)?;
            self.max_mode = Some(maximum);
            Ok(self)
        }

        fn max_mode_for(&self, target: TargetKind) -> u32 {
            self.max_mode.unwrap_or(match target {
                TargetKind::RegularFile => DEFAULT_FILE_MAX_MODE,
                TargetKind::Directory => DEFAULT_DIRECTORY_MAX_MODE,
            })
        }

        /// `Ok` when the path is absolute, normalized and matches at least one pattern.
        pub fn check_path(&self, path: &str) -> Result<(), PathRefusal> {
            let parts = split_path(path)?;
            if self
                .patterns
                .iter()
                .any(|segments| segments_match(segments, &parts))
            {
                Ok(())
            } else {
                Err(PathRefusal::NotAllowedByPolicy)
            }
        }
    }

    /// The largest protocol request that is accepted, checked before parsing.
    fn check_size(bytes: usize) -> Result<(), RequestError> {
        if bytes > MAX_REQUEST_BYTES {
            Err(RequestError::TooLarge {
                bytes,
                limit: MAX_REQUEST_BYTES,
            })
        } else {
            Ok(())
        }
    }

    fn well_formed_applet_name(name: &str) -> bool {
        !name.is_empty()
            && name.len() <= MAX_APPLET_NAME_BYTES
            && name.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_' || byte == b'.'
            })
    }

    /// One applet call as data: exactly one applet name and its JSON arguments.
    #[derive(Debug, Clone, PartialEq)]
    pub struct ElevatedRequest {
        applet: String,
        arguments: Map<String, Value>,
    }

    impl ElevatedRequest {
        pub fn new(applet: &str, arguments: Map<String, Value>) -> Result<Self, RequestError> {
            if !well_formed_applet_name(applet) {
                return Err(RequestError::BadAppletName {
                    name: applet.to_string(),
                });
            }
            Ok(Self {
                applet: applet.to_string(),
                arguments,
            })
        }

        pub fn applet(&self) -> &str {
            &self.applet
        }

        pub fn arguments(&self) -> &Map<String, Value> {
            &self.arguments
        }
    }

    /// A request that is malformed or outside the protocol. None of these runs anything.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum RequestError {
        TooLarge { bytes: usize, limit: usize },
        Malformed { message: String },
        WrongProtocol { found: String },
        UnsupportedVersion { found: u32 },
        BadAppletName { name: String },
    }

    impl fmt::Display for RequestError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::TooLarge { bytes, limit } => {
                    write!(formatter, "request is {bytes} bytes; the limit is {limit}")
                }
                Self::Malformed { message } => write!(formatter, "malformed request: {message}"),
                Self::WrongProtocol { found } => write!(
                    formatter,
                    "unexpected protocol {found:?}; expected {:?}",
                    PROTOCOL
                ),
                Self::UnsupportedVersion { found } => {
                    write!(formatter, "unsupported request version {found}")
                }
                Self::BadAppletName { name } => {
                    write!(formatter, "applet name {name:?} is not a valid name")
                }
            }
        }
    }

    /// The wire form. `deny_unknown_fields` refuses extra keys, and the arguments must be an
    /// object with no repeated key.
    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Wire {
        protocol: String,
        version: u32,
        applet: String,
        #[serde(deserialize_with = "strict_arguments")]
        arguments: Map<String, Value>,
    }

    /// Accepts only a JSON object and refuses a repeated top-level argument key. Values are
    /// parsed as ordinary JSON; a repeated key inside a nested value is not checked here.
    fn strict_arguments<'de, D>(deserializer: D) -> Result<Map<String, Value>, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct Arguments;

        impl<'de> Visitor<'de> for Arguments {
            type Value = Map<String, Value>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object of applet arguments")
            }

            fn visit_map<A>(self, mut access: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut arguments = Map::new();
                while let Some((key, value)) = access.next_entry::<String, Value>()? {
                    if arguments.contains_key(&key) {
                        return Err(de::Error::custom(format!("duplicate argument {key:?}")));
                    }
                    arguments.insert(key, value);
                }
                Ok(arguments)
            }
        }

        deserializer.deserialize_map(Arguments)
    }

    /// Serialise a request to the bytes the helper reads on standard input. The output is one
    /// JSON object. Its argument keys are in sorted order, so the same request always gives the
    /// same bytes.
    pub fn encode_request(request: &ElevatedRequest) -> Result<Vec<u8>, RequestError> {
        let wire = Wire {
            protocol: PROTOCOL.to_string(),
            version: VERSION,
            applet: request.applet.clone(),
            arguments: request.arguments.clone(),
        };
        let bytes = serde_json::to_vec(&wire).map_err(|error| RequestError::Malformed {
            message: error.to_string(),
        })?;
        check_size(bytes.len())?;
        Ok(bytes)
    }

    /// Parse the helper's standard input. It must be exactly one JSON object with the right
    /// protocol and version, no unknown or repeated top-level key, a valid applet name and an
    /// object of arguments.
    pub fn decode_request(bytes: &[u8]) -> Result<ElevatedRequest, RequestError> {
        check_size(bytes.len())?;
        let wire: Wire =
            serde_json::from_slice(bytes).map_err(|error| RequestError::Malformed {
                message: error.to_string(),
            })?;
        if wire.protocol != PROTOCOL {
            return Err(RequestError::WrongProtocol {
                found: wire.protocol,
            });
        }
        if wire.version != VERSION {
            return Err(RequestError::UnsupportedVersion {
                found: wire.version,
            });
        }
        ElevatedRequest::new(&wire.applet, wire.arguments)
    }

    /// Why a request was refused. Nothing ran.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Refusal {
        AppletNotAllowed {
            applet: String,
        },
        UnknownParameter {
            applet: &'static str,
            parameter: String,
        },
        NotAString {
            applet: &'static str,
            parameter: String,
        },
        Path {
            applet: &'static str,
            parameter: String,
            path: String,
            reason: PathRefusal,
        },
        /// An enum-like parameter had a value its table does not list.
        NotAllowedValue {
            applet: &'static str,
            parameter: String,
            value: String,
        },
        /// `symlink_policy` was present and was not the value that refuses links.
        SymlinkPolicyNotRefusing {
            applet: &'static str,
            value: String,
        },
        /// A file mode had the wrong representation or broke a mode rule.
        BadMode {
            applet: &'static str,
            parameter: String,
            reason: ModeRefusal,
        },
    }

    impl fmt::Display for Refusal {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::AppletNotAllowed { applet } => write!(
                    formatter,
                    "applet {applet:?} is not on the elevation allow-list"
                ),
                Self::UnknownParameter { applet, parameter } => {
                    write!(formatter, "{applet} has no parameter {parameter:?}")
                }
                Self::NotAString { applet, parameter } => {
                    write!(
                        formatter,
                        "parameter {parameter:?} of {applet} must be a string"
                    )
                }
                Self::Path {
                    applet,
                    parameter,
                    path,
                    reason,
                } => write!(
                    formatter,
                    "parameter {parameter:?} of {applet} refused for {path:?}: {reason}"
                ),
                Self::NotAllowedValue {
                    applet,
                    parameter,
                    value,
                } => write!(
                    formatter,
                    "parameter {parameter:?} of {applet} cannot be {value:?}"
                ),
                Self::SymlinkPolicyNotRefusing { applet, value } => write!(
                    formatter,
                    "{applet} may only be called with symlink_policy \"reject\", not {value:?}"
                ),
                Self::BadMode {
                    applet,
                    parameter,
                    reason,
                } => write!(
                    formatter,
                    "mode {parameter:?} of {applet} refused: {reason}"
                ),
            }
        }
    }

    /// A request the helper may run. It can be built only by `authorize_elevated`.
    #[derive(Debug, Clone, PartialEq)]
    pub struct Authorized {
        request: ElevatedRequest,
        spec: &'static AppletSpec,
    }

    impl Authorized {
        pub fn applet(&self) -> &'static str {
            self.spec.name
        }

        pub fn request(&self) -> &ElevatedRequest {
            &self.request
        }

        /// What the target must be when it already exists, from the applet's table row.
        pub fn target_kind(&self) -> TargetKind {
            self.spec.target
        }

        /// The (parameter, path) pairs the helper must verify on disk with `verify_on_disk`:
        /// every `Path` parameter, and not a `LinkTarget`, which is stored as text.
        pub fn on_disk_paths(&self) -> Vec<(&str, &str)> {
            self.request
                .arguments()
                .iter()
                .filter(|(name, _)| kind_of(self.spec, name.as_str()) == Some(Kind::Path))
                .filter_map(|(name, value)| Some((name.as_str(), value.as_str()?)))
                .collect()
        }
    }

    /// The mode representation each mode parameter accepts, and the largest value it may
    /// take. `fs.write_atomic` takes a JSON integer; `fs.ensure_file` and `fs.ensure_dir`
    /// take octal text of 1 to 4 digits, as their `parse_mode` functions do.
    fn mode_value(kind: Kind, value: &Value) -> Result<u32, ModeRefusal> {
        match kind {
            Kind::ModeInteger => {
                let number = value.as_u64().ok_or(ModeRefusal::NotAnInteger)?;
                u32::try_from(number).map_err(|_| ModeRefusal::AboveFilePermissionBits)
            }
            _ => {
                let text = value.as_str().ok_or(ModeRefusal::NotOctalText)?;
                if text.is_empty()
                    || text.len() > 4
                    || !text.bytes().all(|byte| (b'0'..=b'7').contains(&byte))
                {
                    return Err(ModeRefusal::NotOctalText);
                }
                u32::from_str_radix(text, 8).map_err(|_| ModeRefusal::NotOctalText)
            }
        }
    }

    /// The helper-side check, run again inside the helper whatever the interpreter checked.
    /// The applet must be on the compiled-in list. Every argument must be a declared
    /// parameter. Every path parameter must be a string that passes the path rules and the
    /// policy, and every content parameter must be a string. Every mode must use the
    /// applet's representation, have no setuid, setgid or sticky bit, no world-writable bit
    /// and no bit above the permission bits, and stay within the policy maximum. Every
    /// enum-like parameter must be one of its listed values. An absent parameter is not
    /// refused here; the applet reports a missing required one. An applet with a
    /// `symlink_policy` parameter is refused unless that parameter is absent or is `reject`.
    pub fn authorize_elevated(
        request: &ElevatedRequest,
        policy: &ElevationPolicy,
    ) -> Result<Authorized, Refusal> {
        let Some(spec) = spec_for(request.applet()) else {
            return Err(Refusal::AppletNotAllowed {
                applet: request.applet().to_string(),
            });
        };
        for (parameter, value) in request.arguments() {
            let Some(kind) = kind_of(spec, parameter) else {
                return Err(Refusal::UnknownParameter {
                    applet: spec.name,
                    parameter: parameter.clone(),
                });
            };
            match kind {
                Kind::Path | Kind::LinkTarget => {
                    let Some(path) = value.as_str() else {
                        return Err(Refusal::NotAString {
                            applet: spec.name,
                            parameter: parameter.clone(),
                        });
                    };
                    // A link target is only stored as text, but it still names a path in the
                    // policy's terms, so the lexical rules apply to it as well.
                    policy.check_path(path).map_err(|reason| Refusal::Path {
                        applet: spec.name,
                        parameter: parameter.clone(),
                        path: path.to_string(),
                        reason,
                    })?;
                }
                Kind::Content => {
                    if !value.is_string() {
                        return Err(Refusal::NotAString {
                            applet: spec.name,
                            parameter: parameter.clone(),
                        });
                    }
                }
                Kind::ModeText | Kind::ModeInteger => {
                    let bad_mode = |reason: ModeRefusal| Refusal::BadMode {
                        applet: spec.name,
                        parameter: parameter.clone(),
                        reason,
                    };
                    let mode = mode_value(kind, value).map_err(bad_mode)?;
                    mode_shape(mode).map_err(bad_mode)?;
                    let maximum = policy.max_mode_for(spec.target);
                    if mode & !maximum != 0 {
                        return Err(bad_mode(ModeRefusal::AboveMaximum { maximum }));
                    }
                }
                Kind::Choice(allowed) => {
                    let Some(text) = value.as_str() else {
                        return Err(Refusal::NotAString {
                            applet: spec.name,
                            parameter: parameter.clone(),
                        });
                    };
                    if !allowed.contains(&text) {
                        return Err(Refusal::NotAllowedValue {
                            applet: spec.name,
                            parameter: parameter.clone(),
                            value: text.to_string(),
                        });
                    }
                    if parameter == SYMLINK_POLICY && text != REFUSING_SYMLINK_POLICY {
                        return Err(Refusal::SymlinkPolicyNotRefusing {
                            applet: spec.name,
                            value: text.to_string(),
                        });
                    }
                }
                Kind::Owner | Kind::Group | Kind::Other => {}
            }
        }
        Ok(Authorized {
            request: request.clone(),
            spec,
        })
    }

    /// The owner every directory from the root down to the target's parent must have.
    pub const ROOT_UID: u32 = 0;

    /// A path that passed `verify_on_disk`.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct VerifiedPath {
        /// The canonical directory that holds the target.
        pub parent: PathBuf,
        /// The final component: one normal name, with no separator.
        pub name: String,
        /// The policy-form path (for example `/srv/app/file`) the canonical location matched.
        pub logical: String,
    }

    /// Check a policy-approved path against the filesystem under `root` (`/` in production)
    /// before the helper acts on it. This is a check made before use, not a guarantee: the
    /// helper must also open the target without following links, which is not done here.
    ///
    /// The checks, in order:
    /// 1. The lexical rules and the policy (`check_path`), as in `authorize_elevated`.
    /// 2. Every component of the parent is inspected with `symlink_metadata` from `root` down.
    ///    A symbolic link (or, on Windows, a reparse point) on the way is refused, and so is a
    ///    component that is not a directory. Canonicalisation is not trusted to show that no
    ///    link was crossed, so this walk is what catches one.
    /// 3. Every directory from `root` down to the parent must be owned by uid 0, and must have
    ///    no group-write and no world-write bit. The sticky bit does not excuse a
    ///    world-writable directory such as `/tmp`. On non-Unix systems this owner and mode
    ///    check is not applied; the root helper is Unix-only.
    /// 4. The parent is canonicalised, and the canonical parent joined with the final name is
    ///    checked against the policy again, so a directory that was renamed or bind-mounted
    ///    somewhere else is refused.
    /// 5. A final component that exists must not be a symbolic link (or reparse point), and
    ///    must be a regular file, or a directory when `expected` is `Directory`. A missing
    ///    final component is accepted.
    ///
    /// The helper must then open the target without following links: open each directory with
    /// `O_NOFOLLOW | O_DIRECTORY` from `root`, and open the final name with `openat` relative to
    /// that verified parent descriptor, using `O_NOFOLLOW` (and `O_CREAT` where the applet
    /// creates the file). It must `fstat` the opened descriptor and confirm its kind. That
    /// step closes the window between this check and the use, and it lives in the helper.
    pub fn verify_on_disk(
        root: &Path,
        path: &str,
        policy: &ElevationPolicy,
        expected: TargetKind,
    ) -> Result<VerifiedPath, PathRefusal> {
        verify_with(root, path, policy, expected, ROOT_UID, |location| {
            fs::canonicalize(location)
        })
    }

    /// `verify_on_disk` with the owner and the canonicalisation injected, so the tests can
    /// use the test user's own uid and simulate a resolved location that moved.
    fn verify_with(
        root: &Path,
        path: &str,
        policy: &ElevationPolicy,
        expected: TargetKind,
        owner: u32,
        canonicalize: impl Fn(&Path) -> io::Result<PathBuf>,
    ) -> Result<VerifiedPath, PathRefusal> {
        policy.check_path(path)?;
        let parts = split_path(path)?;
        let Some((name, directories)) = parts.split_last() else {
            return Err(PathRefusal::Empty);
        };

        let root_metadata = fs::symlink_metadata(root).map_err(|error| io_refusal(&error))?;
        if is_link_like(&root_metadata) {
            return Err(PathRefusal::SymbolicLinkInParent);
        }
        if let Some(refusal) = ancestor_refusal(&root_metadata, owner) {
            return Err(refusal);
        }
        let mut parent = root.to_path_buf();
        for directory in directories {
            parent.push(directory);
            let metadata = fs::symlink_metadata(&parent).map_err(|error| io_refusal(&error))?;
            if is_link_like(&metadata) {
                return Err(PathRefusal::SymbolicLinkInParent);
            }
            if !metadata.is_dir() {
                return Err(PathRefusal::ParentNotDirectory);
            }
            if let Some(refusal) = ancestor_refusal(&metadata, owner) {
                return Err(refusal);
            }
        }

        let canonical_root = canonicalize(root).map_err(|error| io_refusal(&error))?;
        let canonical_parent = canonicalize(&parent).map_err(|error| io_refusal(&error))?;
        let relative = canonical_parent
            .strip_prefix(&canonical_root)
            .map_err(|_| PathRefusal::ResolvedOutsidePolicy)?;
        let mut logical = String::new();
        for component in relative.components() {
            let Component::Normal(text) = component else {
                return Err(PathRefusal::ResolvedOutsidePolicy);
            };
            let text = text.to_str().ok_or(PathRefusal::ResolvedOutsidePolicy)?;
            logical.push('/');
            logical.push_str(text);
        }
        logical.push('/');
        logical.push_str(name);
        policy.check_path(&logical).map_err(|reason| match reason {
            PathRefusal::NotAllowedByPolicy => PathRefusal::ResolvedOutsidePolicy,
            other => other,
        })?;

        let target = canonical_parent.join(name);
        match fs::symlink_metadata(&target) {
            Ok(metadata) => {
                if is_link_like(&metadata) {
                    return Err(PathRefusal::SymbolicLinkTarget);
                }
                match expected {
                    TargetKind::RegularFile if !metadata.is_file() => {
                        return Err(PathRefusal::NotRegularFile)
                    }
                    TargetKind::Directory if !metadata.is_dir() => {
                        return Err(PathRefusal::NotDirectory)
                    }
                    _ => {}
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_refusal(&error)),
        }

        Ok(VerifiedPath {
            parent: canonical_parent,
            name: (*name).to_string(),
            logical,
        })
    }

    fn io_refusal(error: &io::Error) -> PathRefusal {
        if error.kind() == io::ErrorKind::NotFound {
            PathRefusal::ParentMissing
        } else {
            PathRefusal::Unreadable
        }
    }

    /// A symbolic link, or on Windows a reparse point, which can redirect a path.
    fn is_link_like(metadata: &fs::Metadata) -> bool {
        if metadata.file_type().is_symlink() {
            return true;
        }
        #[cfg(windows)]
        {
            crate::platform::windows::is_reparse(metadata)
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    /// The owner and mode rule for a directory on the way to a target. The sticky bit is not
    /// an exception.
    #[cfg(unix)]
    fn ancestor_refusal(metadata: &fs::Metadata, owner: u32) -> Option<PathRefusal> {
        use std::os::unix::fs::MetadataExt;
        let mode = metadata.mode();
        if metadata.uid() != owner {
            Some(PathRefusal::AncestorOwnedByOther)
        } else if mode & 0o002 != 0 {
            Some(PathRefusal::AncestorWorldWritable)
        } else if mode & 0o020 != 0 {
            Some(PathRefusal::AncestorGroupWritable)
        } else {
            None
        }
    }

    #[cfg(not(unix))]
    fn ancestor_refusal(_metadata: &fs::Metadata, _owner: u32) -> Option<PathRefusal> {
        None
    }

    /// The transport the interpreter runs: the argument vector and the bytes for standard
    /// input. The request is on standard input only, never in argv.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct ElevatedCall {
        pub sudo: SudoCall,
        pub stdin: Vec<u8>,
    }

    /// Why a transport could not be built.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum TransportError {
        /// The helper path is relative, unnormalized or otherwise not a usable absolute path.
        HelperPath(PathRefusal),
        Request(RequestError),
    }

    impl fmt::Display for TransportError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::HelperPath(reason) => {
                    write!(formatter, "the helper path is refused: {reason}")
                }
                Self::Request(error) => write!(formatter, "{error}"),
            }
        }
    }

    /// Build `sudo -n -- <helper> elevated-applet` with the fixed sudo environment and the
    /// encoded request as standard input. The helper path must be absolute. A relative path
    /// is refused rather than resolved, because the helper's working directory is not the
    /// caller's.
    pub fn transport_call(
        helper: &str,
        authorized: &Authorized,
    ) -> Result<ElevatedCall, TransportError> {
        split_path(helper)
            .map(|_| ())
            .map_err(TransportError::HelperPath)?;
        let stdin = encode_request(authorized.request()).map_err(TransportError::Request)?;
        let sudo =
            non_interactive_call(&[OsString::from(helper), OsString::from(HELPER_SUBCOMMAND)]);
        Ok(ElevatedCall { sudo, stdin })
    }

    /// Flag passed to `execute-applet` when invoked in single-shot elevated mode.
    pub const ELEVATED_FLAG: &str = "--elevated";

    /// Polkit action id used for `pkexec` elevation of `execute-applet`.
    pub const POLKIT_ACTION_ID: &str = "org.execute.applet";

    /// Elevation transport selected by policy/configuration (never by program text).
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub enum ElevationTransport {
        /// Non-interactive sudo: `sudo -n -- <helper> --elevated`.
        #[default]
        Sudo,
        /// Polkit elevation: `pkexec <helper> --elevated`.
        Pkexec,
    }

    impl ElevationTransport {
        /// Stable lowercase name for config/policy/explain output.
        pub fn label(self) -> &'static str {
            match self {
                Self::Sudo => "sudo",
                Self::Pkexec => "pkexec",
            }
        }

        /// Parse a transport name from policy/configuration.
        pub fn parse(value: &str) -> Option<Self> {
            match value.trim() {
                "sudo" => Some(Self::Sudo),
                "pkexec" => Some(Self::Pkexec),
                _ => None,
            }
        }
    }

    /// One elevation invocation as data (argv + sanitized env + stdin bytes).
    /// The request always travels on standard input, never in argv.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct TransportCommand {
        pub transport: ElevationTransport,
        pub argv: Vec<OsString>,
        pub env: &'static [(&'static str, &'static str)],
        pub stdin: Vec<u8>,
    }

    /// Build a `sudo -n --` or `pkexec` invocation for `<helper> --elevated` with the
    /// encoded request on standard input. Refuses relative or unnormalized helper paths.
    pub fn transport_command(
        transport: ElevationTransport,
        helper: &str,
        authorized: &Authorized,
    ) -> Result<TransportCommand, TransportError> {
        split_path(helper)
            .map(|_| ())
            .map_err(TransportError::HelperPath)?;
        let stdin = encode_request(authorized.request()).map_err(TransportError::Request)?;
        let (argv, env) = match transport {
            ElevationTransport::Sudo => {
                let sudo =
                    non_interactive_call(&[OsString::from(helper), OsString::from(ELEVATED_FLAG)]);
                (sudo.argv, sudo.env)
            }
            ElevationTransport::Pkexec => (
                vec![
                    OsString::from("pkexec"),
                    OsString::from(helper),
                    OsString::from(ELEVATED_FLAG),
                ],
                super::sudo_session::SUDO_ENV,
            ),
        };
        Ok(TransportCommand {
            transport,
            argv,
            env,
            stdin,
        })
    }

    /// Build a `pkexec <helper> --elevated` invocation with the request on standard input.
    pub fn pkexec_call(
        helper: &str,
        authorized: &Authorized,
    ) -> Result<TransportCommand, TransportError> {
        transport_command(ElevationTransport::Pkexec, helper, authorized)
    }

    /// Escape XML text and attribute special characters.
    fn xml_escape(input: &str) -> String {
        let mut escaped = String::with_capacity(input.len());
        for ch in input.chars() {
            match ch {
                '&' => escaped.push_str("&amp;"),
                '<' => escaped.push_str("&lt;"),
                '>' => escaped.push_str("&gt;"),
                '"' => escaped.push_str("&quot;"),
                '\'' => escaped.push_str("&apos;"),
                other => escaped.push(other),
            }
        }
        escaped
    }

    /// Generate the polkit `.policy` XML document for `org.execute.applet`.
    ///
    /// `helper_path` must be an absolute normalized path. The generated action pins
    /// `org.freedesktop.policykit.exec.path` to `helper_path`, disables GUI exec, and
    /// records the compiled-in allow-list in `org.execute.applet.allowlist`.
    pub fn polkit_policy_xml(helper_path: &str) -> Result<String, PathRefusal> {
        split_path(helper_path)?;
        let escaped_helper = xml_escape(helper_path);
        let allowlist = ALLOWED_APPLETS
            .iter()
            .map(|spec| spec.name)
            .collect::<Vec<_>>()
            .join(",");
        Ok(format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <!DOCTYPE policyconfig PUBLIC\n\
             \x20\"-//freedesktop//DTD PolicyKit Policy Configuration 1.0//EN\"\n\
             \x20\"http://www.freedesktop.org/standards/PolicyKit/1/policyconfig.dtd\">\n\
             <policyconfig>\n\
             \x20\x20<vendor>Execute</vendor>\n\
             \x20\x20<vendor_url>https://github.com/monstercameron/NextGenScriptingLanguage</vendor_url>\n\
             \x20\x20<action id=\"{POLKIT_ACTION_ID}\">\n\
             \x20\x20\x20\x20<description>Run an allow-listed Execute applet with elevated privileges</description>\n\
             \x20\x20\x20\x20<message>Authentication is required to run an elevated Execute applet</message>\n\
             \x20\x20\x20\x20<defaults>\n\
             \x20\x20\x20\x20\x20\x20<allow_any>auth_admin</allow_any>\n\
             \x20\x20\x20\x20\x20\x20<allow_inactive>auth_admin</allow_inactive>\n\
             \x20\x20\x20\x20\x20\x20<allow_active>auth_admin_keep</allow_active>\n\
             \x20\x20\x20\x20</defaults>\n\
             \x20\x20\x20\x20<annotate key=\"org.freedesktop.policykit.exec.path\">{escaped_helper}</annotate>\n\
             \x20\x20\x20\x20<annotate key=\"org.freedesktop.policykit.exec.allow_gui\">false</annotate>\n\
             \x20\x20\x20\x20<annotate key=\"org.execute.applet.allowlist\">{allowlist}</annotate>\n\
             \x20\x20</action>\n\
             </policyconfig>\n"
        ))
    }

    /// Verify a policy-approved path against `root` AND, on Unix, traverse every
    /// parent component via `openat` with `O_NOFOLLOW | O_DIRECTORY` and inspect the
    /// final component with `O_NOFOLLOW`, refusing symlink traversal at the descriptor
    /// level as well as via metadata checks.
    pub fn verify_no_follow_at(
        root: &Path,
        path: &str,
        policy: &ElevationPolicy,
        expected: TargetKind,
        owner: u32,
    ) -> Result<VerifiedPath, PathRefusal> {
        let verified = verify_with(root, path, policy, expected, owner, |location| {
            fs::canonicalize(location)
        })?;
        #[cfg(unix)]
        verify_chain_nofollow(root, path, expected, owner)?;
        Ok(verified)
    }

    #[cfg(unix)]
    fn open_parent_dir_nofollow(
        root: &Path,
        directories: &[&str],
        owner: u32,
    ) -> Result<fs::File, PathRefusal> {
        use std::ffi::CString;
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::os::unix::ffi::OsStrExt;

        let map_dir_err = |error: io::Error| match error.raw_os_error() {
            Some(libc::ELOOP) => PathRefusal::SymbolicLinkInParent,
            Some(libc::ENOENT) => PathRefusal::ParentMissing,
            Some(libc::ENOTDIR) => PathRefusal::ParentNotDirectory,
            _ => PathRefusal::Unreadable,
        };

        let root_c = CString::new(root.as_os_str().as_bytes()).map_err(|_| PathRefusal::NulByte)?;
        let dir_flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        let root_fd = {
            // SAFETY: `root_c` is a valid NUL-terminated path for the duration of `open`.
            unsafe { libc::open(root_c.as_ptr(), dir_flags) }
        };
        if root_fd < 0 {
            return Err(map_dir_err(io::Error::last_os_error()));
        }
        let mut dir = {
            // SAFETY: `root_fd` is a newly opened descriptor returned by `open`; `OwnedFd` owns it exclusively.
            let owned = unsafe { OwnedFd::from_raw_fd(root_fd) };
            fs::File::from(owned)
        };
        let root_meta = dir.metadata().map_err(|error| io_refusal(&error))?;
        if let Some(refusal) = ancestor_refusal(&root_meta, owner) {
            return Err(refusal);
        }

        for component in directories {
            let part_c = CString::new(*component).map_err(|_| PathRefusal::NulByte)?;
            let next_fd = {
                // SAFETY: `dir.as_raw_fd()` is an open directory fd and `part_c` is a valid NUL-terminated component.
                unsafe { libc::openat(dir.as_raw_fd(), part_c.as_ptr(), dir_flags) }
            };
            if next_fd < 0 {
                return Err(map_dir_err(io::Error::last_os_error()));
            }
            let next = {
                // SAFETY: `next_fd` is a newly opened descriptor returned by `openat`; `OwnedFd` owns it exclusively.
                let owned = unsafe { OwnedFd::from_raw_fd(next_fd) };
                fs::File::from(owned)
            };
            let meta = next.metadata().map_err(|error| io_refusal(&error))?;
            if let Some(refusal) = ancestor_refusal(&meta, owner) {
                return Err(refusal);
            }
            dir = next;
        }
        Ok(dir)
    }

    #[cfg(unix)]
    fn verify_chain_nofollow(
        root: &Path,
        path: &str,
        expected: TargetKind,
        owner: u32,
    ) -> Result<(), PathRefusal> {
        use std::ffi::CString;
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

        let parts = split_path(path)?;
        let Some((name, directories)) = parts.split_last() else {
            return Err(PathRefusal::Empty);
        };
        let dir = open_parent_dir_nofollow(root, directories, owner)?;
        let name_c = CString::new(*name).map_err(|_| PathRefusal::NulByte)?;
        let flags = match expected {
            TargetKind::RegularFile => {
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK
            }
            TargetKind::Directory => {
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC
            }
        };
        let target_fd = {
            // SAFETY: `dir.as_raw_fd()` is an open directory fd and `name_c` is a valid NUL-terminated name.
            unsafe { libc::openat(dir.as_raw_fd(), name_c.as_ptr(), flags) }
        };
        if target_fd < 0 {
            let error = io::Error::last_os_error();
            return match error.raw_os_error() {
                Some(libc::ENOENT) => Ok(()),
                Some(libc::ELOOP) => Err(PathRefusal::SymbolicLinkTarget),
                Some(libc::ENOTDIR) if expected == TargetKind::Directory => {
                    Err(PathRefusal::NotDirectory)
                }
                _ => Err(PathRefusal::Unreadable),
            };
        }
        let target = {
            // SAFETY: `target_fd` is a newly opened descriptor returned by `openat`; `OwnedFd` owns it exclusively.
            let owned = unsafe { OwnedFd::from_raw_fd(target_fd) };
            fs::File::from(owned)
        };
        let meta = target.metadata().map_err(|error| io_refusal(&error))?;
        match expected {
            TargetKind::RegularFile if !meta.is_file() => Err(PathRefusal::NotRegularFile),
            TargetKind::Directory if !meta.is_dir() => Err(PathRefusal::NotDirectory),
            _ => Ok(()),
        }
    }

    /// Open a regular target file for writing under `root` without following any symlink
    /// in any parent directory or in the final component (`openat` with `O_NOFOLLOW`).
    /// Does not pass `O_TRUNC`, so callers can inspect or replace safely after `fstat`.
    #[cfg(unix)]
    pub fn open_write_nofollow(
        root: &Path,
        path: &str,
        policy: &ElevationPolicy,
        owner: u32,
        create_mode: u32,
    ) -> Result<fs::File, PathRefusal> {
        use std::ffi::CString;
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

        verify_with(
            root,
            path,
            policy,
            TargetKind::RegularFile,
            owner,
            |location| fs::canonicalize(location),
        )?;
        let parts = split_path(path)?;
        let Some((name, directories)) = parts.split_last() else {
            return Err(PathRefusal::Empty);
        };
        let dir = open_parent_dir_nofollow(root, directories, owner)?;
        let name_c = CString::new(*name).map_err(|_| PathRefusal::NulByte)?;
        let flags =
            libc::O_WRONLY | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;
        let mode = (create_mode & 0o644) as libc::c_uint;
        let target_fd = {
            // SAFETY: `dir.as_raw_fd()` is open, `name_c` is NUL-terminated, and `mode` is promoted to `c_uint` for variadic `openat`.
            unsafe { libc::openat(dir.as_raw_fd(), name_c.as_ptr(), flags, mode) }
        };
        if target_fd < 0 {
            let error = io::Error::last_os_error();
            return match error.raw_os_error() {
                Some(libc::ELOOP) => Err(PathRefusal::SymbolicLinkTarget),
                Some(libc::EISDIR) => Err(PathRefusal::NotRegularFile),
                Some(libc::ENOENT) => Err(PathRefusal::ParentMissing),
                _ => Err(PathRefusal::Unreadable),
            };
        }
        let file = {
            // SAFETY: `target_fd` is a newly opened descriptor returned by `openat`; `OwnedFd` owns it exclusively.
            let owned = unsafe { OwnedFd::from_raw_fd(target_fd) };
            fs::File::from(owned)
        };
        let meta = file.metadata().map_err(|error| io_refusal(&error))?;
        if !meta.is_file() {
            return Err(PathRefusal::NotRegularFile);
        }
        Ok(file)
    }

    /// Failure from validating, authorizing, or verifying an elevated request.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum ElevationError {
        Request(RequestError),
        Refusal(Refusal),
        Path {
            applet: &'static str,
            parameter: String,
            path: String,
            reason: PathRefusal,
        },
    }

    impl fmt::Display for ElevationError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::Request(error) => write!(formatter, "{error}"),
                Self::Refusal(refusal) => write!(formatter, "{refusal}"),
                Self::Path {
                    applet,
                    parameter,
                    path,
                    reason,
                } => write!(
                    formatter,
                    "parameter {parameter:?} of {applet} refused on disk for {path:?}: {reason}"
                ),
            }
        }
    }

    /// Validate an elevated request envelope, authorize it against `policy`, and verify
    /// every on-disk path parameter under `root` without following symlinks (`O_NOFOLLOW`).
    pub fn validate_and_verify_elevated(
        request_bytes: &[u8],
        policy: &ElevationPolicy,
        root: &Path,
        expected_owner: u32,
    ) -> Result<Authorized, ElevationError> {
        let request = decode_request(request_bytes).map_err(ElevationError::Request)?;
        let authorized = authorize_elevated(&request, policy).map_err(ElevationError::Refusal)?;
        for (parameter, path) in authorized.on_disk_paths() {
            verify_no_follow_at(root, path, policy, authorized.target_kind(), expected_owner)
                .map_err(|reason| ElevationError::Path {
                    applet: authorized.applet(),
                    parameter: parameter.to_string(),
                    path: path.to_string(),
                    reason,
                })?;
        }
        Ok(authorized)
    }

    /// What explain and what-if list for an elevated call. A content argument appears only as
    /// its SHA-256. Owner, group and mode appear when the spec declares them and the call sets
    /// them.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct AuditRecord {
        pub applet: &'static str,
        /// (parameter, path), in parameter-name order.
        pub paths: Vec<(String, String)>,
        /// (parameter, SHA-256 in lowercase hex) for each content parameter.
        pub content_sha256: Vec<(String, String)>,
        pub mode: Option<Value>,
        pub owner: Option<Value>,
        pub group: Option<Value>,
    }

    pub fn audit_record(authorized: &Authorized) -> AuditRecord {
        let spec = authorized.spec;
        let mut record = AuditRecord {
            applet: spec.name,
            paths: Vec::new(),
            content_sha256: Vec::new(),
            mode: None,
            owner: None,
            group: None,
        };
        for (parameter, value) in authorized.request().arguments() {
            match kind_of(spec, parameter) {
                Some(Kind::Path | Kind::LinkTarget) => {
                    if let Some(path) = value.as_str() {
                        record.paths.push((parameter.clone(), path.to_string()));
                    }
                }
                Some(Kind::Content) => {
                    if let Some(text) = value.as_str() {
                        record
                            .content_sha256
                            .push((parameter.clone(), sha256_hex(text.as_bytes())));
                    }
                }
                Some(Kind::ModeText | Kind::ModeInteger) => record.mode = Some(value.clone()),
                Some(Kind::Owner) => record.owner = Some(value.clone()),
                Some(Kind::Group) => record.group = Some(value.clone()),
                Some(Kind::Choice(_) | Kind::Other) | None => {}
            }
        }
        record
    }

    impl AuditRecord {
        pub fn to_json(&self) -> Value {
            let mut object = Map::new();
            object.insert("applet".to_string(), Value::from(self.applet));
            object.insert(
                "paths".to_string(),
                Value::Array(
                    self.paths
                        .iter()
                        .map(|(parameter, path)| json!({"parameter": parameter, "path": path}))
                        .collect(),
                ),
            );
            object.insert(
                "content".to_string(),
                Value::Array(
                    self.content_sha256
                        .iter()
                        .map(
                            |(parameter, digest)| json!({"parameter": parameter, "sha256": digest}),
                        )
                        .collect(),
                ),
            );
            if let Some(mode) = &self.mode {
                object.insert("mode".to_string(), mode.clone());
            }
            if let Some(owner) = &self.owner {
                object.insert("owner".to_string(), owner.clone());
            }
            if let Some(group) = &self.group {
                object.insert("group".to_string(), group.clone());
            }
            Value::Object(object)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::super::sudo_session::SUDO_ENV;
        use super::*;
        use sha2::{Digest, Sha256};
        use std::fs;
        use std::path::Path;

        fn policy(patterns: &[&str]) -> ElevationPolicy {
            ElevationPolicy::new(patterns.iter().copied()).expect("the test policy is valid")
        }

        fn request(applet: &str, arguments: Value) -> ElevatedRequest {
            let Value::Object(map) = arguments else {
                panic!("test arguments must be a JSON object");
            };
            ElevatedRequest::new(applet, map).expect("the test request is well formed")
        }

        fn outcome(
            patterns: &[&str],
            applet: &str,
            arguments: Value,
        ) -> Result<Authorized, Refusal> {
            authorize_elevated(&request(applet, arguments), &policy(patterns))
        }

        fn allowed(patterns: &[&str], path: &str) -> bool {
            outcome(patterns, "fs.ensure_dir", json!({"path": path})).is_ok()
        }

        fn path_reason(patterns: &[&str], path: &str) -> PathRefusal {
            match outcome(patterns, "fs.ensure_dir", json!({"path": path})) {
                Err(Refusal::Path { reason, .. }) => reason,
                other => panic!("expected a path refusal for {path:?}, got {other:?}"),
            }
        }

        fn sample_authorized() -> Authorized {
            outcome(
                &["/srv/test/**"],
                "fs.ensure_file",
                json!({"path": "/srv/test/a", "content": "SECRET-LINE\n"}),
            )
            .expect("the sample call is allowed")
        }

        #[test]
        fn request_round_trips_and_encodes_one_sorted_json_object() {
            let original = request(
                "fs.ensure_file",
                json!({"path": "/srv/app/a.conf", "content": "x=1\n", "mode": "0640"}),
            );
            let bytes = encode_request(&original).expect("encodes");
            let value: Value = serde_json::from_slice(&bytes).expect("the bytes are JSON");
            assert_eq!(
                value,
                json!({
                    "protocol": PROTOCOL,
                    "version": 1,
                    "applet": "fs.ensure_file",
                    "arguments": {"path": "/srv/app/a.conf", "content": "x=1\n", "mode": "0640"}
                })
            );
            let decoded = decode_request(&bytes).expect("decodes");
            assert_eq!(decoded, original);
            assert_eq!(encode_request(&decoded).expect("re-encodes"), bytes);
        }

        #[test]
        fn request_refuses_extra_fields_wrong_protocol_and_wrong_version() {
            let body = |protocol: &str, version: &str, extra: &str| {
                format!(
                    r#"{{"protocol":"{protocol}","version":{version},"applet":"fs.ensure_dir","arguments":{{"path":"/srv/a"}}{extra}}}"#
                )
            };
            assert!(decode_request(body(PROTOCOL, "1", "").as_bytes()).is_ok());
            assert!(matches!(
                decode_request(body(PROTOCOL, "1", r#","extra":true"#).as_bytes()),
                Err(RequestError::Malformed { .. })
            ));
            assert!(matches!(
                decode_request(body("execute.elevated_applet/2", "1", "").as_bytes()),
                Err(RequestError::WrongProtocol { .. })
            ));
            assert!(matches!(
                decode_request(body(PROTOCOL, "2", "").as_bytes()),
                Err(RequestError::UnsupportedVersion { found: 2 })
            ));
            let without_version = r#"{"protocol":"execute.elevated_applet/1","applet":"fs.ensure_dir","arguments":{}}"#;
            assert!(matches!(
                decode_request(without_version.as_bytes()),
                Err(RequestError::Malformed { .. })
            ));
        }

        #[test]
        fn request_refuses_non_object_arguments_repeated_keys_and_trailing_data() {
            let head =
                r#"{"protocol":"execute.elevated_applet/1","version":1,"applet":"fs.ensure_dir""#;
            for arguments in [r#""/srv/a""#, "[]", "null", "7"] {
                let text = format!(r#"{head},"arguments":{arguments}}}"#);
                assert!(
                    matches!(
                        decode_request(text.as_bytes()),
                        Err(RequestError::Malformed { .. })
                    ),
                    "arguments {arguments} must be refused"
                );
            }
            let repeated_argument =
                format!(r#"{head},"arguments":{{"path":"/srv/a","path":"/etc/x"}}}}"#);
            assert!(matches!(
                decode_request(repeated_argument.as_bytes()),
                Err(RequestError::Malformed { .. })
            ));
            let repeated_field =
                format!(r#"{head},"applet":"fs.ensure_dir","arguments":{{"path":"/srv/a"}}}}"#);
            assert!(matches!(
                decode_request(repeated_field.as_bytes()),
                Err(RequestError::Malformed { .. })
            ));
            let trailing = format!(r#"{head},"arguments":{{"path":"/srv/a"}}}} {{}}"#);
            assert!(matches!(
                decode_request(trailing.as_bytes()),
                Err(RequestError::Malformed { .. })
            ));
            assert!(matches!(
                decode_request(&[0xff, 0xfe, b'{']),
                Err(RequestError::Malformed { .. })
            ));
        }

        #[test]
        fn request_refuses_bad_applet_names_and_oversize_input() {
            for name in [
                "",
                "FS.ENSURE_DIR",
                "fs ensure",
                "fs/../x",
                "fs.ensure_dir ",
            ] {
                assert!(
                    matches!(
                        ElevatedRequest::new(name, Map::new()),
                        Err(RequestError::BadAppletName { .. })
                    ),
                    "name {name:?} must be refused"
                );
            }
            let oversize = vec![b' '; MAX_REQUEST_BYTES + 1];
            assert!(matches!(
                decode_request(&oversize),
                Err(RequestError::TooLarge { .. })
            ));
        }

        #[test]
        fn every_allow_listed_applet_is_accepted_when_its_paths_are_in_policy() {
            for spec in ALLOWED_APPLETS {
                let mut arguments = Map::new();
                for (name, kind) in spec.params {
                    let value = match kind {
                        Kind::Path | Kind::LinkTarget => json!(format!("/srv/test/{name}")),
                        Kind::Content => json!("text"),
                        Kind::ModeText => json!("0644"),
                        Kind::ModeInteger => json!(0o644),
                        Kind::Owner | Kind::Group => json!("root"),
                        Kind::Choice(_) if *name == SYMLINK_POLICY => {
                            json!(REFUSING_SYMLINK_POLICY)
                        }
                        Kind::Choice(values) => json!(values.first().expect("a listed value")),
                        Kind::Other => json!("value"),
                    };
                    arguments.insert((*name).to_string(), value);
                }
                let request = ElevatedRequest::new(spec.name, arguments).expect("well formed");
                let authorized = authorize_elevated(&request, &policy(&["/srv/test/**"]))
                    .unwrap_or_else(|refusal| panic!("{}: {refusal}", spec.name));
                assert_eq!(authorized.applet(), spec.name);
            }
        }

        #[test]
        fn representative_applets_outside_the_list_are_refused_by_name() {
            for applet in [
                "run",
                "llm.ask",
                "http.get",
                "fs.read",
                "exec.which",
                "fs.unlink_checked",
                "fs.transaction",
                "jsonc.set",
                "fs.ensure_file.bak",
                "unknown.applet",
            ] {
                let refusal = outcome(
                    &["/srv/test/**"],
                    applet,
                    json!({"path": "/srv/test/a", "content": "x"}),
                )
                .expect_err("the applet must be refused");
                assert_eq!(
                    refusal,
                    Refusal::AppletNotAllowed {
                        applet: applet.to_string()
                    }
                );
            }
        }

        #[test]
        fn hostile_parent_components_are_refused_even_inside_the_policy() {
            assert_eq!(
                path_reason(&["/etc/**"], "/etc/../root/.ssh/authorized_keys"),
                PathRefusal::ParentComponent
            );
            assert_eq!(
                path_reason(&["/etc/**"], "/etc/sudoers.d/../../root/x"),
                PathRefusal::ParentComponent
            );
            assert_eq!(path_reason(&["/**"], "/a/.."), PathRefusal::ParentComponent);
        }

        #[test]
        fn relative_and_unnormalized_paths_are_refused_not_resolved() {
            let policy_all = &["/**"];
            assert_eq!(
                path_reason(policy_all, "etc/sudoers.d/x"),
                PathRefusal::NotAbsolute
            );
            assert_eq!(path_reason(policy_all, "./x"), PathRefusal::NotAbsolute);
            assert_eq!(path_reason(policy_all, "../x"), PathRefusal::NotAbsolute);
            assert_eq!(path_reason(policy_all, ""), PathRefusal::Empty);
            assert_eq!(
                path_reason(policy_all, "//etc/x"),
                PathRefusal::Unnormalized
            );
            assert_eq!(
                path_reason(policy_all, "/etc/./x"),
                PathRefusal::Unnormalized
            );
            assert_eq!(
                path_reason(policy_all, "/etc/x/"),
                PathRefusal::Unnormalized
            );
            assert_eq!(
                path_reason(policy_all, "/etc//x"),
                PathRefusal::Unnormalized
            );
        }

        #[test]
        fn nul_bytes_are_refused() {
            assert_eq!(
                path_reason(&["/etc/**"], "/etc/sudoers.d/x\0"),
                PathRefusal::NulByte
            );
        }

        #[test]
        fn a_pattern_names_a_whole_directory_and_never_a_prefix_of_a_longer_name() {
            let pattern = &["/etc/sudoers.d/*"];
            assert!(allowed(pattern, "/etc/sudoers.d/omarchy"));
            assert_eq!(
                path_reason(pattern, "/etc/sudoers.d.evil/x"),
                PathRefusal::NotAllowedByPolicy
            );
            assert_eq!(
                path_reason(pattern, "/etc/sudoers.d"),
                PathRefusal::NotAllowedByPolicy
            );
            assert_eq!(
                path_reason(pattern, "/etc/sudoers"),
                PathRefusal::NotAllowedByPolicy
            );
            assert_eq!(
                path_reason(&["/etc/sudoers.d"], "/etc/sudoers.d.evil/x"),
                PathRefusal::NotAllowedByPolicy
            );
        }

        #[test]
        fn a_star_stays_in_one_component_and_double_star_crosses_them() {
            assert!(!allowed(&["/etc/sudoers.d/*"], "/etc/sudoers.d/a/b"));
            assert!(allowed(&["/etc/sudoers.d/**"], "/etc/sudoers.d/a/b/c"));
            assert!(!allowed(&["/etc/sudoers.d/**"], "/etc/sudoers.d"));
            assert!(allowed(&["/etc/**/conf"], "/etc/a/b/conf"));
            assert!(!allowed(&["/etc/**/conf"], "/etc/conf"));
            assert!(allowed(&["/etc/pam.d/su*"], "/etc/pam.d/sudo"));
            assert!(!allowed(&["/etc/pam.d/su*"], "/etc/pam.d/x/sudo"));
            assert!(!allowed(&["/etc/pam.d/su*"], "/etc/pam.d/bsudo"));
        }

        #[test]
        fn an_empty_policy_allows_nothing() {
            assert_eq!(
                path_reason(&[], "/etc/sudoers.d/x"),
                PathRefusal::NotAllowedByPolicy
            );
            assert_eq!(path_reason(&[], "/srv/x"), PathRefusal::NotAllowedByPolicy);
        }

        #[test]
        fn malformed_patterns_are_rejected_when_the_policy_is_built() {
            for bad in [
                "",
                "etc/**",
                "/etc/../x",
                "/etc//x",
                "/etc/**x",
                "/etc/a\0",
                "/etc/./x",
                "/",
            ] {
                assert!(
                    ElevationPolicy::new([bad]).is_err(),
                    "pattern {bad:?} must be refused"
                );
            }
            assert!(ElevationPolicy::new(["/etc/sudoers.d/*"]).is_ok());
        }

        #[test]
        fn path_parameters_must_be_strings_and_undeclared_parameters_are_refused() {
            assert!(matches!(
                outcome(&["/**"], "fs.ensure_dir", json!({"path": ["/etc/x"]})),
                Err(Refusal::NotAString { parameter, .. }) if parameter == "path"
            ));
            assert!(matches!(
                outcome(
                    &["/etc/**"],
                    "fs.ensure_file",
                    json!({"path": "/etc/a", "content": "x", "lock": "/etc/b"}),
                ),
                Err(Refusal::UnknownParameter { parameter, .. }) if parameter == "lock"
            ));
        }

        #[test]
        fn a_second_path_parameter_is_checked_too() {
            assert!(matches!(
                outcome(
                    &["/srv/test/**"],
                    "fs.ensure_symlink",
                    json!({"path": "/srv/test/l", "target": "/etc/../shadow"}),
                ),
                Err(Refusal::Path { parameter, reason: PathRefusal::ParentComponent, .. })
                    if parameter == "target"
            ));
        }

        #[test]
        fn the_table_matches_the_shipped_manifests() {
            let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");
            let manifests: Vec<Value> = fs::read_dir(&dir)
                .expect("the manifests directory is readable")
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
                .map(|path| {
                    let text = fs::read_to_string(&path).expect("the manifest is readable");
                    serde_json::from_str(&text).expect("the manifest is JSON")
                })
                .collect();
            for spec in ALLOWED_APPLETS {
                let matching: Vec<&Value> = manifests
                    .iter()
                    .filter(|manifest| manifest["name"] == spec.name)
                    .collect();
                assert_eq!(
                    matching.len(),
                    1,
                    "exactly one manifest must declare {}",
                    spec.name
                );
                let declared = matching[0]["parameters"]
                    .as_object()
                    .expect("the manifest declares parameters");
                // Read-only modes are not offered through the elevated helper: it refuses
                // them as unknown parameters, so the table deliberately leaves them out.
                const NOT_ELEVATED: &[(&str, &str)] = &[("fs.ensure_line", "preview")];
                let mut declared_names: Vec<&str> = declared
                    .keys()
                    .map(String::as_str)
                    .filter(|name| !NOT_ELEVATED.contains(&(spec.name, *name)))
                    .collect();
                declared_names.sort_unstable();
                let mut table_names: Vec<&str> =
                    spec.params.iter().map(|(name, _)| *name).collect();
                table_names.sort_unstable();
                assert_eq!(
                    table_names, declared_names,
                    "{} gained or lost a parameter; update ALLOWED_APPLETS",
                    spec.name
                );
                for (name, kind) in spec.params {
                    let manifest_param = &declared[*name];
                    let manifest_is_path = manifest_param["type"] == "path";
                    assert_eq!(
                        matches!(kind, Kind::Path | Kind::LinkTarget),
                        manifest_is_path,
                        "{}.{} kind does not match its manifest type",
                        spec.name,
                        name
                    );
                    // The enum values must match exactly, in both directions.
                    let manifest_values: Option<Vec<&str>> =
                        manifest_param.get("enum").map(|list| {
                            list.as_array()
                                .expect("an enum is a list")
                                .iter()
                                .map(|value| value.as_str().expect("enum values are strings"))
                                .collect()
                        });
                    match (kind, manifest_values) {
                        (Kind::Choice(values), Some(mut listed)) => {
                            let mut table: Vec<&str> = values.to_vec();
                            table.sort_unstable();
                            listed.sort_unstable();
                            assert_eq!(
                                table, listed,
                                "{}.{} enum values differ from ALLOWED_APPLETS",
                                spec.name, name
                            );
                        }
                        (Kind::Choice(_), None) => panic!(
                            "{}.{} is a Choice in the table but has no enum in its manifest",
                            spec.name, name
                        ),
                        (_, Some(_)) => panic!(
                            "{}.{} has an enum in its manifest; the table must list it as Kind::Choice",
                            spec.name, name
                        ),
                        (Kind::ModeText, None) => assert!(
                            manifest_param["type"] == "string"
                                && manifest_param["pattern"] == "octal_mode",
                            "{}.{} must be octal text in its manifest",
                            spec.name,
                            name
                        ),
                        (Kind::ModeInteger, None) => assert_eq!(
                            manifest_param["type"], "integer",
                            "{}.{} must be an integer in its manifest",
                            spec.name, name
                        ),
                        _ => {}
                    }
                }
            }
        }

        #[test]
        fn every_allow_listed_applet_is_in_the_applet_dispatch_table() {
            let dispatch = include_str!("applets/mod.rs");
            for spec in ALLOWED_APPLETS {
                assert!(
                    dispatch.contains(&format!("\"{}\" =>", spec.name)),
                    "{} is not dispatched by src/applets/mod.rs",
                    spec.name
                );
            }
        }

        #[test]
        fn the_transport_argv_is_fixed_and_the_request_travels_on_stdin() {
            let authorized = sample_authorized();
            let call = transport_call("/usr/libexec/execute/execute-applet", &authorized)
                .expect("the transport builds");
            let argv: Vec<String> = call
                .sudo
                .argv
                .iter()
                .map(|part| part.to_string_lossy().into_owned())
                .collect();
            assert_eq!(
                argv,
                [
                    "sudo",
                    "-n",
                    "--",
                    "/usr/libexec/execute/execute-applet",
                    "elevated-applet"
                ]
            );
            assert_eq!(call.sudo.env, SUDO_ENV);
            assert_eq!(
                call.stdin,
                encode_request(authorized.request()).expect("encodes")
            );
            assert!(String::from_utf8_lossy(&call.stdin).contains("SECRET-LINE"));
            assert!(argv.iter().all(|part| {
                !part.contains("SECRET")
                    && !part.contains("/srv/test/a")
                    && !part.contains("fs.ensure_file")
            }));
        }

        #[test]
        fn a_relative_or_hostile_helper_path_is_never_built() {
            let authorized = sample_authorized();
            for helper in [
                "execute-applet",
                "./execute-applet",
                "/usr/../bin/execute-applet",
                "",
            ] {
                assert!(
                    matches!(
                        transport_call(helper, &authorized),
                        Err(TransportError::HelperPath(_))
                    ),
                    "helper {helper:?} must be refused"
                );
            }
        }

        #[test]
        fn the_audit_record_names_paths_and_digests_but_never_content() {
            let content = "auth required pam_unix.so PAM-SECRET-7\n";
            let req = request(
                "fs.write_atomic",
                json!({
                    "path": "/etc/pam.d/sudo",
                    "lock": "/etc/pam.d/sudo.lock",
                    "content": content,
                    "mode": 420,
                    "expected_content_hash": "0",
                    "symlink_policy": "reject",
                    "permissions_policy": "preserve",
                    "lock_timeout_ms": 5000
                }),
            );
            let authorized =
                authorize_elevated(&req, &policy(&["/etc/pam.d/**"])).expect("allowed");
            let record = audit_record(&authorized);
            assert_eq!(record.applet, "fs.write_atomic");
            assert!(record
                .paths
                .contains(&("path".to_string(), "/etc/pam.d/sudo".to_string())));
            assert!(record
                .paths
                .contains(&("lock".to_string(), "/etc/pam.d/sudo.lock".to_string())));
            let digest: String = Sha256::digest(content.as_bytes())
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            assert_eq!(
                record.content_sha256,
                vec![("content".to_string(), digest.clone())]
            );
            assert_eq!(record.mode, Some(json!(420)));
            assert_eq!(record.owner, None);
            assert_eq!(record.group, None);
            let text = record.to_json().to_string();
            assert!(!text.contains("PAM-SECRET-7"));
            assert!(text.contains(&digest));
        }

        #[test]
        fn the_audit_record_carries_owner_and_group_when_a_spec_declares_them() {
            static SPEC: AppletSpec = AppletSpec {
                name: "fs.ensure_dir",
                target: TargetKind::Directory,
                params: &[
                    ("path", Kind::Path),
                    ("owner", Kind::Owner),
                    ("group", Kind::Group),
                ],
            };
            let authorized = Authorized {
                request: request(
                    "fs.ensure_dir",
                    json!({"path": "/srv/test/d", "owner": "root", "group": "adm"}),
                ),
                spec: &SPEC,
            };
            let record = audit_record(&authorized);
            assert_eq!(record.owner, Some(json!("root")));
            assert_eq!(record.group, Some(json!("adm")));
            assert_eq!(record.to_json()["group"], json!("adm"));
        }

        // ---- On-disk verification and link refusal (review gap 1) ----

        /// A temporary root holding a plain directory /srv/test.
        fn tree() -> tempfile::TempDir {
            let dir = tempfile::tempdir().expect("a temporary directory");
            fs::create_dir_all(dir.path().join("srv/test")).expect("the test directory");
            dir
        }

        /// The uid that owns the temporary tree: the test user, since root-owned files cannot
        /// be made here. On non-Unix systems the owner rule is not applied, so 0 is passed.
        fn own_uid(dir: &Path) -> u32 {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                fs::metadata(dir).expect("the tree exists").uid()
            }
            #[cfg(not(unix))]
            {
                let _ = dir;
                0
            }
        }

        fn verify(
            root: &Path,
            owner: u32,
            path: &str,
            patterns: &[&str],
            expected: TargetKind,
        ) -> Result<VerifiedPath, PathRefusal> {
            verify_with(root, path, &policy(patterns), expected, owner, |location| {
                fs::canonicalize(location)
            })
        }

        #[test]
        fn a_plain_target_passes_and_resolves_to_its_canonical_parent() {
            let dir = tree();
            let owner = own_uid(dir.path());
            fs::write(dir.path().join("srv/test/a"), b"x").expect("the file");
            let verified = verify(
                dir.path(),
                owner,
                "/srv/test/a",
                &["/srv/test/**"],
                TargetKind::RegularFile,
            )
            .expect("a plain existing file passes");
            assert_eq!(verified.name, "a");
            assert_eq!(verified.logical, "/srv/test/a");
            assert_eq!(
                verified.parent,
                fs::canonicalize(dir.path().join("srv/test")).expect("canonical")
            );
            let missing = verify(
                dir.path(),
                owner,
                "/srv/test/new",
                &["/srv/test/**"],
                TargetKind::RegularFile,
            );
            assert!(missing.is_ok(), "a missing final name passes: {missing:?}");
        }

        #[test]
        fn the_lexical_policy_is_checked_before_the_disk_is_touched() {
            let dir = tree();
            assert_eq!(
                verify(
                    dir.path(),
                    own_uid(dir.path()),
                    "/etc/passwd",
                    &["/srv/test/**"],
                    TargetKind::RegularFile
                ),
                Err(PathRefusal::NotAllowedByPolicy)
            );
        }

        #[test]
        fn a_missing_parent_and_a_parent_that_is_a_file_are_refused() {
            let dir = tree();
            let owner = own_uid(dir.path());
            fs::write(dir.path().join("srv/test/f"), b"x").expect("the file");
            assert_eq!(
                verify(
                    dir.path(),
                    owner,
                    "/srv/missing/a",
                    &["/srv/**"],
                    TargetKind::RegularFile
                ),
                Err(PathRefusal::ParentMissing)
            );
            assert_eq!(
                verify(
                    dir.path(),
                    owner,
                    "/srv/test/f/a",
                    &["/srv/**"],
                    TargetKind::RegularFile
                ),
                Err(PathRefusal::ParentNotDirectory)
            );
        }

        #[test]
        fn a_directory_where_a_file_is_expected_and_a_file_where_a_directory_is_expected_are_refused(
        ) {
            let dir = tree();
            let owner = own_uid(dir.path());
            fs::create_dir(dir.path().join("srv/test/sub")).expect("the directory");
            fs::write(dir.path().join("srv/test/file"), b"x").expect("the file");
            assert_eq!(
                verify(
                    dir.path(),
                    owner,
                    "/srv/test/sub",
                    &["/srv/**"],
                    TargetKind::RegularFile
                ),
                Err(PathRefusal::NotRegularFile)
            );
            assert_eq!(
                verify(
                    dir.path(),
                    owner,
                    "/srv/test/file",
                    &["/srv/**"],
                    TargetKind::Directory
                ),
                Err(PathRefusal::NotDirectory)
            );
            assert!(verify(
                dir.path(),
                owner,
                "/srv/test/sub",
                &["/srv/**"],
                TargetKind::Directory
            )
            .is_ok());
        }

        #[test]
        fn a_canonical_location_outside_the_policy_is_refused_however_it_got_there() {
            let dir = tree();
            let owner = own_uid(dir.path());
            let root = fs::canonicalize(dir.path()).expect("canonical root");
            let parent = dir.path().join("srv/test");
            // Simulates a rename or bind mount: the parent resolves to /moved, which the
            // policy does not allow. The injected resolver stands in for the mount.
            let moved = root.join("moved");
            let result = verify_with(
                dir.path(),
                "/srv/test/a",
                &policy(&["/srv/test/**"]),
                TargetKind::RegularFile,
                owner,
                |location| {
                    if location == parent.as_path() {
                        Ok(moved.clone())
                    } else {
                        fs::canonicalize(location)
                    }
                },
            );
            assert_eq!(result, Err(PathRefusal::ResolvedOutsidePolicy));
            let escaped = verify_with(
                dir.path(),
                "/srv/test/a",
                &policy(&["/srv/test/**"]),
                TargetKind::RegularFile,
                owner,
                |location| {
                    if location == parent.as_path() {
                        Ok(PathBuf::from("/elsewhere/test"))
                    } else {
                        fs::canonicalize(location)
                    }
                },
            );
            assert_eq!(escaped, Err(PathRefusal::ResolvedOutsidePolicy));
        }

        #[cfg(unix)]
        #[test]
        fn an_ancestor_owned_by_another_user_is_refused() {
            let dir = tree();
            let other = own_uid(dir.path()).wrapping_add(1);
            assert_eq!(
                verify(
                    dir.path(),
                    other,
                    "/srv/test/a",
                    &["/srv/test/**"],
                    TargetKind::RegularFile
                ),
                Err(PathRefusal::AncestorOwnedByOther)
            );
        }

        #[cfg(unix)]
        #[test]
        fn a_symlinked_parent_component_is_refused() {
            let dir = tree();
            let owner = own_uid(dir.path());
            std::os::unix::fs::symlink(dir.path().join("srv/test"), dir.path().join("srv/link"))
                .expect("the symlink");
            assert_eq!(
                verify(
                    dir.path(),
                    owner,
                    "/srv/link/a",
                    &["/srv/**"],
                    TargetKind::RegularFile
                ),
                Err(PathRefusal::SymbolicLinkInParent)
            );
        }

        #[cfg(unix)]
        #[test]
        fn a_symlinked_final_component_is_refused_even_when_dangling() {
            let dir = tree();
            let owner = own_uid(dir.path());
            fs::write(dir.path().join("srv/test/real"), b"x").expect("the file");
            std::os::unix::fs::symlink(
                dir.path().join("srv/test/real"),
                dir.path().join("srv/test/a"),
            )
            .expect("the symlink");
            std::os::unix::fs::symlink("/nowhere", dir.path().join("srv/test/b"))
                .expect("the dangling symlink");
            for name in ["a", "b"] {
                assert_eq!(
                    verify(
                        dir.path(),
                        owner,
                        &format!("/srv/test/{name}"),
                        &["/srv/**"],
                        TargetKind::RegularFile
                    ),
                    Err(PathRefusal::SymbolicLinkTarget),
                    "{name}"
                );
            }
        }

        #[cfg(unix)]
        #[test]
        fn a_group_writable_ancestor_is_refused() {
            use std::os::unix::fs::PermissionsExt;
            let dir = tree();
            let owner = own_uid(dir.path());
            fs::set_permissions(
                dir.path().join("srv/test"),
                fs::Permissions::from_mode(0o775),
            )
            .expect("the mode");
            assert_eq!(
                verify(
                    dir.path(),
                    owner,
                    "/srv/test/a",
                    &["/srv/**"],
                    TargetKind::RegularFile
                ),
                Err(PathRefusal::AncestorGroupWritable)
            );
        }

        #[cfg(unix)]
        #[test]
        fn a_sticky_world_writable_ancestor_is_refused_and_the_sticky_bit_does_not_excuse_it() {
            use std::os::unix::fs::PermissionsExt;
            let dir = tree();
            let owner = own_uid(dir.path());
            fs::set_permissions(
                dir.path().join("srv/test"),
                fs::Permissions::from_mode(0o1777),
            )
            .expect("the mode");
            assert_eq!(
                verify(
                    dir.path(),
                    owner,
                    "/srv/test/a",
                    &["/srv/**"],
                    TargetKind::RegularFile
                ),
                Err(PathRefusal::AncestorWorldWritable)
            );
        }

        #[test]
        fn on_disk_paths_are_the_path_parameters_and_never_a_link_target() {
            let authorized = outcome(
                &["/srv/test/**"],
                "fs.ensure_symlink",
                json!({"path": "/srv/test/l", "target": "/srv/test/real"}),
            )
            .expect("allowed");
            assert_eq!(authorized.on_disk_paths(), vec![("path", "/srv/test/l")]);
            assert_eq!(authorized.target_kind(), TargetKind::RegularFile);
        }

        // ---- File modes (review gap 2) ----

        fn write_atomic_base() -> Value {
            json!({
                "path": "/srv/test/a",
                "expected_content_hash": "0",
                "permissions_policy": "preserve"
            })
        }

        /// `base` with the keys of `extra` added or replaced.
        fn merged(mut base: Value, extra: Value) -> Value {
            if let (Some(target), Value::Object(more)) = (base.as_object_mut(), extra) {
                target.extend(more);
            }
            base
        }

        /// The refusal reason of a request that must be refused for its mode.
        fn mode_reason(applet: &str, arguments: Value) -> ModeRefusal {
            match outcome(&["/srv/test/**"], applet, arguments) {
                Err(Refusal::BadMode { reason, .. }) => reason,
                other => panic!("expected a mode refusal, got {other:?}"),
            }
        }

        #[test]
        fn integer_modes_refuse_setuid_setgid_sticky_world_writable_and_wide_values() {
            let mode = |value: Value| merged(write_atomic_base(), json!({"mode": value}));
            assert_eq!(
                mode_reason("fs.write_atomic", mode(json!(0o4755))),
                ModeRefusal::SpecialBits
            );
            assert_eq!(
                mode_reason("fs.write_atomic", mode(json!(0o2755))),
                ModeRefusal::SpecialBits
            );
            assert_eq!(
                mode_reason("fs.write_atomic", mode(json!(0o1777))),
                ModeRefusal::SpecialBits
            );
            assert_eq!(
                mode_reason("fs.write_atomic", mode(json!(0o666))),
                ModeRefusal::WorldWritable
            );
            assert_eq!(
                mode_reason("fs.write_atomic", mode(json!(0o1000000))),
                ModeRefusal::AboveFilePermissionBits
            );
        }

        #[test]
        fn a_string_mode_is_refused_where_an_integer_is_required_and_a_number_where_text_is() {
            assert_eq!(
                mode_reason(
                    "fs.write_atomic",
                    merged(write_atomic_base(), json!({"mode": "0644"}))
                ),
                ModeRefusal::NotAnInteger
            );
            assert_eq!(
                mode_reason(
                    "fs.write_atomic",
                    merged(write_atomic_base(), json!({"mode": -1}))
                ),
                ModeRefusal::NotAnInteger
            );
            let file = |mode: Value| json!({"path": "/srv/test/a", "content": "x", "mode": mode});
            assert_eq!(
                mode_reason("fs.ensure_file", file(json!(420))),
                ModeRefusal::NotOctalText
            );
        }

        #[test]
        fn octal_text_modes_refuse_the_same_bits_and_non_octal_digits() {
            let file = |mode: &str| json!({"path": "/srv/test/a", "content": "x", "mode": mode});
            for (text, reason) in [
                ("4755", ModeRefusal::SpecialBits),
                ("2755", ModeRefusal::SpecialBits),
                ("1777", ModeRefusal::SpecialBits),
                ("666", ModeRefusal::WorldWritable),
                ("0648", ModeRefusal::NotOctalText),
                ("1000000", ModeRefusal::NotOctalText),
            ] {
                assert_eq!(mode_reason("fs.ensure_file", file(text)), reason, "{text}");
            }
        }

        #[test]
        fn modes_0644_and_0600_pass_in_both_representations() {
            for mode in [0o644, 0o600] {
                let integer = merged(write_atomic_base(), json!({"mode": mode}));
                assert!(
                    outcome(&["/srv/test/**"], "fs.write_atomic", integer).is_ok(),
                    "{mode:o} as an integer"
                );
            }
            for text in ["0644", "600"] {
                let file = json!({"path": "/srv/test/a", "content": "x", "mode": text});
                assert!(
                    outcome(&["/srv/test/**"], "fs.ensure_file", file).is_ok(),
                    "{text} as text"
                );
            }
        }

        #[test]
        fn a_mode_above_the_policy_maximum_is_refused_and_the_default_is_644_for_files() {
            let patterns = ["/srv/test/**"];
            let strict = ElevationPolicy::new(patterns)
                .expect("valid")
                .with_max_mode(0o600)
                .expect("0600 is a valid maximum");
            let integer = |mode: u32| merged(write_atomic_base(), json!({"mode": mode}));
            assert!(
                authorize_elevated(&request("fs.write_atomic", integer(0o600)), &strict).is_ok()
            );
            assert!(matches!(
                authorize_elevated(&request("fs.write_atomic", integer(0o644)), &strict),
                Err(Refusal::BadMode {
                    reason: ModeRefusal::AboveMaximum { maximum: 0o600 },
                    ..
                })
            ));
            let file = |text: &str| json!({"path": "/srv/test/a", "content": "x", "mode": text});
            assert!(matches!(
                outcome(&patterns, "fs.ensure_file", file("0664")),
                Err(Refusal::BadMode {
                    reason: ModeRefusal::AboveMaximum { maximum: 0o644 },
                    ..
                })
            ));
            let dir = |text: &str| json!({"path": "/srv/test/d", "mode": text});
            assert!(outcome(&patterns, "fs.ensure_dir", dir("0755")).is_ok());
            assert!(matches!(
                outcome(&patterns, "fs.ensure_dir", dir("0775")),
                Err(Refusal::BadMode {
                    reason: ModeRefusal::AboveMaximum { maximum: 0o755 },
                    ..
                })
            ));
            assert!(ElevationPolicy::new(patterns)
                .expect("valid")
                .with_max_mode(0o666)
                .is_err());
        }

        #[test]
        fn symlink_policy_must_be_absent_or_the_refusing_value() {
            let with = |value: Value| merged(write_atomic_base(), json!({"symlink_policy": value}));
            assert!(outcome(&["/srv/test/**"], "fs.write_atomic", write_atomic_base()).is_ok());
            assert!(outcome(&["/srv/test/**"], "fs.write_atomic", with(json!("reject"))).is_ok());
            for value in ["preserve", "replace"] {
                assert_eq!(
                    outcome(&["/srv/test/**"], "fs.write_atomic", with(json!(value))),
                    Err(Refusal::SymlinkPolicyNotRefusing {
                        applet: "fs.write_atomic",
                        value: value.to_string()
                    })
                );
            }
            assert!(matches!(
                outcome(&["/srv/test/**"], "fs.write_atomic", with(json!("refuse"))),
                Err(Refusal::NotAllowedValue { .. })
            ));
            assert!(matches!(
                outcome(&["/srv/test/**"], "fs.write_atomic", with(json!(1))),
                Err(Refusal::NotAString { .. })
            ));
        }

        #[test]
        fn each_enum_parameter_accepts_a_listed_value_refuses_others_and_accepts_absence() {
            let cases = [
                ("fs.ensure_line", "state", "present", "maybe"),
                ("conf.set", "separator", "=", "::"),
                ("conf.set", "comment", "//", "/*"),
                ("conf.ensure_block", "comment", "#", "%%"),
                ("conf.remove_block", "comment", "--", "*"),
                ("fs.write_atomic", "permissions_policy", "private", "keep"),
            ];
            for (applet, parameter, good, bad) in cases {
                let with = |value: Value| {
                    let mut map = Map::new();
                    map.insert("path".to_string(), json!("/srv/test/f"));
                    map.insert(parameter.to_string(), value);
                    Value::Object(map)
                };
                let pattern = ["/srv/test/**"];
                assert!(
                    outcome(&pattern, applet, with(json!(good))).is_ok(),
                    "{applet}.{parameter} accepts {good:?}"
                );
                assert!(
                    matches!(
                        outcome(&pattern, applet, with(json!(bad))),
                        Err(Refusal::NotAllowedValue { parameter: ref p, value: ref v, .. })
                            if p == parameter && v == bad
                    ),
                    "{applet}.{parameter} refuses {bad:?}"
                );
                assert!(
                    matches!(
                        outcome(&pattern, applet, with(json!(1))),
                        Err(Refusal::NotAString { .. })
                    ),
                    "{applet}.{parameter} refuses a number"
                );
                assert!(
                    outcome(&pattern, applet, json!({"path": "/srv/test/f"})).is_ok(),
                    "{applet} with {parameter} absent is left to the applet"
                );
            }
        }

        #[test]
        fn an_unknown_enum_like_parameter_name_is_refused() {
            let arguments = json!({"path": "/srv/test/a", "content": "x", "state": "present"});
            assert!(matches!(
                outcome(&["/srv/test/**"], "fs.ensure_file", arguments),
                Err(Refusal::UnknownParameter { parameter, .. }) if parameter == "state"
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_listed_elevator_is_recognised_by_name_and_path() {
        for name in ELEVATORS {
            assert!(is_elevator(name), "{name} should be an elevator");
            assert!(is_elevator(&format!("/usr/bin/{name}")), "{name} by path");
            assert_eq!(classify(name), Privilege::Elevator);
        }
    }

    #[test]
    fn the_exe_suffix_is_stripped_in_any_case() {
        for binary in [
            "sudo.exe",
            "SUDO.EXE",
            "Sudo.Exe",
            "C:\\Tools\\sudo.exe",
            "/bin/su.exe",
        ] {
            assert!(is_elevator(binary), "{binary} should be an elevator");
        }
        assert_eq!(normalized_name("PKEXEC.EXE").as_deref(), Some("pkexec"));
    }

    #[test]
    fn similar_names_are_not_elevators() {
        for binary in [
            "printf",
            "/usr/bin/sudoers-helper",
            "pseudo",
            "sudo-rs-tool",
            "subu",
            "",
        ] {
            assert_eq!(classify(binary), Privilege::Standard, "{binary:?}");
        }
    }

    #[test]
    fn wrappers_and_shells_are_wrappers_not_elevators() {
        for name in WRAPPERS.iter().chain(SHELLS) {
            assert_eq!(classify(name), Privilege::Wrapper, "{name}");
            assert!(is_privileged_invocation(name));
        }
        assert_eq!(classify("env.exe"), Privilege::Wrapper);
    }

    #[test]
    fn common_code_and_command_launchers_are_privileged_wrappers() {
        for name in [
            "python", "python3", "perl", "ruby", "node", "awk", "find", "fd", "git", "ssh", "make",
            "sed", "tar", "rsync", "parallel", "strace", "gdb", "fakeroot", "capsh", "bwrap",
            "firejail", "tmux", "screen", "expect", "vim", "less", "man",
        ] {
            assert_eq!(classify(name), Privilege::Wrapper, "{name}");
        }
    }

    #[test]
    fn versioned_names_are_classified_like_the_plain_name() {
        for name in [
            "python3.12",
            "perl5.36",
            "lua5.4",
            "php8.2",
            "node-18",
            "pypy3.10",
        ] {
            assert_eq!(classify(name), Privilege::Wrapper, "{name}");
        }
        assert_eq!(classify("/usr/bin/python3.12"), Privilege::Wrapper);
        assert_eq!(classify("bash5"), Privilege::Wrapper);
        assert_eq!(classify("sha256sum"), Privilege::Standard);
        assert_eq!(classify("7z"), Privilege::Standard);
    }

    #[test]
    fn interpreters_are_wrappers_for_policy_but_not_privileged_in_explain() {
        for name in INTERPRETERS {
            assert_eq!(classify(name), Privilege::Wrapper, "{name}");
            assert!(!is_privileged_invocation(name), "{name}");
        }
        for name in ["xargs", "ssh", "find", "env", "bash", "sudo"] {
            assert!(is_privileged_invocation(name), "{name}");
        }
    }

    #[test]
    fn the_most_restrictive_name_wins() {
        assert_eq!(
            classify_names(["env", "sudo-link-name"]),
            Privilege::Wrapper,
            "an unlisted name does not hide a listed one"
        );
        assert_eq!(classify_names(["env", "sudo"]), Privilege::Elevator);
        assert_eq!(classify_names(["printf"]), Privilege::Standard);
    }

    #[test]
    fn labels_are_stable() {
        assert_eq!(Privilege::Elevator.label(), "elevator");
        assert_eq!(Privilege::Wrapper.label(), "wrapper");
        assert_eq!(Privilege::Standard.label(), "standard");
    }

    #[test]
    fn host_escape_launchers_are_privileged_wrappers() {
        for name in [
            "flatpak-spawn",
            "host-spawn",
            "distrobox",
            "distrobox-host-exec",
            "toolbox",
            "docker",
            "podman",
            "kubectl",
        ] {
            assert_eq!(classify(name), Privilege::Wrapper, "{name}");
            assert!(is_privileged_invocation(name), "{name}");
            assert!(
                is_privileged_invocation(&format!("/usr/bin/{name}")),
                "{name} by absolute path"
            );
        }
    }

    #[test]
    fn schedulers_are_privileged_wrappers_whatever_their_arguments() {
        for name in ["at", "batch", "crontab"] {
            assert_eq!(classify(name), Privilege::Wrapper, "{name}");
            assert!(is_privileged_invocation(name), "{name}");
            assert!(
                is_privileged_invocation(&format!("/usr/bin/{name}")),
                "{name} by absolute path"
            );
        }
    }

    #[test]
    fn dbus_and_desktop_launchers_are_privileged_wrappers() {
        for name in ["dbus-send", "gdbus", "busctl", "xdg-open", "gio"] {
            assert_eq!(classify(name), Privilege::Wrapper, "{name}");
            assert!(is_privileged_invocation(name), "{name}");
        }
        // Case, directory, and Windows suffix do not hide a launcher.
        assert!(is_privileged_invocation("/usr/bin/DBUS-SEND"));
        assert!(is_privileged_invocation("C:\\Windows\\System32\\gio.exe"));
        assert!(is_privileged_invocation("/usr/bin/xdg-open"));
    }

    #[test]
    fn resolved_path_keeps_an_alias_privileged() {
        // The written name is unlisted, but the executable that would run is a
        // listed launcher: still privileged, matching `check_privileged_launch`.
        assert!(is_privileged_step(Some("tool"), Some("/usr/bin/docker")));
        assert!(is_privileged_step(Some("tool"), Some("/usr/bin/at")));
        assert!(is_privileged_step(Some("tool"), Some("/usr/bin/dbus-send")));
        assert!(is_privileged_step(Some("tool"), Some("/usr/bin/gio")));
        assert!(is_privileged_step(
            Some("tool"),
            Some("/usr/bin/flatpak-spawn")
        ));
        assert!(!is_privileged_step(Some("printf"), Some("/usr/bin/printf")));
        assert!(!is_privileged_step(Some("printf"), None));
        // An unknown binary stays privileged (fail closed).
        assert!(is_privileged_step(None, None));
    }

    // ---- dropin::install_dropin (issue #321): fake steps, no root, no real tools ----

    use dropin::{Failure, Replacement, Rollback};
    use std::cell::{Cell, RefCell};
    use std::path::{Path, PathBuf};

    /// The real-file install used by the fake steps: copy the staged bytes over the
    /// target, or remove the target.
    fn copy_or_remove(replacement: Replacement<'_>, target: &Path) -> Result<(), String> {
        match replacement {
            Replacement::Staged(staged) => std::fs::copy(staged, target)
                .map(|_| ())
                .map_err(|error| error.to_string()),
            Replacement::Remove => std::fs::remove_file(target).map_err(|error| error.to_string()),
        }
    }

    fn entries(dir: &Path) -> usize {
        std::fs::read_dir(dir).unwrap().count()
    }

    #[test]
    fn dropin_identical_bytes_run_no_step_and_report_no_change() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("dev-link");
        std::fs::write(&target, b"alpha\n").unwrap();
        let log = RefCell::new(Vec::<String>::new());
        let out = dropin::install_dropin(
            &target,
            b"alpha\n",
            |_| {
                log.borrow_mut().push("validate".into());
                Ok(())
            },
            |_, _| {
                log.borrow_mut().push("install".into());
                Ok(())
            },
            || {
                log.borrow_mut().push("reload".into());
                Ok(())
            },
        );
        assert!(
            log.borrow().is_empty(),
            "no step may run: {:?}",
            log.borrow()
        );
        assert!(!out.changed);
        assert!(!out.validated);
        assert!(!out.reloaded);
        assert!(out.failure.is_none());
        assert_eq!(out.previous_sha256.as_deref().map(str::len), Some(64));
        assert_eq!(entries(dir.path()), 1, "nothing may be staged");
    }

    #[test]
    fn dropin_stages_beside_the_target_under_a_name_the_owning_tool_ignores() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("dev-link");
        let seen = RefCell::new(None::<PathBuf>);
        let out = dropin::install_dropin(
            &target,
            b"Defaults:dev !requiretty\n",
            |staged| {
                assert_eq!(
                    std::fs::read(staged).unwrap(),
                    b"Defaults:dev !requiretty\n"
                );
                #[cfg(unix)]
                assert_eq!(
                    std::os::unix::fs::PermissionsExt::mode(
                        &std::fs::metadata(staged).unwrap().permissions()
                    ) & 0o777,
                    0o600
                );
                *seen.borrow_mut() = Some(staged.to_path_buf());
                Ok(())
            },
            copy_or_remove,
            || Ok(()),
        );
        assert!(out.failure.is_none(), "{:?}", out.failure);
        assert!(out.changed && out.validated && out.reloaded);
        assert!(out.staged_leftovers.is_empty());
        let staged = seen.borrow().clone().unwrap();
        assert_eq!(
            staged.parent(),
            Some(dir.path()),
            "same directory as the target"
        );
        let name = staged.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            name.contains('.'),
            "sudo ignores names containing '.': {name}"
        );
        assert!(
            !name.ends_with('~'),
            "sudo ignores names ending in '~': {name}"
        );
        assert!(!staged.exists(), "staged copy is removed after install");
        assert_eq!(entries(dir.path()), 1, "only the target remains");
    }

    #[test]
    fn dropin_failed_validation_leaves_the_target_byte_for_byte_and_never_installs() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("dev-link");
        std::fs::write(&target, b"old\n").unwrap();
        let log = RefCell::new(Vec::<String>::new());
        let out = dropin::install_dropin(
            &target,
            b"bad line\n",
            |_| {
                log.borrow_mut().push("validate".into());
                Err("parse error in staged file, line 1".to_string())
            },
            |r, t| {
                log.borrow_mut().push("install".into());
                copy_or_remove(r, t)
            },
            || {
                log.borrow_mut().push("reload".into());
                Ok(())
            },
        );
        assert_eq!(*log.borrow(), ["validate"]);
        assert_eq!(
            out.failure,
            Some(Failure::Validation {
                message: "parse error in staged file, line 1".to_string()
            })
        );
        assert!(!out.changed && !out.validated && !out.reloaded);
        assert_eq!(std::fs::read(&target).unwrap(), b"old\n");
        assert_eq!(entries(dir.path()), 1, "staged copy removed on failure");
        assert!(out.staged_leftovers.is_empty());
    }

    #[test]
    fn dropin_failed_install_runs_no_reload_and_removes_the_staged_copy() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("dev-link");
        std::fs::write(&target, b"old\n").unwrap();
        let log = RefCell::new(Vec::<String>::new());
        let out = dropin::install_dropin(
            &target,
            b"new\n",
            |_| {
                log.borrow_mut().push("validate".into());
                Ok(())
            },
            |_, _| {
                log.borrow_mut().push("install".into());
                Err("permission denied".to_string())
            },
            || {
                log.borrow_mut().push("reload".into());
                Ok(())
            },
        );
        assert_eq!(*log.borrow(), ["validate", "install"]);
        assert_eq!(
            out.failure,
            Some(Failure::Install {
                message: "permission denied".to_string()
            })
        );
        assert!(!out.changed && out.validated && !out.reloaded);
        assert_eq!(std::fs::read(&target).unwrap(), b"old\n");
        assert_eq!(entries(dir.path()), 1);
    }

    #[test]
    fn dropin_reload_failure_restores_the_previous_bytes_and_reloads_again() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("50-ssh.conf");
        std::fs::write(&target, b"old\n").unwrap();
        let log = RefCell::new(Vec::<String>::new());
        let reloads = Cell::new(0u32);
        let out = dropin::install_dropin(
            &target,
            b"new\n",
            |_| {
                log.borrow_mut().push("validate".into());
                Ok(())
            },
            |r, t| {
                log.borrow_mut().push(
                    match r {
                        Replacement::Staged(_) => "install-staged",
                        Replacement::Remove => "install-remove",
                    }
                    .into(),
                );
                copy_or_remove(r, t)
            },
            || {
                log.borrow_mut().push("reload".into());
                let n = reloads.get() + 1;
                reloads.set(n);
                if n == 1 {
                    Err("unit failed to start".to_string())
                } else {
                    Ok(())
                }
            },
        );
        assert_eq!(
            *log.borrow(),
            [
                "validate",
                "install-staged",
                "reload",
                "install-staged",
                "reload"
            ]
        );
        assert_eq!(
            out.failure,
            Some(Failure::Reload {
                message: "unit failed to start".to_string(),
                rollback: Rollback::Restored,
            })
        );
        assert!(out.changed && out.validated && !out.reloaded);
        assert_eq!(std::fs::read(&target).unwrap(), b"old\n");
        assert_eq!(entries(dir.path()), 1, "no staged copy left behind");
        assert!(out.staged_leftovers.is_empty());
    }

    #[test]
    fn dropin_reload_failure_on_a_new_file_removes_the_target_again() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("60-new.conf");
        let log = RefCell::new(Vec::<String>::new());
        let out = dropin::install_dropin(
            &target,
            b"new\n",
            |_| Ok(()),
            |r, t| {
                log.borrow_mut().push(
                    match r {
                        Replacement::Staged(_) => "install-staged",
                        Replacement::Remove => "install-remove",
                    }
                    .into(),
                );
                copy_or_remove(r, t)
            },
            || {
                log.borrow_mut().push("reload".into());
                Err("nope".to_string())
            },
        );
        assert_eq!(
            *log.borrow(),
            ["install-staged", "reload", "install-remove", "reload"]
        );
        assert_eq!(
            out.failure,
            Some(Failure::Reload {
                message: "nope".to_string(),
                rollback: Rollback::RestoredReloadFailed {
                    message: "nope".to_string()
                },
            })
        );
        assert!(
            !target.exists(),
            "a file that did not exist before is removed"
        );
        assert_eq!(entries(dir.path()), 0);
    }

    #[test]
    fn dropin_failed_restore_says_so_and_names_the_file_left_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("50-ssh.conf");
        std::fs::write(&target, b"old\n").unwrap();
        let installs = Cell::new(0u32);
        let out = dropin::install_dropin(
            &target,
            b"new\n",
            |_| Ok(()),
            |r, t| {
                let n = installs.get() + 1;
                installs.set(n);
                if n == 2 {
                    Err("disk full".to_string())
                } else {
                    copy_or_remove(r, t)
                }
            },
            || Err("unit failed".to_string()),
        );
        assert_eq!(
            out.failure,
            Some(Failure::Reload {
                message: "unit failed".to_string(),
                rollback: Rollback::RestoreFailed {
                    message: "disk full".to_string(),
                    left_in_place: target.clone(),
                },
            })
        );
        assert_eq!(
            std::fs::read(&target).unwrap(),
            b"new\n",
            "new bytes remain"
        );
        assert_eq!(
            entries(dir.path()),
            1,
            "the failed restore's staged copy is removed"
        );
    }

    #[test]
    fn dropin_command_vectors_pass_the_path_as_its_own_argument() {
        use std::ffi::OsStr;
        let argv = vec!["visudo".to_string(), "-cf".to_string()];
        let path = Path::new("/etc/sudoers.d/dir with spaces; rm -rf /");
        let command = dropin::command_for(&argv, Some(path)).unwrap();
        assert_eq!(command.get_program(), OsStr::new("visudo"));
        let args: Vec<&OsStr> = command.get_args().collect();
        assert_eq!(args, [OsStr::new("-cf"), path.as_os_str()]);
    }

    #[test]
    fn dropin_empty_command_vector_is_an_error_not_a_panic() {
        assert!(dropin::command_for(&[], None).is_err());
        assert!(dropin::run_argv(&[], Some(Path::new("/x"))).is_err());
    }

    use std::ffi::OsString;
    use std::time::{Duration, Instant};
    use sudo_session::{
        no_update_call, Exit, SudoCall, SudoError, SudoEvent, SudoSession, REFRESH_INTERVAL,
        SUDO_ENV,
    };

    type CallLog = std::rc::Rc<std::cell::RefCell<Vec<SudoCall>>>;

    /// A runner that records every call. `script` gives the success of each call in order;
    /// calls past the end of `script` succeed.
    fn sudo_fake(log: &CallLog, script: &[bool]) -> impl FnMut(&SudoCall) -> std::io::Result<Exit> {
        let log = log.clone();
        let mut script: std::collections::VecDeque<bool> = script.iter().copied().collect();
        move |call: &SudoCall| {
            log.borrow_mut().push(call.clone());
            let success = script.pop_front().unwrap_or(true);
            Ok(Exit {
                success,
                code: Some(if success { 0 } else { 1 }),
            })
        }
    }

    fn argvs(log: &CallLog) -> Vec<Vec<String>> {
        log.borrow()
            .iter()
            .map(|call| {
                call.argv
                    .iter()
                    .map(|arg| arg.to_string_lossy().into_owned())
                    .collect()
            })
            .collect()
    }

    fn words(list: &[&str]) -> Vec<String> {
        list.iter().map(|word| word.to_string()).collect()
    }

    #[test]
    fn sudo_happy_path_authorizes_refreshes_and_revokes_with_fixed_env() {
        let log = CallLog::default();
        let t0 = Instant::now();
        let mut session = SudoSession::new(sudo_fake(&log, &[]), REFRESH_INTERVAL);
        assert_eq!(session.authorize(t0), Ok(SudoEvent::Authorized));
        assert!(session.is_active());
        assert_eq!(
            session.tick(t0 + REFRESH_INTERVAL),
            Some(SudoEvent::Refreshed)
        );
        assert_eq!(session.end(), Some(SudoEvent::Revoked));
        assert_eq!(
            argvs(&log),
            vec![
                words(&["sudo", "true"]),
                words(&["sudo", "-n", "true"]),
                words(&["sudo", "-k"]),
            ]
        );
        assert!(log.borrow().iter().all(|call| call.env == SUDO_ENV));
        assert!(SUDO_ENV.contains(&("PATH", sudo_session::SANITIZED_PATH)));
        assert!(SUDO_ENV.contains(&("LC_ALL", "C")));
    }

    #[test]
    fn sudo_refresh_waits_for_the_interval_then_fires_once_per_interval() {
        let log = CallLog::default();
        let t0 = Instant::now();
        let mut session = SudoSession::new(sudo_fake(&log, &[]), REFRESH_INTERVAL);
        session.authorize(t0).unwrap();
        assert_eq!(session.tick(t0), None);
        assert_eq!(session.tick(t0 + Duration::from_secs(59)), None);
        assert_eq!(
            session.tick(t0 + Duration::from_secs(60)),
            Some(SudoEvent::Refreshed)
        );
        assert_eq!(session.tick(t0 + Duration::from_secs(61)), None);
        assert_eq!(session.tick(t0 + Duration::from_secs(119)), None);
        assert_eq!(
            session.tick(t0 + Duration::from_secs(120)),
            Some(SudoEvent::Refreshed)
        );
        let refreshes = argvs(&log)
            .into_iter()
            .filter(|argv| *argv == words(&["sudo", "-n", "true"]))
            .count();
        assert_eq!(refreshes, 2);
    }

    #[test]
    fn sudo_failed_refresh_is_reported_once_and_never_prompts() {
        let log = CallLog::default();
        let t0 = Instant::now();
        // Call 1 (authorize) succeeds, call 2 (refresh) fails, call 3 (revoke) succeeds.
        let mut session = SudoSession::new(sudo_fake(&log, &[true, false]), REFRESH_INTERVAL);
        session.authorize(t0).unwrap();
        assert_eq!(
            session.tick(t0 + REFRESH_INTERVAL),
            Some(SudoEvent::RefreshFailed)
        );
        assert!(!session.is_active());
        assert_eq!(session.tick(t0 + Duration::from_secs(300)), None);
        assert_eq!(session.tick(t0 + Duration::from_secs(600)), None);
        assert_eq!(session.end(), Some(SudoEvent::Revoked));
        assert_eq!(
            argvs(&log),
            vec![
                words(&["sudo", "true"]),
                words(&["sudo", "-n", "true"]),
                words(&["sudo", "-k"]),
            ]
        );
    }

    #[test]
    fn sudo_withhold_revokes_and_tick_then_does_nothing() {
        let log = CallLog::default();
        let t0 = Instant::now();
        let mut session = SudoSession::new(sudo_fake(&log, &[]), REFRESH_INTERVAL);
        session.authorize(t0).unwrap();
        assert_eq!(
            session.withhold(),
            vec![SudoEvent::Revoked, SudoEvent::Withheld]
        );
        assert_eq!(session.tick(t0 + Duration::from_secs(600)), None);
        assert_eq!(session.end(), None);
        assert_eq!(
            argvs(&log),
            vec![words(&["sudo", "true"]), words(&["sudo", "-k"])]
        );
    }

    #[test]
    fn sudo_withhold_cannot_be_authorized_again() {
        let log = CallLog::default();
        let t0 = Instant::now();
        let mut session = SudoSession::new(sudo_fake(&log, &[]), REFRESH_INTERVAL);
        session.authorize(t0).unwrap();
        session.withhold();
        assert_eq!(session.authorize(t0), Err(SudoError::NotUnauthorized));
        assert_eq!(argvs(&log).len(), 2);
    }

    #[test]
    fn sudo_end_twice_revokes_once() {
        let log = CallLog::default();
        let t0 = Instant::now();
        let mut session = SudoSession::new(sudo_fake(&log, &[]), REFRESH_INTERVAL);
        session.authorize(t0).unwrap();
        assert_eq!(session.end(), Some(SudoEvent::Revoked));
        assert_eq!(session.end(), None);
        assert_eq!(
            argvs(&log),
            vec![words(&["sudo", "true"]), words(&["sudo", "-k"])]
        );
    }

    #[test]
    fn sudo_drop_while_active_revokes() {
        let log = CallLog::default();
        let t0 = Instant::now();
        {
            let mut session = SudoSession::new(sudo_fake(&log, &[]), REFRESH_INTERVAL);
            session.authorize(t0).unwrap();
        }
        assert_eq!(
            argvs(&log),
            vec![words(&["sudo", "true"]), words(&["sudo", "-k"])]
        );
    }

    #[test]
    fn sudo_drop_after_end_does_not_revoke_again() {
        let log = CallLog::default();
        let t0 = Instant::now();
        {
            let mut session = SudoSession::new(sudo_fake(&log, &[]), REFRESH_INTERVAL);
            session.authorize(t0).unwrap();
            session.end();
        }
        assert_eq!(
            argvs(&log),
            vec![words(&["sudo", "true"]), words(&["sudo", "-k"])]
        );
    }

    #[test]
    fn sudo_revoke_failure_is_reported_and_the_drop_retries_it() {
        let log = CallLog::default();
        let t0 = Instant::now();
        {
            // Call 1 (authorize) succeeds, call 2 (end's revoke) fails, call 3 (drop) succeeds.
            let mut session = SudoSession::new(sudo_fake(&log, &[true, false]), REFRESH_INTERVAL);
            session.authorize(t0).unwrap();
            assert_eq!(session.end(), Some(SudoEvent::RevokeFailed));
        }
        assert_eq!(
            argvs(&log),
            vec![
                words(&["sudo", "true"]),
                words(&["sudo", "-k"]),
                words(&["sudo", "-k"]),
            ]
        );
    }

    #[test]
    fn sudo_withhold_reports_a_failed_revoke_and_end_retries_it() {
        let log = CallLog::default();
        let t0 = Instant::now();
        let mut session = SudoSession::new(sudo_fake(&log, &[true, false]), REFRESH_INTERVAL);
        session.authorize(t0).unwrap();
        assert_eq!(
            session.withhold(),
            vec![SudoEvent::RevokeFailed, SudoEvent::Withheld]
        );
        assert_eq!(session.tick(t0 + REFRESH_INTERVAL), None);
        assert_eq!(session.end(), Some(SudoEvent::Revoked));
        assert_eq!(session.end(), None);
        assert_eq!(argvs(&log).len(), 3);
    }

    #[test]
    fn sudo_failed_authorize_stays_unauthorized_and_leaves_nothing_to_revoke() {
        let log = CallLog::default();
        let t0 = Instant::now();
        {
            let mut session = SudoSession::new(sudo_fake(&log, &[false]), REFRESH_INTERVAL);
            assert_eq!(
                session.authorize(t0),
                Err(SudoError::AuthorizeFailed { code: Some(1) })
            );
            assert_eq!(session.tick(t0 + REFRESH_INTERVAL), None);
        }
        assert_eq!(argvs(&log), vec![words(&["sudo", "true"])]);
    }

    #[test]
    fn sudo_second_authorize_is_refused_without_running_sudo() {
        let log = CallLog::default();
        let t0 = Instant::now();
        let mut session = SudoSession::new(sudo_fake(&log, &[]), REFRESH_INTERVAL);
        session.authorize(t0).unwrap();
        assert_eq!(session.authorize(t0), Err(SudoError::NotUnauthorized));
        assert_eq!(argvs(&log), vec![words(&["sudo", "true"])]);
    }

    #[test]
    fn sudo_no_update_call_is_an_argument_vector_on_the_fixed_env() {
        let command = [OsString::from("makepkg"), OsString::from("--syncdeps")];
        let call = no_update_call(&command);
        assert_eq!(
            call.argv,
            vec![
                OsString::from("sudo"),
                OsString::from("-N"),
                OsString::from("makepkg"),
                OsString::from("--syncdeps"),
            ]
        );
        assert_eq!(call.env, SUDO_ENV);
    }
}
