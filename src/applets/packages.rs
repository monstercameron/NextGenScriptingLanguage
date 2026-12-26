//! Arch package applets (#328): `pkg.ensure`, `pkg.list`, `pkg.owner`, `pkg.info`,
//! `pkg.upgrade_plan`, `pkg.set_load`, and `pkg.sync_set`.
//!
//! All seven applets operate in-process without executing privileged commands. They read
//! pacman's local database under an explicit `root` fixture tree, parse supplied `pacman` /
//! `checkupdates` stdout, load `.packages` set files, poll `db.lck` with cooperative
//! cancellation, and emit exact `pacman` argument vectors for review or host execution.

use super::{
    checkpoint_work, failed, invalid, io_error, open_regular_input, optional_bool, optional_string,
    optional_u64, AppletError, ExecutionContext,
};
use crate::packages::arch::{
    self, InstalledPackage, ListFilter, ListScope, LockWaitError, LockWaitOutcome, Ownership,
    PackageInfo, PackageSpec, RemoveMode,
};
use crate::packages::{parse_package_set, set_delta, PackagesError};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Maximum wait accepted for `lock_timeout_ms` (900 seconds, matching `omarchy-migrate`).
const MAX_LOCK_TIMEOUT_MS: u64 = 900_000;
const LOCK_POLL_INTERVAL: Duration = Duration::from_millis(25);
/// Maximum size of a `.packages` set file read from disk.
const MAX_PACKAGE_SET_BYTES: usize = 1024 * 1024;

fn packages_error(operation: &str, error: PackagesError) -> AppletError {
    match error {
        PackagesError::DbIo { .. } => failed("io_error", format!("{operation}: {error}")),
        _ => invalid(format!("{operation}: {error}")),
    }
}

fn optional_present_string<'a>(
    args: &'a Map<String, Value>,
    key: &str,
) -> Result<Option<&'a str>, AppletError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.as_str())),
        Some(_) => Err(invalid(format!("args.{key} must be a string"))),
    }
}

fn optional_absolute_path<'a>(
    args: &'a Map<String, Value>,
    key: &str,
) -> Result<Option<&'a Path>, AppletError> {
    match optional_present_string(args, key)? {
        None => Ok(None),
        Some(value) if value.contains('\0') => {
            Err(invalid(format!("args.{key} cannot contain a NUL byte")))
        }
        Some(value) if Path::new(value).is_absolute() => Ok(Some(Path::new(value))),
        Some(_) => Err(invalid(format!("args.{key} must be an absolute path"))),
    }
}

fn optional_string_list<'a>(
    args: &'a Map<String, Value>,
    key: &str,
    context: &ExecutionContext<'_>,
) -> Result<Option<Vec<&'a str>>, AppletError> {
    let Some(value) = args.get(key) else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let Some(items) = value.as_array() else {
        return Err(invalid(format!("args.{key} must be a list of strings")));
    };
    let mut out = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        checkpoint_work(context, index)?;
        let Some(text) = item.as_str() else {
            return Err(invalid(format!("args.{key}[{index}] must be a string")));
        };
        out.push(text);
    }
    Ok(Some(out))
}

fn parse_specs(
    operation: &str,
    values: &[&str],
    context: &ExecutionContext<'_>,
) -> Result<Vec<PackageSpec>, AppletError> {
    let mut specs = Vec::with_capacity(values.len());
    for (index, raw) in values.iter().enumerate() {
        checkpoint_work(context, index)?;
        specs.push(PackageSpec::parse(raw).map_err(|error| packages_error(operation, error))?);
    }
    Ok(specs)
}

fn parse_remove_mode(args: &Map<String, Value>) -> Result<RemoveMode, AppletError> {
    let mode = optional_string(args, "remove_mode", "plain")?;
    RemoveMode::parse(mode).ok_or_else(|| {
        invalid(
            "args.remove_mode must be \"plain\", \"cascade\", \"cascade_no_save\", or \"nodeps\"",
        )
    })
}

fn check_lock_if_requested(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<(Option<String>, u64, bool), AppletError> {
    let lock_path = optional_absolute_path(args, "lock_path")?;
    let timeout_ms = optional_u64(args, "lock_timeout_ms", 0)?;
    if timeout_ms > MAX_LOCK_TIMEOUT_MS {
        return Err(invalid(format!(
            "args.lock_timeout_ms must be at most {MAX_LOCK_TIMEOUT_MS}"
        )));
    }
    let Some(lock_path) = lock_path else {
        return Ok((None, 0, false));
    };
    match arch::wait_for_db_lock(lock_path, timeout_ms, LOCK_POLL_INTERVAL, || {
        context.checkpoint()
    }) {
        Ok(LockWaitOutcome::Acquired { path, waited_ms }) => Ok((Some(path), waited_ms, false)),
        Ok(LockWaitOutcome::LockTimeout { path, waited_ms }) => Ok((Some(path), waited_ms, true)),
        Err(LockWaitError::Checkpoint(error)) => Err(error),
        Err(LockWaitError::Io(error)) => Err(io_error(
            error,
            format!("checking lock {}", lock_path.display()),
        )),
    }
}

fn read_installed_names(
    operation: &str,
    args: &Map<String, Value>,
    explicit_only: bool,
    context: &ExecutionContext<'_>,
) -> Result<Vec<String>, AppletError> {
    let installed = optional_string_list(args, "installed", context)?;
    let root = optional_absolute_path(args, "root")?;
    if installed.is_some() && root.is_some() {
        return Err(invalid(
            "args.installed and args.root are mutually exclusive",
        ));
    }
    if explicit_only && root.is_none() {
        return Err(invalid("args.explicit_only requires args.root"));
    }
    if let Some(root) = root {
        let entries =
            arch::read_local_db_entries(root).map_err(|error| packages_error(operation, error))?;
        let filter = if explicit_only {
            ListFilter::Explicit
        } else {
            ListFilter::All
        };
        Ok(arch::list_from_entries(&entries, filter)
            .into_iter()
            .map(|pkg| pkg.name)
            .collect())
    } else if let Some(names) = installed {
        let specs = parse_specs(operation, &names, context)?;
        Ok(specs
            .into_iter()
            .map(|spec| spec.name().to_string())
            .collect())
    } else {
        Ok(Vec::new())
    }
}

fn read_package_set_file(
    path_arg: &str,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<(PathBuf, String), AppletError> {
    if path_arg.is_empty() || path_arg.contains('\0') {
        return Err(invalid(
            "args.path must be a non-empty path without NUL bytes",
        ));
    }
    let resolved = {
        let path = Path::new(path_arg);
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            cwd.join(path)
        }
    };
    let mut file = open_regular_input(&resolved, &resolved, false, context)?;
    let mut bytes = Vec::new();
    let limit = (MAX_PACKAGE_SET_BYTES + 1) as u64;
    file.by_ref()
        .take(limit)
        .read_to_end(&mut bytes)
        .map_err(|error| io_error(error, format!("reading {}", resolved.display())))?;
    if bytes.len() > MAX_PACKAGE_SET_BYTES {
        return Err(invalid(format!(
            "package set file exceeds the {MAX_PACKAGE_SET_BYTES}-byte limit: {}",
            resolved.display()
        )));
    }
    let text = String::from_utf8(bytes)
        .map_err(|error| invalid(format!("package set file is not valid UTF-8: {error}")))?;
    Ok((resolved, text))
}

fn load_desired_specs(
    operation: &str,
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<(Vec<PackageSpec>, Option<String>), AppletError> {
    let path_arg = optional_present_string(args, "path")?;
    let text_arg = optional_present_string(args, "text")?;
    let packages_arg = optional_string_list(args, "packages", context)?;
    let source_count = usize::from(path_arg.is_some())
        + usize::from(text_arg.is_some())
        + usize::from(packages_arg.is_some());
    if source_count != 1 {
        return Err(invalid(
            "provide exactly one of args.path, args.text, or args.packages",
        ));
    }
    if let Some(path_str) = path_arg {
        let (resolved, contents) = read_package_set_file(path_str, cwd, context)?;
        let specs =
            parse_package_set(&contents).map_err(|error| packages_error(operation, error))?;
        Ok((specs, Some(resolved.display().to_string())))
    } else if let Some(text) = text_arg {
        let specs = parse_package_set(text).map_err(|error| packages_error(operation, error))?;
        Ok((specs, None))
    } else {
        let list = packages_arg.unwrap_or_default();
        let specs = parse_specs(operation, &list, context)?;
        Ok((specs, None))
    }
}

fn info_to_json(info: Option<PackageInfo>, argv: Option<Vec<String>>) -> Value {
    match info {
        None => json!({
            "found": false,
            "name": null,
            "version": null,
            "description": null,
            "install_reason": null,
            "repository": null,
            "architecture": null,
            "url": null,
            "depends": [],
            "required_by": [],
            "optional_for": [],
            "provides": [],
            "conflicts": [],
            "replaces": [],
            "groups": [],
            "licenses": [],
            "packager": null,
            "install_date": null,
            "validated_by": null,
            "argv": argv,
        }),
        Some(info) => json!({
            "found": true,
            "name": info.name,
            "version": info.version,
            "description": info.description,
            "install_reason": info.install_reason,
            "repository": info.repository,
            "architecture": info.architecture,
            "url": info.url,
            "depends": info.depends,
            "required_by": info.required_by,
            "optional_for": info.optional_for,
            "provides": info.provides,
            "conflicts": info.conflicts,
            "replaces": info.replaces,
            "groups": info.groups,
            "licenses": info.licenses,
            "packager": info.packager,
            "install_date": info.install_date,
            "validated_by": info.validated_by,
            "argv": argv,
        }),
    }
}

/// `pkg.ensure`: computes exact install/remove deltas and `pacman` argv against `installed` or
/// a fixture `root`, optionally waits on `lock_path`, and verifies post-operation `-Q` state
/// when `post_installed` is supplied.
pub(super) fn pkg_ensure(
    args: &Map<String, Value>,
    _cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let dry_run = optional_bool(args, "dry_run", true)?;
    let needed = optional_bool(args, "needed", true)?;
    let remove_mode = parse_remove_mode(args)?;
    let present_raw = optional_string_list(args, "present", context)?.unwrap_or_default();
    let absent_raw = optional_string_list(args, "absent", context)?.unwrap_or_default();
    let present = parse_specs("pkg.ensure", &present_raw, context)?;
    let absent = parse_specs("pkg.ensure", &absent_raw, context)?;
    let post_installed_raw = optional_string_list(args, "post_installed", context)?;

    let (lock_path, waited_ms, timed_out) = check_lock_if_requested(args, context)?;
    if timed_out {
        return Ok(json!({
            "outcome": "lock_timeout",
            "installed": [],
            "removed": [],
            "already": [],
            "failed": [],
            "to_install": [],
            "to_remove": [],
            "install_argv": null,
            "remove_argv": null,
            "changed": false,
            "dry_run": dry_run,
            "verified": false,
            "lock_path": lock_path,
            "waited_ms": waited_ms,
        }));
    }

    if !dry_run && post_installed_raw.is_none() {
        return Err(failed(
            "unsupported_operation",
            "pkg.ensure does not execute privileged pacman commands in-process; pass dry_run: true or post_installed for verification",
        ));
    }

    let current = read_installed_names("pkg.ensure", args, false, context)?;
    let current_refs: Vec<&str> = current.iter().map(String::as_str).collect();
    let plan = arch::plan_ensure(&present, &absent, &current_refs, remove_mode, needed)
        .map_err(|error| packages_error("pkg.ensure", error))?;

    let mut already_set = BTreeSet::new();
    let mut already = Vec::new();
    for name in plan
        .already_present
        .iter()
        .chain(plan.already_absent.iter())
    {
        if already_set.insert(name.as_str()) {
            already.push(name.clone());
        }
    }
    let install_argv = plan.install_argv.as_ref().map(|inv| inv.to_argv());
    let remove_argv = plan.remove_argv.as_ref().map(|inv| inv.to_argv());

    if let Some(post_raw) = post_installed_raw {
        let post_specs = parse_specs("pkg.ensure", &post_raw, context)?;
        let post_refs: Vec<&str> = post_specs.iter().map(PackageSpec::name).collect();
        let verification = arch::verify_ensure(&plan, &post_refs);
        let outcome = if verification.failed.is_empty() {
            "ok"
        } else {
            "partial"
        };
        Ok(json!({
            "outcome": outcome,
            "installed": verification.installed,
            "removed": verification.removed,
            "already": already,
            "failed": verification.failed,
            "to_install": plan.to_install,
            "to_remove": plan.to_remove,
            "install_argv": install_argv,
            "remove_argv": remove_argv,
            "changed": verification.changed,
            "dry_run": dry_run,
            "verified": true,
            "lock_path": lock_path,
            "waited_ms": waited_ms,
        }))
    } else {
        let outcome = if plan.changed { "planned" } else { "ok" };
        Ok(json!({
            "outcome": outcome,
            "installed": [],
            "removed": [],
            "already": already,
            "failed": [],
            "to_install": plan.to_install,
            "to_remove": plan.to_remove,
            "install_argv": install_argv,
            "remove_argv": remove_argv,
            "changed": plan.changed,
            "dry_run": dry_run,
            "verified": false,
            "lock_path": lock_path,
            "waited_ms": waited_ms,
        }))
    }
}

/// `pkg.list`: lists installed, explicit, or orphan packages from a fixture `root` local DB
/// or parses raw `pacman -Q`/`-Qe`/`-Qtdq` output.
pub(super) fn pkg_list(
    args: &Map<String, Value>,
    _cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let explicit = optional_bool(args, "explicit", false)?;
    let orphans = optional_bool(args, "orphans", false)?;
    if explicit && orphans {
        return Err(invalid(
            "args.explicit and args.orphans are mutually exclusive",
        ));
    }
    let root = optional_absolute_path(args, "root")?;
    let raw = optional_present_string(args, "raw")?;
    if root.is_some() && raw.is_some() {
        return Err(invalid("args.root and args.raw are mutually exclusive"));
    }
    if root.is_none() && raw.is_none() {
        return Err(invalid("pkg.list requires args.root or args.raw"));
    }

    let (scope_name, filter, argv) = if orphans {
        ("orphans", ListFilter::Orphans, arch::orphans().to_argv())
    } else if explicit {
        (
            "explicit",
            ListFilter::Explicit,
            arch::list_installed(ListScope::Explicit).to_argv(),
        )
    } else {
        (
            "all",
            ListFilter::All,
            arch::list_installed(ListScope::All).to_argv(),
        )
    };

    let packages: Vec<Value> = if let Some(raw) = raw {
        if orphans {
            arch::parse_orphans(raw)
                .map_err(|error| packages_error("pkg.list", error))?
                .into_iter()
                .map(|spec| json!({ "name": spec.name(), "version": null }))
                .collect()
        } else {
            arch::parse_installed(raw)
                .map_err(|error| packages_error("pkg.list", error))?
                .into_iter()
                .map(|pkg| json!({ "name": pkg.name, "version": pkg.version }))
                .collect()
        }
    } else {
        let root = root.expect("checked root or raw is present");
        let entries =
            arch::read_local_db_entries(root).map_err(|error| packages_error("pkg.list", error))?;
        arch::list_from_entries(&entries, filter)
            .into_iter()
            .map(|pkg| json!({ "name": pkg.name, "version": pkg.version }))
            .collect()
    };

    context.checkpoint()?;
    let count = packages.len();
    Ok(json!({
        "scope": scope_name,
        "packages": packages,
        "count": count,
        "argv": argv,
    }))
}

/// `pkg.owner`: finds the package owning a file path from `<root>/var/lib/pacman/local/*/files`
/// or parses raw `pacman -Qo` output.
pub(super) fn pkg_owner(
    args: &Map<String, Value>,
    _cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let path = optional_present_string(args, "path")?;
    let root = optional_absolute_path(args, "root")?;
    let raw = optional_present_string(args, "raw")?;
    if root.is_some() && raw.is_some() {
        return Err(invalid("args.root and args.raw are mutually exclusive"));
    }
    if root.is_none() && raw.is_none() {
        return Err(invalid("pkg.owner requires args.root or args.raw"));
    }
    let argv = match path {
        Some(path) => Some(
            arch::owner(path)
                .map_err(|error| packages_error("pkg.owner", error))?
                .to_argv(),
        ),
        None => None,
    };

    let ownership = if let Some(raw) = raw {
        arch::parse_owner(raw).map_err(|error| packages_error("pkg.owner", error))?
    } else {
        let root = root.expect("checked root or raw is present");
        let Some(query_path) = path else {
            return Err(invalid("args.path is required when querying args.root"));
        };
        arch::owner_in_root(root, query_path).map_err(|error| packages_error("pkg.owner", error))?
    };

    context.checkpoint()?;
    Ok(match ownership {
        Ownership::Owned(owner) => json!({
            "owned": true,
            "path": owner.path,
            "name": owner.name,
            "version": owner.version,
            "argv": argv,
        }),
        Ownership::NotOwned => json!({
            "owned": false,
            "path": path,
            "name": null,
            "version": null,
            "argv": argv,
        }),
    })
}

/// `pkg.info`: reads package metadata from `<root>/var/lib/pacman/local/<pkg>/desc` or parses
/// raw `pacman -Qi` / `-Si` output.
pub(super) fn pkg_info(
    args: &Map<String, Value>,
    _cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let name_arg = optional_present_string(args, "name")?;
    let root = optional_absolute_path(args, "root")?;
    let raw = optional_present_string(args, "raw")?;
    if root.is_some() && raw.is_some() {
        return Err(invalid("args.root and args.raw are mutually exclusive"));
    }
    if root.is_none() && raw.is_none() {
        return Err(invalid("pkg.info requires args.root or args.raw"));
    }

    let spec = match name_arg {
        Some(name) => Some(PackageSpec::parse(name).map_err(|e| packages_error("pkg.info", e))?),
        None => None,
    };
    let argv = spec.as_ref().map(|s| arch::info(s).to_argv());

    let info = if let Some(raw) = raw {
        let parsed = arch::parse_info(raw).map_err(|error| packages_error("pkg.info", error))?;
        if let Some(expected) = &spec {
            if parsed.name != expected.name() {
                return Err(invalid(format!(
                    "pkg.info: raw output is for package {:?}, expected {:?}",
                    parsed.name,
                    expected.name()
                )));
            }
        }
        Some(parsed)
    } else {
        let root = root.expect("checked root or raw is present");
        let Some(pkg) = &spec else {
            return Err(invalid("args.name is required when querying args.root"));
        };
        arch::info_in_root(root, pkg).map_err(|error| packages_error("pkg.info", error))?
    };

    context.checkpoint()?;
    Ok(info_to_json(info, argv))
}

fn parse_installed_entries(
    operation: &str,
    field: &str,
    values: &[&str],
    context: &ExecutionContext<'_>,
) -> Result<Vec<InstalledPackage>, AppletError> {
    let mut out = Vec::with_capacity(values.len());
    for (index, item) in values.iter().enumerate() {
        checkpoint_work(context, index)?;
        let mut parsed =
            arch::parse_installed(item).map_err(|error| packages_error(operation, error))?;
        if parsed.len() != 1 {
            return Err(invalid(format!(
                "{operation}: args.{field}[{index}] must be a single \"name version\" entry"
            )));
        }
        out.push(parsed.remove(0));
    }
    Ok(out)
}

/// `pkg.upgrade_plan`: parses `checkupdates` / `pacman -Qu` output or computes pending upgrades
/// from `installed` and `available` lists, returning the exact `pacman -Syu` / `-Syyuu` argv.
pub(super) fn pkg_upgrade_plan(
    args: &Map<String, Value>,
    _cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let raw = optional_present_string(args, "raw")?;
    let installed_raw = optional_string_list(args, "installed", context)?;
    let available_raw = optional_string_list(args, "available", context)?;
    let ignored_raw = optional_string_list(args, "ignored", context)?.unwrap_or_default();
    let overwrite_raw = optional_string_list(args, "overwrite", context)?.unwrap_or_default();
    let downgrade = optional_bool(args, "downgrade", false)?;

    if raw.is_some() && (installed_raw.is_some() || available_raw.is_some()) {
        return Err(invalid(
            "args.raw is mutually exclusive with args.installed and args.available",
        ));
    }

    let argv = arch::upgrade(&overwrite_raw, downgrade)
        .map_err(|error| packages_error("pkg.upgrade_plan", error))?
        .to_argv();

    let upgrades = if let Some(raw) = raw {
        let ignored_set: BTreeSet<&str> = ignored_raw.iter().copied().collect();
        let mut list = arch::parse_upgrade_plan(raw)
            .map_err(|error| packages_error("pkg.upgrade_plan", error))?;
        for item in &mut list {
            if ignored_set.contains(item.name.as_str()) {
                item.ignored = true;
            }
        }
        list
    } else if let (Some(inst), Some(avail)) = (installed_raw, available_raw) {
        let installed = parse_installed_entries("pkg.upgrade_plan", "installed", &inst, context)?;
        let available = parse_installed_entries("pkg.upgrade_plan", "available", &avail, context)?;
        let ignored_specs = parse_specs("pkg.upgrade_plan", &ignored_raw, context)?;
        let ignored_refs: Vec<&str> = ignored_specs.iter().map(PackageSpec::name).collect();
        arch::compute_upgrade_plan(&installed, &available, &ignored_refs)
    } else {
        return Err(invalid(
            "pkg.upgrade_plan requires args.raw or both args.installed and args.available",
        ));
    };

    context.checkpoint()?;
    let ignored_count = upgrades.iter().filter(|u| u.ignored).count();
    let count = upgrades.len();
    let encoded: Vec<Value> = upgrades
        .into_iter()
        .map(|u| {
            json!({
                "name": u.name,
                "from": u.from,
                "to": u.to,
                "ignored": u.ignored,
            })
        })
        .collect();
    Ok(json!({
        "upgrades": encoded,
        "count": count,
        "ignored_count": ignored_count,
        "argv": argv,
    }))
}

/// `pkg.set_load`: reads a `*.packages` set file from `path` (or parses inline `text`),
/// dropping `#` comments and blank lines and validating every package name.
pub(super) fn pkg_set_load(
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let path_arg = optional_present_string(args, "path")?;
    let text_arg = optional_present_string(args, "text")?;
    if path_arg.is_some() == text_arg.is_some() {
        return Err(invalid(
            "pkg.set_load requires exactly one of args.path or args.text",
        ));
    }
    let (resolved_path, text) = if let Some(path_str) = path_arg {
        let (resolved, contents) = read_package_set_file(path_str, cwd, context)?;
        (Some(resolved.display().to_string()), contents)
    } else {
        (None, text_arg.unwrap_or_default().to_string())
    };
    let specs = parse_package_set(&text).map_err(|error| packages_error("pkg.set_load", error))?;
    let packages: Vec<String> = specs.into_iter().map(|s| s.name().to_string()).collect();
    let count = packages.len();
    context.checkpoint()?;
    Ok(json!({
        "packages": packages,
        "count": count,
        "path": resolved_path,
    }))
}

/// `pkg.sync_set`: computes install/remove deltas between a desired package set and `installed`
/// or `<root>/var/lib/pacman/local`, with optional `db.lck` waiting.
pub(super) fn pkg_sync_set(
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let remove_extra = optional_bool(args, "remove_extra", false)?;
    let explicit_only = optional_bool(args, "explicit_only", false)?;
    let remove_mode = parse_remove_mode(args)?;
    let (desired_specs, _source_path) = load_desired_specs("pkg.sync_set", args, cwd, context)?;

    let (lock_path, waited_ms, timed_out) = check_lock_if_requested(args, context)?;
    if timed_out {
        return Ok(json!({
            "outcome": "lock_timeout",
            "desired": [],
            "install": [],
            "extra": [],
            "remove": [],
            "install_argv": null,
            "remove_argv": null,
            "changed": false,
            "lock_path": lock_path,
            "waited_ms": waited_ms,
        }));
    }

    let current = read_installed_names("pkg.sync_set", args, explicit_only, context)?;
    let current_refs: Vec<&str> = current.iter().map(String::as_str).collect();
    let delta = set_delta(&desired_specs, &current_refs);

    let mut seen_desired = BTreeSet::new();
    let mut desired = Vec::new();
    for spec in &desired_specs {
        if seen_desired.insert(spec.name()) {
            desired.push(spec.name().to_string());
        }
    }

    let install_argv = if delta.install.is_empty() {
        None
    } else {
        let install_refs: Vec<&str> = delta.install.iter().map(String::as_str).collect();
        let install_specs = parse_specs("pkg.sync_set", &install_refs, context)?;
        Some(
            arch::install(&install_specs, true)
                .map_err(|error| packages_error("pkg.sync_set", error))?
                .to_argv(),
        )
    };

    let remove = if remove_extra {
        delta.remove.clone()
    } else {
        Vec::new()
    };
    let remove_argv = if remove.is_empty() {
        None
    } else {
        let remove_refs: Vec<&str> = remove.iter().map(String::as_str).collect();
        let remove_specs = parse_specs("pkg.sync_set", &remove_refs, context)?;
        Some(
            arch::remove(&remove_specs, remove_mode)
                .map_err(|error| packages_error("pkg.sync_set", error))?
                .to_argv(),
        )
    };

    let changed = !delta.install.is_empty() || !remove.is_empty();
    let outcome = if changed { "changes_needed" } else { "in_sync" };
    context.checkpoint()?;
    Ok(json!({
        "outcome": outcome,
        "desired": desired,
        "install": delta.install,
        "extra": delta.remove,
        "remove": remove,
        "install_argv": install_argv,
        "remove_argv": remove_argv,
        "changed": changed,
        "lock_path": lock_path,
        "waited_ms": waited_ms,
    }))
}
