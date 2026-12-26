//! Restart-required detection from kernel, binaries and marker files (#343).
//!
//! [`assess`] answers "does this machine need a reboot or a service restart after an
//! update?" from three sources, all read beneath a root directory (`/` in production, a
//! temporary tree in tests):
//!
//! 1. Marker files written by distro tooling: `var/run/reboot-required` and, when present,
//!    `var/run/reboot-required.pkgs` (Debian and Ubuntu, written by update-notifier-common).
//! 2. The kernel: `proc/sys/kernel/osrelease` (or an explicit override) compared with the
//!    module trees under `usr/lib/modules` and `lib/modules`, plus distro package databases:
//!    Arch Linux `var/lib/pacman/local/linux*/desc` (and optional `files`) and Debian/Ubuntu
//!    `var/lib/dpkg/status` `linux-image-*` entries.
//! 3. Processes that run a binary or library replaced on disk: `proc/<pid>/exe` and
//!    `proc/<pid>/maps` entries whose path ends in ` (deleted)`.
//! 4. Service restart flags: `flags/restart-<service>-required` under the named-state
//!    directory passed to [`assess_with_state`] or [`assess_with_options`]. Only the state
//!    directory is read for these; [`assess`] alone never reads service flags.
//! 5. Optional `needrestart -b` batch output parsed by [`parse_needrestart_batch`]. Supplied
//!    output never spawns a process; running `needrestart -b` happens only when explicitly
//!    enabled via [`AssessOptions::check_needrestart`] on the live root `/`.
//!
//! A missing file or directory is an absent reason, never an error.

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

const MARKER: &str = "var/run/reboot-required";
const MARKER_PKGS: &str = "var/run/reboot-required.pkgs";
const PACMAN_LOCAL: &str = "var/lib/pacman/local";
const DPKG_STATUS: &str = "var/lib/dpkg/status";
/// Bytes read from the `.pkgs` file at most.
const PKGS_MAX_BYTES: u64 = 64 * 1024;
/// Package names reported at most.
const PKGS_MAX_NAMES: usize = 256;
/// Bytes read from one pacman `desc` file at most.
const PACMAN_DESC_MAX_BYTES: u64 = 64 * 1024;
/// Bytes read from one pacman `files` file at most.
const PACMAN_FILES_MAX_BYTES: u64 = 256 * 1024;
/// `linux*` directories inspected under pacman's local database at most.
const PACMAN_LINUX_MAX_DIRS: usize = 128;
/// Bytes read from Debian's `var/lib/dpkg/status` file at most.
const DPKG_STATUS_MAX_BYTES: u64 = 16 * 1024 * 1024;
/// Kernel package reasons reported at most.
const KERNEL_PKGS_MAX: usize = 64;
/// Bytes parsed from `needrestart -b` batch output at most.
const NEEDRESTART_MAX_BYTES: usize = 256 * 1024;
/// Bytes read from one `/proc/<pid>/maps` file at most.
const MAPS_MAX_BYTES: u64 = 16 * 1024 * 1024;
/// Replaced paths reported per process at most.
const DELETED_PER_PROCESS: usize = 8;
/// Replaced-binary reasons reported in total at most.
const DELETED_TOTAL: usize = 256;
const DELETED_SUFFIX: &str = " (deleted)";
/// Named-state directory holding flags; mirrors `named_state`'s private `FLAG_DIR`.
const FLAG_DIR: &str = "flags";
const SERVICE_PREFIX: &str = "restart-";
const SERVICE_SUFFIX: &str = "-required";
/// Service restart reasons reported at most.
const SERVICE_MAX: usize = 256;

/// One reason that a restart or reboot may be needed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Reason {
    /// A distro marker file asks for a reboot.
    RebootFlag {
        path: String,
        packages: Vec<String>,
        packages_truncated: bool,
    },
    /// The running kernel release is compared with the installed module trees. Reboot is
    /// required only when the running release has no module tree any more; a different
    /// release that is merely also installed is informational.
    Kernel {
        running: String,
        installed: Vec<String>,
        reboot_required: bool,
    },
    /// An installed kernel package reported by the distro package database disagrees with
    /// the running kernel release.
    KernelPackage {
        manager: String,
        package: String,
        running: String,
        installed: String,
        reboot_required: bool,
    },
    /// A process runs a binary or library that was replaced on disk.
    ReplacedBinary {
        pid: u32,
        command: Option<String>,
        path: String,
    },
    /// A state flag `restart-<service>-required` asks for that service to be restarted.
    ServiceFlag { service: String, flag: String },
    /// Kernel status reported by `needrestart -b` (`NEEDRESTART-KSTA`).
    NeedrestartKernel {
        status: u32,
        current: Option<String>,
        expected: Option<String>,
        reboot_required: bool,
    },
    /// Service reported by `needrestart -b` (`NEEDRESTART-SVC`) as needing a restart.
    NeedrestartService { service: String },
}

impl Reason {
    /// True when this reason calls for a reboot.
    pub fn needs_reboot(&self) -> bool {
        match self {
            Reason::RebootFlag { .. } => true,
            Reason::Kernel {
                reboot_required, ..
            }
            | Reason::KernelPackage {
                reboot_required, ..
            }
            | Reason::NeedrestartKernel {
                reboot_required, ..
            } => *reboot_required,
            Reason::ReplacedBinary { .. }
            | Reason::ServiceFlag { .. }
            | Reason::NeedrestartService { .. } => false,
        }
    }

    /// True when this reason calls for restarting a process or service.
    pub fn needs_restart(&self) -> bool {
        matches!(
            self,
            Reason::ReplacedBinary { .. }
                | Reason::ServiceFlag { .. }
                | Reason::NeedrestartService { .. }
        )
    }
}

/// Parsed result of `needrestart -b` batch output.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct NeedrestartReport {
    /// Value of `NEEDRESTART-KSTA` when present (0 = unknown, 1 = current, 2 = ABI change, 3 = new version).
    pub kernel_status: Option<u32>,
    /// Value of `NEEDRESTART-KCUR` when present.
    pub current_kernel: Option<String>,
    /// Value of `NEEDRESTART-KEXP` when present.
    pub expected_kernel: Option<String>,
    /// Services listed by `NEEDRESTART-SVC` entries, sorted and deduplicated.
    pub services: Vec<String>,
    /// True when `services` was capped at `SERVICE_MAX`.
    pub services_truncated: bool,
}

impl NeedrestartReport {
    /// True when `NEEDRESTART-KSTA` indicates a kernel reboot is required (2 = ABI change, 3 = new version).
    pub fn kernel_reboot_required(&self) -> bool {
        matches!(self.kernel_status, Some(2 | 3))
    }

    /// True when no kernel status, kernel release, or service entry was parsed.
    pub fn is_empty(&self) -> bool {
        self.kernel_status.is_none()
            && self.current_kernel.is_none()
            && self.expected_kernel.is_none()
            && self.services.is_empty()
    }
}

/// Options controlling [`assess_with_options`].
#[derive(Debug, Clone, Default)]
pub struct AssessOptions<'a> {
    /// Named-state directory containing `flags/restart-<service>-required`.
    pub state_dir: Option<&'a Path>,
    /// Override for the running kernel release (defaults to `proc/sys/kernel/osrelease` under `root`).
    pub running_kernel: Option<&'a str>,
    /// Pre-captured `needrestart -b` output (fixture or caller-supplied). Never spawns a process.
    pub needrestart_output: Option<&'a str>,
    /// When `true` and `needrestart_output` is `None` and `root` is `/`, run `needrestart -b`.
    pub check_needrestart: bool,
}

/// The single value a program branches on: the strongest action any reason calls for.
/// `Reboot` outranks `Restart`, and `Restart` outranks `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    #[default]
    None,
    Restart,
    Reboot,
}

/// The typed answer of [`assess`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Assessment {
    pub reboot_required: bool,
    pub restart_required: bool,
    /// `reboot` when `reboot_required`, else `restart` when `restart_required`, else `none`.
    pub outcome: Outcome,
    pub reasons: Vec<Reason>,
    /// True when the process scan stopped at a bound, so more replaced binaries may exist.
    pub truncated: bool,
    /// Parsed `needrestart -b` report when `needrestart_output` was supplied or `check_needrestart` succeeded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needrestart: Option<NeedrestartReport>,
}

/// Reads the target of a `/proc` link. Production uses the filesystem; tests substitute a
/// table because Windows test runners cannot create Unix symlinks reliably.
trait LinkSource {
    fn read_link(&self, path: &Path) -> io::Result<PathBuf>;
}

struct FsLinks;

impl LinkSource for FsLinks {
    fn read_link(&self, path: &Path) -> io::Result<PathBuf> {
        fs::read_link(path)
    }
}

/// Assesses the restart and reboot state of the system rooted at `root`.
pub fn assess(root: &Path) -> Assessment {
    assess_with_state(root, None)
}

/// Assesses the system rooted at `root` and also the service restart flags in `state_dir`
/// (the named-state directory). `None` reads no service flags.
pub fn assess_with_state(root: &Path, state_dir: Option<&Path>) -> Assessment {
    let options = AssessOptions {
        state_dir,
        ..AssessOptions::default()
    };
    assess_with_options(root, &options)
}

/// Assesses the system rooted at `root` using explicit [`AssessOptions`].
pub fn assess_with_options(root: &Path, options: &AssessOptions<'_>) -> Assessment {
    assess_with_all(root, options, &FsLinks)
}

#[cfg(test)]
fn assess_with(root: &Path, state_dir: Option<&Path>, links: &dyn LinkSource) -> Assessment {
    let options = AssessOptions {
        state_dir,
        ..AssessOptions::default()
    };
    assess_with_all(root, &options, links)
}

fn assess_with_all(root: &Path, options: &AssessOptions<'_>, links: &dyn LinkSource) -> Assessment {
    let mut reasons = Vec::new();
    let mut truncated = false;
    reasons.extend(marker_reason(root));

    let running = running_kernel_release(root, options.running_kernel);
    if let Some(ref running) = running {
        reasons.extend(kernel_reason(root, running));
        let (pacman_reasons, pacman_truncated) = pacman_kernel_reasons(root, running);
        reasons.extend(pacman_reasons);
        truncated |= pacman_truncated;
        let (dpkg_reasons, dpkg_truncated) = dpkg_kernel_reasons(root, running);
        reasons.extend(dpkg_reasons);
        truncated |= dpkg_truncated;
    }

    let (services, services_truncated) = service_flags(options.state_dir);
    reasons.extend(services);
    truncated |= services_truncated;

    let needrestart = if let Some(output) = options.needrestart_output {
        Some(parse_needrestart_batch(output))
    } else if options.check_needrestart && root == Path::new("/") {
        run_needrestart().map(|output| parse_needrestart_batch(&output))
    } else {
        None
    };
    if let Some(ref report) = needrestart {
        if let Some(status) = report.kernel_status {
            if status != 1 {
                reasons.push(Reason::NeedrestartKernel {
                    status,
                    current: report.current_kernel.clone(),
                    expected: report.expected_kernel.clone(),
                    reboot_required: report.kernel_reboot_required(),
                });
            }
        }
        for service in &report.services {
            reasons.push(Reason::NeedrestartService {
                service: service.clone(),
            });
        }
        truncated |= report.services_truncated;
    }

    let (binaries, binaries_truncated) = replaced_binaries(root, links);
    truncated |= binaries_truncated;
    reasons.extend(binaries);

    let reboot_required = reasons.iter().any(Reason::needs_reboot);
    let restart_required = reasons.iter().any(Reason::needs_restart);
    let outcome = if reboot_required {
        Outcome::Reboot
    } else if restart_required {
        Outcome::Restart
    } else {
        Outcome::None
    };
    Assessment {
        reboot_required,
        restart_required,
        outcome,
        reasons,
        truncated,
        needrestart,
    }
}

/// Parses `needrestart -b` batch output without executing any command.
pub fn parse_needrestart_batch(output: &str) -> NeedrestartReport {
    let mut end = output.len().min(NEEDRESTART_MAX_BYTES);
    while end > 0 && !output.is_char_boundary(end) {
        end -= 1;
    }
    let slice = &output[..end];
    let mut report = NeedrestartReport::default();
    let mut services = BTreeSet::new();

    for raw_line in slice.lines() {
        let line = raw_line.trim_end_matches('\r').trim();
        if let Some(value) = line.strip_prefix("NEEDRESTART-KSTA:") {
            if let Ok(status) = value.trim().parse::<u32>() {
                report.kernel_status = Some(status);
            }
        } else if let Some(value) = line.strip_prefix("NEEDRESTART-KCUR:") {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                report.current_kernel = Some(trimmed.to_string());
            }
        } else if let Some(value) = line.strip_prefix("NEEDRESTART-KEXP:") {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                report.expected_kernel = Some(trimmed.to_string());
            }
        } else if let Some(value) = line.strip_prefix("NEEDRESTART-SVC:") {
            let trimmed = value.trim();
            if is_valid_unit_name(trimmed) {
                services.insert(trimmed.to_string());
            }
        }
    }

    if services.len() > SERVICE_MAX {
        report.services_truncated = true;
    }
    report.services = services.into_iter().take(SERVICE_MAX).collect();
    report
}

fn is_valid_unit_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'@' | b':'))
}

#[cfg(unix)]
fn run_needrestart() -> Option<String> {
    use std::process::{Command, Stdio};

    let mut child = Command::new("needrestart")
        .arg("-b")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let mut bytes = Vec::new();
    let read_ok = stdout
        .by_ref()
        .take(NEEDRESTART_MAX_BYTES as u64)
        .read_to_end(&mut bytes)
        .is_ok();
    drop(stdout);
    let status = child.wait().ok()?;
    if !read_ok || !status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(not(unix))]
fn run_needrestart() -> Option<String> {
    None
}

fn marker_reason(root: &Path) -> Option<Reason> {
    if !root.join(MARKER).is_file() {
        return None;
    }
    let (packages, packages_truncated) = read_package_names(&root.join(MARKER_PKGS));
    Some(Reason::RebootFlag {
        path: MARKER.to_string(),
        packages,
        packages_truncated,
    })
}

/// Reads one package name per line, skipping blank lines, within the byte and name bounds.
/// An unreadable file yields no names.
fn read_package_names(path: &Path) -> (Vec<String>, bool) {
    let mut bytes = Vec::new();
    let read = fs::File::open(path).and_then(|f| f.take(PKGS_MAX_BYTES).read_to_end(&mut bytes));
    if read.is_err() {
        return (Vec::new(), false);
    }
    let mut truncated = bytes.len() as u64 >= PKGS_MAX_BYTES;
    let mut names = Vec::new();
    for line in String::from_utf8_lossy(&bytes).lines() {
        let name = line.trim();
        if name.is_empty() {
            continue;
        }
        if names.len() == PKGS_MAX_NAMES {
            truncated = true;
            break;
        }
        names.push(name.to_string());
    }
    (names, truncated)
}

/// Resolves the running kernel release from an explicit override or `proc/sys/kernel/osrelease`.
fn running_kernel_release(root: &Path, override_release: Option<&str>) -> Option<String> {
    let raw = match override_release {
        Some(value) => value.to_string(),
        None => fs::read_to_string(root.join("proc/sys/kernel/osrelease")).ok()?,
    };
    let running = raw.trim().to_string();
    if running.is_empty()
        || running == "."
        || running == ".."
        || running.chars().any(|c| c == '/' || c == '\\')
    {
        return None;
    }
    Some(running)
}

/// Compares the running kernel release with the installed module trees.
fn kernel_reason(root: &Path, running: &str) -> Option<Reason> {
    let mut installed = BTreeSet::new();
    for tree in ["usr/lib/modules", "lib/modules"] {
        let Ok(entries) = fs::read_dir(root.join(tree)) else {
            continue;
        };
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                if entry.path().is_dir() {
                    installed.insert(name.to_string());
                }
            }
        }
    }
    if installed.is_empty() {
        return None;
    }
    let running_present = installed.contains(running);
    if running_present && installed.len() == 1 {
        return None;
    }
    Some(Reason::Kernel {
        running: running.to_string(),
        installed: installed.into_iter().collect(),
        reboot_required: !running_present,
    })
}

fn read_bounded_utf8(path: &Path, max_bytes: u64) -> Option<String> {
    let mut bytes = Vec::new();
    fs::File::open(path)
        .and_then(|f| f.take(max_bytes).read_to_end(&mut bytes))
        .ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Compares the running kernel release with installed Arch Linux kernel packages in
/// `var/lib/pacman/local/linux*/desc` (and sibling `files` when present).
fn pacman_kernel_reasons(root: &Path, running: &str) -> (Vec<Reason>, bool) {
    let Ok(entries) = fs::read_dir(root.join(PACMAN_LOCAL)) else {
        return (Vec::new(), false);
    };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let s = name.to_str()?;
            (s.starts_with("linux") && entry.path().is_dir()).then(|| entry.path())
        })
        .collect();
    dirs.sort();
    let truncated = dirs.len() > PACMAN_LINUX_MAX_DIRS;

    struct ArchKernel {
        package: String,
        version: String,
        module_releases: BTreeSet<String>,
    }

    let mut kernels = Vec::new();
    for dir in dirs.into_iter().take(PACMAN_LINUX_MAX_DIRS) {
        let Some(desc) = read_bounded_utf8(&dir.join("desc"), PACMAN_DESC_MAX_BYTES) else {
            continue;
        };
        let (Some(name), Some(version)) = parse_pacman_desc(&desc) else {
            continue;
        };
        if !is_arch_kernel_package(&name) {
            continue;
        }
        let module_releases = read_bounded_utf8(&dir.join("files"), PACMAN_FILES_MAX_BYTES)
            .map(|body| parse_pacman_module_releases(&body))
            .unwrap_or_default();
        kernels.push(ArchKernel {
            package: name,
            version,
            module_releases,
        });
    }

    if kernels.is_empty() {
        return (Vec::new(), truncated);
    }

    let any_matches = kernels.iter().any(|k| {
        if !k.module_releases.is_empty() {
            k.module_releases.contains(running)
        } else {
            arch_kernel_version_matches(&k.package, &k.version, running)
        }
    });
    if any_matches {
        return (Vec::new(), truncated);
    }

    kernels.sort_by(|a, b| a.package.cmp(&b.package).then(a.version.cmp(&b.version)));
    let reasons_truncated = truncated || kernels.len() > KERNEL_PKGS_MAX;
    let reasons = kernels
        .into_iter()
        .take(KERNEL_PKGS_MAX)
        .map(|k| {
            let installed = k
                .module_releases
                .iter()
                .next_back()
                .cloned()
                .unwrap_or(k.version);
            Reason::KernelPackage {
                manager: "pacman".to_string(),
                package: k.package,
                running: running.to_string(),
                installed,
                reboot_required: true,
            }
        })
        .collect();
    (reasons, reasons_truncated)
}

fn parse_pacman_desc(desc: &str) -> (Option<String>, Option<String>) {
    let mut name = None;
    let mut version = None;
    let mut section: Option<&str> = None;
    for raw_line in desc.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            section = None;
            continue;
        }
        if line.starts_with('%') && line.ends_with('%') {
            section = Some(line);
            continue;
        }
        match section {
            Some("%NAME%") if name.is_none() => name = Some(line.to_string()),
            Some("%VERSION%") if version.is_none() => version = Some(line.to_string()),
            _ => {}
        }
    }
    (name, version)
}

fn is_arch_kernel_package(name: &str) -> bool {
    if name == "linux" {
        return true;
    }
    let Some(rest) = name.strip_prefix("linux-") else {
        return false;
    };
    if rest.is_empty() {
        return false;
    }
    const EXCLUDED_SUFFIXES: &[&str] = &[
        "headers",
        "docs",
        "api-headers",
        "firmware",
        "pam",
        "atm",
        "man-pages",
        "tools",
        "utils",
        "meta",
        "common",
        "source",
        "devel",
    ];
    if EXCLUDED_SUFFIXES
        .iter()
        .any(|suffix| rest == *suffix || rest.ends_with(&format!("-{suffix}")))
    {
        return false;
    }
    if name.contains("-firmware-") {
        return false;
    }
    true
}

fn parse_pacman_module_releases(files: &str) -> BTreeSet<String> {
    let mut releases = BTreeSet::new();
    let mut in_files = false;
    for raw_line in files.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line == "%FILES%" {
            in_files = true;
            continue;
        }
        if line.starts_with('%') && line.ends_with('%') {
            in_files = false;
            continue;
        }
        if !in_files {
            continue;
        }
        let tail = line
            .strip_prefix("usr/lib/modules/")
            .or_else(|| line.strip_prefix("lib/modules/"));
        if let Some(tail) = tail {
            let release = tail.split('/').next().unwrap_or("");
            if !release.is_empty() && release != "." && release != ".." {
                releases.insert(release.to_string());
            }
        }
    }
    releases
}

fn arch_kernel_version_matches(package: &str, version: &str, running: &str) -> bool {
    let version = version.split_once(':').map_or(version, |(_, v)| v);
    let norm_ver = version.replace('.', "-").to_ascii_lowercase();
    let norm_run = running.replace('.', "-").to_ascii_lowercase();
    if norm_ver == norm_run {
        return true;
    }
    if package == "linux-aarch64" && norm_run == format!("{norm_ver}-arch") {
        return true;
    }
    if let Some(flavor) = package.strip_prefix("linux-") {
        let flavor_norm = flavor.replace('.', "-").to_ascii_lowercase();
        if norm_run == format!("{norm_ver}-{flavor_norm}") {
            return true;
        }
    }
    false
}

/// Compares the running kernel release with installed Debian/Ubuntu `linux-image-*`
/// packages in `var/lib/dpkg/status`.
fn dpkg_kernel_reasons(root: &Path, running: &str) -> (Vec<Reason>, bool) {
    let Some(status) = read_bounded_utf8(&root.join(DPKG_STATUS), DPKG_STATUS_MAX_BYTES) else {
        return (Vec::new(), false);
    };
    let mut installed: Vec<(String, String)> = Vec::new();
    let mut cur_package: Option<String> = None;
    let mut cur_status: Option<String> = None;

    let flush =
        |pkg: &mut Option<String>, st: &mut Option<String>, out: &mut Vec<(String, String)>| {
            if let (Some(package), Some(status)) = (pkg.take(), st.take()) {
                if status == "install ok installed" {
                    if let Some(release) = dpkg_kernel_release_of(&package).map(str::to_owned) {
                        out.push((package, release));
                    }
                }
            } else {
                *pkg = None;
                *st = None;
            }
        };

    for raw_line in status.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() {
            flush(&mut cur_package, &mut cur_status, &mut installed);
            continue;
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            continue;
        }
        if let Some(value) = line.strip_prefix("Package:") {
            cur_package = Some(value.trim().to_string());
        } else if let Some(value) = line.strip_prefix("Status:") {
            cur_status = Some(value.trim().to_string());
        }
    }
    flush(&mut cur_package, &mut cur_status, &mut installed);

    if installed.is_empty() {
        return (Vec::new(), false);
    }

    installed.sort();
    installed.dedup();
    let (run_nums, run_flavor) = split_kernel_version(running);
    let running_installed = installed.iter().any(|(_, rel)| rel == running);

    if running_installed {
        // Only flag a reboot when a strictly newer installed image of the same flavor exists.
        let newer = installed
            .iter()
            .filter(|(_, rel)| {
                let (nums, flavor) = split_kernel_version(rel);
                flavor == run_flavor && nums > run_nums
            })
            .max_by(|(pkg_a, rel_a), (pkg_b, rel_b)| {
                let (nums_a, _) = split_kernel_version(rel_a);
                let (nums_b, _) = split_kernel_version(rel_b);
                nums_a.cmp(&nums_b).then(pkg_a.cmp(pkg_b))
            });
        return match newer {
            Some((package, rel)) => (
                vec![Reason::KernelPackage {
                    manager: "dpkg".to_string(),
                    package: package.clone(),
                    running: running.to_string(),
                    installed: rel.clone(),
                    reboot_required: true,
                }],
                false,
            ),
            None => (Vec::new(), false),
        };
    }

    // Running kernel is not among installed linux-image-* packages; prefer newest of same flavor.
    let same_flavor_best = installed
        .iter()
        .filter(|(_, rel)| split_kernel_version(rel).1 == run_flavor)
        .max_by(|(pkg_a, rel_a), (pkg_b, rel_b)| {
            split_kernel_version(rel_a)
                .0
                .cmp(&split_kernel_version(rel_b).0)
                .then(pkg_a.cmp(pkg_b))
        });
    let best = same_flavor_best.or_else(|| {
        installed.iter().max_by(|(pkg_a, rel_a), (pkg_b, rel_b)| {
            split_kernel_version(rel_a)
                .0
                .cmp(&split_kernel_version(rel_b).0)
                .then(pkg_a.cmp(pkg_b))
        })
    });
    match best {
        Some((package, rel)) => (
            vec![Reason::KernelPackage {
                manager: "dpkg".to_string(),
                package: package.clone(),
                running: running.to_string(),
                installed: rel.clone(),
                reboot_required: true,
            }],
            false,
        ),
        None => (Vec::new(), false),
    }
}

fn dpkg_kernel_release_of(package: &str) -> Option<&str> {
    let release = package.strip_prefix("linux-image-")?;
    if !release.as_bytes().first().is_some_and(u8::is_ascii_digit) {
        return None;
    }
    if release.ends_with("-dbg") || release.ends_with("-dbgsym") {
        return None;
    }
    Some(release)
}

/// Splits a kernel release like `6.8.0-45-generic` into `([6, 8, 0, 45], "generic")`.
fn split_kernel_version(release: &str) -> (Vec<u64>, &str) {
    let mut nums = Vec::new();
    let mut rest = release;
    let mut flavor_start = release.len();
    let mut offset = 0;

    while !rest.is_empty() {
        let digits_len = rest.bytes().take_while(u8::is_ascii_digit).count();
        if digits_len == 0 {
            flavor_start = offset;
            break;
        }
        if let Ok(value) = rest[..digits_len].parse::<u64>() {
            nums.push(value);
        }
        offset += digits_len;
        rest = &rest[digits_len..];
        if let Some(after) = rest.strip_prefix('.').or_else(|| rest.strip_prefix('-')) {
            offset += 1;
            rest = after;
            if !rest.as_bytes().first().is_some_and(u8::is_ascii_digit) {
                flavor_start = offset;
                break;
            }
        } else {
            flavor_start = offset;
            break;
        }
    }

    (nums, &release[flavor_start..])
}

/// One `ServiceFlag` per `flags/restart-<service>-required` regular file under `state_dir`,
/// in name order and bounded by `SERVICE_MAX`. A missing directory yields none.
fn service_flags(state_dir: Option<&Path>) -> (Vec<Reason>, bool) {
    let Some(state_dir) = state_dir else {
        return (Vec::new(), false);
    };
    let Ok(entries) = fs::read_dir(state_dir.join(FLAG_DIR)) else {
        return (Vec::new(), false);
    };
    let mut services = BTreeSet::new();
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(service) = file_name.to_str().and_then(service_of) else {
            continue;
        };
        if entry.path().is_file() {
            services.insert(service.to_string());
        }
    }
    let truncated = services.len() > SERVICE_MAX;
    let reasons = services
        .into_iter()
        .take(SERVICE_MAX)
        .map(|service| Reason::ServiceFlag {
            flag: format!("{SERVICE_PREFIX}{service}{SERVICE_SUFFIX}"),
            service,
        })
        .collect();
    (reasons, truncated)
}

/// The service named by a flag file name, or `None` when the name is not one. Only ASCII
/// letters, digits, `-`, `_` and `.` are accepted, so the name is safe to show and to pass on.
fn service_of(flag: &str) -> Option<&str> {
    let service = flag
        .strip_prefix(SERVICE_PREFIX)?
        .strip_suffix(SERVICE_SUFFIX)?;
    let valid = !service.is_empty()
        && service
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    valid.then_some(service)
}

/// Scans every numeric `proc/<pid>` for replaced executables and libraries. Entries that
/// cannot be read are skipped silently.
fn replaced_binaries(root: &Path, links: &dyn LinkSource) -> (Vec<Reason>, bool) {
    let mut pids: Vec<u32> = match fs::read_dir(root.join("proc")) {
        Ok(entries) => entries
            .flatten()
            .filter_map(|e| e.file_name().to_str().and_then(pid_of))
            .collect(),
        Err(_) => return (Vec::new(), false),
    };
    pids.sort_unstable();

    let mut reasons = Vec::new();
    let mut truncated = false;
    'processes: for pid in pids {
        let dir = root.join("proc").join(pid.to_string());
        let mut paths = BTreeSet::new();
        if let Ok(target) = links.read_link(&dir.join("exe")) {
            if let Some(path) = deleted_path(&target.to_string_lossy()) {
                paths.insert(path.to_string());
            }
        }
        if let Ok(maps) = read_maps(&dir.join("maps")) {
            for line in maps.lines() {
                if let Some(path) = maps_pathname(line).and_then(deleted_path) {
                    paths.insert(path.to_string());
                }
            }
        }
        if paths.is_empty() {
            continue;
        }
        let command = fs::read_to_string(dir.join("comm"))
            .ok()
            .map(|c| c.trim_end().to_string());
        for (count, path) in paths.into_iter().enumerate() {
            if count == DELETED_PER_PROCESS {
                truncated = true;
                break;
            }
            if reasons.len() == DELETED_TOTAL {
                truncated = true;
                break 'processes;
            }
            reasons.push(Reason::ReplacedBinary {
                pid,
                command: command.clone(),
                path,
            });
        }
    }
    (reasons, truncated)
}

fn pid_of(name: &str) -> Option<u32> {
    if !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit()) {
        name.parse().ok()
    } else {
        None
    }
}

fn read_maps(path: &Path) -> io::Result<String> {
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(MAPS_MAX_BYTES)
        .read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// The pathname column of a `/proc/<pid>/maps` line. Per proc(5) the first five fields are
/// address, permissions, offset, device and inode; the remainder of the line is the
/// pathname, which may contain spaces.
fn maps_pathname(line: &str) -> Option<&str> {
    let mut rest = line.trim_start();
    for _ in 0..5 {
        let end = rest.find(char::is_whitespace)?;
        rest = rest[end..].trim_start();
    }
    let path = rest.trim_end();
    (!path.is_empty()).then_some(path)
}

/// The replaced path named by a link target or maps pathname, or `None` when the entry is
/// not one. proc(5) describes the kernel appending " (deleted)" to the name of an unlinked
/// file. The exclusion of anonymous memory is this module's rule, not a kernel rule: memfd
/// regions appear as "/memfd:<name>", SysV shared memory as "/SYSV<key>" and POSIX shared
/// memory under "/dev/shm/". None of these is a file a package update replaces.
fn deleted_path(entry: &str) -> Option<&str> {
    let path = entry.strip_suffix(DELETED_SUFFIX)?;
    let anonymous =
        path.starts_with("/memfd:") || path.starts_with("/SYSV") || path.starts_with("/dev/shm/");
    (path.starts_with('/') && !anonymous).then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// A link table: paths missing from it fail to read, as an unreadable process would.
    struct Table(HashMap<PathBuf, PathBuf>);

    impl LinkSource for Table {
        fn read_link(&self, path: &Path) -> io::Result<PathBuf> {
            self.0
                .get(path)
                .cloned()
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
        }
    }

    fn write(root: &Path, rel: &str, body: &str) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    /// Adds a process directory with comm, optional maps and an optional exe link target.
    fn process(
        root: &Path,
        links: &mut HashMap<PathBuf, PathBuf>,
        pid: u32,
        comm: &str,
        exe: Option<&str>,
        maps: Option<&str>,
    ) {
        let dir = root.join("proc").join(pid.to_string());
        write(root, &format!("proc/{pid}/comm"), comm);
        if let Some(maps) = maps {
            write(root, &format!("proc/{pid}/maps"), maps);
        }
        if let Some(exe) = exe {
            links.insert(dir.join("exe"), PathBuf::from(exe));
        }
    }

    fn kernel(root: &Path, running: &str, trees: &[&str]) {
        write(root, "proc/sys/kernel/osrelease", &format!("{running}\n"));
        for tree in trees {
            fs::create_dir_all(root.join("usr/lib/modules").join(tree)).unwrap();
        }
    }

    fn run(root: &Path, links: &HashMap<PathBuf, PathBuf>) -> Assessment {
        assess_with(root, None, &Table(links.clone()))
    }

    #[test]
    fn clean_root_has_no_reasons() {
        let dir = tempfile::tempdir().unwrap();
        let a = assess(dir.path());
        assert_eq!(a, Assessment::default());
    }

    #[test]
    fn missing_root_is_absent_not_error() {
        let dir = tempfile::tempdir().unwrap();
        let a = assess(&dir.path().join("does-not-exist"));
        assert_eq!(a, Assessment::default());
    }

    #[test]
    fn marker_alone_with_packages() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), MARKER, "");
        write(
            dir.path(),
            MARKER_PKGS,
            "linux-image-6.8.0-40-generic\n\n  linux-base  \n",
        );
        let a = run(dir.path(), &HashMap::new());
        assert!(a.reboot_required);
        assert!(!a.restart_required);
        assert_eq!(
            a.reasons,
            vec![Reason::RebootFlag {
                path: MARKER.to_string(),
                packages: vec![
                    "linux-image-6.8.0-40-generic".to_string(),
                    "linux-base".to_string()
                ],
                packages_truncated: false,
            }]
        );
    }

    #[test]
    fn marker_without_packages_file() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), MARKER, "");
        let a = run(dir.path(), &HashMap::new());
        assert!(a.reboot_required);
        assert_eq!(
            a.reasons,
            vec![Reason::RebootFlag {
                path: MARKER.to_string(),
                packages: vec![],
                packages_truncated: false,
            }]
        );
    }

    #[test]
    fn marker_packages_are_bounded() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), MARKER, "");
        let body: String = (0..PKGS_MAX_NAMES + 50)
            .map(|i| format!("pkg{i}\n"))
            .collect();
        write(dir.path(), MARKER_PKGS, &body);
        let a = run(dir.path(), &HashMap::new());
        match a.reasons.as_slice() {
            [Reason::RebootFlag {
                packages,
                packages_truncated,
                ..
            }] => {
                assert_eq!(packages.len(), PKGS_MAX_NAMES);
                assert!(*packages_truncated);
            }
            other => panic!("unexpected reasons: {other:?}"),
        }
    }

    #[test]
    fn kernel_running_tree_removed_requires_reboot() {
        let dir = tempfile::tempdir().unwrap();
        kernel(dir.path(), "6.8.0-1-arch1", &["6.9.2-arch1"]);
        let a = run(dir.path(), &HashMap::new());
        assert!(a.reboot_required);
        assert!(!a.restart_required);
        assert_eq!(
            a.reasons,
            vec![Reason::Kernel {
                running: "6.8.0-1-arch1".to_string(),
                installed: vec!["6.9.2-arch1".to_string()],
                reboot_required: true,
            }]
        );
    }

    #[test]
    fn kernel_other_release_also_installed_is_informational() {
        let dir = tempfile::tempdir().unwrap();
        kernel(dir.path(), "6.8.0", &["6.8.0", "6.9.0"]);
        let a = run(dir.path(), &HashMap::new());
        assert!(!a.reboot_required);
        assert_eq!(
            a.reasons,
            vec![Reason::Kernel {
                running: "6.8.0".to_string(),
                installed: vec!["6.8.0".to_string(), "6.9.0".to_string()],
                reboot_required: false,
            }]
        );
    }

    #[test]
    fn kernel_only_running_tree_is_absent() {
        let dir = tempfile::tempdir().unwrap();
        kernel(dir.path(), "6.8.0", &["6.8.0"]);
        assert_eq!(run(dir.path(), &HashMap::new()), Assessment::default());
    }

    #[test]
    fn kernel_without_module_trees_is_absent() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "proc/sys/kernel/osrelease", "6.8.0\n");
        assert_eq!(run(dir.path(), &HashMap::new()), Assessment::default());
    }

    #[test]
    fn kernel_release_with_separator_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        kernel(dir.path(), "6.8.0", &["6.9.0"]);
        // The running value is overwritten by the bad one, so the kernel check is skipped.
        write(dir.path(), "proc/sys/kernel/osrelease", "../..\n");
        assert_eq!(run(dir.path(), &HashMap::new()), Assessment::default());
    }

    #[test]
    fn replaced_executable_alone() {
        let dir = tempfile::tempdir().unwrap();
        let mut links = HashMap::new();
        process(
            dir.path(),
            &mut links,
            101,
            "Hyprland\n",
            Some("/usr/bin/Hyprland (deleted)"),
            None,
        );
        let a = run(dir.path(), &links);
        assert!(!a.reboot_required);
        assert!(a.restart_required);
        assert_eq!(
            a.reasons,
            vec![Reason::ReplacedBinary {
                pid: 101,
                command: Some("Hyprland".to_string()),
                path: "/usr/bin/Hyprland".to_string(),
            }]
        );
    }

    #[test]
    fn replaced_libraries_from_maps_are_deduplicated_and_filtered() {
        let dir = tempfile::tempdir().unwrap();
        let maps = "\
7f00-7f10 r-xp 00000000 08:01 1234 /usr/lib/libfoo.so.1 (deleted)
7f20-7f30 rw-s 00000000 00:01 99 /memfd:doubled (deleted)
7f40-7f50 rw-s 00000000 00:05 77 /dev/shm/pulse-shm-1 (deleted)
7f60-7f70 rw-s 00000000 00:04 55 /SYSV00000000 (deleted)
7f80-7f90 r--p 00000000 08:01 13 /usr/lib/libbar with space.so (deleted)
7fa0-7fb0 r--p 00000000 08:01 14 /usr/lib/libok.so
7fc0-7fd0 r-xp 00000000 08:01 15 /usr/bin/app (deleted)
";
        let mut links = HashMap::new();
        process(
            dir.path(),
            &mut links,
            7,
            "app\n",
            Some("/usr/bin/app (deleted)"),
            Some(maps),
        );
        let a = run(dir.path(), &links);
        let paths: Vec<&str> = a
            .reasons
            .iter()
            .filter_map(|r| match r {
                Reason::ReplacedBinary { path, .. } => Some(path.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            paths,
            vec![
                "/usr/bin/app",
                "/usr/lib/libbar with space.so",
                "/usr/lib/libfoo.so.1",
            ]
        );
    }

    #[test]
    fn maps_pathname_parses_fields() {
        assert_eq!(
            maps_pathname("7f00-7f10 r-xp 00000000 08:01 1234    /usr/lib/a b.so (deleted)"),
            Some("/usr/lib/a b.so (deleted)")
        );
        assert_eq!(maps_pathname("7f00-7f10 rw-p 00000000 00:00 0 "), None);
        assert_eq!(maps_pathname("garbage"), None);
    }

    #[test]
    fn per_process_and_total_bounds_are_enforced() {
        let dir = tempfile::tempdir().unwrap();
        let mut links = HashMap::new();
        let many: String = (0..DELETED_PER_PROCESS + 3)
            .map(|i| format!("7f00-7f01 r--p 0 08:01 {i} /usr/lib/lib{i}.so (deleted)\n"))
            .collect();
        process(
            dir.path(),
            &mut links,
            1,
            "many\n",
            None,
            Some(many.as_str()),
        );
        let a = run(dir.path(), &links);
        assert_eq!(a.reasons.len(), DELETED_PER_PROCESS);
        assert!(a.truncated);

        let dir = tempfile::tempdir().unwrap();
        let mut links = HashMap::new();
        for pid in 1..=(DELETED_TOTAL as u32 + 20) {
            process(
                dir.path(),
                &mut links,
                pid,
                "x\n",
                Some(format!("/usr/bin/x{pid} (deleted)").as_str()),
                None,
            );
        }
        let a = run(dir.path(), &links);
        assert_eq!(a.reasons.len(), DELETED_TOTAL);
        assert!(a.truncated);
    }

    #[test]
    fn unreadable_process_entries_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let mut links = HashMap::new();
        // pid 201: no exe link readable and no maps file: nothing to report.
        process(dir.path(), &mut links, 201, "quiet\n", None, None);
        // pid 202: exe unreadable, maps readable: the maps entry is still reported.
        process(
            dir.path(),
            &mut links,
            202,
            "partial\n",
            None,
            Some("7f00-7f01 r--p 0 08:01 5 /usr/lib/libz.so (deleted)\n"),
        );
        // pid 203: an unreadable maps file (a directory where the file should be).
        write(dir.path(), "proc/203/comm", "broken\n");
        fs::create_dir_all(dir.path().join("proc/203/maps")).unwrap();
        // Non-numeric entries under proc are not processes, even with a replaced exe.
        write(dir.path(), "proc/self/comm", "self\n");
        links.insert(
            dir.path().join("proc/self/exe"),
            PathBuf::from("/usr/bin/self (deleted)"),
        );

        let a = run(dir.path(), &links);
        assert_eq!(
            a.reasons,
            vec![Reason::ReplacedBinary {
                pid: 202,
                command: Some("partial".to_string()),
                path: "/usr/lib/libz.so".to_string(),
            }]
        );
        assert!(a.restart_required);
        assert!(!a.reboot_required);
    }

    #[test]
    fn all_reasons_together() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), MARKER, "");
        write(dir.path(), MARKER_PKGS, "linux-image-generic\n");
        kernel(dir.path(), "6.8.0-1-arch1", &["6.9.2-arch1"]);
        let mut links = HashMap::new();
        process(
            dir.path(),
            &mut links,
            101,
            "Hyprland\n",
            Some("/usr/bin/Hyprland (deleted)"),
            None,
        );
        let a = run(dir.path(), &links);
        assert!(a.reboot_required);
        assert!(a.restart_required);
        assert!(!a.truncated);
        let kinds: Vec<bool> = a.reasons.iter().map(Reason::needs_reboot).collect();
        assert_eq!(kinds, vec![true, true, false]);
        assert!(matches!(a.reasons[0], Reason::RebootFlag { .. }));
        assert!(matches!(a.reasons[1], Reason::Kernel { .. }));
        assert!(matches!(a.reasons[2], Reason::ReplacedBinary { .. }));
    }

    #[test]
    fn outcome_is_reboot_restart_or_none() {
        // Clean root: no reasons, so the outcome is none.
        let dir = tempfile::tempdir().unwrap();
        let a = run(dir.path(), &HashMap::new());
        assert_eq!(a.outcome, Outcome::None);

        // A replaced binary alone calls for a restart.
        let dir = tempfile::tempdir().unwrap();
        let mut links = HashMap::new();
        process(
            dir.path(),
            &mut links,
            101,
            "Hyprland\n",
            Some("/usr/bin/Hyprland (deleted)"),
            None,
        );
        assert_eq!(run(dir.path(), &links).outcome, Outcome::Restart);

        // A reboot flag outranks the replaced binary in the same tree.
        write(dir.path(), MARKER, "");
        assert_eq!(run(dir.path(), &links).outcome, Outcome::Reboot);

        // The running kernel tree removed calls for a reboot on its own.
        let dir = tempfile::tempdir().unwrap();
        kernel(dir.path(), "6.8.0-1-arch1", &["6.9.2-arch1"]);
        assert_eq!(run(dir.path(), &HashMap::new()).outcome, Outcome::Reboot);

        let value = serde_json::to_value(Outcome::Reboot).unwrap();
        assert_eq!(value, serde_json::json!("reboot"));
    }

    #[test]
    fn service_flag_alone_calls_for_restart() {
        let root = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        write(state.path(), "flags/restart-pipewire-required", "");
        write(state.path(), "flags/restart-hyprland-required", "");
        // Names that are not service flags, and a value rather than a flag, are ignored.
        write(state.path(), "flags/restart--required", "");
        write(state.path(), "flags/restart-required", "");
        write(state.path(), "flags/restart-a b-required", "");
        write(state.path(), "flags/other-flag", "");
        write(state.path(), "values/restart-cups-required", "");
        let a = assess_with(root.path(), Some(state.path()), &Table(HashMap::new()));
        assert_eq!(
            a.reasons,
            vec![
                Reason::ServiceFlag {
                    service: "hyprland".to_string(),
                    flag: "restart-hyprland-required".to_string(),
                },
                Reason::ServiceFlag {
                    service: "pipewire".to_string(),
                    flag: "restart-pipewire-required".to_string(),
                },
            ]
        );
        assert!(a.restart_required);
        assert!(!a.reboot_required);
        assert_eq!(a.outcome, Outcome::Restart);
        assert!(!a.truncated);
        let value = serde_json::to_value(&a).unwrap();
        assert_eq!(
            value["reasons"][0]["kind"],
            serde_json::json!("service_flag")
        );
    }

    #[test]
    fn service_flags_need_a_state_directory_and_yield_to_reboot() {
        let root = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        write(state.path(), "flags/restart-hyprland-required", "");
        // Without a state directory no service flag is read, so the system is clean.
        assert_eq!(assess_with_state(root.path(), None), Assessment::default());
        // A reboot flag outranks a service restart flag, and both are reported.
        write(root.path(), MARKER, "");
        let a = assess_with_state(root.path(), Some(state.path()));
        assert_eq!(a.outcome, Outcome::Reboot);
        assert_eq!(a.reasons.len(), 2);
        assert!(matches!(a.reasons[0], Reason::RebootFlag { .. }));
        assert!(matches!(a.reasons[1], Reason::ServiceFlag { .. }));
    }

    #[test]
    fn assessment_serialises_with_kind_tags() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), MARKER, "");
        let value = serde_json::to_value(assess(dir.path())).unwrap();
        assert_eq!(value["reboot_required"], serde_json::json!(true));
        assert_eq!(
            value["reasons"][0]["kind"],
            serde_json::json!("reboot_flag")
        );
    }
}
