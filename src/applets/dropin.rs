//! Validated drop-in install applet (`system.install_dropin`, issue #321).
//!
//! Stages bytes beside the target path, validates the staged copy with the
//! built-in or overridden owning tool (without invoking a shell), applies mode
//! and optional owner/group on the staged file, renames it atomically into
//! place, runs the matching reload command(s), and rolls back to the previous
//! bytes on reload failure when `rollback_on_reload_failure` is true.

use super::filesystem::resolve_path;
use super::{failed, invalid, io_error, optional_bool, AppletError, ExecutionContext};
use crate::privilege::dropin::{
    install_dropin_with_options, profile_for_path, reload_action_argv, run_argv, sha256_hex,
    Failure, Replacement, Rollback,
};
use serde_json::{json, Map, Value};
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::{Component, Path};

const MAX_DROPIN_BYTES: usize = 16 * 1024 * 1024;

pub(super) fn install(
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;

    let raw_path = required_safe_path(args, "path")?;
    let target = resolve_path(raw_path, cwd);
    check_target_not_symlink(&target)?;

    let bytes = load_dropin_bytes(args, cwd)?;
    let new_sha256 = sha256_hex(&bytes);
    let profile = profile_for_path(&target);

    let mode_text = parse_mode(args, profile.and_then(|item| item.default_mode))?;
    let mode_bits = mode_text
        .as_deref()
        .map(|text| u32::from_str_radix(text, 8))
        .transpose()
        .map_err(|_| invalid("args.mode is not a valid octal mode"))?;
    let owner = parse_owner(args)?;
    let group = parse_group(args)?;

    let (validate_argv, validate_appends_path) = resolve_validator(args, profile)?;
    let reload_commands = resolve_reload(args, profile)?;
    let rollback_on_reload_failure = optional_bool(args, "rollback_on_reload_failure", true)?;
    let dry_run = optional_bool(args, "dry_run", false)?;

    let profile_name = profile.map(|item| item.name);
    let current = read_current_state(&target)?;
    let bytes_match = current
        .as_ref()
        .is_some_and(|state| state.bytes.as_slice() == bytes.as_slice());
    let mode_matches = match (mode_bits, current.as_ref().and_then(|state| state.mode)) {
        (Some(wanted), Some(actual)) => wanted == actual,
        _ => true,
    };
    let owner_matches = match (owner, current.as_ref().and_then(|state| state.uid)) {
        (Some(wanted), Some(actual)) => wanted == actual,
        _ => true,
    };
    let group_matches = match (group, current.as_ref().and_then(|state| state.gid)) {
        (Some(wanted), Some(actual)) => wanted == actual,
        _ => true,
    };
    let metadata_matches = mode_matches && owner_matches && group_matches;
    let previous_sha256 = current.as_ref().map(|state| sha256_hex(&state.bytes));

    if bytes_match && metadata_matches {
        return Ok(build_result(
            false,
            false,
            false,
            dry_run,
            raw_path,
            profile_name,
            mode_text.as_deref(),
            previous_sha256.as_deref(),
            &new_sha256,
            &validate_argv,
            &reload_commands,
            rollback_on_reload_failure,
        ));
    }

    if bytes_match {
        if !dry_run {
            apply_metadata(&target, mode_bits, owner, group)?;
        }
        return Ok(build_result(
            true,
            false,
            false,
            dry_run,
            raw_path,
            profile_name,
            mode_text.as_deref(),
            previous_sha256.as_deref(),
            &new_sha256,
            &validate_argv,
            &reload_commands,
            rollback_on_reload_failure,
        ));
    }

    if dry_run {
        return Ok(build_result(
            true,
            false,
            false,
            true,
            raw_path,
            profile_name,
            mode_text.as_deref(),
            previous_sha256.as_deref(),
            &new_sha256,
            &validate_argv,
            &reload_commands,
            rollback_on_reload_failure,
        ));
    }

    context.checkpoint()?;
    let outcome = install_dropin_with_options(
        &target,
        &bytes,
        rollback_on_reload_failure,
        false,
        |staged| {
            if validate_argv.is_empty() {
                return Ok(());
            }
            let path_arg = validate_appends_path.then_some(staged);
            run_argv(&validate_argv, path_arg)
        },
        |replacement, dest| match replacement {
            Replacement::Staged(staged) => {
                apply_metadata(staged, mode_bits, owner, group).map_err(|error| error.message)?;
                sync_file(staged)?;
                fs::rename(staged, dest).map_err(|error| {
                    format!(
                        "cannot install {} to {}: {error}",
                        staged.display(),
                        dest.display()
                    )
                })?;
                sync_parent_dir(dest);
                Ok(())
            }
            Replacement::Remove => match fs::remove_file(dest) {
                Ok(()) => {
                    sync_parent_dir(dest);
                    Ok(())
                }
                Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
                Err(error) => Err(format!("cannot remove {}: {error}", dest.display())),
            },
        },
        || {
            for command in &reload_commands {
                run_argv(command, None)?;
            }
            Ok(())
        },
    );
    context.checkpoint()?;

    if let Some(failure) = outcome.failure {
        return Err(failure_to_error(&target, failure));
    }

    Ok(build_result(
        outcome.changed,
        outcome.validated && !validate_argv.is_empty(),
        outcome.reloaded && !reload_commands.is_empty(),
        false,
        raw_path,
        profile_name,
        mode_text.as_deref(),
        outcome.previous_sha256.as_deref(),
        &new_sha256,
        &validate_argv,
        &reload_commands,
        rollback_on_reload_failure,
    ))
}

#[allow(clippy::too_many_arguments)]
fn build_result(
    changed: bool,
    validated: bool,
    reloaded: bool,
    dry_run: bool,
    path: &str,
    profile: Option<&str>,
    mode: Option<&str>,
    previous_sha256: Option<&str>,
    sha256: &str,
    validate_argv: &[String],
    reload_commands: &[Vec<String>],
    rollback_on_reload_failure: bool,
) -> Value {
    json!({
        "changed": changed,
        "validated": validated,
        "reloaded": reloaded,
        "dry_run": dry_run,
        "path": path,
        "profile": profile,
        "mode": mode,
        "previous_sha256": previous_sha256,
        "sha256": sha256,
        "validate_argv": validate_argv,
        "reload_commands": reload_commands,
        "rollback_on_reload_failure": rollback_on_reload_failure,
    })
}

fn failure_to_error(target: &Path, failure: Failure) -> AppletError {
    match failure {
        Failure::Read { message } => failed("io_error", message),
        Failure::Stage { message } => failed("stage_failed", message),
        Failure::Validation { message } => failed(
            "validation_failed",
            format!(
                "refusing to install an invalid {}: {message}",
                target.display()
            ),
        ),
        Failure::Install { message } => failed("install_failed", message),
        Failure::Reload { message, rollback } => failed(
            "reload_failed",
            format!(
                "reload failed after installing {}: {message} (rollback: {})",
                target.display(),
                describe_rollback(&rollback)
            ),
        ),
    }
}

fn describe_rollback(rollback: &Rollback) -> String {
    match rollback {
        Rollback::Restored => "restored previous state and reloaded".to_string(),
        Rollback::RestoredReloadFailed { message } => {
            format!("restored previous state, but rollback reload failed: {message}")
        }
        Rollback::RestoreFailed {
            message,
            left_in_place,
        } => {
            format!(
                "restore failed ({message}); new file left in place at {}",
                left_in_place.display()
            )
        }
        Rollback::Skipped => "disabled; new file left in place".to_string(),
    }
}

fn required_safe_path<'a>(args: &'a Map<String, Value>, key: &str) -> Result<&'a str, AppletError> {
    let text = args
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| invalid(format!("args.{key} must be a string")))?;
    validate_safe_path_text(text, key)?;
    Ok(text)
}

fn validate_safe_path_text(text: &str, key: &str) -> Result<(), AppletError> {
    if text.is_empty() {
        return Err(invalid(format!("args.{key} must be nonempty")));
    }
    if text.contains('\0') {
        return Err(invalid(format!("args.{key} must not contain a NUL byte")));
    }
    if text.ends_with('/') || text.ends_with('\\') {
        return Err(invalid(format!(
            "args.{key} must name a file, not a directory"
        )));
    }
    if text.split(['/', '\\']).any(|segment| segment == "..")
        || Path::new(text)
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(invalid(format!(
            "args.{key} must not contain parent-directory traversal (..)"
        )));
    }
    Ok(())
}

fn check_target_not_symlink(target: &Path) -> Result<(), AppletError> {
    match fs::symlink_metadata(target) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(invalid(format!(
            "refusing to install drop-in through symlink {}",
            target.display()
        ))),
        Ok(metadata) if !metadata.is_file() => Err(invalid(format!(
            "drop-in target is not a regular file: {}",
            target.display()
        ))),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io_error(error, format!("checking {}", target.display()))),
    }
}

fn load_dropin_bytes(args: &Map<String, Value>, cwd: &Path) -> Result<Vec<u8>, AppletError> {
    let has_content = args.contains_key("content");
    let has_source = args.contains_key("source");
    match (has_content, has_source) {
        (true, false) => {
            let content = args
                .get("content")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid("args.content must be a string"))?;
            if content.len() > MAX_DROPIN_BYTES {
                return Err(invalid(format!(
                    "args.content exceeds the {MAX_DROPIN_BYTES}-byte limit"
                )));
            }
            Ok(content.as_bytes().to_vec())
        }
        (false, true) => {
            let raw_source = required_safe_path(args, "source")?;
            let source_path = resolve_path(raw_source, cwd);
            let metadata = fs::symlink_metadata(&source_path)
                .map_err(|error| io_error(error, format!("checking {}", source_path.display())))?;
            if metadata.file_type().is_symlink() {
                return Err(invalid(format!(
                    "refusing to read drop-in source through symlink {}",
                    source_path.display()
                )));
            }
            if !metadata.is_file() {
                return Err(invalid(format!(
                    "drop-in source is not a regular file: {}",
                    source_path.display()
                )));
            }
            if metadata.len() > MAX_DROPIN_BYTES as u64 {
                return Err(invalid(format!(
                    "args.source exceeds the {MAX_DROPIN_BYTES}-byte limit"
                )));
            }
            let file = File::open(&source_path)
                .map_err(|error| io_error(error, format!("opening {}", source_path.display())))?;
            let mut bytes = Vec::new();
            file.take((MAX_DROPIN_BYTES + 1) as u64)
                .read_to_end(&mut bytes)
                .map_err(|error| io_error(error, format!("reading {}", source_path.display())))?;
            if bytes.len() > MAX_DROPIN_BYTES {
                return Err(invalid(format!(
                    "args.source exceeds the {MAX_DROPIN_BYTES}-byte limit"
                )));
            }
            Ok(bytes)
        }
        _ => Err(invalid(
            "system.install_dropin requires exactly one of args.content or args.source",
        )),
    }
}

struct CurrentState {
    bytes: Vec<u8>,
    mode: Option<u32>,
    uid: Option<u32>,
    gid: Option<u32>,
}

fn read_current_state(path: &Path) -> Result<Option<CurrentState>, AppletError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io_error(error, format!("checking {}", path.display()))),
    };
    if metadata.file_type().is_symlink() {
        return Err(invalid(format!(
            "refusing to install drop-in through symlink {}",
            path.display()
        )));
    }
    if !metadata.is_file() {
        return Err(invalid(format!(
            "drop-in target is not a regular file: {}",
            path.display()
        )));
    }
    let bytes =
        fs::read(path).map_err(|error| io_error(error, format!("reading {}", path.display())))?;
    #[cfg(unix)]
    let (mode, uid, gid) = {
        use std::os::unix::fs::MetadataExt;
        (
            Some(metadata.mode() & 0o7777),
            Some(metadata.uid()),
            Some(metadata.gid()),
        )
    };
    #[cfg(not(unix))]
    let (mode, uid, gid) = (None, None, None);
    Ok(Some(CurrentState {
        bytes,
        mode,
        uid,
        gid,
    }))
}

fn parse_mode(
    args: &Map<String, Value>,
    default_mode: Option<&str>,
) -> Result<Option<String>, AppletError> {
    let text = match args.get("mode") {
        None => return Ok(default_mode.map(str::to_string)),
        Some(value) => value
            .as_str()
            .ok_or_else(|| invalid("args.mode must be octal text such as \"0440\""))?,
    };
    if text.is_empty() || text.len() > 4 || !text.bytes().all(|byte| (b'0'..=b'7').contains(&byte))
    {
        return Err(invalid(format!(
            "args.mode {text:?} must be 1 to 4 octal digits"
        )));
    }
    Ok(Some(text.to_string()))
}

fn resolve_validator(
    args: &Map<String, Value>,
    profile: Option<&crate::privilege::dropin::DropinProfile>,
) -> Result<(Vec<String>, bool), AppletError> {
    if let Some(value) = args.get("validate") {
        let argv = parse_argv_list(value, "validate")?;
        return Ok((argv, true));
    }
    match profile {
        Some(item) => Ok((
            item.validate_argv
                .iter()
                .map(|part| (*part).to_string())
                .collect(),
            item.validate_appends_path,
        )),
        None => Ok((Vec::new(), true)),
    }
}

fn resolve_reload(
    args: &Map<String, Value>,
    profile: Option<&crate::privilege::dropin::DropinProfile>,
) -> Result<Vec<Vec<String>>, AppletError> {
    let has_reload = args.contains_key("reload");
    let has_action = args.contains_key("reload_action");
    if has_reload && has_action {
        return Err(invalid(
            "args.reload and args.reload_action are mutually exclusive",
        ));
    }
    if let Some(value) = args.get("reload") {
        let argv = parse_argv_list(value, "reload")?;
        return Ok(if argv.is_empty() {
            Vec::new()
        } else {
            vec![argv]
        });
    }
    if let Some(value) = args.get("reload_action") {
        let action = value
            .as_str()
            .ok_or_else(|| invalid("args.reload_action must be a string"))?;
        return reload_action_argv(action)
            .ok_or_else(|| invalid(format!("unknown args.reload_action {action:?}")));
    }
    Ok(profile
        .map(|item| {
            item.reload_commands
                .iter()
                .map(|argv| argv.iter().map(|part| (*part).to_string()).collect())
                .collect()
        })
        .unwrap_or_default())
}

fn parse_argv_list(value: &Value, key: &str) -> Result<Vec<String>, AppletError> {
    let items = value
        .as_array()
        .ok_or_else(|| invalid(format!("args.{key} must be a list of strings")))?;
    let mut argv = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let text = item
            .as_str()
            .ok_or_else(|| invalid(format!("args.{key}[{index}] must be a string")))?;
        if text.contains('\0') {
            return Err(invalid(format!(
                "args.{key}[{index}] must not contain a NUL byte"
            )));
        }
        if index == 0 && text.is_empty() {
            return Err(invalid(format!("args.{key}[0] must be a nonempty program")));
        }
        argv.push(text.to_string());
    }
    Ok(argv)
}

#[cfg(unix)]
fn parse_owner(args: &Map<String, Value>) -> Result<Option<u32>, AppletError> {
    let Some(value) = args.get("owner") else {
        return Ok(None);
    };
    parse_unix_id(value, "owner", "/etc/passwd").map(Some)
}

#[cfg(unix)]
fn parse_group(args: &Map<String, Value>) -> Result<Option<u32>, AppletError> {
    let Some(value) = args.get("group") else {
        return Ok(None);
    };
    parse_unix_id(value, "group", "/etc/group").map(Some)
}

#[cfg(not(unix))]
fn parse_owner(args: &Map<String, Value>) -> Result<Option<u32>, AppletError> {
    if args.contains_key("owner") {
        return Err(invalid("args.owner is only supported on Unix"));
    }
    Ok(None)
}

#[cfg(not(unix))]
fn parse_group(args: &Map<String, Value>) -> Result<Option<u32>, AppletError> {
    if args.contains_key("group") {
        return Err(invalid("args.group is only supported on Unix"));
    }
    Ok(None)
}

#[cfg(unix)]
fn parse_unix_id(value: &Value, field: &str, db_path: &str) -> Result<u32, AppletError> {
    let text = value.as_str().ok_or_else(|| {
        invalid(format!(
            "args.{field} must be a user/group name or numeric id"
        ))
    })?;
    if text.is_empty() || text.contains('\0') || text.contains(':') || text.trim() != text {
        return Err(invalid(format!(
            "args.{field} must be a nonempty name or numeric id without whitespace, NUL, or ':'"
        )));
    }
    if text.bytes().all(|byte| byte.is_ascii_digit()) {
        return text.parse::<u32>().map_err(|_| {
            invalid(format!(
                "args.{field} {text:?} is out of range for a 32-bit id"
            ))
        });
    }
    lookup_unix_id(db_path, text, field)
}

#[cfg(unix)]
fn lookup_unix_id(db_path: &str, name: &str, field: &str) -> Result<u32, AppletError> {
    let contents = fs::read_to_string(db_path)
        .map_err(|error| io_error(error, format!("reading {db_path}")))?;
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split(':');
        let Some(entry_name) = parts.next() else {
            continue;
        };
        let _password = parts.next();
        let Some(id_text) = parts.next() else {
            continue;
        };
        if entry_name == name {
            return id_text.parse::<u32>().map_err(|_| {
                invalid(format!(
                    "invalid numeric id {id_text:?} for {field} {name:?} in {db_path}"
                ))
            });
        }
    }
    Err(invalid(format!("unknown {field} {name:?}")))
}

#[cfg(unix)]
fn apply_metadata(
    path: &Path,
    mode: Option<u32>,
    uid: Option<u32>,
    gid: Option<u32>,
) -> Result<(), AppletError> {
    use std::os::unix::fs::PermissionsExt;
    if uid.is_some() || gid.is_some() {
        std::os::unix::fs::chown(path, uid, gid).map_err(|error| {
            io_error(error, format!("setting owner/group on {}", path.display()))
        })?;
    }
    if let Some(bits) = mode {
        fs::set_permissions(path, fs::Permissions::from_mode(bits))
            .map_err(|error| io_error(error, format!("setting mode on {}", path.display())))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn apply_metadata(
    _path: &Path,
    _mode: Option<u32>,
    uid: Option<u32>,
    gid: Option<u32>,
) -> Result<(), AppletError> {
    if uid.is_some() || gid.is_some() {
        return Err(invalid("owner/group changes are only supported on Unix"));
    }
    Ok(())
}

fn sync_file(path: &Path) -> Result<(), String> {
    let file = File::open(path)
        .map_err(|error| format!("cannot open {} to sync: {error}", path.display()))?;
    file.sync_all()
        .map_err(|error| format!("cannot sync {}: {error}", path.display()))
}

#[cfg(unix)]
fn sync_parent_dir(target: &Path) {
    let parent = match target.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    if let Ok(dir) = File::open(parent) {
        let _ = dir.sync_all();
    }
}

#[cfg(not(unix))]
fn sync_parent_dir(_target: &Path) {}
